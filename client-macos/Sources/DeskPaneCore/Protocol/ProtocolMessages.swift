import Foundation

public enum ProtocolConstants {
    public static let version: UInt16 = 1
    public static let maxFrameBytes: Int = 131_072
    public static let maxClipboardTextBytes: Int = 65_536
    public static let defaultHeartbeatIntervalMs: UInt32 = 2_000
    public static let defaultHeartbeatTimeoutMs: UInt32 = 6_000
    public static let maxOutboundQueueLen: Int = 256
}

public struct Capabilities: Codable, Equatable, Sendable {
    public var keyboard: Bool
    public var mouseAbsolute: Bool
    public var mouseRelative: Bool
    public var clipboardText: Bool

    public init(
        keyboard: Bool = true,
        mouseAbsolute: Bool = true,
        mouseRelative: Bool = false,
        clipboardText: Bool = true
    ) {
        self.keyboard = keyboard
        self.mouseAbsolute = mouseAbsolute
        self.mouseRelative = mouseRelative
        self.clipboardText = clipboardText
    }

    enum CodingKeys: String, CodingKey {
        case keyboard
        case mouseAbsolute = "mouse_absolute"
        case mouseRelative = "mouse_relative"
        case clipboardText = "clipboard_text"
    }
}

public struct DisplayInfo: Codable, Equatable, Sendable, Identifiable {
    public let id: String
    public let name: String
    public let x: Int32
    public let y: Int32
    public let width: UInt32
    public let height: UInt32
    public let dpiScale: Double
    public let isPrimary: Bool

    public init(
        id: String,
        name: String,
        x: Int32,
        y: Int32,
        width: UInt32,
        height: UInt32,
        dpiScale: Double,
        isPrimary: Bool
    ) {
        self.id = id
        self.name = name
        self.x = x
        self.y = y
        self.width = width
        self.height = height
        self.dpiScale = dpiScale
        self.isPrimary = isPrimary
    }

    enum CodingKeys: String, CodingKey {
        case id, name, x, y, width, height
        case dpiScale = "dpi_scale"
        case isPrimary = "is_primary"
    }
}

public enum MouseButton: String, Codable, Equatable, Hashable, Sendable {
    case left, right, middle, x1, x2
}

public enum KeyCode: String, Codable, Equatable, Hashable, Sendable {
    case keyA = "key_a", keyB = "key_b", keyC = "key_c", keyD = "key_d"
    case keyE = "key_e", keyF = "key_f", keyG = "key_g", keyH = "key_h"
    case keyI = "key_i", keyJ = "key_j", keyK = "key_k", keyL = "key_l"
    case keyM = "key_m", keyN = "key_n", keyO = "key_o", keyP = "key_p"
    case keyQ = "key_q", keyR = "key_r", keyS = "key_s", keyT = "key_t"
    case keyU = "key_u", keyV = "key_v", keyW = "key_w", keyX = "key_x"
    case keyY = "key_y", keyZ = "key_z"

    case digit0 = "digit0", digit1 = "digit1", digit2 = "digit2", digit3 = "digit3", digit4 = "digit4"
    case digit5 = "digit5", digit6 = "digit6", digit7 = "digit7", digit8 = "digit8", digit9 = "digit9"

    case f1 = "f1", f2 = "f2", f3 = "f3", f4 = "f4", f5 = "f5", f6 = "f6"
    case f7 = "f7", f8 = "f8", f9 = "f9", f10 = "f10", f11 = "f11", f12 = "f12"

    case escape = "escape", tab = "tab", capsLock = "caps_lock", space = "space"
    case enter = "enter", backspace = "backspace", delete = "delete", insert = "insert"
    case home = "home", end = "end", pageUp = "page_up", pageDown = "page_down"

    case arrowUp = "arrow_up", arrowDown = "arrow_down", arrowLeft = "arrow_left", arrowRight = "arrow_right"

    case minus = "minus", equal = "equal", bracketLeft = "bracket_left", bracketRight = "bracket_right"
    case backslash = "backslash", semicolon = "semicolon", quote = "quote", backquote = "backquote"
    case comma = "comma", period = "period", slash = "slash"

