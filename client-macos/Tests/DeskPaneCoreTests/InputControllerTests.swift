import DeskPaneCore
import Testing

@Suite("Input Session Controller")
struct InputControllerTests {
    @Test("Forwarding requires focus, control toggle, Host readiness, and active video signal")
    func forwardingRequiresFocusControlHostAndVideoSignal() {
        let controller = InputSessionController()
        var sent: [WireMessage] = []
        controller.onEmitMessage = { sent.append($0) }

        controller.handleKey(key: .keyA, pressed: true)
        #expect(sent.isEmpty)

        controller.setWindowFocused(true)
        controller.setHostState(connected: true, hostControlEnabled: true)
        controller.setUserControlEnabled(true)
        sent.removeAll()

        controller.handleKey(key: .keyA, pressed: true)
        #expect(sent.isEmpty)

        controller.setVideoSignalActive(true)
        sent.removeAll()
        controller.handleKey(key: .keyA, pressed: true)
        #expect(sent.count == 1)

        sent.removeAll()
        controller.setVideoSignalActive(false)
        #expect(sent.contains { msg in
            if case let .releaseAllInput(r) = msg.body { return r.reason == "signal_lost" }
            return false
        })
    }

    @Test("Command+C/V maps to Windows Control shortcuts and invokes beforePaste barrier")
    func commandCAndCommandVMapToWindowsControlAndInvokeBeforePaste() {
        let controller = InputSessionController()
        var sent: [WireMessage] = []
        var beforePasteCalled = 0
        controller.onEmitMessage = { sent.append($0) }
        controller.onBeforePaste = { proceed in
            beforePasteCalled += 1
            proceed()
        }

        controller.setWindowFocused(true)
        controller.setHostState(connected: true, hostControlEnabled: true)
        controller.setVideoSignalActive(true)
        controller.setUserControlEnabled(true)
        sent.removeAll()

        controller.handleKey(key: .metaLeft, pressed: true)
        controller.handleKey(key: .keyC, pressed: true)
        controller.handleKey(key: .keyC, pressed: false)
        controller.handleKey(key: .metaLeft, pressed: false)

        let keys: [(KeyCode, Bool)] = sent.compactMap { msg in
            if case let .inputEvent(ev) = msg.body,
               case let .key(k, p, _) = ev.event {
                return (k, p)
            }
            return nil
        }
        #expect(keys.count == 4)
        #expect(keys[0].0 == .controlLeft && keys[0].1 == true)
        #expect(keys[1].0 == .keyC && keys[1].1 == true)
        #expect(keys[2].0 == .keyC && keys[2].1 == false)
        #expect(keys[3].0 == .controlLeft && keys[3].1 == false)

        controller.handleKey(key: .metaLeft, pressed: true)
        controller.handleKey(key: .keyV, pressed: true)
        #expect(beforePasteCalled == 1)

        sent.removeAll()
        controller.setWindowFocused(false)
        #expect(sent.contains { msg in
            if case let .releaseAllInput(r) = msg.body { return r.reason == "window_blur" }
            return false
        })
    }
}
