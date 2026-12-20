// The Spotlight-style panel: a search field over a virtualized result list.
//
// The daemon sorts and filters; the list only asks for the rows it is about to
// draw (`Search` with offset/count) and keeps them in `rows` by position.

import AppKit
import Quartz

final class SearchPanel: NSPanel {
    weak var controller: SearchController?

    init() {
        super.init(
            contentRect: NSRect(x: 0, y: 0, width: SearchController.width, height: SearchController.fieldHeight),
            styleMask: [.borderless, .nonactivatingPanel],
            backing: .buffered,
            defer: false
        )
        isFloatingPanel = true
        level = .floating
        collectionBehavior = [.canJoinAllSpaces, .fullScreenAuxiliary, .transient]
        isOpaque = false
        backgroundColor = .clear
        hasShadow = true
        isMovableByWindowBackground = true
        hidesOnDeactivate = false
        isReleasedWhenClosed = false
        animationBehavior = .utilityWindow
    }

    override var canBecomeKey: Bool { true }
    override var canBecomeMain: Bool { true }

    override func performKeyEquivalent(with event: NSEvent) -> Bool {
        if controller?.handleKeyEquivalent(event) == true { return true }
        return super.performKeyEquivalent(with: event)
    }

    override func cancelOperation(_ sender: Any?) {
        controller?.escape()
    }

    // Quick Look asks the responder chain who drives it.
    override func acceptsPreviewPanelControl(_ panel: QLPreviewPanel!) -> Bool { true }

    override func beginPreviewPanelControl(_ panel: QLPreviewPanel!) {
        panel.dataSource = controller
        panel.delegate = controller
    }

    override func endPreviewPanelControl(_ panel: QLPreviewPanel!) {
        panel.dataSource = nil
        panel.delegate = nil
    }
}

/// Lays out its subviews top-down through a closure.
final class FlippedView: NSView {
    var onLayout: (() -> Void)?
    override var isFlipped: Bool { true }
    override func layout() {
        super.layout()
        onLayout?()
    }
}

final class SearchController: NSObject {
    static let width: CGFloat = 720
    static let fieldHeight: CGFloat = 58
    static let rowHeight: CGFloat = 46
    static let footerHeight: CGFloat = 30
    static let visibleRows = 9

    let panel = SearchPanel()
    private let client = DaemonClient()

    private let content = FlippedView()
    private let searchIcon = NSImageView()
    private let field = NSTextField()
    private let divider = NSBox()
    private let scroll = NSScrollView()
    private let table = NSTableView()
    private let message = NSTextField(wrappingLabelWithString: "")
    private let footerLeft = NSTextField(labelWithString: "")
    private let footerRight = NSTextField(labelWithString: "")

    // Results state.
    private var query = ""
    private var sort: Sort = .Score
    /// Query and sort of the rows on screen (they lag `query` until the daemon answers).
    private var shown: (query: String, sort: Sort)?
    private var rows: [Int: Row] = [:]
    private var matched: UInt64 = 0
    private var page: Page?
    private var version: [UInt64] = []
    private var lastWindow: PageReq?
    private var fetchScheduled = false
    private var problem: String?

    var onStatus: ((DaemonStatus?) -> Void)?

    override init() {
        super.init()
        panel.controller = self
        panel.delegate = self
        buildViews()
        client.onMessage = { [weak self] in self?.received($0) }
        client.onClose = { [weak self] why in self?.disconnected(why) }
    }

    // MARK: views

    private func buildViews() {
        let background: NSView
        if #available(macOS 26.0, *) {
            let glass = NSGlassEffectView()
            glass.cornerRadius = 22
            glass.contentView = content
            background = glass
        } else {
            let effect = NSVisualEffectView()
            effect.material = .popover
            effect.blendingMode = .behindWindow
            effect.state = .active
            effect.maskImage = Self.roundedMask(radius: 16)
            effect.addSubview(content)
            content.autoresizingMask = [.width, .height]
            background = effect
        }
        panel.contentView = background
        content.frame = background.bounds

        searchIcon.image = NSImage(systemSymbolName: "magnifyingglass", accessibilityDescription: nil)
        searchIcon.symbolConfiguration = .init(pointSize: 20, weight: .regular)
        searchIcon.contentTintColor = .secondaryLabelColor

