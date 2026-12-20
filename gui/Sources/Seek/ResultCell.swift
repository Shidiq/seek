// One result row: icon, name, folder, and size · date on the right.

import AppKit
import UniformTypeIdentifiers

/// Draws the selection in the accent color even though the search field, not the
/// table, has focus.
final class ResultRowView: NSTableRowView {
    override var isEmphasized: Bool {
        get { true }
        set {}
    }
}

final class ResultCell: NSTableCellView {
    static let id = NSUserInterfaceItemIdentifier("ResultCell")

    private let icon = NSImageView()
    private let name = NSTextField(labelWithString: "")
    private let folder = NSTextField(labelWithString: "")
    private let meta = NSTextField(labelWithString: "")
    private let cloud = NSImageView()

    init() {
        super.init(frame: .zero)
        identifier = Self.id

        icon.imageScaling = .scaleProportionallyUpOrDown
        name.font = .systemFont(ofSize: 14)
        name.lineBreakMode = .byTruncatingMiddle
        folder.font = .systemFont(ofSize: 11.5)
        folder.lineBreakMode = .byTruncatingHead
        meta.font = .monospacedDigitSystemFont(ofSize: 11.5, weight: .regular)
        meta.alignment = .right
        cloud.image = NSImage(systemSymbolName: "icloud", accessibilityDescription: "In iCloud, not downloaded")
        cloud.symbolConfiguration = .init(pointSize: 11, weight: .regular)

        let text = NSStackView(views: [name, folder])
        text.orientation = .vertical
        text.alignment = .leading
        text.spacing = 1

        for v in [icon, text, meta, cloud] as [NSView] {
            v.translatesAutoresizingMaskIntoConstraints = false
            addSubview(v)
        }
        name.setContentCompressionResistancePriority(.defaultLow, for: .horizontal)
        folder.setContentCompressionResistancePriority(.defaultLow, for: .horizontal)
        meta.setContentCompressionResistancePriority(.required, for: .horizontal)
        meta.setContentHuggingPriority(.required, for: .horizontal)

        NSLayoutConstraint.activate([
            icon.leadingAnchor.constraint(equalTo: leadingAnchor, constant: 8),
            icon.centerYAnchor.constraint(equalTo: centerYAnchor),
            icon.widthAnchor.constraint(equalToConstant: 30),
            icon.heightAnchor.constraint(equalToConstant: 30),

            text.leadingAnchor.constraint(equalTo: icon.trailingAnchor, constant: 10),
            text.centerYAnchor.constraint(equalTo: centerYAnchor),
            text.trailingAnchor.constraint(lessThanOrEqualTo: cloud.leadingAnchor, constant: -10),

            cloud.trailingAnchor.constraint(equalTo: meta.leadingAnchor, constant: -6),
            cloud.centerYAnchor.constraint(equalTo: centerYAnchor),

            meta.trailingAnchor.constraint(equalTo: trailingAnchor, constant: -10),
            meta.centerYAnchor.constraint(equalTo: centerYAnchor),
        ])
    }

    required init?(coder: NSCoder) { fatalError() }

    func configure(_ row: Row?) {
        guard let row else {
            icon.image = nil
            name.stringValue = " "
            folder.stringValue = " "
            meta.stringValue = ""
            cloud.isHidden = true
            setAccessibilityLabel(nil)
            return
        }
        icon.image = IconCache.icon(for: row)
        name.stringValue = row.name
        folder.stringValue = Format.folder(row.folder)
        let size = Format.size(row.size, isDir: row.isDir)
        meta.stringValue = size.isEmpty ? Format.date(row.mtime) : "\(size)  ·  \(Format.date(row.mtime))"
        cloud.isHidden = !row.isCloud
        setAccessibilityLabel("\(row.name), in \(folder.stringValue)")
        applyColors()
    }

    override var backgroundStyle: NSView.BackgroundStyle {
        didSet { applyColors() }
    }

    private func applyColors() {
        let selected = backgroundStyle == .emphasized
        name.textColor = selected ? .alternateSelectedControlTextColor : .labelColor
        let secondary: NSColor = selected ? .alternateSelectedControlTextColor.withAlphaComponent(0.8) : .secondaryLabelColor
        folder.textColor = secondary
        meta.textColor = secondary
        cloud.contentTintColor = secondary
    }
}

/// Icons by type, without touching the disk: results scroll through hundreds of
/// thousands of rows, many of them cloud placeholders. Apps and bundles are read
/// from disk since their icon is their own.
enum IconCache {
    private static let cache = NSCache<NSString, NSImage>()

    static func icon(for row: Row) -> NSImage {
        let ext = (row.name as NSString).pathExtension.lowercased()
        let bundle = row.isDir && ["app", "prefpane", "bundle", "framework", "photoslibrary"].contains(ext)
        let key = (bundle ? row.path : (row.isDir ? "/dir" : "." + ext)) as NSString
        if let hit = cache.object(forKey: key) { return hit }
        let image: NSImage
        if bundle {
            image = NSWorkspace.shared.icon(forFile: row.path)
        } else if row.isDir {
            image = NSWorkspace.shared.icon(for: .folder)
        } else {
            image = NSWorkspace.shared.icon(for: UTType(filenameExtension: ext) ?? .data)
        }
        cache.setObject(image, forKey: key)
        return image
    }
}
