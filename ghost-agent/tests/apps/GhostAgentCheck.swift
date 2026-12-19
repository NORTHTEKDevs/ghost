// A one-field native AppKit form for the macOS live check: window "GhostAgentCheck",
// a "Name" label, a text box labelled "Name" for accessibility, and an OK button.
// Build: swiftc -O tests/apps/GhostAgentCheck.swift -o GhostAgentCheck
import AppKit

final class Delegate: NSObject, NSApplicationDelegate {
    var window: NSWindow!
    func applicationDidFinishLaunching(_ note: Notification) {
        window = NSWindow(contentRect: NSRect(x: 200, y: 300, width: 380, height: 130),
                          styleMask: [.titled, .closable], backing: .buffered, defer: false)
        window.title = "GhostAgentCheck"
        let label = NSTextField(labelWithString: "Name")
        label.frame = NSRect(x: 20, y: 70, width: 60, height: 22)
        let field = NSTextField(frame: NSRect(x: 90, y: 70, width: 260, height: 24))
        field.setAccessibilityLabel("Name")
        let ok = NSButton(title: "OK", target: nil, action: nil)
        ok.frame = NSRect(x: 270, y: 20, width: 80, height: 30)
        for v in [label, field, ok] { window.contentView!.addSubview(v) }
        window.makeKeyAndOrderFront(nil)
        NSApp.activate(ignoringOtherApps: true)
    }
}

let app = NSApplication.shared
let delegate = Delegate()
app.delegate = delegate
app.setActivationPolicy(.regular)
app.run()