        field.isBordered = false
        field.drawsBackground = false
        field.focusRingType = .none
        field.font = .systemFont(ofSize: 22)
        field.cell?.wraps = false
        field.cell?.isScrollable = true
        field.cell?.usesSingleLineMode = true
        field.placeholderAttributedString = NSAttributedString(
            string: "Seek files and folders",
            attributes: [.foregroundColor: NSColor.tertiaryLabelColor, .font: NSFont.systemFont(ofSize: 22)]
        )
        field.delegate = self
        field.setAccessibilityLabel("Search")

        divider.boxType = .separator

        let column = NSTableColumn(identifier: NSUserInterfaceItemIdentifier("result"))
        table.addTableColumn(column)
        table.headerView = nil
        table.style = .inset
        table.rowHeight = Self.rowHeight
        table.intercellSpacing = NSSize(width: 0, height: 0)
        table.backgroundColor = .clear
        table.allowsMultipleSelection = true
        table.refusesFirstResponder = true
        table.dataSource = self
        table.delegate = self
        table.target = self
        table.doubleAction = #selector(openClicked)
        table.setDraggingSourceOperationMask(.copy, forLocal: false)

        scroll.documentView = table
        scroll.drawsBackground = false
        scroll.hasVerticalScroller = true
        scroll.autohidesScrollers = true
        scroll.scrollerStyle = .overlay

        message.alignment = .center
        message.textColor = .secondaryLabelColor
        message.font = .systemFont(ofSize: 13)
        message.isSelectable = true

        for label in [footerLeft, footerRight] {
            label.font = .systemFont(ofSize: 11)
            label.textColor = .secondaryLabelColor
            label.lineBreakMode = .byTruncatingTail
        }
        footerRight.alignment = .right