    case shiftLeft = "shift_left", shiftRight = "shift_right"
    case controlLeft = "control_left", controlRight = "control_right"
    case altLeft = "alt_left", altRight = "alt_right"
    case metaLeft = "meta_left", metaRight = "meta_right"
}

public struct PairRequest: Codable, Equatable, Sendable {
    public let clientId: String
    public let clientName: String
    public let pairingCode: String

    public init(clientId: String, clientName: String, pairingCode: String) {
        self.clientId = clientId
        self.clientName = clientName
        self.pairingCode = pairingCode
    }

    enum CodingKeys: String, CodingKey {
        case clientId = "client_id"
        case clientName = "client_name"
        case pairingCode = "pairing_code"
    }
}

public struct PairResponse: Codable, Equatable, Sendable {
    public let approved: Bool
    public let hostId: String
    public let hostName: String
    public let authToken: String?
    public let reason: String?

    public init(approved: Bool, hostId: String, hostName: String, authToken: String?, reason: String?) {
        self.approved = approved
        self.hostId = hostId
        self.hostName = hostName
        self.authToken = authToken
        self.reason = reason
    }

    enum CodingKeys: String, CodingKey {
        case approved
        case hostId = "host_id"
        case hostName = "host_name"
        case authToken = "auth_token"
        case reason
    }

    public func encode(to encoder: Encoder) throws {
        var c = encoder.container(keyedBy: CodingKeys.self)
        try c.encode(approved, forKey: .approved)
        try c.encode(hostId, forKey: .hostId)
        try c.encode(hostName, forKey: .hostName)
        try c.encode(authToken, forKey: .authToken)
        try c.encode(reason, forKey: .reason)
    }
}

public struct Hello: Codable, Equatable, Sendable {
    public let clientId: String
    public let clientName: String
    public let authToken: String
    public let capabilities: Capabilities

    public init(clientId: String, clientName: String, authToken: String, capabilities: Capabilities = Capabilities()) {
        self.clientId = clientId
        self.clientName = clientName
        self.authToken = authToken
        self.capabilities = capabilities
    }

    enum CodingKeys: String, CodingKey {
        case clientId = "client_id"
        case clientName = "client_name"
        case authToken = "auth_token"
        case capabilities
    }
}

public struct Welcome: Codable, Equatable, Sendable {
    public let sessionId: String
    public let hostId: String
    public let hostName: String
    public let capabilities: Capabilities
    public let heartbeatIntervalMs: UInt32
    public let heartbeatTimeoutMs: UInt32
    public let controlEnabled: Bool
    public let clipboardEnabled: Bool
    public let selectedDisplay: DisplayInfo?
    public let displays: [DisplayInfo]

    enum CodingKeys: String, CodingKey {
        case sessionId = "session_id"
        case hostId = "host_id"
        case hostName = "host_name"
        case capabilities
        case heartbeatIntervalMs = "heartbeat_interval_ms"
        case heartbeatTimeoutMs = "heartbeat_timeout_ms"
        case controlEnabled = "control_enabled"
        case clipboardEnabled = "clipboard_enabled"
        case selectedDisplay = "selected_display"
        case displays
    }
}

public struct Ping: Codable, Equatable, Sendable {
    public let seq: UInt64
    public let sentAtMs: UInt64

    public init(seq: UInt64, sentAtMs: UInt64) {
        self.seq = seq
        self.sentAtMs = sentAtMs
    }

    enum CodingKeys: String, CodingKey {
        case seq
        case sentAtMs = "sent_at_ms"
    }
}

public struct Pong: Codable, Equatable, Sendable {
    public let seq: UInt64
    public let sentAtMs: UInt64

    public init(seq: UInt64, sentAtMs: UInt64) {
        self.seq = seq
        self.sentAtMs = sentAtMs
    }

    enum CodingKeys: String, CodingKey {
        case seq
        case sentAtMs = "sent_at_ms"
    }
}

public struct DisplayState: Codable, Equatable, Sendable {
    public let displays: [DisplayInfo]
    public let selectedDisplayId: String?
    public let layoutRevision: UInt64

