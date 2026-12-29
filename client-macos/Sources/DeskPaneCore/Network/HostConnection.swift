import Foundation
import Network
import Security

public enum HostConnectionState: Equatable, Sendable {
    case disconnected
    case connecting(address: String)
    case pairing(address: String)
    case connected(Welcome)
    case failed(String)

    public var isConnected: Bool {
        if case .connected = self { return true }
        return false
    }

    public var statusDescription: String {
        switch self {
        case .disconnected:
            return "Host Disconnected"
        case let .connecting(addr):
            return "Connecting to \(addr)..."
        case let .pairing(addr):
            return "Pairing with \(addr)..."
        case let .connected(w):
            return "Connected: \(w.hostName)"
        case let .failed(reason):
            return "Host Error: \(reason)"
        }
    }
}

/// Manages TCP + TLS 1.3 connections from macOS Client to Windows Host using Network.framework
/// with strict SHA-256 leaf certificate fingerprint pinning, length-prefixed framing, prioritized
/// outbound sending, and heartbeat keepalive.
public final class HostConnection {
    public var onStateChange: ((HostConnectionState) -> Void)?
    public var onMessage: ((WireMessage) -> Void)?

    public private(set) var state: HostConnectionState = .disconnected {
        didSet {
            if state != oldValue {
                onStateChange?(state)
            }
        }
    }

    private let queue = DispatchQueue(label: "com.deskpane.network.host", qos: .userInteractive)
    private var connection: NWConnection?
    private var streamBuffer = FrameStreamBuffer()
    private var outboundQueue = PrioritizedOutboundQueue()
    private var isSending = false
    private var heartbeatTimer: DispatchSourceTimer?
    private var pingSeq: UInt64 = 0
    private var lastPongUptimeNs: UInt64 = 0
    private var heartbeatTimeoutNs: UInt64 = 6_000_000_000

    public init() {}

    deinit {
        let timer = heartbeatTimer
        let conn = connection
        queue.async {
            timer?.cancel()
            if let conn {
                conn.stateUpdateHandler = nil
                conn.cancel()
            }
        }
    }

    /// Performs one-time pairing against a Host over TLS verified by `expectedFingerprint`.
    public static func pair(
        host: String,
        port: UInt16,
        expectedFingerprint: String,
        clientId: String,
        clientName: String,
        pairingCode: String,
        timeoutSeconds: TimeInterval = 30,
        completion: @escaping (Result<PairResponse, Error>) -> Void
    ) {
        let conn = HostConnection()
        var settled = false
        let finish: (Result<PairResponse, Error>) -> Void = { result in
            guard !settled else { return }
            settled = true
            conn.disconnect()
            completion(result)
        }

        let workItem = DispatchWorkItem {
            finish(.failure(NSError(
                domain: "DeskPane",
                code: -1,
                userInfo: [NSLocalizedDescriptionKey: "Pairing timed out"]
            )))
        }
        conn.queue.asyncAfter(deadline: .now() + timeoutSeconds, execute: workItem)

        conn.onMessage = { msg in
            switch msg.body {
            case let .pairResponse(resp):
                workItem.cancel()
                finish(.success(resp))
            case let .error(err):
                workItem.cancel()
                finish(.failure(NSError(
                    domain: "DeskPane",
                    code: -2,
                    userInfo: [NSLocalizedDescriptionKey: err.message]
                )))
            default:
                break
            }
        }

        conn.onStateChange = { st in
            if case let .failed(reason) = st {
                workItem.cancel()
                finish(.failure(NSError(
                    domain: "DeskPane",
                    code: -3,
                    userInfo: [NSLocalizedDescriptionKey: reason]
                )))
            }
        }

        conn.openTLSConnection(
            host: host,
            port: port,
            expectedFingerprint: expectedFingerprint,
            initialMessage: WireMessage.v1(.pairRequest(PairRequest(
                clientId: clientId,
                clientName: clientName,
                pairingCode: pairingCode
            ))),
            isPairing: true
        )
    }

    public func connect(
        record: PairedHostRecord,
        clientId: String,
        clientName: String,
        capabilities: Capabilities = Capabilities()
    ) {
        openTLSConnection(
            host: record.address,
            port: record.port,
            expectedFingerprint: record.certFingerprint,
            initialMessage: WireMessage.v1(.hello(Hello(
                clientId: record.clientId ?? clientId,
                clientName: clientName,
                authToken: record.authToken,
                capabilities: capabilities
            ))),
            isPairing: false
        )
    }

    public func send(_ message: WireMessage) {
        queue.async { [weak self] in
            guard let self else { return }
            self.outboundQueue.push(message)
            self.drainOutboundLocked()
        }
    }

    public func disconnect() {
        queue.async { [weak self] in
            self?.teardownLocked(newState: .disconnected)
        }
    }

