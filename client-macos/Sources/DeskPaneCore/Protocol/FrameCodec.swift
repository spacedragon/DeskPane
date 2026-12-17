import Foundation

public enum FrameCodecError: Error, LocalizedError, Equatable {
    case emptyFrame
    case incompleteFrame
    case payloadTooLarge(size: Int, max: Int)
    case validation(String)
    case decoding(String)

    public var errorDescription: String? {
        switch self {
        case .emptyFrame: return "Empty frame payload"
        case .incompleteFrame: return "Incomplete frame"
        case let .payloadTooLarge(size, max): return "Frame payload \(size) exceeds limit \(max)"
        case let .validation(msg): return "Validation error: \(msg)"
        case let .decoding(msg): return "Decoding error: \(msg)"
        }
    }
}

public enum FrameCodec {
    public static func encode(_ message: WireMessage) throws -> Data {
        try message.validate()
        let payload = try JSONEncoder().encode(message)
        guard !payload.isEmpty else {
            throw FrameCodecError.emptyFrame
        }
        guard payload.count <= ProtocolConstants.maxFrameBytes else {
            throw FrameCodecError.payloadTooLarge(
                size: payload.count,
                max: ProtocolConstants.maxFrameBytes
            )
        }
        var lenBE = UInt32(payload.count).bigEndian
        var frame = Data(capacity: 4 + payload.count)
        withUnsafeBytes(of: &lenBE) { frame.append(contentsOf: $0) }
        frame.append(payload)
        return frame
    }

    public static func decode(_ frame: Data) throws -> WireMessage {
        guard frame.count >= 4 else {
            throw FrameCodecError.incompleteFrame
        }
        let len = frame.prefix(4).reduce(UInt32(0)) { ($0 << 8) | UInt32($1) }
        let payloadLen = Int(len)
        guard payloadLen > 0 else {
            throw FrameCodecError.emptyFrame
        }
        guard payloadLen <= ProtocolConstants.maxFrameBytes else {
            throw FrameCodecError.payloadTooLarge(
                size: payloadLen,
                max: ProtocolConstants.maxFrameBytes
            )
        }
        guard frame.count >= 4 + payloadLen else {
            throw FrameCodecError.incompleteFrame
        }
        let payload = frame.subdata(in: 4..<(4 + payloadLen))
        let msg: WireMessage
        do {
            msg = try JSONDecoder().decode(WireMessage.self, from: payload)
        } catch {
            throw FrameCodecError.decoding(error.localizedDescription)
        }
        try msg.validate()
        return msg
    }
}

/// Incremental stream accumulator that extracts length-prefixed `WireMessage` frames from TCP/TLS chunks.
public struct FrameStreamBuffer {
    private var buffer = Data()

    public init() {}

    public mutating func append(_ chunk: Data) {
        buffer.append(chunk)
    }

    public mutating func drainMessages() throws -> [WireMessage] {
        var result: [WireMessage] = []
        while buffer.count >= 4 {
            let len = buffer.prefix(4).reduce(UInt32(0)) { ($0 << 8) | UInt32($1) }
            let payloadLen = Int(len)
            guard payloadLen > 0 else {
                throw FrameCodecError.emptyFrame
            }
            guard payloadLen <= ProtocolConstants.maxFrameBytes else {
                throw FrameCodecError.payloadTooLarge(
                    size: payloadLen,
                    max: ProtocolConstants.maxFrameBytes
                )
            }
            guard buffer.count >= 4 + payloadLen else {
                break
            }
            let frameData = buffer.prefix(4 + payloadLen)
            let msg = try FrameCodec.decode(Data(frameData))
            buffer.removeFirst(4 + payloadLen)
            result.append(msg)
        }
        return result
    }
}
