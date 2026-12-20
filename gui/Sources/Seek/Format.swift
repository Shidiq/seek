// Display helpers, matching the terminal UI (src/view.rs).

import Foundation

enum Format {
    static let home = NSHomeDirectory()

    /// "1.2 K", "34 M", "999 B". Empty for folders.
    static func size(_ bytes: UInt64, isDir: Bool) -> String {
        if isDir { return "" }
        let units = ["B", "K", "M", "G", "T"]
        var v = Double(bytes)
        var u = 0
        while v >= 1000, u < units.count - 1 {
            v /= 1024
            u += 1
        }
        if u == 0 { return "\(bytes) B" }
        return v < 10 ? String(format: "%.1f %@", v, units[u]) : String(format: "%.0f %@", v, units[u])
    }

    private static let time: DateFormatter = {
        let f = DateFormatter()
        f.dateStyle = .none
        f.timeStyle = .short
        return f
    }()

    private static let dayMonth: DateFormatter = {
        let f = DateFormatter()
        f.setLocalizedDateFormatFromTemplate("MMMd")
        return f
    }()

    private static let full: DateFormatter = {
        let f = DateFormatter()
        f.dateFormat = "yyyy-MM-dd"
        return f
    }()

    /// Time today, "Dec 18" this year, "2024-05-13" otherwise.
    static func date(_ mtime: UInt32) -> String {
        let d = Date(timeIntervalSince1970: TimeInterval(mtime))
        let cal = Calendar.current
        if cal.isDateInToday(d) { return time.string(from: d) }
        if cal.component(.year, from: d) == cal.component(.year, from: Date()) {
            return dayMonth.string(from: d)
        }
        return full.string(from: d)
    }

    /// `$HOME` → `~`, cloud roots → `iCloud:` / `GoogleDrive:` etc.
    static func folder(_ path: String) -> String {
        let cloudDocs = home + "/Library/Mobile Documents/com~apple~CloudDocs"
        let cloudStorage = home + "/Library/CloudStorage/"
        if path.hasPrefix(cloudDocs) {
            let rest = path.dropFirst(cloudDocs.count)
            return "iCloud:" + (rest.isEmpty ? "/" : rest)
        }
        if path.hasPrefix(cloudStorage) {
            let rest = path.dropFirst(cloudStorage.count)
            let parts = rest.split(separator: "/", maxSplits: 1, omittingEmptySubsequences: false)
            let provider = parts[0].split(separator: "-", maxSplits: 1).first.map(String.init) ?? String(parts[0])
            return provider + ":/" + (parts.count > 1 ? parts[1] : "")
        }
        if path == home { return "~" }
        if path.hasPrefix(home + "/") { return "~" + path.dropFirst(home.count) }
        return path
    }

    static func count(_ n: UInt64) -> String {
        n.formatted(.number)
    }
}
