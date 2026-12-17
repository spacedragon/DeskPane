import DeskPaneCore
import Foundation
import Testing

@Suite("Cursor Presentation Architecture")
struct CursorPresentationTests {
    @Test("Default state starts in Plan 1 (.remoteOnly) with safe .systemDefault appearance")
    func defaultStateIsSafeSystemDefault() {
        let state = CursorPresentationState()
        #expect(state.mode == .remoteOnly)
        #expect(state.hideLocalCursorEnabled == true)
        #expect(state.isSessionEligibleForVideoRectCursor == false)
        #expect(state.videoRectAppearance == .systemDefault)
        #expect(state.appearance == .systemDefault)
    }

    @Test("Plan 1 (.remoteOnly) hides local cursor only when connected, control enabled, window key, and pointer inside video rect")
    func remoteOnlyRequiresAllFourGates() {
        let active = CursorPresentationState(
            mode: .remoteOnly,
            isConnected: true,
            controlEnabled: true,
            isWindowKey: true,
            isPointerInVideoRect: true
        )
        #expect(active.videoRectAppearance == .hidden)
        #expect(active.appearance == .hidden)

        // Disconnected -> must restore system cursor
        var disconnected = active
        disconnected.isConnected = false
        #expect(disconnected.videoRectAppearance == .systemDefault)
        #expect(disconnected.appearance == .systemDefault)

        // Control off -> must restore system cursor
        var controlOff = active
        controlOff.controlEnabled = false
        #expect(controlOff.videoRectAppearance == .systemDefault)
        #expect(controlOff.appearance == .systemDefault)

        // Window loses key / switches app -> must restore system cursor
        var resignedKey = active
        resignedKey.isWindowKey = false
        #expect(resignedKey.videoRectAppearance == .systemDefault)
        #expect(resignedKey.appearance == .systemDefault)

        // Pointer leaves effective video rect (letterbox, toolbar, outside window) -> immediate system cursor,
        // while videoRectAppearance remains .hidden so AppKit re-applies on re-entry.
        var outsideVideo = active
        outsideVideo.isPointerInVideoRect = false
        #expect(outsideVideo.appearance == .systemDefault)
        #expect(outsideVideo.videoRectAppearance == .hidden)
    }

    @Test("Disabling hideLocalCursorEnabled overrides hiding without altering CursorMode")
    func hideLocalCursorDebugToggle() {
        var state = CursorPresentationState(
            mode: .remoteOnly,
            isConnected: true,
            controlEnabled: true,
            isWindowKey: true,
            isPointerInVideoRect: true,
            hideLocalCursorEnabled: true
        )
        #expect(state.appearance == .hidden)

        state.hideLocalCursorEnabled = false
        #expect(state.mode == .remoteOnly)
        #expect(state.videoRectAppearance == .systemDefault)
        #expect(state.appearance == .systemDefault)

        state.hideLocalCursorEnabled = true
        #expect(state.videoRectAppearance == .hidden)
        #expect(state.appearance == .hidden)
    }

    @Test("Plan 2 (.localSynced) safely falls back to .systemDefault without shape, renders .custom when synced, and honors invisible remote shapes")
    func localSyncedReservedPaths() {
        var state = CursorPresentationState(
            mode: .localSynced,
            isConnected: true,
            controlEnabled: true,
            isWindowKey: true,
            isPointerInVideoRect: true,
            remoteCursorShape: nil
        )
        // Safe fallback before Host sends a cursor shape
        #expect(state.videoRectAppearance == .systemDefault)
        #expect(state.appearance == .systemDefault)

        // Semantic system shape
        let iBeam = RemoteCursorShape(shapeId: 1, payload: .system(.iBeam), isVisible: true)
        state.remoteCursorShape = iBeam
        #expect(state.videoRectAppearance == .custom(iBeam))
        #expect(state.appearance == .custom(iBeam))

        // Boundary safety still enforced under .localSynced
        var outside = state
        outside.isPointerInVideoRect = false
        #expect(outside.appearance == .systemDefault)
        #expect(outside.videoRectAppearance == .custom(iBeam))

        var unfocused = state
        unfocused.isWindowKey = false
        #expect(unfocused.appearance == .systemDefault)
        #expect(unfocused.videoRectAppearance == .systemDefault)

        // Custom RGBA bitmap shape
        let rgba = Data(repeating: 0xFF, count: 4 * 4 * 4)
        let bitmap = RemoteCursorBitmap(width: 4, height: 4, hotspotX: 1, hotspotY: 1, rgbaData: rgba, scale: 2.0)
        #expect(bitmap.isValid == true)
        let customBitmapShape = RemoteCursorShape(shapeId: 2, payload: .bitmap(bitmap), isVisible: true)
        state.remoteCursorShape = customBitmapShape
        #expect(state.appearance == .custom(customBitmapShape))

        // Remote app explicitly hides cursor (isVisible == false)
        let invisibleShape = RemoteCursorShape(shapeId: 3, payload: .system(.arrow), isVisible: false)
        state.remoteCursorShape = invisibleShape
        #expect(state.appearance == .hidden)

        // Respect hideLocalCursorEnabled == false even for invisible remote shapes
        state.hideLocalCursorEnabled = false
        #expect(state.appearance == .systemDefault)
    }

