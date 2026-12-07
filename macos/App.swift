import AppKit
import Metal
import QuartzCore

// agent-wm-view for macOS: a window onto an agent-wm screen, nothing more.
// It composes the layers agent-wm sends, on the GPU, and forwards input exactly like the Linux
// `agent-wm-view` (wm/src/bin/agent-wm-view.rs): pointer as moves, button presses and releases, and scrolls in screen
// coordinates, keyboard as raw evdev key presses/releases. All UI (menus, toolbar, focus,
// shortcuts) belongs to agent-wm, so humans see and do the same thing on every platform.

/// Shows the screen scaled to the view (like the Linux viewer: no letterboxing) and turns
/// pointer events into agent-wm actions.
final class ScreenView: NSView {
    private let actions: ActionClient
    private let renderer: Renderer
    private let metal = CAMetalLayer()
    private var screenSize: (w: Int, h: Int)?

    init(actions: ActionClient, renderer: Renderer) {
        self.actions = actions
        self.renderer = renderer
        super.init(frame: .zero)
        metal.device = renderer.device
        metal.pixelFormat = Renderer.pixelFormat
        // agent-wm's pixels are sRGB and are shown as they are.
        metal.colorspace = CGColorSpace(name: CGColorSpace.sRGB)
        metal.isOpaque = true
        wantsLayer = true
    }

    override func makeBackingLayer() -> CALayer { metal }

    /// The drawable has one pixel per display pixel, whatever the window's size.
    private func fitDrawable() {
        let scale = window?.backingScaleFactor ?? 1
        let size = CGSize(width: max(bounds.width * scale, 1), height: max(bounds.height * scale, 1))
        if metal.drawableSize != size {
            metal.drawableSize = size
            renderer.draw(to: metal)
        }
    }

    override func setFrameSize(_ newSize: NSSize) {
        super.setFrameSize(newSize)
        fitDrawable()
    }

    override func viewDidChangeBackingProperties() {
        super.viewDidChangeBackingProperties()
        fitDrawable()
    }

    @available(*, unavailable)
    required init?(coder: NSCoder) { fatalError("init(coder:) is not used") }

    override var acceptsFirstResponder: Bool { true }
    override var isFlipped: Bool { true }
    override func acceptsFirstMouse(for event: NSEvent?) -> Bool { true }

    /// Draw the scene the renderer now holds.
    func show(_ scene: Scene) {
        screenSize = (scene.width, scene.height)
        fitDrawable()
        renderer.draw(to: metal)
    }

    func setConnected(_ connected: Bool) {
        alphaValue = connected ? 1.0 : 0.45
    }

    /// View point -> agent-wm screen pixel (independent x/y scale, matching how the frame is drawn).
    private func screenPoint(_ event: NSEvent) -> (Double, Double)? {
        guard let s = screenSize, bounds.width > 0, bounds.height > 0 else { return nil }
        let p = convert(event.locationInWindow, from: nil)
        return (Double(p.x / bounds.width) * Double(s.w), Double(p.y / bounds.height) * Double(s.h))
    }

    /// A button goes down and comes back up as two events, exactly as the mouse sent them; what
    /// they add up to (a click, a double click, a drag) is for agent-wm and its apps to decide.
    private func button(_ event: NSEvent, _ name: String, down: Bool) {
        if down { window?.makeFirstResponder(self) }
        guard let (x, y) = screenPoint(event) else { return }
        actions.send(["op": down ? "pointer_down" : "pointer_up", "x": x, "y": y, "button": name])
    }

    private func moved(_ event: NSEvent) {
        guard let (x, y) = screenPoint(event) else { return }
        actions.sendMove(x: x, y: y)
    }

    /// AppKit reports plain mouse movement only to the key window: a viewer that is merely being
    /// watched does not move a pointer an agent may be using.
    override func viewDidMoveToWindow() {
        window?.acceptsMouseMovedEvents = true
    }

