// A connection to the seek daemon over its Unix socket.
//
// Requests are written on a background queue; a reader thread decodes every frame
// and hands it to `onMessage` on the main queue. The daemon answers each Search with
// a Page and pushes a fresh Page on its own when the index changes.

import Darwin
import Foundation

enum DaemonError: Error, CustomStringConvertible {
    case notRunning
    case io(String)
    case protocolMismatch(UInt32)
    case unexpected(String)

    var description: String {
        switch self {
        case .notRunning: "The seek daemon is not running."
        case .io(let why): why
        case .protocolMismatch(let p):
            "The daemon speaks protocol \(p), this app speaks \(seekProtocol). Update one of them."
        case .unexpected(let what): "Unexpected answer from the daemon: \(what)"
        }
    }
}

final class DaemonClient {
    static var socketPath: String {
        if let p = ProcessInfo.processInfo.environment["SEEK_SOCKET"], !p.isEmpty { return p }
        return NSHomeDirectory() + "/Library/Caches/seek/daemon.sock"
    }

    private static let maxFrame = 64 << 20

    /// Called on the main queue for every message of the current connection.
    var onMessage: ((Response) -> Void)?
    /// Called on the main queue when the current connection ends by itself.
    var onClose: ((String) -> Void)?
    private(set) var daemonVersion = ""

    private let lock = NSLock()
    private var fd: Int32 = -1
    /// Bumped on every connect and close, so a finished reader stays quiet.
    private var generation = 0
    private let writer = DispatchQueue(label: "local.seek.app.write")

    var isConnected: Bool { lock.withLock { fd >= 0 } }

    func connect() throws {
        close()
        let s = socket(AF_UNIX, SOCK_STREAM, 0)
        guard s >= 0 else { throw DaemonError.io(String(cString: strerror(errno))) }
        var one: Int32 = 1
        setsockopt(s, SOL_SOCKET, SO_NOSIGPIPE, &one, socklen_t(MemoryLayout<Int32>.size))

        var addr = sockaddr_un()
        addr.sun_family = sa_family_t(AF_UNIX)
        let path = Array(Self.socketPath.utf8)
        let capacity = MemoryLayout.size(ofValue: addr.sun_path)
        guard path.count < capacity else {
            Darwin.close(s)
            throw DaemonError.io("socket path too long")
        }
        withUnsafeMutableBytes(of: &addr.sun_path) { buf in
            buf.copyBytes(from: path)
            buf[path.count] = 0
        }
        addr.sun_len = UInt8(MemoryLayout<sockaddr_un>.size)
        let rc = withUnsafePointer(to: &addr) {
            $0.withMemoryRebound(to: sockaddr.self, capacity: 1) {
                Darwin.connect(s, $0, socklen_t(MemoryLayout<sockaddr_un>.size))
            }
        }
        guard rc == 0 else {
            let e = errno
            Darwin.close(s)
            if e == ENOENT || e == ECONNREFUSED { throw DaemonError.notRunning }
            throw DaemonError.io(String(cString: strerror(e)))
        }

        do {
            Self.setReadTimeout(s, seconds: 2)
            try Self.writeFrame(s, Request.hello())
            guard let body = try Self.readFrame(s) else { throw DaemonError.notRunning }
            switch try JSONDecoder().decode(Response.self, from: body) {
            case .hello(let proto, let version):
                guard proto == seekProtocol else { throw DaemonError.protocolMismatch(proto) }
                daemonVersion = version
            case .error(let why): throw DaemonError.io("daemon: \(why)")
            default: throw DaemonError.unexpected("greeting")
            }
            Self.setReadTimeout(s, seconds: 0)
        } catch {
            Darwin.close(s)
            throw error
        }

        let gen: Int = lock.withLock {
            fd = s
            generation += 1
            return generation
        }
        let thread = Thread { [weak self] in self?.readLoop(s, gen) }
        thread.name = "seek-daemon-reader"
        thread.start()
    }

    func close() {
        lock.withLock {
            if fd >= 0 { shutdown(fd, SHUT_RDWR) }  // the reader closes it
            fd = -1
            generation += 1
        }
    }

    func search(_ req: PageReq) { send(Request.search(req)) }
    func requestStatus() { send(Request.status()) }

    private func send(_ body: Data) {
        writer.async { [weak self] in
            guard let self else { return }
            self.lock.lock()
            defer { self.lock.unlock() }
            guard self.fd >= 0 else { return }
            do {
                try Self.writeFrame(self.fd, body)
            } catch {
                shutdown(self.fd, SHUT_RDWR)  // the reader reports it
            }
        }
    }

    private func readLoop(_ s: Int32, _ gen: Int) {
        let decoder = JSONDecoder()
        var why = "the daemon closed the connection"
        while true {
            do {
                guard let body = try Self.readFrame(s) else { break }
                let msg = try decoder.decode(Response.self, from: body)
                DispatchQueue.main.async { [weak self] in
                    guard let self, self.lock.withLock({ self.generation == gen }) else { return }
                    self.onMessage?(msg)
                }
            } catch {
                why = "\(error)"
                break
            }
        }
        let current: Bool = lock.withLock {
            if fd == s { fd = -1 }
            return generation == gen
        }
        Darwin.close(s)
        guard current else { return }
        DispatchQueue.main.async { [weak self] in
            guard let self, self.lock.withLock({ self.generation == gen }) else { return }
            self.onClose?(why)
        }
    }

    // MARK: framing

    private static func setReadTimeout(_ s: Int32, seconds: Int) {
        var tv = timeval(tv_sec: seconds, tv_usec: 0)
        setsockopt(s, SOL_SOCKET, SO_RCVTIMEO, &tv, socklen_t(MemoryLayout<timeval>.size))
    }

    private static func writeFrame(_ s: Int32, _ body: Data) throws {
        var frame = Data(capacity: body.count + 4)
        withUnsafeBytes(of: UInt32(body.count).littleEndian) { frame.append(contentsOf: $0) }
        frame.append(body)
        try frame.withUnsafeBytes { (buf: UnsafeRawBufferPointer) in
            var done = 0
            while done < buf.count {
                let n = Darwin.send(s, buf.baseAddress! + done, buf.count - done, 0)
                if n < 0 {
                    if errno == EINTR { continue }
                    throw DaemonError.io(String(cString: strerror(errno)))
                }
                done += n
            }
        }
    }

    /// `nil` on a clean end of stream before a frame starts.
    private static func readFrame(_ s: Int32) throws -> Data? {
        var header = [UInt8](repeating: 0, count: 4)
        guard try readExact(s, &header, allowEOF: true) else { return nil }
        let len = Int(UInt32(header[0]) | UInt32(header[1]) << 8 | UInt32(header[2]) << 16 | UInt32(header[3]) << 24)
        guard len <= maxFrame else { throw DaemonError.io("frame too large") }
        var body = [UInt8](repeating: 0, count: len)
        _ = try readExact(s, &body, allowEOF: false)
        return Data(body)
    }

    private static func readExact(_ s: Int32, _ buf: inout [UInt8], allowEOF: Bool) throws -> Bool {
        var got = 0
        while got < buf.count {
            let n = buf.withUnsafeMutableBytes { recv(s, $0.baseAddress! + got, $0.count - got, 0) }
            if n == 0 {
                if got == 0 && allowEOF { return false }
                throw DaemonError.io("the daemon closed the connection")
            }
            if n < 0 {
                if errno == EINTR { continue }
                if errno == EAGAIN { throw DaemonError.io("the daemon did not answer") }
                throw DaemonError.io(String(cString: strerror(errno)))
            }
            got += n
        }
        return true
    }
}
