import Foundation

public enum MessagePriority: Int, Comparable, Sendable {
    case control = 0
    case input = 1
    case clipboard = 2

    public static func < (lhs: MessagePriority, rhs: MessagePriority) -> Bool {
        lhs.rawValue < rhs.rawValue
    }

    public static func forMessage(_ msg: WireMessage) -> MessagePriority {
        switch msg.body {
        case .pairRequest, .pairResponse, .hello, .welcome, .ping, .pong,
             .displayState, .selectDisplay, .controlState, .releaseAllInput, .error:
            return .control
        case .inputEvent:
            return .input
        case .clipboardToggle, .clipboardUpdate, .clipboardAck:
            return .clipboard
        }
    }
}

/// Bounded outbound queue that prioritizes control & input over clipboard and coalesces consecutive
/// absolute mouse moves.
public struct PrioritizedOutboundQueue: Sendable {
    private let maxTotal: Int
    private var control: [WireMessage] = []
    private var input: [WireMessage] = []
    private var clipboard: [WireMessage] = []
    public private(set) var droppedCount: UInt64 = 0

    public init(maxTotal: Int = ProtocolConstants.maxOutboundQueueLen) {
        self.maxTotal = max(4, maxTotal)
    }

    public var count: Int {
        control.count + input.count + clipboard.count
    }

    public var isEmpty: Bool {
        count == 0
    }

    @discardableResult
    public mutating func push(_ msg: WireMessage) -> Bool {
        let priority = MessagePriority.forMessage(msg)

        // ReleaseAllInput invalidates any unsent queued input events so a stale KeyDown
        // can never be transmitted after ReleaseAllInput.
        if case .releaseAllInput = msg.body {
            droppedCount &+= UInt64(input.count)
            input.removeAll()
        }

        if priority == .input,
           case let .inputEvent(newEv) = msg.body,
           case .mouseMoveAbs = newEv.event,
           let last = input.last,
           case let .inputEvent(lastEv) = last.body,
           case .mouseMoveAbs = lastEv.event {
            input[input.count - 1] = msg
            return true
        }

        if count >= maxTotal {
            switch priority {
            case .control:
                if !clipboard.isEmpty {
                    clipboard.removeFirst()
                    droppedCount += 1
                } else if !input.isEmpty {
                    input.removeFirst()
                    droppedCount += 1
                } else {
                    droppedCount += 1
                    return false
                }
            case .input:
                if !clipboard.isEmpty {
                    clipboard.removeFirst()
                    droppedCount += 1
                } else {
                    droppedCount += 1
                    return false
                }
            case .clipboard:
                if !clipboard.isEmpty {
                    clipboard.removeFirst()
                    droppedCount += 1
                } else {
                    droppedCount += 1
                    return false
                }
            }
        }

        switch priority {
        case .control: control.append(msg)
        case .input: input.append(msg)
        case .clipboard: clipboard.append(msg)
        }
        return true
    }

    public mutating func pop() -> WireMessage? {
        if !control.isEmpty { return control.removeFirst() }
        if !input.isEmpty { return input.removeFirst() }
        if !clipboard.isEmpty { return clipboard.removeFirst() }
        return nil
    }
}