    override func mouseDown(with event: NSEvent) { button(event, "left", down: true) }
    override func mouseUp(with event: NSEvent) { button(event, "left", down: false) }
    override func rightMouseDown(with event: NSEvent) { button(event, "right", down: true) }
    override func rightMouseUp(with event: NSEvent) { button(event, "right", down: false) }
    override func otherMouseDown(with event: NSEvent) { button(event, "middle", down: true) }
    override func otherMouseUp(with event: NSEvent) { button(event, "middle", down: false) }
    override func mouseMoved(with event: NSEvent) { moved(event) }
    override func mouseDragged(with event: NSEvent) { moved(event) }
    override func rightMouseDragged(with event: NSEvent) { moved(event) }
    override func otherMouseDragged(with event: NSEvent) { moved(event) }

    override func scrollWheel(with event: NSEvent) {
        guard let (x, y) = screenPoint(event) else { return }
        // Trackpads report pixel deltas; wheels report lines (~16px each). AppKit already applies
        // the user's natural-scrolling preference, so the sign is negated to Wayland's convention.
        let scale = event.hasPreciseScrollingDeltas ? 1.0 : 16.0
        let dx = -Double(event.scrollingDeltaX) * scale
        let dy = -Double(event.scrollingDeltaY) * scale
        if dx != 0 || dy != 0 {
            actions.send(["op": "scroll", "x": x, "y": y, "dx": dx, "dy": dy])
        }
    }
}

/// Forwards every key as an evdev press/release. Uses an application-level event monitor because
/// AppKit never delivers keyUp to views while ⌘ is held, which would leave keys stuck in agent-wm.
final class KeyForwarder {
    private let actions: ActionClient
    private weak var window: NSWindow?
    private var monitor: Any?
    private var held = Set<UInt32>()

    init(actions: ActionClient, window: NSWindow) {
        self.actions = actions
        self.window = window
        monitor = NSEvent.addLocalMonitorForEvents(matching: [.keyDown, .keyUp, .flagsChanged]) { [weak self] event in
            guard let self, event.window === self.window else { return event }
            self.handle(event)
            return nil // agent-wm owns the keyboard; nothing is handled locally
        }
    }

    deinit {
        if let monitor { NSEvent.removeMonitor(monitor) }
    }

    private func handle(_ event: NSEvent) {
        guard let code = KeyMap.evdev[event.keyCode] else { return }
        switch event.type {
        case .keyDown:
            // Wayland clients do their own key repeat, so AppKit's auto-repeat is not forwarded.
            if !event.isARepeat { send(code, pressed: true) }
        case .keyUp:
            send(code, pressed: false)
        case .flagsChanged:
            if event.keyCode == KeyMap.capsLock {
                // macOS reports Caps Lock as a toggle; a Linux keyboard sends a full tap each time.
                send(code, pressed: true)
                send(code, pressed: false)
            } else if let down = KeyMap.modifierIsDown(keyCode: event.keyCode, flags: event.modifierFlags) {
                send(code, pressed: down)
            }
        default:
            break
        }
    }

    private func send(_ code: UInt32, pressed: Bool) {
        if pressed {
            held.insert(code)
        } else if held.remove(code) == nil {
            return // a release agent-wm never saw a press for (e.g. key went down in another app)
        }
        actions.send(["op": "raw_key", "code": code, "pressed": pressed])
    }

    /// When the viewer loses focus it will not see the releases, so release everything now.
    func releaseAll() {
        for code in held.sorted() {
            send(code, pressed: false)
        }
    }
}

/// What the app shows: a desktop already running somewhere, or one it starts itself.
enum Target {
    case running(host: String, port: UInt16)
    case desktop(name: String)
}

final class AppDelegate: NSObject, NSApplicationDelegate, NSWindowDelegate {
    private let title: String
    private let target: Target
    private var stream: FrameStream?
    private var actions: ActionClient?
    private var window: NSWindow!
    private var view: ScreenView?
    private var keys: KeyForwarder?
    private var sized = false
    private let renderer: Renderer
    /// Write the first scene composed to this file and quit, in place of opening a window on it.
    private let snapshot: String?
    /// How long after the first scene the snapshot is taken, so it can show changes that followed.
    private let snapshotAfter: Double
    private var snapshotDue = false

    init(target: Target, title: String, renderer: Renderer, snapshot: String?, snapshotAfter: Double) {
        self.snapshotAfter = snapshotAfter
        self.title = title
        self.target = target
        self.renderer = renderer
        self.snapshot = snapshot
    }

