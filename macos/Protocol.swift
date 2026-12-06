import CoreGraphics
import Foundation

// The agent-wm viewer protocol, exactly as the Linux `agent-wm-view` uses it:
//   GET  /stream       the screen as it changes, in frames (8-byte header: type at [0], LE u32
//                      length at [4..8]): each texture once and again when it changes, then the
//                      scene that places them
//   POST /act          input: move / pointer_down / pointer_up / scroll / raw_key, with "actor": "human"
// Every request carries `Authorization: Bearer $AGENT_WM_TOKEN`.
// The viewer places what agent-wm sends and draws nothing of its own.

private let msgSceneJson: UInt8 = 1
private let msgTexture: UInt8 = 2
private let msgPatch: UInt8 = 4

/// The token agent-wm asks for: from `AGENT_WM_TOKEN` (set by agent-harness when it launches the
/// viewer), or set by the app once it has started a desktop itself. Set before any connection.
nonisolated(unsafe) var agentWmToken = ProcessInfo.processInfo.environment["AGENT_WM_TOKEN"] ?? ""

/// `Authorization` header line for agent-wm, which rejects requests without it.
private var authHeader: String {
    agentWmToken.isEmpty ? "" : "Authorization: Bearer \(agentWmToken)\r\n"
}

/// One thing agent-wm sent: a texture's pixels, or the scene that places the textures sent so far.
enum StreamEvent {
    case texture(id: UInt64, rev: UInt64, width: Int, height: Int, rgba: Data)
    /// The one rectangle of a texture that differs from the revision the viewer holds.
    case patch(id: UInt64, rev: UInt64, x: Int, y: Int, width: Int, height: Int, rgba: Data)
    case scene(Scene)
}

/// Follows `/stream`. Events arrive in the order agent-wm sent them: a scene always comes after
/// the textures it uses. Callbacks run on the stream thread; the caller hops to the main thread.
final class FrameStream: @unchecked Sendable {
    private let host: String
    private let port: UInt16
    private let fdLock = NSLock()
    private var currentFd: Int32 = -1
    private var stopped = false

    var onEvent: ((StreamEvent) -> Void)?
    var onConnectionChanged: ((Bool) -> Void)?

    init(host: String, port: UInt16) {
        self.host = host
        self.port = port
    }

    func start() {
        let thread = Thread { [weak self] in self?.run() }
        thread.name = "agent-wm-view-stream"
        thread.start()
    }

    func stop() {
        fdLock.lock()
        stopped = true
        let fd = currentFd
        currentFd = -1
        fdLock.unlock()
        if fd >= 0 {
            Darwin.shutdown(fd, SHUT_RDWR)
        }
    }

    private var isStopped: Bool {
        fdLock.lock()
        defer { fdLock.unlock() }
        return stopped
    }

    private func run() {
        var backoff = 0.12
        while !isStopped {
            let fd = connectTcp(host: host, port: port)
            guard fd >= 0 else {
                onConnectionChanged?(false)
                Thread.sleep(forTimeInterval: backoff)
                backoff = min(backoff * 2, 2.0)
                continue
            }
            fdLock.lock()
            currentFd = fd
            fdLock.unlock()
            defer {
                fdLock.lock()
                if currentFd == fd { currentFd = -1 }
                fdLock.unlock()
                Darwin.close(fd)
            }
            let req = "GET /stream HTTP/1.1\r\nHost: \(host):\(port)\r\n\(authHeader)Connection: close\r\n\r\n"
            guard writeAll(fd: fd, data: Data(req.utf8)),
                  let status = readStatusAndSkipHeaders(fd: fd), status == 200
            else {
                onConnectionChanged?(false)
                Thread.sleep(forTimeInterval: backoff)
                backoff = min(backoff * 2, 2.0)
                continue
            }
            backoff = 0.12
            onConnectionChanged?(true)
            var header = [UInt8](repeating: 0, count: 8)
            while !isStopped, readExact(fd: fd, into: &header) {
                let len = Int(UInt32(header[4]) | UInt32(header[5]) << 8 | UInt32(header[6]) << 16 | UInt32(header[7]) << 24)
                if len > 64 * 1024 * 1024 { break }
                var payload = Data(count: len)
                let ok = payload.withUnsafeMutableBytes { raw in raw.baseAddress.map { readRaw(fd: fd, $0, len) } ?? (len == 0) }
                guard ok else { break }
                if header[0] == msgTexture, let event = textureEvent(payload) {
                    onEvent?(event)
                } else if header[0] == msgPatch, let event = patchEvent(payload) {
                    onEvent?(event)
                } else if header[0] == msgSceneJson, let scene = parseScene(payload) {
                    onEvent?(.scene(scene))
                }
            }
            onConnectionChanged?(false)
        }
    }
}

/// Sends `/act` requests in order on one keep-alive connection. Order matters: a key release
/// must never overtake its press. Failures are reported, never silently dropped.
final class ActionClient: @unchecked Sendable {
    private let host: String
    private let port: UInt16
    private let queue = DispatchQueue(label: "agent-wm-view-actions", qos: .userInteractive)
    private var fd: Int32 = -1

