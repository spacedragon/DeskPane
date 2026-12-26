import AppKit
import Foundation

public protocol PasteboardAdapter: AnyObject {
    var changeCount: Int { get }
    func readString() -> String?
    func writeString(_ text: String)
}

public final class SystemPasteboardAdapter: PasteboardAdapter {
    private let pasteboard: NSPasteboard

    public init(pasteboard: NSPasteboard = .general) {
        self.pasteboard = pasteboard
    }

    public var changeCount: Int {
        pasteboard.changeCount
    }

    public func readString() -> String? {
        pasteboard.string(forType: .string)
    }

    public func writeString(_ text: String) {
        pasteboard.clearContents()
        pasteboard.setString(text, forType: .string)
    }
}

/// Manages bidirectional plain-text clipboard sync on macOS.
///
/// Behavior aligned with DeskPane v1 design:
/// - Opt-in per paired Host; only syncs changes created during an active connected session.
/// - Detects local updates via `NSPasteboard.changeCount`.
/// - Suppresses echo caused by writing remote Host text into macOS pasteboard.
/// - Applies only strictly newer Host-confirmed sequence numbers (`host_seq`).
/// - Enforces 64 KiB UTF-8 limit while preserving Unicode, newlines, and empty text.
/// - Supports sync-before-paste barrier so pressing `⌘V` waits for pending clipboard ack (up to
///   a bounded timeout) before injecting paste into Windows.
public final class ClipboardSyncManager {
    public var onSendMessage: ((WireMessage) -> Void)?
    public var onPasteFailed: (() -> Void)?

    public let localDeviceId: String
    public private(set) var enabled: Bool = false
    public private(set) var connected: Bool = false
    public private(set) var lastConfirmedHostSeq: UInt64 = 0

    private let adapter: PasteboardAdapter
    private var lastObservedChangeCount: Int
    private var suppressedChangeCount: Int?
    private var pendingAckUpdateId: String?
    private var pasteFailed = false
    private var pendingPasteCallbacks: [() -> Void] = []
    private var pollTimer: Timer?

    public init(localDeviceId: String, adapter: PasteboardAdapter = SystemPasteboardAdapter()) {
        self.localDeviceId = localDeviceId
        self.adapter = adapter
        self.lastObservedChangeCount = adapter.changeCount
    }

    deinit {
        stopPolling()
    }

    public func startPolling(interval: TimeInterval = 0.2) {
        stopPolling()
        lastObservedChangeCount = adapter.changeCount
        pollTimer = Timer.scheduledTimer(withTimeInterval: interval, repeats: true) { [weak self] _ in
            self?.pollLocalPasteboard()
        }
    }

    public func stopPolling() {
        pollTimer?.invalidate()
        pollTimer = nil
    }

    public func setSessionConnected(_ isConnected: Bool, initialClipboardEnabled: Bool) {
        connected = isConnected
        enabled = initialClipboardEnabled
        // Never dump pre-existing clipboard contents on connect: snapshot current changeCount.
        lastObservedChangeCount = adapter.changeCount
        suppressedChangeCount = nil
        pendingAckUpdateId = nil
        pasteFailed = false
        pendingPasteCallbacks.removeAll()
        if !isConnected {
            lastConfirmedHostSeq = 0
        }
    }

    /// Starts with the choice saved here and tells a Host that has another one.
    @discardableResult
    public func beginSession(saved: Bool?, host: Bool) -> Bool {
        let desired = saved ?? host
        setSessionConnected(true, initialClipboardEnabled: desired)
        if desired != host {
            setEnabled(desired, notifyHost: true)
        }
        return desired
    }

    public func setEnabled(_ isEnabled: Bool, notifyHost: Bool = true) {
        enabled = isEnabled
        lastObservedChangeCount = adapter.changeCount
        if notifyHost && connected {
            onSendMessage?(WireMessage.v1(.clipboardToggle(ClipboardToggle(enabled: isEnabled))))
        }
        if !isEnabled {
            pendingAckUpdateId = nil
            pasteFailed = false
            pendingPasteCallbacks.removeAll()
        }
    }

