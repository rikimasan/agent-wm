import Foundation

// Starting and stopping a desktop for the app, by asking the `agent-harness` tool that ships
// inside it. The tool owns how a desktop is run; the app only asks and reports what it said.

struct DesktopError: Error {
    let message: String
}

enum Desktop {
    /// The folder a desktop started from the app gets as its workspace.
    private static var workspace: URL {
        FileManager.default.homeDirectoryForCurrentUser.appendingPathComponent(".agent-harness/desktop", isDirectory: true)
    }

    /// Whether a desktop the app starts runs in the Linux system the harness boots itself, instead
    /// of on Docker. Kept across launches; a desktop that is already running stays where it is.
    static var startsInLinuxSystem: Bool {
        get { UserDefaults.standard.bool(forKey: "startsInLinuxSystem") }
        set { UserDefaults.standard.set(newValue, forKey: "startsInLinuxSystem") }
    }

    /// The tool inside the app bundle, or the one `AGENT_HARNESS_BIN` names.
    private static func tool() throws -> URL {
        if let inside = Bundle.main.url(forAuxiliaryExecutable: "agent-harness") { return inside }
        if let named = ProcessInfo.processInfo.environment["AGENT_HARNESS_BIN"], !named.isEmpty {
            return URL(fileURLWithPath: named)
        }
        throw DesktopError(message: "This copy of Agent WM has no agent-harness tool inside it.")
    }

    private static func run(_ arguments: [String]) throws -> String {
        let process = Process()
        process.executableURL = try tool()
        process.arguments = arguments
        // An app opened from Finder gets a bare PATH; Docker's command lives in one of these.
        var environment = ProcessInfo.processInfo.environment
        let home = FileManager.default.homeDirectoryForCurrentUser.path
        environment["PATH"] = "/usr/local/bin:/opt/homebrew/bin:\(home)/.docker/bin:" + (environment["PATH"] ?? "/usr/bin:/bin")
        if startsInLinuxSystem { environment["AGENT_HARNESS_VM"] = "1" }
        process.environment = environment
        let (out, err) = (Pipe(), Pipe())
        process.standardOutput = out
        process.standardError = err
        process.standardInput = FileHandle.nullDevice
        do {
            try process.run()
        } catch {
            throw DesktopError(message: "Could not run agent-harness: \(error.localizedDescription)")
        }
        // Both are read to the end before waiting, so a long message cannot fill a pipe and stall the tool.
        var said = Data()
        let reading = DispatchQueue(label: "agent-wm-view-tool-stderr")
        reading.async { said = err.fileHandleForReading.readDataToEndOfFile() }
        let printed = out.fileHandleForReading.readDataToEndOfFile()
        reading.sync {}
        process.waitUntilExit()
        guard process.terminationStatus == 0 else {
            let why = String(decoding: said.isEmpty ? printed : said, as: UTF8.self).trimmingCharacters(in: .whitespacesAndNewlines)
            throw DesktopError(message: why.isEmpty ? "agent-harness failed (\(process.terminationStatus))." : why)
        }
        return String(decoding: printed, as: UTF8.self)
    }

    /// Start the desktop called `name`, or find it already running. Gives where to reach it.
    static func start(name: String) -> Result<(port: UInt16, token: String), DesktopError> {
        do {
            try FileManager.default.createDirectory(at: workspace, withIntermediateDirectories: true)
            _ = try run(["open", workspace.path, "--name", name, "--no-open"])
            let status = try run(["wm", "status", "--name", name, "--json"])
            guard let json = try? JSONSerialization.jsonObject(with: Data(status.utf8)) as? [String: Any],
                  let session = json["session"] as? [String: Any],
                  let port = (session["port"] as? Int).flatMap(UInt16.init(exactly:))
            else { throw DesktopError(message: "The desktop started, but agent-harness did not say where it is.") }
            return .success((port, session["token"] as? String ?? ""))
        } catch let error as DesktopError {
            return .failure(error)
        } catch {
            return .failure(DesktopError(message: error.localizedDescription))
        }
    }

    static func stop(name: String) {
        _ = try? run(["wm", "down", "--name", name])
    }
}
