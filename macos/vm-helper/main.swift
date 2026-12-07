// agent-wm-vm --home <the harness's folder>
//
// Owns the Linux system a Mac's desktops run in. It boots the system from <home>/vm/system
// (built by vm/build.sh), gives it <home> as a shared folder and <home>/vm/data.img as the disk
// that outlives system updates, and then serves <home>/vm/control.sock: one JSON line in, one
// JSON line out.
//
//   {"op":"run","argv":[...]}   run a harness command inside (with "stdin":"..." as its input, if
//                               given); the system's own answer comes back
//   {"op":"expose","port":N}    make the system's port N reachable at 127.0.0.1:N on this Mac
//   {"op":"unexpose","port":N}
//   {"op":"share","path":"/a/folder","for":"<desktop>"}
//                               give the system a folder of this Mac for as long as that desktop
//                               wants it; answers {"tag":"…"}, what the system mounts to see it
//   {"op":"unshare","for":"<desktop>"}  the desktop is done with its folders
//   {"op":"stop"}               shut the system down; this process then exits
import Foundation
import Virtualization

/// The system's listening ports (see vm/guest.nix).
let controlPort: UInt32 = 7000
let linkPort: UInt32 = 7001
/// A reader on this Mac that falls this far behind what the system sends it is cut off.
let behindLimit = 64 << 20

setvbuf(stdout, nil, _IOLBF, 0)
signal(SIGPIPE, SIG_IGN)

func fail(_ message: String) -> Never {
    print("agent-wm-vm: \(message)")
    exit(1)
}

func writeAll(_ fd: Int32, _ bytes: UnsafeRawBufferPointer) -> Bool {
    var sent = 0
    while sent < bytes.count {
        let n = write(fd, bytes.baseAddress! + sent, bytes.count - sent)
        if n <= 0 { return false }
        sent += n
    }
    return true
}

func writeLine(_ fd: Int32, _ line: String) -> Bool {
    Array((line + "\n").utf8).withUnsafeBytes { writeAll(fd, $0) }
}

/// Reads up to and without the next newline; nil if the other side closed first.
func readLine(_ fd: Int32, limit: Int = 8 << 20) -> String? {
    var line = [UInt8]()
    var chunk = [UInt8](repeating: 0, count: 1 << 16)
    while line.count < limit {
        let n = read(fd, &chunk, chunk.count)
        if n <= 0 { return nil }
        if let end = chunk[0..<n].firstIndex(of: 10) {
            line.append(contentsOf: chunk[0..<end])
            return String(decoding: line, as: UTF8.self)
        }
        line.append(contentsOf: chunk[0..<n])
    }
    return nil
}

/// This Mac to the system: copies until either side closes.
func pump(from: Int32, to: Int32) {
    var chunk = [UInt8](repeating: 0, count: 1 << 16)
    while true {
        let n = read(from, &chunk, chunk.count)
        if n <= 0 || !chunk.withUnsafeBytes({ writeAll(to, UnsafeRawBufferPointer(rebasing: $0[0..<n])) }) { break }
    }
    shutdown(to, SHUT_WR)
    shutdown(from, SHUT_RD)
}

/// The system to this Mac. The system's side is always read, whatever this Mac's reader does:
/// while one of its connections has data nobody takes, the system's socket device stops serving
/// every other connection too. So what the reader has not taken is held here, and a reader that
/// falls `behindLimit` behind is cut off. Returns once the system's side has ended and everything
/// held has been written, or the reader is gone.
func drain(from: Int32, to: Int32) {
    let lock = NSCondition()
    var queue: [Data] = []
    var held = 0
    var done = false
    var written = false
    Thread.detachNewThread {
        while true {
            lock.lock()
            while queue.isEmpty && !done { lock.wait() }
            if queue.isEmpty { lock.unlock(); break }
            let next = queue.removeFirst()
            lock.unlock()
            let sent = next.withUnsafeBytes { writeAll(to, $0) }
            lock.lock()
            held -= next.count
            if !sent { done = true; queue.removeAll() }
            lock.unlock()
            if !sent { break }
        }
        shutdown(to, SHUT_WR)
        shutdown(from, SHUT_RD)
        lock.lock(); written = true; lock.broadcast(); lock.unlock()
    }
    var chunk = [UInt8](repeating: 0, count: 1 << 16)
    while true {
        let n = read(from, &chunk, chunk.count)
        lock.lock()
        if n <= 0 || done {
            done = true
        } else {
            queue.append(Data(chunk[0..<n]))
            held += n
            if held > behindLimit {
                print("agent-wm-vm: a reader fell \(held >> 20) MB behind and was cut off")
                done = true
                queue.removeAll()
                shutdown(to, SHUT_RDWR)
            }
        }
        let stop = done
        lock.broadcast()
        lock.unlock()
        if stop { break }
    }
    lock.lock()
    while !written { lock.wait() }
    lock.unlock()
}