    func applicationDidFinishLaunching(_ notification: Notification) {
        installMenu()
        window = NSWindow(
            contentRect: NSRect(x: 0, y: 0, width: 1280, height: 800),
            styleMask: [.titled, .closable, .miniaturizable, .resizable],
            backing: .buffered, defer: false)
        window.delegate = self
        window.center()
        if snapshot == nil {
            window.makeKeyAndOrderFront(nil)
            NSApp.setActivationPolicy(.regular)
            NSApp.activate(ignoringOtherApps: true)
        }
        switch target {
        case .running(let host, let port):
            connect(host: host, port: port)
        case .desktop(let name):
            say("Starting your desktop…")
            DispatchQueue.global(qos: .userInitiated).async { [weak self] in
                let started = Desktop.start(name: name)
                DispatchQueue.main.async {
                    switch started {
                    case .success(let at):
                        agentWmToken = at.token
                        self?.connect(host: "127.0.0.1", port: at.port)
                    case .failure(let error):
                        if self?.snapshot != nil {
                            fputs("agent-wm-view: the desktop could not start: \(error.message)\n", stderr)
                            exit(1)
                        }
                        self?.say("The desktop could not start.\n\n\(error.message)")
                    }
                }
            }
        }
    }

    /// Before there is a desktop to show: say what is happening, or what went wrong.
    private func say(_ message: String) {
        window.title = title
        let label = NSTextField(wrappingLabelWithString: message)
        label.alignment = .center
        label.isSelectable = true
        label.textColor = .secondaryLabelColor
        label.translatesAutoresizingMaskIntoConstraints = false
        let holder = NSView()
        holder.addSubview(label)
        NSLayoutConstraint.activate([
            label.centerXAnchor.constraint(equalTo: holder.centerXAnchor),
            label.centerYAnchor.constraint(equalTo: holder.centerYAnchor),
            label.widthAnchor.constraint(lessThanOrEqualTo: holder.widthAnchor, multiplier: 0.8),
        ])
        window.contentView = holder
    }

    private func connect(host: String, port: UInt16) {
        let actions = ActionClient(host: host, port: port)
        let stream = FrameStream(host: host, port: port)
        let view = ScreenView(actions: actions, renderer: renderer)
        (self.actions, self.stream, self.view) = (actions, stream, view)
        window.title = "\(title) — connecting"
        window.contentView = view
        if snapshot == nil {
            window.makeFirstResponder(view)
            keys = KeyForwarder(actions: actions, window: window)
        }
        stream.onEvent = { [weak self] event in
            DispatchQueue.main.async { self?.take(event) }
        }
        stream.onConnectionChanged = { [weak self] connected in
            DispatchQueue.main.async {
                guard let self else { return }
                self.view?.setConnected(connected)
                self.window.title = connected ? self.title : "\(self.title) — disconnected, retrying"
            }
        }
        stream.start()
    }

    private func take(_ event: StreamEvent) {
        switch event {
        case .texture(let id, let rev, let width, let height, let rgba):
            renderer.setTexture(id: id, rev: rev, width: width, height: height, rgba: rgba)
        case .patch(let id, let rev, let x, let y, let width, let height, let rgba):
            renderer.patchTexture(id: id, rev: rev, x: x, y: y, width: width, height: height, rgba: rgba)
        case .scene(let scene):
            renderer.setScene(scene)
            if let snapshot {
                if !snapshotDue {
                    snapshotDue = true
                    DispatchQueue.main.asyncAfter(deadline: .now() + snapshotAfter) { [renderer] in
                        let written = renderer.writeSnapshot(to: snapshot)
                        if !written { fputs("could not write \(snapshot)\n", stderr) }
                        exit(written ? 0 : 1)
                    }
                }
                return
            }
            show(scene)
        }
    }

    private func show(_ frame: Scene) {
        if !sized, let screen = window.screen ?? NSScreen.main {
            // First frame: open at agent-wm's size (one screen pixel per point), shrunk to fit.
            sized = true
            let avail = screen.visibleFrame.size
            let k = min(1, avail.width / CGFloat(frame.width), avail.height / CGFloat(frame.height))
            window.setContentSize(NSSize(width: CGFloat(frame.width) * k, height: CGFloat(frame.height) * k))
            window.contentAspectRatio = NSSize(width: frame.width, height: frame.height)
            window.center()
        }
        view?.show(frame)
    }