    enum CodingKeys: String, CodingKey {
        case displays
        case selectedDisplayId = "selected_display_id"
        case layoutRevision = "layout_revision"
    }
}

public struct SelectDisplay: Codable, Equatable, Sendable {
    public let displayId: String

    public init(displayId: String) {
        self.displayId = displayId
    }

    enum CodingKeys: String, CodingKey {
        case displayId = "display_id"
    }
}

public struct ControlState: Codable, Equatable, Sendable {
    public let active: Bool
    public let reason: String

    public init(active: Bool, reason: String) {
        self.active = active
        self.reason = reason
    }
}

public enum InputEvent: Codable, Equatable, Sendable {
    case key(key: KeyCode, pressed: Bool, `repeat`: Bool)
    case mouseMoveAbs(x: Double, y: Double)
    case mouseButton(button: MouseButton, pressed: Bool)
    case mouseWheel(deltaX: Int32, deltaY: Int32)

    enum CodingKeys: String, CodingKey {
        case kind, key, pressed, `repeat`, x, y, button
        case deltaX = "delta_x"
        case deltaY = "delta_y"
    }

    public init(from decoder: Decoder) throws {
        let c = try decoder.container(keyedBy: CodingKeys.self)
        let kind = try c.decode(String.self, forKey: .kind)
        switch kind {
        case "key":
            self = .key(
                key: try c.decode(KeyCode.self, forKey: .key),
                pressed: try c.decode(Bool.self, forKey: .pressed),
                repeat: try c.decode(Bool.self, forKey: .repeat)
            )
        case "mouse_move_abs":
            self = .mouseMoveAbs(
                x: try c.decode(Double.self, forKey: .x),
                y: try c.decode(Double.self, forKey: .y)
            )
        case "mouse_button":
            self = .mouseButton(
                button: try c.decode(MouseButton.self, forKey: .button),
                pressed: try c.decode(Bool.self, forKey: .pressed)
            )
        case "mouse_wheel":
            self = .mouseWheel(
                deltaX: try c.decode(Int32.self, forKey: .deltaX),
                deltaY: try c.decode(Int32.self, forKey: .deltaY)
            )
        default:
            throw DecodingError.dataCorruptedError(
                forKey: .kind,
                in: c,
                debugDescription: "unknown input event kind: \(kind)"
            )
        }
    }

    public func encode(to encoder: Encoder) throws {
        var c = encoder.container(keyedBy: CodingKeys.self)
        switch self {
        case let .key(key, pressed, isRepeat):
            try c.encode("key", forKey: .kind)
            try c.encode(key, forKey: .key)
            try c.encode(pressed, forKey: .pressed)
            try c.encode(isRepeat, forKey: .repeat)
        case let .mouseMoveAbs(x, y):
            try c.encode("mouse_move_abs", forKey: .kind)
            try c.encode(x, forKey: .x)
            try c.encode(y, forKey: .y)
        case let .mouseButton(button, pressed):
            try c.encode("mouse_button", forKey: .kind)
            try c.encode(button, forKey: .button)
            try c.encode(pressed, forKey: .pressed)
        case let .mouseWheel(deltaX, deltaY):
            try c.encode("mouse_wheel", forKey: .kind)
            try c.encode(deltaX, forKey: .deltaX)
            try c.encode(deltaY, forKey: .deltaY)
        }
    }
}

public struct InputEventMessage: Codable, Equatable, Sendable {
    public let seq: UInt64
    public let event: InputEvent

    public init(seq: UInt64, event: InputEvent) {
        self.seq = seq
        self.event = event
    }
}

public struct ReleaseAllInput: Codable, Equatable, Sendable {
    public let reason: String

    public init(reason: String) {
        self.reason = reason
    }
}

public struct ClipboardToggle: Codable, Equatable, Sendable {
    public let enabled: Bool

    public init(enabled: Bool) {
        self.enabled = enabled
    }
}

public struct ClipboardUpdate: Codable, Equatable, Sendable {
    public let updateId: String
    public let sourceDeviceId: String
    public let hostSeq: UInt64?
    public let text: String