/// One answer line.
func reply(_ object: [String: Any]) -> String {
    String(decoding: (try? JSONSerialization.data(withJSONObject: object)) ?? Data("{}".utf8), as: UTF8.self)
}

func listenUnix(_ path: String) -> Int32 {
    let fd = socket(AF_UNIX, SOCK_STREAM, 0)
    var addr = sockaddr_un()
    addr.sun_family = sa_family_t(AF_UNIX)
    let fits = withUnsafeMutableBytes(of: &addr.sun_path) { buf in
        path.withCString { strlcpy(buf.baseAddress!.assumingMemoryBound(to: CChar.self), $0, buf.count) < buf.count }
    }
    guard fits else { fail("\(path) is too long for a socket") }
    let bound = withUnsafePointer(to: &addr) {
        $0.withMemoryRebound(to: sockaddr.self, capacity: 1) { bind(fd, $0, socklen_t(MemoryLayout<sockaddr_un>.size)) }
    }
    guard bound == 0, chmod(path, 0o600) == 0, listen(fd, 64) == 0 else { fail("cannot listen on \(path): \(String(cString: strerror(errno)))") }
    return fd
}

func connectUnix(_ path: String) -> Bool {
    let fd = socket(AF_UNIX, SOCK_STREAM, 0)
    defer { close(fd) }
    var addr = sockaddr_un()
    addr.sun_family = sa_family_t(AF_UNIX)
    withUnsafeMutableBytes(of: &addr.sun_path) { buf in
        _ = path.withCString { strlcpy(buf.baseAddress!.assumingMemoryBound(to: CChar.self), $0, buf.count) }
    }
    return withUnsafePointer(to: &addr) {
        $0.withMemoryRebound(to: sockaddr.self, capacity: 1) { connect(fd, $0, socklen_t(MemoryLayout<sockaddr_un>.size)) }
    } == 0
}

/// A listener on this Mac's loopback address only; nil if the port is taken.
func listenLoopback(_ port: UInt16) -> Int32? {
    let fd = socket(AF_INET, SOCK_STREAM, 0)
    var yes: Int32 = 1
    setsockopt(fd, SOL_SOCKET, SO_REUSEADDR, &yes, socklen_t(MemoryLayout<Int32>.size))
    var addr = sockaddr_in()
    addr.sin_family = sa_family_t(AF_INET)
    addr.sin_port = port.bigEndian
    addr.sin_addr.s_addr = inet_addr("127.0.0.1")
    let bound = withUnsafePointer(to: &addr) {
        $0.withMemoryRebound(to: sockaddr.self, capacity: 1) { bind(fd, $0, socklen_t(MemoryLayout<sockaddr_in>.size)) }
    }
    guard bound == 0, listen(fd, 64) == 0 else { close(fd); return nil }
    return fd
}

final class Machine: NSObject, VZVirtualMachineDelegate {
    let vm: VZVirtualMachine
    let socketPath: String
    private var exposed: [UInt16: Int32] = [:]
    /// The folders of this Mac the system has now: one per slot, with the desktops that want it.
    /// A slot is a shared-folder device of its own, because giving a device a new set of folders
    /// cuts off the ones the system already has from it. Devices cannot be added to a running
    /// system, so there is a fixed number of them.
    private var slots: [(path: String, wanted: Set<String>)?] = Array(repeating: nil, count: Machine.slotCount)
    /// The framework refuses a system with too many devices: 24 of these were refused, 16 accepted.
    static let slotCount = 16
    private let lock = NSLock()