    /// Applies the next time a desktop is started: the one on screen stays where it is running.
    @objc private func toggleLinuxSystem(_ item: NSMenuItem) {
        Desktop.startsInLinuxSystem.toggle()
        item.state = Desktop.startsInLinuxSystem ? .on : .off
    }

    /// Only Quit, with no shortcut: ⌘Q is Super+Q in agent-wm and is forwarded like every other key.
    private func installMenu() {
        let appMenu = NSMenu()
        appMenu.addItem(withTitle: "Quit \(title)", action: #selector(NSApplication.terminate(_:)), keyEquivalent: "")
        if case .desktop = target {
            // Quitting leaves the desktop running, as closing a window onto it should.
            let stop = appMenu.addItem(withTitle: "Stop Desktop and Quit", action: #selector(stopDesktopAndQuit), keyEquivalent: "")
            stop.target = self
            appMenu.addItem(.separator())
            let system = appMenu.addItem(withTitle: "Start Desktops in the Built-in Linux System", action: #selector(toggleLinuxSystem(_:)), keyEquivalent: "")
            system.target = self
            system.state = Desktop.startsInLinuxSystem ? .on : .off
        }
        let appItem = NSMenuItem()
        appItem.submenu = appMenu
        let bar = NSMenu()
        bar.addItem(appItem)
        NSApp.mainMenu = bar
    }

    @objc private func stopDesktopAndQuit() {
        keys?.releaseAll()
        stream?.stop()
        if case .desktop(let name) = target {
            say("Stopping your desktop…")
            DispatchQueue.global(qos: .userInitiated).async {
                Desktop.stop(name: name)
                DispatchQueue.main.async { NSApp.terminate(nil) }
            }
        }
    }

    func windowDidResignKey(_ notification: Notification) {
        keys?.releaseAll()
    }

    func applicationWillTerminate(_ notification: Notification) {
        keys?.releaseAll()
        stream?.stop()
    }

    func applicationShouldTerminateAfterLastWindowClosed(_ sender: NSApplication) -> Bool { true }
}

@main
enum AgentWmViewMain {
    static func main() {
        var host = "127.0.0.1"
        var port: UInt16?
        var desktop = "default"
        var title = "Agent WM"
        var snapshot: String?
        var snapshotAfter = 0.0
        var args = CommandLine.arguments.dropFirst().makeIterator()
        while let flag = args.next() {
            switch flag {
            case "--host": if let v = args.next() { host = v }
            case "--port":
                guard let v = args.next(), let p = UInt16(v), p > 0 else {
                    fputs("--port requires 1-65535\n", stderr)
                    exit(2)
                }
                port = p
            case "--title": if let v = args.next() { title = v }
            case "--desktop": if let v = args.next() { desktop = v }
            case "--snapshot": snapshot = args.next()
            case "--after":
                guard let v = args.next(), let seconds = Double(v), seconds >= 0 else {
                    fputs("--after requires a number of seconds\n", stderr)
                    exit(2)
                }
                snapshotAfter = seconds
            case "-h", "--help":
                print("Usage: agent-wm-view [--host 127.0.0.1] [--port 8088 | --desktop default] [--title \"Agent WM\"] [--snapshot out.png [--after seconds]]")
                exit(0)
            default:
                fputs("Unknown option: \(flag)\n", stderr)
                exit(2)
            }
        }
        let app = NSApplication.shared
        let renderer: Renderer
        do {
            renderer = try Renderer()
        } catch {
            fputs("agent-wm-view: \(error)\n", stderr)
            exit(1)
        }
        // With a port: a window onto that agent-wm. Without one: start (or find) a desktop and show it.
        let target = port.map { Target.running(host: host, port: $0) } ?? .desktop(name: desktop)
        let delegate = AppDelegate(target: target, title: title, renderer: renderer, snapshot: snapshot, snapshotAfter: snapshotAfter)
        app.delegate = delegate
        app.run()
    }
}
