// The macOS form that js/desktop.test.ts and `tapify --desktop bench` drive. Form.cs is the same form on Windows.
import AppKit

/// Draws itself and tells accessibility nothing, so only real clicks reach it.
final class Pad: NSView {
  var clicks = 0
  var changed: (String) -> Void = { _ in }
  override func draw(_ r: NSRect) { NSColor.systemTeal.setFill(); bounds.fill() }
  override func mouseDown(with e: NSEvent) { changed("Pad \(e.clickCount)") }
  override func rightMouseDown(with e: NSEvent) { changed("Pad right") }
  override func isAccessibilityElement() -> Bool { false }
}

final class Form: NSObject, NSApplicationDelegate, NSWindowDelegate, NSTableViewDataSource, NSTableViewDelegate {
  let window = NSWindow(contentRect: NSRect(x: 200, y: 300, width: 520, height: 480), styleMask: [.titled, .closable, .miniaturizable, .resizable], backing: .buffered, defer: false)
  let name = NSTextField(), pin = NSSecureTextField(), bank = NSPopUpButton(), out = NSTextField(labelWithString: "Ready")
  let agree = NSButton(checkboxWithTitle: "Agree", target: nil, action: nil)
  let table = NSTableView()

  func add(_ v: NSView, _ x: CGFloat, _ top: CGFloat, _ w: CGFloat, _ h: CGFloat, _ id: String? = nil) {
    v.frame = NSRect(x: x, y: 480 - top - h, width: w, height: h)
    if let id { v.setAccessibilityIdentifier(id) }
    window.contentView!.addSubview(v)
  }

  static var all: [Form] = []

  func applicationDidFinishLaunching(_: Notification) {
    let bar = NSMenu(), app = NSMenuItem(), file = NSMenuItem()
    app.submenu = NSMenu(); app.submenu!.addItem(withTitle: "Quit", action: #selector(NSApplication.terminate), keyEquivalent: "q")
    file.submenu = NSMenu(title: "File")
    let new = file.submenu!.addItem(withTitle: "New", action: #selector(open), keyEquivalent: "n"); new.target = self
    file.submenu!.addItem(withTitle: "Stamp", action: #selector(stamped), keyEquivalent: "t") // goes to the main window
    bar.addItem(app); bar.addItem(file)
    let edit = NSMenuItem(); edit.submenu = NSMenu(title: "Edit")
    edit.submenu!.addItem(withTitle: "Select All", action: #selector(NSText.selectAll), keyEquivalent: "a")
    bar.addItem(edit); NSApp.mainMenu = bar
    open()
  }

  @objc func open() { let f = Self.all.isEmpty ? self : Form(); Self.all.append(f); f.show(Self.all.count) }

  func show(_ n: Int) {
    window.title = n == 1 ? "Tapify Form" : "Tapify Form \(n)"
    window.isReleasedWhenClosed = false; window.delegate = self
    window.setFrameOrigin(NSPoint(x: 200 + 40 * (n - 1), y: 300 - 40 * (n - 1)))
    add(NSTextField(labelWithString: "Name"), 20, 20, 80, 20)
    add(name, 110, 18, 200, 24, "name")
    add(NSTextField(labelWithString: "PIN"), 20, 55, 80, 20)
    add(pin, 110, 53, 200, 24, "pin")
    add(agree, 110, 88, 120, 20, "agree")
    bank.addItems(withTitles: ["Alpha", "Beta", "Gamma"])
    add(bank, 110, 118, 200, 26, "bank")
    add(NSButton(title: "Send", target: self, action: #selector(send)), 110, 155, 90, 30, "send")
    add(NSButton(title: "Ask", target: self, action: #selector(ask)), 210, 155, 90, 30, "ask")
    add(out, 20, 200, 480, 20, "out")
    let pad = Pad(); pad.changed = { [out] in out.stringValue = $0 }
    add(pad, 340, 20, 160, 160)
    let column = NSTableColumn(identifier: .init("row")); column.width = 440
    table.addTableColumn(column); table.headerView = nil; table.dataSource = self; table.delegate = self
    let scroll = NSScrollView(); scroll.documentView = table; scroll.hasVerticalScroller = true
    add(scroll, 20, 235, 480, 225)
    window.orderFront(nil)
  }
  func applicationShouldTerminateAfterLastWindowClosed(_: NSApplication) -> Bool { true }

  // The answer comes late, as from a server.
  @objc func send() {
    let said = "Sent \(name.stringValue) to \(bank.titleOfSelectedItem!)" + (agree.state == .on ? " agreed" : "")
    DispatchQueue.main.asyncAfter(deadline: .now() + 0.2) { self.out.stringValue = said }
  }
  @objc func stamped() { out.stringValue = "Stamped" }
  @objc func ask() {
    let a = NSAlert(); a.messageText = "Really?"; a.addButton(withTitle: "Yes"); a.addButton(withTitle: "No")
    a.beginSheetModal(for: window) { self.out.stringValue = $0 == .alertFirstButtonReturn ? "Said yes" : "Said no" }
  }
  func numberOfRows(in _: NSTableView) -> Int { 200 }
  func tableView(_: NSTableView, viewFor _: NSTableColumn?, row: Int) -> NSView? { NSTextField(labelWithString: "Row \(row + 1)") }
  func tableViewSelectionDidChange(_: Notification) { if table.selectedRow >= 0 { out.stringValue = "Chose \(table.selectedRow + 1)" } }
}

let form = Form()
NSApplication.shared.setActivationPolicy(.regular)
NSApp.delegate = form
NSApp.run()
