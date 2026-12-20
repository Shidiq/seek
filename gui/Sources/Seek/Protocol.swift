// Messages of the seek daemon protocol (src/ipc.rs, src/source.rs).
//
// Frames are a little-endian u32 length followed by a JSON body. Enums use serde's
// default external tagging: unit variants are bare strings ("Status", "Ok"), the
// others are one-key objects ({"Search": {...}}, {"Page": {...}}).

import Foundation

/// `ipc::PROTOCOL`: the daemon refuses nothing, but we refuse a daemon that differs.
let seekProtocol: UInt32 = 1

/// `fuzzy::Sort`.
enum Sort: String, Codable, CaseIterable {
    case Score, Modified, Size, Name

    var label: String {
        switch self {
        case .Score: "Relevance"
        case .Modified: "Date Modified"
        case .Size: "Size"
        case .Name: "Name"
        }
    }
}

/// `source::PageReq`.
struct PageReq: Codable, Equatable {
    var query: String
    var sort: Sort
    var offset: UInt32
    var count: UInt32
}

/// `index::flag`.
enum EntryFlag {
    static let dir: UInt32 = 1 << 0
    static let symlink: UInt32 = 1 << 1
    static let dataless: UInt32 = 1 << 2
}

/// `source::Row`.
struct Row: Decodable {
    let pos: UInt32
    let name: String
    /// Absolute path of the folder holding the entry.
    let folder: String
    let size: UInt64
    let mtime: UInt32
    let flags: UInt32

    var isDir: Bool { flags & EntryFlag.dir != 0 }
    var isCloud: Bool { flags & EntryFlag.dataless != 0 }
    var path: String { folder.hasSuffix("/") ? folder + name : folder + "/" + name }
    var url: URL { URL(fileURLWithPath: path, isDirectory: isDir) }
}

/// `source::Page`.
struct Page: Decodable {
    let query: String
    let sort: Sort
    let offset: UInt32
    let rows: [Row]
    let matched: UInt64
    let total: UInt64
    let errors: [String]
    let skipped: UInt64
    let building: Bool
    /// (generation, length) of the index the page was built from.
    let version: [UInt64]
    let searchUs: UInt64

    enum CodingKeys: String, CodingKey {
        case query, sort, offset, rows, matched, total, errors, skipped, building, version
        case searchUs = "search_us"
    }
}

/// The parts of `ipc::Status` the menu shows.
struct DaemonStatus: Decodable {
    let entries: UInt64
    let building: Bool
}

enum Response: Decodable {
    case hello(protocol: UInt32, version: String)
    case page(Page)
    case status(DaemonStatus)
    case ok
    case error(String)
    case other(String)

    private struct Hello: Decodable {
        let `protocol`: UInt32
        let version: String
    }

    private struct Key: CodingKey {
        var stringValue: String
        var intValue: Int? { nil }
        init(stringValue: String) { self.stringValue = stringValue }
        init?(intValue: Int) { nil }
    }

    init(from decoder: Decoder) throws {
        if let unit = try? decoder.singleValueContainer().decode(String.self) {
            self = unit == "Ok" ? .ok : .other(unit)
            return
        }
        let c = try decoder.container(keyedBy: Key.self)
        guard let key = c.allKeys.first else {
            throw DecodingError.dataCorrupted(.init(codingPath: [], debugDescription: "empty message"))
        }
        switch key.stringValue {
        case "Hello":
            let h = try c.decode(Hello.self, forKey: key)
            self = .hello(protocol: h.protocol, version: h.version)
        case "Page": self = .page(try c.decode(Page.self, forKey: key))
        case "Status": self = .status(try c.decode(DaemonStatus.self, forKey: key))
        case "Error": self = .error(try c.decode(String.self, forKey: key))
        default: self = .other(key.stringValue)
        }
    }
}

enum Request {
    static func hello() -> Data {
        try! JSONSerialization.data(withJSONObject: ["Hello": ["protocol": seekProtocol]])
    }

    static func search(_ req: PageReq) -> Data {
        try! JSONEncoder().encode(["Search": req])
    }

    static func status() -> Data { Data(#""Status""#.utf8) }
}