    @Test("RemoteCursorBitmap validation rejects malformed dimensions, scale, or byte count")
    func remoteCursorBitmapValidation() {
        let valid = RemoteCursorBitmap(
            width: 2,
            height: 2,
            hotspotX: 0,
            hotspotY: 0,
            rgbaData: Data(count: 16),
            scale: 1.0
        )
        #expect(valid.isValid == true)

        let shortData = RemoteCursorBitmap(
            width: 2,
            height: 2,
            hotspotX: 0,
            hotspotY: 0,
            rgbaData: Data(count: 12),
            scale: 1.0
        )
        #expect(shortData.isValid == false)

        let zeroWidth = RemoteCursorBitmap(
            width: 0,
            height: 2,
            hotspotX: 0,
            hotspotY: 0,
            rgbaData: Data(),
            scale: 1.0
        )
        #expect(zeroWidth.isValid == false)

        let badScale = RemoteCursorBitmap(
            width: 1,
            height: 1,
            hotspotX: 0,
            hotspotY: 0,
            rgbaData: Data(count: 4),
            scale: 0.0
        )
        #expect(badScale.isValid == false)
    }

    @Test("CursorPresentationController notifies only on effective output transitions and clears stale shapes on disconnect")
    func controllerTransitionsAndRecovery() {
        let controller = CursorPresentationController()
        var outputs: [CursorPresentationOutput] = []
        controller.onOutputChange = { outputs.append($0) }

        // Connecting + enabling control while pointer is still outside video rect (e.g. clicking toolbar)
        controller.setConnected(true)
        controller.setWindowKey(true)
        #expect(outputs.isEmpty)

        controller.setControlEnabled(true)
        #expect(outputs.count == 1)
        #expect(outputs.last == CursorPresentationOutput(appearance: .systemDefault, videoRectAppearance: .hidden))

        // Pointer enters video rect -> appearance transitions to .hidden
        controller.setPointerInVideoRect(true)
        #expect(outputs.count == 2)
        #expect(outputs.last == CursorPresentationOutput(appearance: .hidden, videoRectAppearance: .hidden))

        // Repeated steady-state mouse moves inside video rect must NOT spam notifications
        controller.setPointerInVideoRect(true)
        controller.setPointerInVideoRect(true)
        #expect(outputs.count == 2)

        // Switching to Plan 2 (.localSynced) with RemoteCursorShapeSink
        let sink: RemoteCursorShapeSink = controller
        let hand = RemoteCursorShape(shapeId: 42, payload: .system(.pointingHand), isVisible: true)
        sink.applyRemoteCursorShape(hand)
        // Still in .remoteOnly, so output unchanged
        #expect(outputs.count == 2)
        #expect(controller.appearance == .hidden)

        controller.setMode(.localSynced)
        #expect(outputs.count == 3)
        #expect(outputs.last == CursorPresentationOutput(appearance: .custom(hand), videoRectAppearance: .custom(hand)))

        // Disconnect clears stale synced shape and restores .systemDefault
        controller.setConnected(false)
        #expect(controller.state.remoteCursorShape == nil)
        #expect(controller.appearance == .systemDefault)
        #expect(controller.videoRectAppearance == .systemDefault)

        // Reconnect in .localSynced without a new shape falls back safely to .systemDefault
        controller.setConnected(true)
        #expect(controller.appearance == .systemDefault)
        #expect(controller.videoRectAppearance == .systemDefault)

        // Switch back to .remoteOnly -> immediately hides again
        controller.setMode(.remoteOnly)
        #expect(controller.appearance == .hidden)

        // Reset transient state (e.g. window close) restores safe default while keeping user prefs
        controller.setHideLocalCursorEnabled(false)
        controller.resetTransientState()
        #expect(controller.mode == .remoteOnly)
        #expect(controller.hideLocalCursorEnabled == false)
        #expect(controller.appearance == .systemDefault)
        #expect(controller.state.isConnected == false)
        #expect(controller.state.controlEnabled == false)
        #expect(controller.state.isWindowKey == false)
        #expect(controller.state.isPointerInVideoRect == false)
    }
}
