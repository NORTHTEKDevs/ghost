// A tiny AppKit app for Ghost's macOS live tests: the README's invoice-approval
// demo. Field "Invoice", button "Approve", read-only "Status".
//   Approve with an invoice id  -> Status = "Approved INV-..." (what Ghost must verify)
//   Approve with the field empty -> Status = "Error: invoice required" (a press that must NOT verify as approved)
// Build: swiftc -O InvoiceApp.swift -o InvoiceApp   (see tests/live_ax.rs)
import AppKit

final class Delegate: NSObject, NSApplicationDelegate {
    var window: NSWindow!
    let invoice = NSTextField(frame: NSRect(x: 110, y: 130, width: 270, height: 24))
    let status = NSTextField(labelWithString: "Pending")
    let approve = NSButton(title: "Approve", target: nil, action: nil)

    func applicationDidFinishLaunching(_ n: Notification) {
        window = NSWindow(contentRect: NSRect(x: 240, y: 240, width: 420, height: 200),
                          styleMask: [.titled, .closable], backing: .buffered, defer: false)
        window.title = "Invoice Approval"
        let v = window.contentView!
        let l1 = NSTextField(labelWithString: "Invoice"); l1.frame = NSRect(x: 20, y: 132, width: 80, height: 20)
        let l2 = NSTextField(labelWithString: "Status"); l2.frame = NSRect(x: 20, y: 52, width: 80, height: 20)
        invoice.setAccessibilityLabel("Invoice")
        status.frame = NSRect(x: 110, y: 52, width: 270, height: 20)
        status.setAccessibilityLabel("Approval status")
        approve.frame = NSRect(x: 110, y: 90, width: 100, height: 28)
        approve.target = self; approve.action = #selector(onApprove)
        // No Edit menu: Cmd+A (Select All) does nothing here. The password
        // field is the secure-field case for clear_focused_field.
        let l3 = NSTextField(labelWithString: "Password"); l3.frame = NSRect(x: 20, y: 18, width: 80, height: 20)
        let password = NSSecureTextField(frame: NSRect(x: 110, y: 16, width: 270, height: 24))
        password.setAccessibilityLabel("Password")
        [l1, l2, l3, invoice, status, approve, password].forEach { v.addSubview($0) }
        window.makeKeyAndOrderFront(nil)
        NSApp.activate(ignoringOtherApps: true)
    }
    @objc func onApprove() {
        let id = invoice.stringValue
        status.stringValue = id.isEmpty ? "Error: invoice required" : "Approved \(id)"
    }
    func applicationShouldTerminateAfterLastWindowClosed(_ s: NSApplication) -> Bool { true }
}

let app = NSApplication.shared
let d = Delegate()
app.delegate = d
app.setActivationPolicy(.regular)
app.run()