    private func openTLSConnection(
        host: String,
        port: UInt16,
        expectedFingerprint: String,
        initialMessage: WireMessage,
        isPairing: Bool
    ) {
        queue.async { [weak self] in
            guard let self else { return }
            self.teardownLocked(newState: isPairing ? .pairing(address: "\(host):\(port)") : .connecting(address: "\(host):\(port)"))

            guard let nwPort = NWEndpoint.Port(rawValue: port) else {
                self.state = .failed("Invalid port \(port)")
                return
            }

            let tlsOptions = NWProtocolTLS.Options()
            let secOpts = tlsOptions.securityProtocolOptions
            sec_protocol_options_set_min_tls_protocol_version(secOpts, .TLSv12)
            let normalizedExpected = TLSFingerprint.normalize(expectedFingerprint)

            sec_protocol_options_set_verify_block(
                secOpts,
                { _, secTrust, complete in
                    let trust = sec_trust_copy_ref(secTrust).takeRetainedValue()
                    guard let actual = TLSFingerprint.extractLeafFingerprint(from: trust) else {
                        complete(false)
                        return
                    }
                    let ok = TLSFingerprint.constantTimeEquals(actual, normalizedExpected)
                    complete(ok)
                },
                self.queue
            )

            let tcpOptions = NWProtocolTCP.Options()
            tcpOptions.noDelay = true
            let params = NWParameters(tls: tlsOptions, tcp: tcpOptions)

            let nwConn = NWConnection(host: NWEndpoint.Host(host), port: nwPort, using: params)
            self.connection = nwConn
            self.streamBuffer = FrameStreamBuffer()
            self.outboundQueue = PrioritizedOutboundQueue()
            self.isSending = false

            nwConn.stateUpdateHandler = { [weak self] newState in
                guard let self else { return }
                switch newState {
                case .ready:
                    self.lastPongUptimeNs = DispatchTime.now().uptimeNanoseconds
                    self.outboundQueue.push(initialMessage)
                    self.drainOutboundLocked()
                    self.receiveLoopLocked(conn: nwConn)
                case let .failed(err):
                    self.teardownLocked(newState: .failed(err.localizedDescription))
                case let .waiting(err):
                    self.teardownLocked(newState: .failed("Connection waiting: \(err.localizedDescription)"))
                case .cancelled:
                    break
                default:
                    break
                }
            }

            nwConn.start(queue: self.queue)
        }
    }

    private func receiveLoopLocked(conn: NWConnection) {
        conn.receive(minimumIncompleteLength: 1, maximumLength: 65_536) { [weak self] data, _, isComplete, error in
            guard let self else { return }
            if let error {
                self.teardownLocked(newState: .failed(error.localizedDescription))
                return
            }
            if let data, !data.isEmpty {
                self.streamBuffer.append(data)
                do {
                    let messages = try self.streamBuffer.drainMessages()
                    for msg in messages {
                        self.handleIncomingLocked(msg)
                    }
                } catch {
                    self.teardownLocked(newState: .failed("Protocol error: \(error.localizedDescription)"))
                    return
                }
            }
            if isComplete {
                self.teardownLocked(newState: .disconnected)
                return
            }
            if self.connection === conn {
                self.receiveLoopLocked(conn: conn)
            }
        }
    }

    private func handleIncomingLocked(_ msg: WireMessage) {
        lastPongUptimeNs = DispatchTime.now().uptimeNanoseconds

        switch msg.body {
        case let .welcome(welcome):
            state = .connected(welcome)
            heartbeatTimeoutNs = UInt64(welcome.heartbeatTimeoutMs) * 1_000_000
            startHeartbeatLocked(intervalMs: welcome.heartbeatIntervalMs)
        case let .ping(ping):
            outboundQueue.push(WireMessage.v1(.pong(Pong(seq: ping.seq, sentAtMs: ping.sentAtMs))))
            drainOutboundLocked()
        case .pong:
            break
        case let .error(err) where err.fatal:
            onMessage?(msg)
            teardownLocked(newState: .failed("\(err.code.rawValue): \(err.message)"))
            return
        default:
            break
        }

        onMessage?(msg)
    }

    private func startHeartbeatLocked(intervalMs: UInt32) {
        heartbeatTimer?.cancel()
        let timer = DispatchSource.makeTimerSource(queue: queue)
        let interval = DispatchTimeInterval.milliseconds(max(500, Int(intervalMs)))
        timer.schedule(deadline: .now() + interval, repeating: interval)
        timer.setEventHandler { [weak self] in
            guard let self else { return }
            let nowNs = DispatchTime.now().uptimeNanoseconds
            if self.lastPongUptimeNs > 0 && nowNs &- self.lastPongUptimeNs > self.heartbeatTimeoutNs {
                self.teardownLocked(newState: .failed("Heartbeat timeout"))
                return
            }
            self.pingSeq &+= 1
            let ms = UInt64(Date().timeIntervalSince1970 * 1000.0)
            self.outboundQueue.push(WireMessage.v1(.ping(Ping(seq: self.pingSeq, sentAtMs: ms))))
            self.drainOutboundLocked()
        }
        timer.resume()
        heartbeatTimer = timer
    }

    private func drainOutboundLocked() {
        guard !isSending, let conn = connection else { return }
        guard let next = outboundQueue.pop() else { return }

        do {
            let frame = try FrameCodec.encode(next)
            isSending = true
            conn.send(content: frame, completion: .contentProcessed { [weak self] error in
                guard let self else { return }
                self.isSending = false
                if let error {
                    self.teardownLocked(newState: .failed("Send failed: \(error.localizedDescription)"))
                    return
                }
                self.drainOutboundLocked()
            })
        } catch {
            isSending = false
            drainOutboundLocked()
        }
    }

    private func teardownLocked(newState: HostConnectionState) {
        heartbeatTimer?.cancel()
        heartbeatTimer = nil
        if let conn = connection {
            conn.stateUpdateHandler = nil
            conn.cancel()
        }
        connection = nil
        isSending = false
        streamBuffer = FrameStreamBuffer()
        state = newState
    }
}