        for v in [searchIcon, field, divider, scroll, message, footerLeft, footerRight] as [NSView] {
            content.addSubview(v)
        }
        content.onLayout = { [weak self] in self?.layoutContent() }
    }

    private func layoutContent() {
        let w = content.bounds.width
        let f = Self.fieldHeight
        searchIcon.frame = NSRect(x: 20, y: (f - 26) / 2, width: 26, height: 26)
        let fieldH = field.intrinsicContentSize.height
        field.frame = NSRect(x: 56, y: (f - fieldH) / 2, width: w - 56 - 20, height: fieldH)
        divider.frame = NSRect(x: 0, y: f, width: w, height: 1)
        let listTop = f + 1
        let listH = max(0, content.bounds.height - listTop - Self.footerHeight)
        scroll.frame = NSRect(x: 0, y: listTop, width: w, height: listH)
        let msgH = message.cell!.cellSize(forBounds: NSRect(x: 0, y: 0, width: w - 80, height: 400)).height
        message.frame = NSRect(x: 40, y: listTop + (listH - msgH) / 2, width: w - 80, height: msgH)
        let footY = content.bounds.height - Self.footerHeight + 8
        footerLeft.frame = NSRect(x: 18, y: footY, width: w * 0.55, height: 16)
        footerRight.frame = NSRect(x: w * 0.55, y: footY, width: w * 0.45 - 18, height: 16)
    }

    private static func roundedMask(radius: CGFloat) -> NSImage {
        let edge = radius * 2 + 1
        let image = NSImage(size: NSSize(width: edge, height: edge), flipped: false) { rect in
            NSColor.black.setFill()
            NSBezierPath(roundedRect: rect, xRadius: radius, yRadius: radius).fill()
            return true
        }
        image.capInsets = NSEdgeInsets(top: radius, left: radius, bottom: radius, right: radius)
        image.resizingMode = .stretch
        return image
    }

    // MARK: showing

    var isVisible: Bool { panel.isVisible }

    func toggle() {
        isVisible ? hide() : show()
    }

    func show(query initial: String? = nil) {
        if let initial {
            field.stringValue = initial
            query = initial
        }
        ensureConnected()
        let screen = NSScreen.screens.first { NSMouseInRect(NSEvent.mouseLocation, $0.frame, false) } ?? NSScreen.main
        if let screen {
            let vf = screen.visibleFrame
            let top = vf.maxY - vf.height * 0.18
            panel.setFrameTopLeftPoint(NSPoint(x: vf.midX - Self.width / 2, y: top))
        }
        resize()
        panel.makeKeyAndOrderFront(nil)
        panel.makeFirstResponder(field)
        field.currentEditor()?.selectAll(nil)
        if !query.isEmpty { refresh() }
    }

    func hide() {
        if QLPreviewPanel.sharedPreviewPanelExists(), QLPreviewPanel.shared().isVisible {
            QLPreviewPanel.shared().orderOut(nil)
        }
        panel.orderOut(nil)
    }

    /// Height follows the content; the top edge stays put.
    private func resize() {
        var h = Self.fieldHeight
        if !query.isEmpty || problem != nil {
            let n = shown == nil ? 0 : min(Int(matched), Self.visibleRows)
            let list = n > 0 ? CGFloat(n) * Self.rowHeight + 12 : 96
            h += 1 + list + Self.footerHeight
        }
        let lower = h > Self.fieldHeight
        divider.isHidden = !lower
        scroll.isHidden = !lower || rowCount == 0 || problem != nil
        message.isHidden = !lower || !scroll.isHidden
        footerLeft.isHidden = !lower
        footerRight.isHidden = !lower

        var frame = panel.frame
        guard frame.height != h else { return }
        let top = frame.maxY
        frame.size.height = h
        frame.origin.y = top - h
        panel.setFrame(frame, display: true)
        content.needsLayout = true
        panel.invalidateShadow()
    }

    // MARK: daemon

    private func ensureConnected() {
        guard !client.isConnected else { return }
        do {
            try client.connect()
            problem = nil
        } catch DaemonError.notRunning {
            problem = "The seek daemon isn't running.\nStart it once in Terminal with:  seek daemon install"
        } catch {
            problem = "\(error)"
        }
        updateMessage()
    }

    private func disconnected(_ why: String) {
        problem = "Lost the seek daemon (\(why)).\nIt reconnects on the next keystroke."
        updateMessage()
        resize()
    }

    func requestStatus() {
        if !client.isConnected { ensureConnected() }
        if client.isConnected { client.requestStatus() } else { onStatus?(nil) }
    }

    private func received(_ msg: Response) {
        switch msg {
        case .page(let p): receivedPage(p)
        case .status(let s): onStatus?(s)
        case .error(let e):
            problem = "Daemon error: \(e)"
            updateMessage()
            resize()
        default: break
        }
    }

    private func receivedPage(_ p: Page) {
        guard p.query == query, p.sort == sort else { return }  // an older request
        let fresh = shown == nil || shown!.query != p.query || shown!.sort != p.sort
        if fresh || p.version != version {
            rows.removeAll(keepingCapacity: true)
            if !fresh { lastWindow = nil }  // the index changed: refetch what is on screen
        }
        shown = (p.query, p.sort)
        version = p.version
        matched = p.matched
        page = p
        for r in p.rows { rows[Int(r.pos)] = r }
        trimRows()

        let selected = table.selectedRowIndexes
        table.reloadData()
        if fresh {
            table.scrollRowToVisible(0)
            if rowCount > 0 { table.selectRowIndexes([0], byExtendingSelection: false) }
        } else {
            let keep = selected.filteredIndexSet { $0 < rowCount }
            if !keep.isEmpty { table.selectRowIndexes(keep, byExtendingSelection: false) }
            else if rowCount > 0 { table.selectRowIndexes([rowCount - 1], byExtendingSelection: false) }
        }
        updateMessage()
        updateFooter()
        resize()
        refreshQuickLook()
    }

    private var rowCount: Int { shown == nil ? 0 : Int(min(matched, UInt64(Int32.max))) }

    /// Ask for the rows around what is on screen if any is missing.
    private func fetchVisible() {
        fetchScheduled = false
        guard client.isConnected, !query.isEmpty, rowCount > 0 else { return }
        var range = table.rows(in: table.visibleRect)
        if range.length == 0 { range = NSRange(location: 0, length: min(rowCount, 20)) }
        let missing = (range.location..<range.location + range.length).contains { rows[$0] == nil }
        guard missing else { return }
        let offset = max(0, range.location - 40)
        let req = PageReq(query: query, sort: sort, offset: UInt32(offset), count: UInt32(range.length + 80))
        guard req != lastWindow else { return }
        lastWindow = req
        client.search(req)
    }

    private func scheduleFetch() {
        guard !fetchScheduled else { return }
        fetchScheduled = true
        DispatchQueue.main.async { [weak self] in self?.fetchVisible() }
    }

    /// Keep memory flat when someone scrolls through a huge result list.
    private func trimRows() {
        guard rows.count > 6000 else { return }
        let center = table.rows(in: table.visibleRect).location
        rows = rows.filter { abs($0.key - center) < 1500 }
    }

    private func refresh() {
        ensureConnected()
        guard client.isConnected else {
            resize()
            return
        }
        if query.isEmpty {
            shown = nil
            rows.removeAll()
            matched = 0
            table.reloadData()
            resize()
            return
        }
        let req = PageReq(query: query, sort: sort, offset: 0, count: UInt32(Self.visibleRows * 4))
        lastWindow = req
        client.search(req)
    }

    // MARK: text

    private func updateMessage() {
        if let problem {
            message.stringValue = problem
        } else if shown != nil, matched == 0 {
            let errors = page?.errors ?? []
            message.stringValue = errors.isEmpty ? "No results" : errors.joined(separator: "\n")
        } else {
            message.stringValue = ""
        }
        content.needsLayout = true
    }

    private func updateFooter() {
        guard let page else {
            footerLeft.stringValue = ""
            footerRight.stringValue = ""
            return
        }
        var left = "\(Format.count(page.matched)) of \(Format.count(page.total))"
        if page.building { left += "  ·  indexing…" }
        let ms = Double(page.searchUs) / 1000
        left += ms < 10 ? String(format: "  ·  %.1f ms", ms) : String(format: "  ·  %.0f ms", ms)
        if !page.errors.isEmpty, page.matched > 0 { left += "  ·  " + page.errors[0] }
        footerLeft.stringValue = left
        footerRight.stringValue = "\(sort.label) (⇥)   ↵ Open   ⌘↵ Reveal   ⌘Y Quick Look"
    }

    // MARK: actions

    private var selectedRows: [Row] {
        table.selectedRowIndexes.compactMap { rows[$0] }
    }

    private func move(_ delta: Int) {
        guard rowCount > 0 else { return }
        let current = table.selectedRowIndexes.last ?? -1
        let next = max(0, min(rowCount - 1, current + delta))
        table.selectRowIndexes([next], byExtendingSelection: false)
        table.scrollRowToVisible(next)
    }

    private func cycleSort(_ step: Int) {
        let all = Sort.allCases
        let i = all.firstIndex(of: sort)!
        setSort(all[(i + step + all.count) % all.count])
    }

    private func setSort(_ s: Sort) {
        guard s != sort else { return }
        sort = s
        updateFooter()
        refresh()
    }

    private func open() {
        let targets = selectedRows
        guard !targets.isEmpty else { return }
        hide()
        for r in targets { NSWorkspace.shared.open(r.url) }
    }

    private func reveal() {
        let targets = selectedRows
        guard !targets.isEmpty else { return }
        hide()
        NSWorkspace.shared.activateFileViewerSelecting(targets.map(\.url))
    }

    private func copyFiles() {
        let targets = selectedRows
        guard !targets.isEmpty else { return }
        let pb = NSPasteboard.general
        pb.clearContents()
        pb.writeObjects(targets.map { $0.url as NSURL })
        // Plain text too, so the paths paste into a terminal.
        pb.setString(targets.map(\.path).joined(separator: "\n"), forType: .string)
    }

    private func toggleQuickLook() {
        let ql = QLPreviewPanel.shared()!
        if ql.isVisible {
            ql.orderOut(nil)
        } else if !selectedRows.isEmpty {
            ql.makeKeyAndOrderFront(nil)
        }
    }

    private func refreshQuickLook() {
        guard QLPreviewPanel.sharedPreviewPanelExists(), QLPreviewPanel.shared().isVisible else { return }
        QLPreviewPanel.shared().reloadData()
    }

    @objc private func openClicked() {
        if table.clickedRow >= 0 { open() }
    }

    func escape() {
        if !query.isEmpty {
            field.stringValue = ""
            queryChanged("")
        } else {
            hide()
        }
    }

    /// ⌘-shortcuts. The app has no Edit menu (it never becomes active), so the
    /// field's own editing shortcuts are routed here too.
    func handleKeyEquivalent(_ event: NSEvent) -> Bool {
        let mods = event.modifierFlags.intersection(.deviceIndependentFlagsMask)
        guard mods.contains(.command) else { return false }
        let key = event.charactersIgnoringModifiers?.lowercased() ?? ""
        let editor = field.currentEditor() as? NSTextView
        let shift = mods.contains(.shift)
        switch key {
        case "\r":
            reveal()
        case "y":
            toggleQuickLook()
        case "o":
            open()
        case "c":
            if let editor, editor.selectedRange().length > 0 { editor.copy(nil) } else { copyFiles() }
        case "x": editor?.cut(nil)
        case "v": editor?.paste(nil)
        case "a": editor?.selectAll(nil)
        case "z": shift ? editor?.undoManager?.redo() : editor?.undoManager?.undo()
        case "w", "q": hide()
        case "1", "2", "3", "4":
            setSort(Sort.allCases[Int(key)! - 1])
        default:
            return false
        }
        return true
    }

    private func queryChanged(_ text: String) {
        query = text
        refresh()
        if text.isEmpty {
            page = nil
            updateFooter()
            updateMessage()
        }
    }
}