    init(host: String, port: UInt16) {
        self.host = host
        self.port = port
    }

    private var pendingMove: Data?

    /// Pointer moves arrive faster than they are worth sending: only the newest one waiting goes.
    func sendMove(x: Double, y: Double) {
        guard let body = encode(["op": "move", "x": x, "y": y]) else { return }
        queue.async { [self] in
            let idle = pendingMove == nil
            pendingMove = body
            guard idle else { return }
            queue.async { [self] in
                guard let move = pendingMove else { return }
                pendingMove = nil
                report("move", post(body: move))
            }
        }
    }

    func send(_ op: [String: Any]) {
        guard let body = encode(op) else { return }
        queue.async { [self] in
            // Keep the order things happened in: a move still waiting goes first.
            if let move = pendingMove {
                pendingMove = nil
                report("move", post(body: move))
            }
            report(op["op"] as? String ?? "?", post(body: body))
        }
    }

    private func encode(_ op: [String: Any]) -> Data? {
        var payload = op
        payload["actor"] = "human"
        return try? JSONSerialization.data(withJSONObject: payload)
    }

    private func report(_ op: String, _ error: String?) {
        if let error { fputs("agent-wm-view: \(op) failed: \(error)\n", stderr) }
    }

    /// Returns nil on success, else a description. Retries once on a stale keep-alive socket.
    private func post(body: Data) -> String? {
        for attempt in 0..<2 {
            if fd < 0 {
                fd = connectTcp(host: host, port: port)
                if fd < 0 { return "cannot connect to \(host):\(port)" }
            }
            var wire = Data("POST /act HTTP/1.1\r\nHost: \(host):\(port)\r\n\(authHeader)Content-Type: application/json\r\nContent-Length: \(body.count)\r\nConnection: keep-alive\r\n\r\n".utf8)
            wire.append(body)
            if writeAll(fd: fd, data: wire), let (status, headers, reply) = readResponse(fd: fd) {
                if headers["connection"] == "close" {
                    Darwin.close(fd)
                    fd = -1
                }
                guard status == 200 else { return "HTTP \(status): \(String(decoding: reply, as: UTF8.self))" }
                if let obj = try? JSONSerialization.jsonObject(with: reply) as? [String: Any],
                   obj["ok"] as? Bool == false {
                    return obj["error"] as? String ?? "rejected"
                }
                return nil
            }
            Darwin.close(fd)
            fd = -1
            if attempt == 1 { return "connection lost" }
        }
        return "unreachable"
    }
}

// MARK: - HTTP over a blocking socket (loopback only; mirrors the Linux viewer's std::net code)

/// A texture frame's payload: id, revision (LE u64 each), width, height (LE u32 each), then RGBA.
private func textureEvent(_ payload: Data) -> StreamEvent? {
    guard payload.count >= 24 else { return nil }
    func number<T: FixedWidthInteger>(_ at: Int, _: T.Type) -> T {
        payload.subdata(in: at..<at + MemoryLayout<T>.size).withUnsafeBytes { T(littleEndian: $0.loadUnaligned(as: T.self)) }
    }
    let (width, height) = (Int(number(16, UInt32.self)), Int(number(20, UInt32.self)))
    let rgba = payload.subdata(in: 24..<payload.count)
    guard width > 0, height > 0, rgba.count == width * height * 4 else { return nil }
    return .texture(id: number(0, UInt64.self), rev: number(8, UInt64.self), width: width, height: height, rgba: rgba)
}

/// A patch frame's payload: id, revision (LE u64 each), x, y, width, height (LE u32 each), then RGBA.
private func patchEvent(_ payload: Data) -> StreamEvent? {
    guard payload.count >= 32 else { return nil }
    func number<T: FixedWidthInteger>(_ at: Int, _: T.Type) -> T {
        payload.subdata(in: at..<at + MemoryLayout<T>.size).withUnsafeBytes { T(littleEndian: $0.loadUnaligned(as: T.self)) }
    }
    let (x, y) = (Int(number(16, UInt32.self)), Int(number(20, UInt32.self)))
    let (width, height) = (Int(number(24, UInt32.self)), Int(number(28, UInt32.self)))
    let rgba = payload.subdata(in: 32..<payload.count)
    guard rgba.count == width * height * 4 else { return nil }
    return .patch(id: number(0, UInt64.self), rev: number(8, UInt64.self), x: x, y: y, width: width, height: height, rgba: rgba)
}

private func parseScene(_ payload: Data) -> Scene? {
    guard let json = try? JSONSerialization.jsonObject(with: payload) as? [String: Any],
          let width = json["width"] as? Int, let height = json["height"] as? Int, width > 0, height > 0,
          let list = json["layers"] as? [[String: Any]]
    else { return nil }
    var layers: [SceneLayer] = []
    for item in list {
        guard let dst = item["dst"] as? [Int], dst.count == 4, let clip = item["clip"] as? [Int], clip.count == 4 else { return nil }
        let content: SceneLayer.Content
        if let id = (item["texture"] as? String).flatMap(UInt64.init), let rev = (item["rev"] as? String).flatMap(UInt64.init) {
            content = .texture(id: id, rev: rev)
        } else if let color = item["color"] as? [Int], color.count == 4 {
            content = .fill(SIMD4(Float(color[0]), Float(color[1]), Float(color[2]), Float(color[3])) / 255)
        } else {
            return nil
        }
        layers.append(SceneLayer(
            content: content,
            dst: SIMD4(Float(dst[0]), Float(dst[1]), Float(dst[2]), Float(dst[3])),
            clip: (clip[0], clip[1], clip[2], clip[3])))
    }
    return Scene(width: width, height: height, layers: layers)
}

