import CoreGraphics
import DeskPaneCore
import Testing

@Suite("Full-Screen Window Chrome State")
struct WindowChromeTests {
    @Test("Default windowed state keeps controls visible and disables full-screen toggle")
    func defaultWindowedState() {
        let state = WindowChromeState()
        #expect(state.isFullScreen == false)
        #expect(state.controlsVisible == true)
        #expect(state.controlsHiddenInFullScreen == false)
        #expect(state.canToggleControls == false)
        #expect(state.toggleControlsMenuTitle == "Hide Controls")
        #expect(
            state.layout == WindowChromeLayout(
                showsTopBar: true,
                showsStatusBar: true,
                fillsFullContentBounds: false,
                usesBlackWindowBackground: false
            )
        )
    }

    @Test("Windowed mode preserves visible controls against invalid init or toggle attempts")
    func windowedModePreservesControls() {
        var state = WindowChromeState(isFullScreen: false, controlsVisible: false)
        #expect(state.isFullScreen == false)
        #expect(state.controlsVisible == true)

        state.toggleControls()
        #expect(state.controlsVisible == true)

        state.setControlsVisible(false)
        #expect(state.controlsVisible == true)
    }

    @Test("Entering full screen auto-hides controls and enables full-bleed black layout")
    func enterFullScreenAutoHidesControls() {
        var state = WindowChromeState()
        state.enterFullScreen()

        #expect(state.isFullScreen == true)
        #expect(state.controlsVisible == false)
        #expect(state.controlsHiddenInFullScreen == true)
        #expect(state.canToggleControls == true)
        #expect(state.toggleControlsMenuTitle == "Show Controls")
        #expect(
            state.layout == WindowChromeLayout(
                showsTopBar: false,
                showsStatusBar: false,
                fillsFullContentBounds: true,
                usesBlackWindowBackground: true
            )
        )
    }

    @Test("Full screen supports manual show/hide toggling and remains idempotent on repeated enter")
    func fullScreenManualToggleAndIdempotentEnter() {
        var state = WindowChromeState()
        state.enterFullScreen()
        #expect(state.controlsVisible == false)

        // Manually show controls while in full screen
        state.toggleControls()
        #expect(state.isFullScreen == true)
        #expect(state.controlsVisible == true)
        #expect(state.controlsHiddenInFullScreen == false)
        #expect(state.toggleControlsMenuTitle == "Hide Controls")
        #expect(
            state.layout == WindowChromeLayout(
                showsTopBar: true,
                showsStatusBar: true,
                fillsFullContentBounds: false,
                usesBlackWindowBackground: false
            )
        )

        // Repeated enterFullScreen while already full screen does not unexpectedly clobber state
        state.enterFullScreen()
        #expect(state.controlsVisible == true)

        // Manually hide controls again
        state.toggleControls()
        #expect(state.controlsVisible == false)
        #expect(state.controlsHiddenInFullScreen == true)
        #expect(state.toggleControlsMenuTitle == "Show Controls")

        // Explicit setControlsVisible works in full screen
        state.setControlsVisible(true)
        #expect(state.controlsVisible == true)
        state.setControlsVisible(false)
        #expect(state.controlsVisible == false)
    }

    @Test("Exiting full screen restores controls and subsequent full screen auto-hides again")
    func exitFullScreenRestoresAndNextEnterAutoHides() {
        var state = WindowChromeState()
        state.enterFullScreen()
        #expect(state.controlsVisible == false)

        // Exit while hidden -> restored
        state.exitFullScreen()
        #expect(state.isFullScreen == false)
        #expect(state.controlsVisible == true)
        #expect(state.canToggleControls == false)

        // Enter again, manually show controls, then exit -> restored
        state.enterFullScreen()
        #expect(state.controlsVisible == false)
        state.setControlsVisible(true)
        #expect(state.controlsVisible == true)
        state.exitFullScreen()
        #expect(state.isFullScreen == false)
        #expect(state.controlsVisible == true)

        // Enter a third time -> defaults back to hidden controls
        state.enterFullScreen()
        #expect(state.isFullScreen == true)
        #expect(state.controlsVisible == false)
    }

    @Test("WindowChromeController emits transitions once and recovers cleanly from failed transitions")
    func controllerLifecycleAndRollback() {
        let controller = WindowChromeController()
        var history: [WindowChromeState] = []
        controller.onStateChange = { history.append($0) }

        // Windowed toggles must not emit
        controller.toggleControls()
        controller.setControlsVisible(false)
        #expect(history.isEmpty)

        // Normal enter full screen: willEnter + didEnter emits once
        controller.willEnterFullScreen()
        controller.didEnterFullScreen()
        #expect(history.count == 1)
        #expect(controller.isFullScreen == true)
        #expect(controller.controlsVisible == false)

        // Show controls in full screen
        controller.toggleControls()
        #expect(history.count == 2)
        #expect(controller.controlsVisible == true)

        // Failed exit full screen rolls back to full screen with controls still visible
        controller.willExitFullScreen()
        #expect(controller.isFullScreen == false)
        #expect(controller.controlsVisible == true)
        #expect(history.count == 3)

        controller.didFailToExitFullScreen()
        #expect(controller.isFullScreen == true)
        #expect(controller.controlsVisible == true)
        #expect(history.count == 4)

        // Hide controls, then fail exit -> rolls back to full screen with controls hidden
        controller.setControlsVisible(false)
        #expect(history.count == 5)
        controller.willExitFullScreen()
        #expect(controller.isFullScreen == false)
        #expect(controller.controlsVisible == true)
        controller.didFailToExitFullScreen()
        #expect(controller.isFullScreen == true)
        #expect(controller.controlsVisible == false)

        // Successful exit full screen
        controller.willExitFullScreen()
        controller.didExitFullScreen()
        #expect(controller.isFullScreen == false)
        #expect(controller.controlsVisible == true)

        // Failed enter full screen rolls back to windowed with controls visible
        controller.willEnterFullScreen()
        #expect(controller.isFullScreen == true)
        #expect(controller.controlsVisible == false)
        controller.didFailToEnterFullScreen()
        #expect(controller.isFullScreen == false)
        #expect(controller.controlsVisible == true)
    }

    @Test("Full-bleed 16:9 viewport layout eliminates vertical chrome bars and preserves exact normalized mapping")
    func fullBleedViewportMapping() {
        let video1080p = VideoDimensions(width: 1920, height: 1080)

        // Full screen with controls hidden: full 1920x1080 content bounds -> edge-to-edge video rect
        let fullScreenRect = ViewportLayout.effectiveVideoRect(
            containerSize: CGSize(width: 1920, height: 1080),
            videoDimensions: video1080p
        )
        #expect(abs(fullScreenRect.origin.x) < 0.01)
        #expect(abs(fullScreenRect.origin.y) < 0.01)
        #expect(abs(fullScreenRect.width - 1920) < 0.01)
        #expect(abs(fullScreenRect.height - 1080) < 0.01)

        // Top-left and near-bottom-right interior pixels map cleanly in AppKit non-flipped coords
        // (CGRect.contains is half-open on maxX/maxY, while dragging clamps edges to exact 1.0).
        let topLeft = ViewportLayout.normalizedPoint(
            viewPoint: CGPoint(x: 0, y: 1080),
            containerSize: CGSize(width: 1920, height: 1080),
            videoDimensions: video1080p,
            isFlippedView: false
        )
        let bottomRightInterior = ViewportLayout.normalizedPoint(
            viewPoint: CGPoint(x: 1919.5, y: 0.5),
            containerSize: CGSize(width: 1920, height: 1080),
            videoDimensions: video1080p,
            isFlippedView: false
        )
        let bottomRightClamped = ViewportLayout.normalizedPoint(
            viewPoint: CGPoint(x: 1920, y: 0),
            containerSize: CGSize(width: 1920, height: 1080),
            videoDimensions: video1080p,
            isFlippedView: false,
            clampToEdge: true
        )
        #expect(abs((topLeft?.x ?? -1) - 0.0) < 0.001)
        #expect(abs((topLeft?.y ?? -1) - 0.0) < 0.001)
        #expect(abs((bottomRightInterior?.x ?? -1) - 1.0) < 0.001)
        #expect(abs((bottomRightInterior?.y ?? -1) - 1.0) < 0.001)
        #expect(abs((bottomRightClamped?.x ?? -1) - 1.0) < 0.001)
        #expect(abs((bottomRightClamped?.y ?? -1) - 1.0) < 0.001)

        // Full screen with controls shown (e.g. 60pt total chrome height): pillarboxed to maintain 16:9
        let withControlsSize = CGSize(width: 1920, height: 1020)
        let withControlsRect = ViewportLayout.effectiveVideoRect(
            containerSize: withControlsSize,
            videoDimensions: video1080p
        )
        #expect(withControlsRect.origin.x > 0)
        #expect(abs(withControlsRect.height - 1020) < 0.01)
    }
}