// MARK: - field

extension SearchController: NSTextFieldDelegate {
    func controlTextDidChange(_ obj: Notification) {
        queryChanged(field.stringValue)
    }

    func control(_ control: NSControl, textView: NSTextView, doCommandBy sel: Selector) -> Bool {
        switch sel {
        case #selector(NSResponder.moveUp(_:)): move(-1)
        case #selector(NSResponder.moveDown(_:)): move(1)
        case #selector(NSResponder.scrollPageUp(_:)), #selector(NSResponder.pageUp(_:)): move(-Self.visibleRows)
        case #selector(NSResponder.scrollPageDown(_:)), #selector(NSResponder.pageDown(_:)): move(Self.visibleRows)
        case #selector(NSResponder.insertNewline(_:)):
            NSApp.currentEvent?.modifierFlags.contains(.command) == true ? reveal() : open()
        case #selector(NSResponder.insertTab(_:)): cycleSort(1)
        case #selector(NSResponder.insertBacktab(_:)): cycleSort(-1)
        case #selector(NSResponder.cancelOperation(_:)): escape()
        default: return false
        }
        return true
    }
}

// MARK: - list

extension SearchController: NSTableViewDataSource, NSTableViewDelegate {
    func numberOfRows(in tableView: NSTableView) -> Int { rowCount }