    init(home: String) throws {
        let dir = URL(fileURLWithPath: home).appendingPathComponent("vm")
        let system = dir.appendingPathComponent("system")
        socketPath = dir.appendingPathComponent("control.sock").path
        let cfg = VZVirtualMachineConfiguration()
        cfg.cpuCount = min(max(ProcessInfo.processInfo.activeProcessorCount, VZVirtualMachineConfiguration.minimumAllowedCPUCount), VZVirtualMachineConfiguration.maximumAllowedCPUCount)
        let wanted = UInt64(ProcessInfo.processInfo.environment["AGENT_WM_VM_MEMORY_GB"] ?? "") ?? 8
        cfg.memorySize = min(max(wanted << 30, VZVirtualMachineConfiguration.minimumAllowedMemorySize), min(ProcessInfo.processInfo.physicalMemory / 2, VZVirtualMachineConfiguration.maximumAllowedMemorySize))

        let boot = VZLinuxBootLoader(kernelURL: system.appendingPathComponent("kernel"))
        boot.initialRamdiskURL = system.appendingPathComponent("initrd")
        let arguments = try String(contentsOf: system.appendingPathComponent("cmdline"), encoding: .utf8).trimmingCharacters(in: .whitespacesAndNewlines)
        // The system mounts the shared folder where this Mac has it, so paths mean the same on both.
        boot.commandLine = "\(arguments) agentwm.home=\(home)"
        cfg.bootLoader = boot
        cfg.platform = VZGenericPlatformConfiguration()

        let data = dir.appendingPathComponent("data.img")
        if !FileManager.default.fileExists(atPath: data.path) {
            // Sparse: it takes space on this Mac only as the system writes to it.
            FileManager.default.createFile(atPath: data.path, contents: nil)
            let file = try FileHandle(forWritingTo: data)
            try file.truncate(atOffset: 64 << 30)
            try file.close()
        }
        cfg.storageDevices = [
            VZVirtioBlockDeviceConfiguration(attachment: try VZDiskImageStorageDeviceAttachment(url: system.appendingPathComponent("system.squashfs"), readOnly: true)),
            // The framework's default flushes every sync to the drive itself (77 synced writes a
            // second, measured); syncing to this Mac's file system gives about 2,000.
            VZVirtioBlockDeviceConfiguration(attachment: try VZDiskImageStorageDeviceAttachment(url: data, readOnly: false, cachingMode: .cached, synchronizationMode: .fsync)),
        ]
        let share = VZVirtioFileSystemDeviceConfiguration(tag: "home")
        share.share = VZSingleDirectoryShare(directory: VZSharedDirectory(url: URL(fileURLWithPath: home), readOnly: false))
        // Each is given a folder while the system runs (see `share`). A device must have one to
        // start with, so until then it is an empty folder nobody mounts.
        let nothing = dir.appendingPathComponent("empty")
        try FileManager.default.createDirectory(at: nothing, withIntermediateDirectories: true)
        let folders = (0..<Machine.slotCount).map { slot in
            let device = VZVirtioFileSystemDeviceConfiguration(tag: "mac\(slot)")
            device.share = VZSingleDirectoryShare(directory: VZSharedDirectory(url: nothing, readOnly: true))
            return device
        }
        cfg.directorySharingDevices = [share] + folders
        let console = VZVirtioConsoleDeviceSerialPortConfiguration()
        console.attachment = try VZFileSerialPortAttachment(url: dir.appendingPathComponent("console.log"), append: false)
        cfg.serialPorts = [console]
        let network = VZVirtioNetworkDeviceConfiguration()
        network.attachment = VZNATNetworkDeviceAttachment()
        cfg.networkDevices = [network]
        cfg.socketDevices = [VZVirtioSocketDeviceConfiguration()]
        cfg.entropyDevices = [VZVirtioEntropyDeviceConfiguration()]
        cfg.memoryBalloonDevices = [VZVirtioTraditionalMemoryBalloonDeviceConfiguration()]
        try cfg.validate()
        vm = VZVirtualMachine(configuration: cfg)
        super.init()
        vm.delegate = self
    }

