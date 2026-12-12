// AppKit test app for the secure-text-field round (2026-12-12).
// Window "Secure Test": NSSecureTextField "Secret", NSTextField "Plain", button "Go".
// Every 20 ms the app writes its TRUE state to the file in argv[1] (JSON): the real
// stringValue of both fields, which one is first responder, and whether Secure Event
// Input is on. That file is the ground truth the Rust test compares ghost against.
// argv[2] = "menu" (Edit > Select All present) or "nomenu".  argv[3] = "secure"|"plain" initial focus.
// Build: swiftc -O SecureApp.swift -o SecureApp
import AppKit
import Carbon

// A field whose AX value writes are accepted (kAXErrorSuccess) but silently ignored,
// like a framework-controlled/custom widget. Keyboard typing still works.
final class SwallowField: NSTextField {
    override func setAccessibilityValue(_ accessibilityValue: Any?) { /* swallowed */ }
    override func accessibilitySetValue(_ value: Any?, forAttribute attribute: NSAccessibility.Attribute) {
        if attribute == .value { return }
        super.accessibilitySetValue(value, forAttribute: attribute)
    }
}

final class Delegate: NSObject, NSApplicationDelegate {
    var window: NSWindow!
    let secret = NSSecureTextField(frame: NSRect(x: 110, y: 130, width: 270, height: 24))
    let plain = NSTextField(frame: NSRect(x: 110, y: 90, width: 270, height: 24))
    let swallow = SwallowField(frame: NSRect(x: 110, y: 50, width: 270, height: 24))
    let go = NSButton(title: "Go", target: nil, action: nil)
    var truth = CommandLine.arguments.count > 1 ? CommandLine.arguments[1] : "/dev/null"
    var withMenu = CommandLine.arguments.count > 2 ? CommandLine.arguments[2] == "menu" : true
    var focusSecure = CommandLine.arguments.count > 3 ? CommandLine.arguments[3] == "secure" : true

    func applicationDidFinishLaunching(_ n: Notification) {
        window = NSWindow(contentRect: NSRect(x: 240, y: 240, width: 420, height: 200),
                          styleMask: [.titled, .closable], backing: .buffered, defer: false)
        window.title = "Secure Test"
        let v = window.contentView!
        let l1 = NSTextField(labelWithString: "Secret"); l1.frame = NSRect(x: 20, y: 132, width: 80, height: 20)
        let l2 = NSTextField(labelWithString: "Plain"); l2.frame = NSRect(x: 20, y: 92, width: 80, height: 20)
        secret.setAccessibilityLabel("Secret"); plain.setAccessibilityLabel("Plain")
        go.frame = NSRect(x: 110, y: 12, width: 100, height: 28)
        let l3 = NSTextField(labelWithString: "Swallow"); l3.frame = NSRect(x: 20, y: 52, width: 80, height: 20)
        swallow.setAccessibilityLabel("Swallow")
        [l1, l2, l3, secret, plain, swallow, go].forEach { v.addSubview($0) }
        if withMenu {
            let mm = NSMenu(); let ai = NSMenuItem(); mm.addItem(ai); ai.submenu = NSMenu()
            let ei = NSMenuItem(); mm.addItem(ei); let em = NSMenu(title: "Edit"); ei.submenu = em
            em.addItem(withTitle: "Select All", action: #selector(NSText.selectAll(_:)), keyEquivalent: "a")
            NSApp.mainMenu = mm
        }
        window.makeKeyAndOrderFront(nil)
        NSApp.activate(ignoringOtherApps: true)
        window.makeFirstResponder(focusSecure ? secret : plain)
        Timer.scheduledTimer(withTimeInterval: 0.02, repeats: true) { _ in self.dump() }
    }
    func dump() {
        var fr = "other"
        if let e = window.firstResponder as? NSText, let d = e.delegate as? NSTextField {
            fr = d === secret ? "secret" : (d === plain ? "plain" : (d === swallow ? "swallow" : "other"))
        }
        let o: [String: Any] = ["secret": secret.stringValue, "plain": plain.stringValue, "swallow": swallow.stringValue, "focus": fr,
                                "sei": IsSecureEventInputEnabled(), "active": NSApp.isActive,
                                "pid": ProcessInfo.processInfo.processIdentifier]
        if let d = try? JSONSerialization.data(withJSONObject: o) { try? d.write(to: URL(fileURLWithPath: truth), options: .atomic) }
    }
    func applicationShouldTerminateAfterLastWindowClosed(_ s: NSApplication) -> Bool { true }
}
let app = NSApplication.shared
let d = Delegate()
app.delegate = d
app.setActivationPolicy(.regular)
app.run()