    func tableView(_ tableView: NSTableView, viewFor tableColumn: NSTableColumn?, row: Int) -> NSView? {
        let cell = tableView.makeView(withIdentifier: ResultCell.id, owner: nil) as? ResultCell ?? ResultCell()
        let r = rows[row]
        if r == nil { scheduleFetch() }
        cell.configure(r)
        return cell
    }

    func tableView(_ tableView: NSTableView, rowViewForRow row: Int) -> NSTableRowView? {
        ResultRowView()
    }

    func tableView(_ tableView: NSTableView, pasteboardWriterForRow row: Int) -> NSPasteboardWriting? {
        rows[row].map { $0.url as NSURL }
    }

    func tableViewSelectionDidChange(_ notification: Notification) {
        refreshQuickLook()
    }

    func tableView(_ tableView: NSTableView, didRemove rowView: NSTableRowView, forRow row: Int) {}
}

// MARK: - window

extension SearchController: NSWindowDelegate {
    func windowDidResignKey(_ notification: Notification) {
        // Quick Look takes the key window; the panel stays up behind it.
        if QLPreviewPanel.sharedPreviewPanelExists(), QLPreviewPanel.shared().isVisible { return }
        hide()
    }
}

// MARK: - Quick Look

extension SearchController: QLPreviewPanelDataSource, QLPreviewPanelDelegate {
    func numberOfPreviewItems(in panel: QLPreviewPanel!) -> Int { selectedRows.count }

    func previewPanel(_ panel: QLPreviewPanel!, previewItemAt index: Int) -> QLPreviewItem! {
        selectedRows[index].url as NSURL
    }

    func previewPanel(_ panel: QLPreviewPanel!, handle event: NSEvent!) -> Bool {
        guard event.type == .keyDown else { return false }
        switch event.keyCode {
        case 125: move(1); return true  // down
        case 126: move(-1); return true  // up
        default: return false
        }
    }
}
