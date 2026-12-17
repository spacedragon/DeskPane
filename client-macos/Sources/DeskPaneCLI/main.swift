import DeskPaneCore
import Foundation

/// Headless Swift CLI tool for DeskPane end-to-end TLS smoke verification against the Rust Host.
/// Usage:
///   DeskPaneCLI smoke --host 127.0.0.1 --port 39450 --fingerprint <hex> --code <6-digit>
///   DeskPaneCLI list-video-devices
func parseArg(_ flag: String, from args: [String]) -> String? {
    guard let idx = args.firstIndex(of: flag), idx + 1 < args.count else { return nil }
    return args[idx + 1]
}

let args = Array(CommandLine.arguments.dropFirst())
let command = args.first ?? "help"

switch command {
case "list-video-devices":
    let devices = CaptureVideoSource.listDevices(includeTestPattern: true)
    for d in devices {
        print("\(d.id)\t\(d.name)\t4K60_NV12=\(d.supports4K60NV12)\ttest=\(d.isTestPattern)")
    }
    exit(0)

case "smoke":
    guard let host = parseArg("--host", from: args),
          let portStr = parseArg("--port", from: args),
          let port = UInt16(portStr),
          let fp = parseArg("--fingerprint", from: args),
          let code = parseArg("--code", from: args) else {
        fputs("Usage: DeskPaneCLI smoke --host <ip> --port <port> --fingerprint <sha256> --code <code>\n", stderr)
        exit(2)
    }

    let clientId = "swift-smoke-\(UUID().uuidString.prefix(8))"
    let clientName = "Swift-CLI-Smoke"
    let sem = DispatchSemaphore(value: 0)
    var pairResult: Result<PairResponse, Error>?

    HostConnection.pair(
        host: host,
        port: port,
        expectedFingerprint: fp,
        clientId: clientId,
        clientName: clientName,
        pairingCode: code,
        timeoutSeconds: 10
    ) { res in
        pairResult = res
        sem.signal()
    }

    if sem.wait(timeout: .now() + 12) == .timedOut {
        fputs("ERROR: Pairing timed out\n", stderr)
        exit(1)
    }

    let authToken: String
    let hostId: String
    let hostName: String
    switch pairResult {
    case let .success(resp) where resp.approved && resp.authToken != nil:
        authToken = resp.authToken!
        hostId = resp.hostId
        hostName = resp.hostName
        print("PAIR_OK host=\(hostName) (\(hostId))")
    case let .success(resp):
        fputs("ERROR: Pairing rejected: \(resp.reason ?? "unknown")\n", stderr)
        exit(1)
    case let .failure(err):
        fputs("ERROR: Pairing failed: \(err.localizedDescription)\n", stderr)
        exit(1)
    case nil:
        fputs("ERROR: Missing pair response\n", stderr)
        exit(1)
    }

    let conn = HostConnection()
    let sessionSem = DispatchSemaphore(value: 0)
    var gotWelcome = false
    var gotPong = false
    var gotClipAck = false
    var fatalErrorMsg: String?

    conn.onStateChange = { st in
        if case let .failed(reason) = st {
            fatalErrorMsg = reason
            sessionSem.signal()
        }
    }

    conn.onMessage = { msg in
        switch msg.body {
        case let .welcome(w):
            gotWelcome = true
            print("WELCOME_OK session=\(w.sessionId) displays=\(w.displays.count)")
            conn.send(WireMessage.v1(.ping(Ping(seq: 1, sentAtMs: 1000))))
            conn.send(WireMessage.v1(.inputEvent(InputEventMessage(seq: 1, event: .mouseMoveAbs(x: 0.5, y: 0.5)))))
            conn.send(WireMessage.v1(.inputEvent(InputEventMessage(seq: 2, event: .key(key: .keyA, pressed: true, repeat: false)))))
            conn.send(WireMessage.v1(.releaseAllInput(ReleaseAllInput(reason: "window_blur"))))
            conn.send(WireMessage.v1(.clipboardToggle(ClipboardToggle(enabled: true))))
            conn.send(WireMessage.v1(.clipboardUpdate(ClipboardUpdate(
                updateId: "smoke-clip-1",
                sourceDeviceId: clientId,
                hostSeq: nil,
                text: "Hello from Swift CLI\n你好 DeskPane 🚀"
            ))))
        case let .pong(p):
            gotPong = true
            print("PONG_OK seq=\(p.seq)")
        case let .clipboardAck(ack):
            gotClipAck = ack.applied && ack.updateId == "smoke-clip-1" && ack.hostSeq == 1
            print("CLIPBOARD_ACK_OK update=\(ack.updateId) seq=\(ack.hostSeq) applied=\(ack.applied)")
            if gotWelcome && gotPong && gotClipAck {
                sessionSem.signal()
            }
        default:
            break
        }
    }

    let record = PairedHostRecord(
        hostId: hostId,
        hostName: hostName,
        address: host,
        port: port,
        certFingerprint: fp,
        authToken: authToken,
        clipboardEnabled: true
    )
    conn.connect(record: record, clientId: clientId, clientName: clientName)

    if sessionSem.wait(timeout: .now() + 10) == .timedOut {
        fputs("ERROR: Control session verification timed out (welcome=\(gotWelcome), pong=\(gotPong), clipAck=\(gotClipAck))\n", stderr)
        conn.disconnect()
        exit(1)
    }

    conn.disconnect()
    if let err = fatalErrorMsg {
        fputs("ERROR: Session failed: \(err)\n", stderr)
        exit(1)
    }
    guard gotWelcome && gotPong && gotClipAck else {
        fputs("ERROR: Incomplete smoke results\n", stderr)
        exit(1)
    }
    print("SMOKE_ALL_PASSED")
    exit(0)

default:
    print("DeskPaneCLI commands:\n  list-video-devices\n  smoke --host <ip> --port <port> --fingerprint <sha256> --code <code>")
    exit(0)
}