    /// Checks `NSPasteboard.changeCount` and emits `ClipboardUpdate` if new local text appeared.
    @discardableResult
    public func pollLocalPasteboard() -> ClipboardUpdate? {
        let currentCount = adapter.changeCount
        guard currentCount != lastObservedChangeCount else {
            return nil
        }
        lastObservedChangeCount = currentCount

        if let suppressed = suppressedChangeCount, suppressed == currentCount {
            suppressedChangeCount = nil
            return nil
        }

        guard connected && enabled else {
            return nil
        }

        guard let text = adapter.readString() else {
            return nil
        }

        guard text.utf8.count <= ProtocolConstants.maxClipboardTextBytes else {
            return nil
        }

        let update = ClipboardUpdate(
            updateId: UUID().uuidString,
            sourceDeviceId: localDeviceId,
            hostSeq: nil,
            text: text
        )
        pendingPasteCallbacks.removeAll()
        pasteFailed = false
        pendingAckUpdateId = update.updateId
        onSendMessage?(WireMessage.v1(.clipboardUpdate(update)))
        return update
    }

    /// Handles an authoritative clipboard broadcast from Host.
    @discardableResult
    public func handleRemoteUpdate(_ update: ClipboardUpdate) -> ClipboardAck {
        let seq = update.hostSeq ?? 0
        guard enabled else {
            return ClipboardAck(updateId: update.updateId, hostSeq: seq, applied: false, reason: "clipboard_sync_disabled")
        }
        guard update.text.utf8.count <= ProtocolConstants.maxClipboardTextBytes else {
            return ClipboardAck(updateId: update.updateId, hostSeq: seq, applied: false, reason: "payload_too_large")
        }
        if update.sourceDeviceId == localDeviceId {
            return ClipboardAck(updateId: update.updateId, hostSeq: seq, applied: false, reason: "echo_ignored")
        }
        if seq > 0 && seq <= lastConfirmedHostSeq {
            return ClipboardAck(updateId: update.updateId, hostSeq: lastConfirmedHostSeq, applied: false, reason: "stale_sequence")
        }

        if seq > 0 {
            lastConfirmedHostSeq = seq
        }
        pasteFailed = false
        adapter.writeString(update.text)
        let newCount = adapter.changeCount
        suppressedChangeCount = newCount
        lastObservedChangeCount = newCount

        let ack = ClipboardAck(updateId: update.updateId, hostSeq: lastConfirmedHostSeq, applied: true, reason: nil)
        if connected {
            onSendMessage?(WireMessage.v1(.clipboardAck(ack)))
        }
        return ack
    }

    /// Handles Host's confirmation of a client-originated clipboard update.
    public func handleHostAck(_ ack: ClipboardAck) {
        if ack.hostSeq > lastConfirmedHostSeq {
            lastConfirmedHostSeq = ack.hostSeq
        }
        if pendingAckUpdateId == ack.updateId {
            pendingAckUpdateId = nil
            if ack.applied {
                pasteFailed = false
                flushPendingPasteCallbacks()
            } else {
                refusePaste()
            }
        }
    }

    /// Ensures any newly copied Mac text is pushed and acknowledged by Host before emitting Paste (`⌘V`).
    public func syncBeforePaste(timeout: TimeInterval = 0.25, completion: @escaping () -> Void) {
        _ = pollLocalPasteboard()
        if pasteFailed {
            onPasteFailed?()
            return
        }
        guard connected && enabled, let waitingFor = pendingAckUpdateId else {
            completion()
            return
        }

        pendingPasteCallbacks.append(completion)
        DispatchQueue.main.asyncAfter(deadline: .now() + timeout) { [weak self] in
            guard let self, self.pendingAckUpdateId == waitingFor else { return }
            // A late success can allow a new shortcut, never the expired one.
            self.refusePaste()
        }
    }

    private func refusePaste() {
        pasteFailed = true
        guard !pendingPasteCallbacks.isEmpty else { return }
        pendingPasteCallbacks.removeAll()
        onPasteFailed?()
    }

    private func flushPendingPasteCallbacks() {
        let callbacks = pendingPasteCallbacks
        pendingPasteCallbacks.removeAll()
        for cb in callbacks {
            cb()
        }
    }
}
