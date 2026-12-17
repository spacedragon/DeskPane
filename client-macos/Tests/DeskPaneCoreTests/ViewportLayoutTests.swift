import CoreGraphics
import DeskPaneCore
import Testing

@Suite("Viewport Layout & Letterboxing")
struct ViewportLayoutTests {
    @Test("Letterbox and pillarbox effective video rect calculation")
    func letterboxAndPillarboxEffectiveRect() {
        let video4K = VideoDimensions(width: 3840, height: 2160)

        let tallRect = ViewportLayout.effectiveVideoRect(
            containerSize: CGSize(width: 1600, height: 1200),
            videoDimensions: video4K
        )
        #expect(abs(tallRect.origin.x - 0) < 0.01)
        #expect(abs(tallRect.origin.y - 150) < 0.01)
        #expect(abs(tallRect.width - 1600) < 0.01)
        #expect(abs(tallRect.height - 900) < 0.01)

        let wideRect = ViewportLayout.effectiveVideoRect(
            containerSize: CGSize(width: 2400, height: 900),
            videoDimensions: video4K
        )
        #expect(abs(wideRect.origin.x - 400) < 0.01)
        #expect(abs(wideRect.origin.y - 0) < 0.01)
        #expect(abs(wideRect.width - 1600) < 0.01)
        #expect(abs(wideRect.height - 900) < 0.01)
    }

    @Test("Normalized coordinates reject black bars, clamp drags, and invert AppKit Y")
    func normalizedCoordinatesIgnoreBlackBarsAndFlipAppKitY() {
        let video4K = VideoDimensions(width: 3840, height: 2160)
        let container = CGSize(width: 1600, height: 1200)

        let inBlackBar = ViewportLayout.normalizedPoint(
            viewPoint: CGPoint(x: 800, y: 50),
            containerSize: container,
            videoDimensions: video4K,
            isFlippedView: false,
            clampToEdge: false
        )
        #expect(inBlackBar == nil)

        let clampedDrag = ViewportLayout.normalizedPoint(
            viewPoint: CGPoint(x: 800, y: 50),
            containerSize: container,
            videoDimensions: video4K,
            isFlippedView: false,
            clampToEdge: true
        )
        #expect(clampedDrag != nil)
        #expect(abs((clampedDrag?.x ?? -1) - 0.5) < 0.001)
        #expect(abs((clampedDrag?.y ?? -1) - 1.0) < 0.001)

        let topLeft = ViewportLayout.normalizedPoint(
            viewPoint: CGPoint(x: 0, y: 1050),
            containerSize: container,
            videoDimensions: video4K,
            isFlippedView: false
        )
        #expect(topLeft != nil)
        #expect(abs((topLeft?.x ?? -1) - 0.0) < 0.001)
        #expect(abs((topLeft?.y ?? -1) - 0.0) < 0.001)
    }
}
