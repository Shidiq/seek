// Seek: a menu-bar app that searches through the seek daemon, Spotlight style.

import AppKit
import ServiceManagement

final class AppDelegate: NSObject, NSApplicationDelegate, NSMenuDelegate {
    static let defaultHotKey = "hyper+space"

    private let search = SearchController()
    private var statusItem: NSStatusItem!
    private var hotKey: HotKey?
    private let searchItem = NSMenuItem(title: "Search Files", action: #selector(showSearch), keyEquivalent: "")
    private let indexItem = NSMenuItem(title: "", action: nil, keyEquivalent: "")
    private let hotKeyItem = NSMenuItem(title: "", action: nil, keyEquivalent: "")
    private let loginItem = NSMenuItem(title: "Open at Login", action: #selector(toggleLogin), keyEquivalent: "")

    func applicationDidFinishLaunching(_ notification: Notification) {
        statusItem = NSStatusBar.system.statusItem(withLength: NSStatusItem.squareLength)
        statusItem.button?.image = NSImage(systemSymbolName: "magnifyingglass", accessibilityDescription: "Seek")

        let menu = NSMenu()
        menu.delegate = self
        menu.autoenablesItems = false
        searchItem.target = self
        indexItem.isEnabled = false
        hotKeyItem.isEnabled = false
        loginItem.target = self
        menu.addItem(searchItem)
        menu.addItem(.separator())
        menu.addItem(indexItem)
        menu.addItem(hotKeyItem)
        menu.addItem(.separator())
        menu.addItem(loginItem)
        menu.addItem(.separator())
        menu.addItem(NSMenuItem(title: "Quit Seek", action: #selector(NSApplication.terminate(_:)), keyEquivalent: "q"))
        statusItem.menu = menu

        search.onStatus = { [weak self] status in self?.showStatus(status) }
        registerHotKey()

        let args = CommandLine.arguments
        if let i = args.firstIndex(of: "--query"), i + 1 < args.count {
            search.show(query: args[i + 1])
        } else if args.contains("--show") {
            search.show()
        }
    }

    /// Opening the app again (Finder, `open -a Seek`) shows the search panel.
    func applicationShouldHandleReopen(_ sender: NSApplication, hasVisibleWindows flag: Bool) -> Bool {
        search.show()
        return false
    }

    private func registerHotKey() {
        let spec = UserDefaults.standard.string(forKey: "hotkey") ?? Self.defaultHotKey
        guard let combo = HotKey.Combo.parse(spec) ?? HotKey.Combo.parse(Self.defaultHotKey) else { return }
        hotKey = HotKey(combo) { [weak self] in self?.search.toggle() }
        hotKeyItem.title = hotKey == nil
            ? "Shortcut \(combo.display) is taken by another app"
            : "Shortcut: \(combo.display)"
        searchItem.title = hotKey == nil ? "Search Files" : "Search Files    \(combo.display)"
        NSLog("Seek: %@", hotKeyItem.title)
    }

    @objc private func showSearch() {
        search.show()
    }

    @objc private func toggleLogin() {
        let service = SMAppService.mainApp
        do {
            if service.status == .enabled {
                try service.unregister()
            } else {
                try service.register()
            }
        } catch {
            let alert = NSAlert()
            alert.messageText = "Couldn't change Open at Login"
            alert.informativeText = "\(error.localizedDescription)\n\nMove Seek.app to /Applications and try again."
            NSApp.activate(ignoringOtherApps: true)
            alert.runModal()
        }
    }

    func menuWillOpen(_ menu: NSMenu) {
        loginItem.state = SMAppService.mainApp.status == .enabled ? .on : .off
        indexItem.title = "Checking the seek daemon…"
        search.requestStatus()
    }

    private func showStatus(_ status: DaemonStatus?) {
        guard let status else {
            indexItem.title = "seek daemon not running"
            return
        }
        indexItem.title = "\(Format.count(status.entries)) items indexed" + (status.building ? " (indexing…)" : "")
    }
}

/// `Seek --selftest QUERY`: one search through the daemon, printed, for checking the
/// protocol without the UI.
func selfTest(_ query: String) -> Never {
    let client = DaemonClient()
    do {
        try client.connect()
    } catch {
        print("connect failed: \(error)")
        exit(1)
    }
    print("connected, daemon \(client.daemonVersion)")
    client.onMessage = { msg in
        switch msg {
        case .page(let p):
            print("matched \(p.matched) of \(p.total) in \(p.searchUs) µs, rows \(p.rows.count), version \(p.version)")
            for r in p.rows.prefix(5) {
                print("  \(r.pos)  \(r.path)  \(Format.size(r.size, isDir: r.isDir))  \(Format.date(r.mtime))")
            }
            client.requestStatus()
        case .status(let s):
            print("status: \(s.entries) entries, building \(s.building)")
            exit(0)
        default:
            print("other: \(msg)")
        }
    }
    client.onClose = { why in
        print("closed: \(why)")
        exit(1)
    }
    client.search(PageReq(query: query, sort: .Score, offset: 0, count: 20))
    DispatchQueue.main.asyncAfter(deadline: .now() + 5) {
        print("timed out")
        exit(1)
    }
    dispatchMain()
}

if let i = CommandLine.arguments.firstIndex(of: "--selftest") {
    selfTest(i + 1 < CommandLine.arguments.count ? CommandLine.arguments[i + 1] : "readme")
}

let app = NSApplication.shared
let delegate = AppDelegate()
app.delegate = delegate
app.setActivationPolicy(.accessory)
app.run()