    public init(updateId: String, sourceDeviceId: String, hostSeq: UInt64?, text: String) {
        self.updateId = updateId
        self.sourceDeviceId = sourceDeviceId
        self.hostSeq = hostSeq
        self.text = text
    }

    enum CodingKeys: String, CodingKey {
        case updateId = "update_id"
        case sourceDeviceId = "source_device_id"
        case hostSeq = "host_seq"
        case text
    }

    public func encode(to encoder: Encoder) throws {
        var c = encoder.container(keyedBy: CodingKeys.self)
        try c.encode(updateId, forKey: .updateId)
        try c.encode(sourceDeviceId, forKey: .sourceDeviceId)
        try c.encode(hostSeq, forKey: .hostSeq)
        try c.encode(text, forKey: .text)
    }
}

public struct ClipboardAck: Codable, Equatable, Sendable {
    public let updateId: String
    public let hostSeq: UInt64
    public let applied: Bool
    public let reason: String?

    public init(updateId: String, hostSeq: UInt64, applied: Bool, reason: String?) {
        self.updateId = updateId
        self.hostSeq = hostSeq
        self.applied = applied
        self.reason = reason
    }

    enum CodingKeys: String, CodingKey {
        case updateId = "update_id"
        case hostSeq = "host_seq"
        case applied
        case reason
    }

    public func encode(to encoder: Encoder) throws {
        var c = encoder.container(keyedBy: CodingKeys.self)
        try c.encode(updateId, forKey: .updateId)
        try c.encode(hostSeq, forKey: .hostSeq)
        try c.encode(applied, forKey: .applied)
        try c.encode(reason, forKey: .reason)
    }
}

public enum ErrorCode: String, Codable, Equatable, Sendable {
    case unsupportedVersion = "unsupported_version"
    case unauthorized
    case pairingExpired = "pairing_expired"
    case pairingRejected = "pairing_rejected"
    case sessionBusy = "session_busy"
    case invalidMessage = "invalid_message"
    case payloadTooLarge = "payload_too_large"
    case controlDisabled = "control_disabled"
}

public struct ErrorMessage: Codable, Equatable, Sendable {
    public let code: ErrorCode
    public let message: String
    public let fatal: Bool

    public init(code: ErrorCode, message: String, fatal: Bool) {
        self.code = code
        self.message = message
        self.fatal = fatal
    }
}

public enum MessageBody: Equatable, Sendable {
    case pairRequest(PairRequest)
    case pairResponse(PairResponse)
    case hello(Hello)
    case welcome(Welcome)
    case ping(Ping)
    case pong(Pong)
    case displayState(DisplayState)
    case selectDisplay(SelectDisplay)
    case controlState(ControlState)
    case inputEvent(InputEventMessage)
    case releaseAllInput(ReleaseAllInput)
    case clipboardToggle(ClipboardToggle)
    case clipboardUpdate(ClipboardUpdate)
    case clipboardAck(ClipboardAck)
    case error(ErrorMessage)

    public var typeName: String {
        switch self {
        case .pairRequest: return "pair_request"
        case .pairResponse: return "pair_response"
        case .hello: return "hello"
        case .welcome: return "welcome"
        case .ping: return "ping"
        case .pong: return "pong"
        case .displayState: return "display_state"
        case .selectDisplay: return "select_display"
        case .controlState: return "control_state"
        case .inputEvent: return "input_event"
        case .releaseAllInput: return "release_all_input"
        case .clipboardToggle: return "clipboard_toggle"
        case .clipboardUpdate: return "clipboard_update"
        case .clipboardAck: return "clipboard_ack"
        case .error: return "error"
        }
    }
}

public struct WireMessage: Codable, Equatable, Sendable {
    public let version: UInt16
    public let body: MessageBody

    public init(version: UInt16 = ProtocolConstants.version, body: MessageBody) {
        self.version = version
        self.body = body
    }

    public static func v1(_ body: MessageBody) -> WireMessage {
        WireMessage(version: ProtocolConstants.version, body: body)
    }

    enum CodingKeys: String, CodingKey {
        case version, type, payload
    }