private func connectTcp(host: String, port: UInt16) -> Int32 {
    var hints = addrinfo()
    hints.ai_socktype = SOCK_STREAM
    hints.ai_family = AF_UNSPEC
    var res: UnsafeMutablePointer<addrinfo>?
    guard getaddrinfo(host, String(port), &hints, &res) == 0 else { return -1 }
    defer { freeaddrinfo(res) }
    var cur = res
    while let info = cur {
        let fd = Darwin.socket(info.pointee.ai_family, info.pointee.ai_socktype, info.pointee.ai_protocol)
        if fd >= 0 {
            var one: Int32 = 1
            setsockopt(fd, IPPROTO_TCP, TCP_NODELAY, &one, socklen_t(MemoryLayout<Int32>.size))
            setsockopt(fd, SOL_SOCKET, SO_NOSIGPIPE, &one, socklen_t(MemoryLayout<Int32>.size))
            var tv = timeval(tv_sec: 10, tv_usec: 0)
            setsockopt(fd, SOL_SOCKET, SO_SNDTIMEO, &tv, socklen_t(MemoryLayout<timeval>.size))
            if Darwin.connect(fd, info.pointee.ai_addr, info.pointee.ai_addrlen) == 0 { return fd }
            Darwin.close(fd)
        }
        cur = info.pointee.ai_next
    }
    return -1
}

private func writeAll(fd: Int32, data: Data) -> Bool {
    data.withUnsafeBytes { raw in
        guard let base = raw.baseAddress else { return data.isEmpty }
        var off = 0
        while off < data.count {
            let n = Darwin.send(fd, base + off, data.count - off, 0)
            if n < 0 && errno == EINTR { continue }
            if n <= 0 { return false }
            off += n
        }
        return true
    }
}

private func readRaw(fd: Int32, _ ptr: UnsafeMutableRawPointer, _ count: Int) -> Bool {
    var off = 0
    while off < count {
        let n = Darwin.recv(fd, ptr + off, count - off, 0)
        if n < 0 && errno == EINTR { continue }
        if n <= 0 { return false }
        off += n
    }
    return true
}

private func readExact(fd: Int32, into buf: inout [UInt8]) -> Bool {
    let count = buf.count
    return buf.withUnsafeMutableBytes { raw in raw.baseAddress.map { readRaw(fd: fd, $0, count) } ?? (count == 0) }
}

/// Reads a status line and headers (lower-cased names). Bounded at 16 KiB.
private func readHead(fd: Int32) -> (Int, [String: String])? {
    var bytes: [UInt8] = []
    var b: UInt8 = 0
    while bytes.count < 16384 {
        guard readRaw(fd: fd, &b, 1) else { return nil }
        bytes.append(b)
        if bytes.count >= 4 && bytes.suffix(4) == [13, 10, 13, 10] { break }
    }
    let lines = String(decoding: bytes, as: UTF8.self).components(separatedBy: "\r\n")
    guard let first = lines.first, let status = first.split(separator: " ").dropFirst().first.flatMap({ Int($0) })
    else { return nil }
    var headers: [String: String] = [:]
    for line in lines.dropFirst() {
        guard let colon = line.firstIndex(of: ":") else { continue }
        headers[line[..<colon].trimmingCharacters(in: .whitespaces).lowercased()] =
            line[line.index(after: colon)...].trimmingCharacters(in: .whitespaces).lowercased()
    }
    return (status, headers)
}

private func readStatusAndSkipHeaders(fd: Int32) -> Int? {
    readHead(fd: fd)?.0
}

/// Reads a response with a Content-Length body, or to EOF when the server closes the connection.
private func readResponse(fd: Int32) -> (Int, [String: String], Data)? {
    guard let (status, headers) = readHead(fd: fd) else { return nil }
    if let len = headers["content-length"].flatMap(Int.init) {
        var body = Data(count: len)
        let ok = body.withUnsafeMutableBytes { raw in raw.baseAddress.map { readRaw(fd: fd, $0, len) } ?? (len == 0) }
        return ok ? (status, headers, body) : nil
    }
    var body = Data()
    var chunk = [UInt8](repeating: 0, count: 1 << 16)
    while true {
        let n = chunk.withUnsafeMutableBytes { Darwin.recv(fd, $0.baseAddress!, $0.count, 0) }
        if n < 0 && errno == EINTR { continue }
        if n <= 0 { break }
        body.append(contentsOf: chunk[0..<n])
    }
    return (status, headers, body)
}