    func guestDidStop(_ virtualMachine: VZVirtualMachine) { finish(0) }
    func virtualMachine(_ virtualMachine: VZVirtualMachine, didStopWithError error: Error) {
        print("agent-wm-vm: the system stopped: \(error.localizedDescription)")
        finish(1)
    }
    func finish(_ code: Int32) -> Never {
        unlink(socketPath)
        exit(code)
    }

    /// A connection to one of the system's ports, as a file descriptor the caller closes. Called
    /// off the main queue. The descriptor is a duplicate: the framework's own is closed when its
    /// connection object goes, at a moment of its choosing, and its number is then given to
    /// whatever opens next, so nothing here may hold on to that one.
    func connect(_ port: UInt32) -> Int32? {
        let wait = DispatchSemaphore(value: 0)
        var fd: Int32?
        DispatchQueue.main.async {
            guard let device = self.vm.socketDevices.first as? VZVirtioSocketDevice else { wait.signal(); return }
            device.connect(toPort: port) { result in
                if case .success(let conn) = result {
                    let own = dup(conn.fileDescriptor)
                    if own >= 0 { fd = own }
                }
                wait.signal()
            }
        }
        wait.wait()
        return fd
    }

    /// Runs a command inside and returns the system's answer line as it is.
    func run(_ argv: [String], stdin: String? = nil) -> String {
        guard let fd = connect(controlPort) else { return #"{"error":"the system is not answering yet"}"# }
        defer { close(fd) }
        var asked: [String: Any] = ["argv": argv]
        if let stdin { asked["stdin"] = stdin }
        guard let request = try? JSONSerialization.data(withJSONObject: asked),
              writeLine(fd, String(decoding: request, as: UTF8.self)),
              let reply = readLine(fd) else { return #"{"error":"the system closed the connection without answering"}"# }
        return reply
    }

    func expose(_ port: UInt16) -> String {
        lock.lock(); let already = exposed[port] != nil; lock.unlock()
        if already { return "{}" }
        guard let listener = listenLoopback(port) else { return #"{"error":"port \#(port) is already in use on this Mac"}"# }
        lock.lock(); exposed[port] = listener; lock.unlock()
        Thread.detachNewThread {
            while true {
                let client = accept(listener, nil, nil)
                if client < 0 { break }
                Thread.detachNewThread {
                    guard let guest = self.connect(linkPort), writeLine(guest, String(port)) else { close(client); return }
                    let sent = DispatchSemaphore(value: 0)
                    Thread.detachNewThread { pump(from: client, to: guest); sent.signal() }
                    drain(from: guest, to: client)
                    // The system's side has ended, so the other direction ends with it. Nothing is
                    // closed until its thread has stopped: a closed descriptor's number is given to
                    // the next connection, which that thread would then be shutting down.
                    shutdown(client, SHUT_RD)
                    sent.wait()
                    close(client)
                    close(guest)
                }
            }
        }
        return "{}"
    }

    func share(_ path: String, for desktop: String) -> String {
        var isFolder: ObjCBool = false
        guard path.hasPrefix("/"), FileManager.default.fileExists(atPath: path, isDirectory: &isFolder), isFolder.boolValue else {
            return reply(["error": "\(path) is not a folder on this Mac"])
        }
        lock.lock()
        if let slot = slots.firstIndex(where: { $0?.path == path }) {
            slots[slot]?.wanted.insert(desktop)
            lock.unlock()
            return reply(["tag": "mac\(slot)"])
        }
        guard let slot = slots.firstIndex(where: { $0 == nil }) else {
            let held = slots.compactMap { $0?.path }.joined(separator: ", ")
            lock.unlock()
            return reply(["error": "the system already has \(Machine.slotCount) folders of this Mac, which is all it can hold: \(held)"])
        }
        slots[slot] = (path, [desktop])
        lock.unlock()
        DispatchQueue.main.sync {
            let device = self.vm.directorySharingDevices.compactMap { $0 as? VZVirtioFileSystemDevice }.first { $0.tag == "mac\(slot)" }
            device?.share = VZSingleDirectoryShare(directory: VZSharedDirectory(url: URL(fileURLWithPath: path), readOnly: false))
        }
        return reply(["tag": "mac\(slot)"])
    }

    /// Frees the slots only this desktop wanted, and names their folders so the system can let go.
    func unshare(for desktop: String) -> String {
        lock.lock()
        var freed: [String] = []
        for slot in slots.indices {
            guard var held = slots[slot], held.wanted.remove(desktop) != nil else { continue }
            if held.wanted.isEmpty { freed.append(held.path); slots[slot] = nil } else { slots[slot] = held }
        }
        lock.unlock()
        return reply(["freed": freed])
    }

    func unexpose(_ port: UInt16) -> String {
        lock.lock(); let listener = exposed.removeValue(forKey: port); lock.unlock()
        if let listener { close(listener) }
        return "{}"
    }

    func stop() -> String {
        _ = run(["poweroff"])
        // The system powering off ends this process (guestDidStop); this is for one that hangs.
        DispatchQueue.main.asyncAfter(deadline: .now() + 20) {
            self.vm.stop { _ in self.finish(0) }
        }
        return "{}"
    }

    func answer(_ line: String) -> String {
        guard let request = try? JSONSerialization.jsonObject(with: Data(line.utf8)) as? [String: Any],
              let op = request["op"] as? String else { return #"{"error":"a request is one JSON object with an \"op\""}"# }
        let port = (request["port"] as? Int).flatMap { UInt16(exactly: $0) }
        switch (op, port) {
        case ("run", _):
            guard let argv = request["argv"] as? [String] else { return #"{"error":"run needs \"argv\""}"# }
            return run(argv, stdin: request["stdin"] as? String)
        case ("expose", let port?): return expose(port)
        case ("unexpose", let port?): return unexpose(port)
        case ("share", _):
            guard let path = request["path"] as? String, let desktop = request["for"] as? String else { return #"{"error":"share needs \"path\" and \"for\""}"# }
            return share(path, for: desktop)
        case ("unshare", _):
            guard let desktop = request["for"] as? String else { return #"{"error":"unshare needs \"for\""}"# }
            return unshare(for: desktop)
        case ("stop", _): return stop()
        default: return #"{"error":"unknown request"}"#
        }
    }

    func serve() {
        let listener = listenUnix(socketPath)
        Thread.detachNewThread {
            while true {
                let client = accept(listener, nil, nil)
                if client < 0 { continue }
                Thread.detachNewThread {
                    if let line = readLine(client, limit: 1 << 20) { _ = writeLine(client, self.answer(line)) }
                    close(client)
                }
            }
        }
    }
}

let arguments = CommandLine.arguments
guard arguments.count == 3, arguments[1] == "--home" else { fail("usage: agent-wm-vm --home <the harness's folder>") }
// Used exactly as given: the harness names its folder the same way, and the system mounts it there.
let home = arguments[2]
guard home.hasPrefix("/") else { fail("\(home) is not an absolute path") }
// The kernel's arguments are split at spaces, so the folder's path cannot hold one.
guard !home.contains(" ") else { fail("\(home) contains a space, which the system's start-up cannot carry") }
let control = home + "/vm/control.sock"
if connectUnix(control) { fail("already running for \(home)") }
unlink(control)
do {
    let machine = try Machine(home: home)
    machine.vm.start { result in
        if case .failure(let error) = result { fail("the system did not start: \(error.localizedDescription)") }
        machine.serve()
    }
    let stopSignal = DispatchSource.makeSignalSource(signal: SIGTERM, queue: .main)
    signal(SIGTERM, SIG_IGN)
    stopSignal.setEventHandler { Thread.detachNewThread { _ = machine.stop() } }
    stopSignal.resume()
    dispatchMain()
} catch {
    fail("\(error.localizedDescription)")
}
