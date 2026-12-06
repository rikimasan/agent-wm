import AppKit

// agent-wm-view for macOS: a window onto an agent-wm screen, nothing more.
// It shows the composed frame agent-wm renders and forwards input exactly like the Linux
// `agent-wm-view` (wm/src/bin/agent-wm-view.rs): pointer as moves, button presses and releases, and scrolls in screen
// coordinates, keyboard as raw evdev key presses/releases. All UI (menus, toolbar, focus,
// shortcuts) belongs to agent-wm, so humans see and do the same thing on every platform.

/// Shows the latest frame scaled to the view (like the Linux viewer: no letterboxing) and
/// turns pointer events into agent-wm actions.
final class ScreenView: NSView {
    private let actions: ActionClient
    private var screenSize: (w: Int, h: Int)?

    init(actions: ActionClient) {
        self.actions = actions
        super.init(frame: .zero)
        wantsLayer = true
        layer?.backgroundColor = NSColor(srgbRed: 0.05, green: 0.06, blue: 0.09, alpha: 1).cgColor
        layer?.contentsGravity = .resize
        layer?.magnificationFilter = .linear
    }

    @available(*, unavailable)
    required init?(coder: NSCoder) { fatalError("init(coder:) is not used") }

    override var acceptsFirstResponder: Bool { true }
    override var isFlipped: Bool { true }
    override func acceptsFirstMouse(for event: NSEvent?) -> Bool { true }

    func show(_ frame: ComposedFrame) {
        screenSize = (frame.width, frame.height)
        CATransaction.begin()
        CATransaction.setDisableActions(true)
        layer?.contents = frame.image
        CATransaction.commit()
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

final class AppDelegate: NSObject, NSApplicationDelegate, NSWindowDelegate {
    private let title: String
    private let stream: FrameStream
    private let actions: ActionClient
    private var window: NSWindow!
    private var view: ScreenView!
    private var keys: KeyForwarder?
    private var sized = false

    init(host: String, port: UInt16, title: String) {
        self.title = title
        stream = FrameStream(host: host, port: port)
        actions = ActionClient(host: host, port: port)
    }

    func applicationDidFinishLaunching(_ notification: Notification) {
        installMenu()
        view = ScreenView(actions: actions)
        window = NSWindow(
            contentRect: NSRect(x: 0, y: 0, width: 1280, height: 800),
            styleMask: [.titled, .closable, .miniaturizable, .resizable],
            backing: .buffered, defer: false)
        window.title = "\(title) — connecting"
        window.contentView = view
        window.delegate = self
        window.center()
        window.makeKeyAndOrderFront(nil)
        window.makeFirstResponder(view)
        keys = KeyForwarder(actions: actions, window: window)

        stream.onFrame = { [weak self] frame in
            DispatchQueue.main.async { self?.show(frame) }
        }
        stream.onConnectionChanged = { [weak self] connected in
            DispatchQueue.main.async {
                guard let self else { return }
                self.view.setConnected(connected)
                self.window.title = connected ? self.title : "\(self.title) — disconnected, retrying"
            }
        }
        stream.start()
        NSApp.setActivationPolicy(.regular)
        NSApp.activate(ignoringOtherApps: true)
    }

    private func show(_ frame: ComposedFrame) {
        if !sized, let screen = window.screen ?? NSScreen.main {
            // First frame: open at agent-wm's size (one screen pixel per point), shrunk to fit.
            sized = true
            let avail = screen.visibleFrame.size
            let k = min(1, avail.width / CGFloat(frame.width), avail.height / CGFloat(frame.height))
            window.setContentSize(NSSize(width: CGFloat(frame.width) * k, height: CGFloat(frame.height) * k))
            window.contentAspectRatio = NSSize(width: frame.width, height: frame.height)
            window.center()
        }
        view.show(frame)
    }

    /// Only Quit, with no shortcut: ⌘Q is Super+Q in agent-wm and is forwarded like every other key.
    private func installMenu() {
        let appMenu = NSMenu()
        appMenu.addItem(withTitle: "Quit \(title)", action: #selector(NSApplication.terminate(_:)), keyEquivalent: "")
        let appItem = NSMenuItem()
        appItem.submenu = appMenu
        let bar = NSMenu()
        bar.addItem(appItem)
        NSApp.mainMenu = bar
    }

    func windowDidResignKey(_ notification: Notification) {
        keys?.releaseAll()
    }

    func applicationWillTerminate(_ notification: Notification) {
        keys?.releaseAll()
        stream.stop()
    }

    func applicationShouldTerminateAfterLastWindowClosed(_ sender: NSApplication) -> Bool { true }
}

@main
enum AgentWmViewMain {
    static func main() {
        var host = "127.0.0.1"
        var port: UInt16 = 8088
        var title = "Agent WM"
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
            case "-h", "--help":
                print("Usage: agent-wm-view [--host 127.0.0.1] [--port 8088] [--title \"Agent WM\"]")
                exit(0)
            default:
                fputs("Unknown option: \(flag)\n", stderr)
                exit(2)
            }
        }
        let app = NSApplication.shared
        let delegate = AppDelegate(host: host, port: port, title: title)
        app.delegate = delegate
        app.run()
    }
}