    public init(from decoder: Decoder) throws {
        let c = try decoder.container(keyedBy: CodingKeys.self)
        self.version = try c.decode(UInt16.self, forKey: .version)
        let type = try c.decode(String.self, forKey: .type)
        switch type {
        case "pair_request":
            self.body = .pairRequest(try c.decode(PairRequest.self, forKey: .payload))
        case "pair_response":
            self.body = .pairResponse(try c.decode(PairResponse.self, forKey: .payload))
        case "hello":
            self.body = .hello(try c.decode(Hello.self, forKey: .payload))
        case "welcome":
            self.body = .welcome(try c.decode(Welcome.self, forKey: .payload))
        case "ping":
            self.body = .ping(try c.decode(Ping.self, forKey: .payload))
        case "pong":
            self.body = .pong(try c.decode(Pong.self, forKey: .payload))
        case "display_state":
            self.body = .displayState(try c.decode(DisplayState.self, forKey: .payload))
        case "select_display":
            self.body = .selectDisplay(try c.decode(SelectDisplay.self, forKey: .payload))
        case "control_state":
            self.body = .controlState(try c.decode(ControlState.self, forKey: .payload))
        case "input_event":
            self.body = .inputEvent(try c.decode(InputEventMessage.self, forKey: .payload))
        case "release_all_input":
            self.body = .releaseAllInput(try c.decode(ReleaseAllInput.self, forKey: .payload))
        case "clipboard_toggle":
            self.body = .clipboardToggle(try c.decode(ClipboardToggle.self, forKey: .payload))
        case "clipboard_update":
            self.body = .clipboardUpdate(try c.decode(ClipboardUpdate.self, forKey: .payload))
        case "clipboard_ack":
            self.body = .clipboardAck(try c.decode(ClipboardAck.self, forKey: .payload))
        case "error":
            self.body = .error(try c.decode(ErrorMessage.self, forKey: .payload))
        default:
            throw DecodingError.dataCorruptedError(
                forKey: .type,
                in: c,
                debugDescription: "unknown wire message type: \(type)"
            )
        }
    }

    public func encode(to encoder: Encoder) throws {
        var c = encoder.container(keyedBy: CodingKeys.self)
        try c.encode(version, forKey: .version)
        try c.encode(body.typeName, forKey: .type)
        switch body {
        case let .pairRequest(p): try c.encode(p, forKey: .payload)
        case let .pairResponse(p): try c.encode(p, forKey: .payload)
        case let .hello(p): try c.encode(p, forKey: .payload)
        case let .welcome(p): try c.encode(p, forKey: .payload)
        case let .ping(p): try c.encode(p, forKey: .payload)
        case let .pong(p): try c.encode(p, forKey: .payload)
        case let .displayState(p): try c.encode(p, forKey: .payload)
        case let .selectDisplay(p): try c.encode(p, forKey: .payload)
        case let .controlState(p): try c.encode(p, forKey: .payload)
        case let .inputEvent(p): try c.encode(p, forKey: .payload)
        case let .releaseAllInput(p): try c.encode(p, forKey: .payload)
        case let .clipboardToggle(p): try c.encode(p, forKey: .payload)
        case let .clipboardUpdate(p): try c.encode(p, forKey: .payload)
        case let .clipboardAck(p): try c.encode(p, forKey: .payload)
        case let .error(p): try c.encode(p, forKey: .payload)
        }
    }

    public func validate() throws {
        guard version == ProtocolConstants.version else {
            throw FrameCodecError.validation("unsupported protocol version \(version)")
        }
        switch body {
        case let .clipboardUpdate(u):
            let byteCount = u.text.utf8.count
            if byteCount > ProtocolConstants.maxClipboardTextBytes {
                throw FrameCodecError.validation(
                    "clipboard text exceeds \(ProtocolConstants.maxClipboardTextBytes) bytes (got \(byteCount))"
                )
            }
        case let .inputEvent(ev):
            if case let .mouseMoveAbs(x, y) = ev.event {
                guard x.isFinite && y.isFinite else {
                    throw FrameCodecError.validation("non-finite mouse coordinates")
                }
            }
        default:
            break
        }
    }
}
