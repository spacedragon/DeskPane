import CoreGraphics
import Foundation

/// Computes aspect-fit video layout inside a resizable macOS preview view (handling letterboxing
/// and pillarboxing) and converts local view coordinates to normalized `[0.0, 1.0]` top-left
/// screen coordinates for the Windows Host.
public enum ViewportLayout {
    /// Returns the effective video content rect inside `containerSize` (in top-left-origin or
    /// bottom-left-origin view coordinates; rect origin is symmetric).
    public static func effectiveVideoRect(
        containerSize: CGSize,
        videoDimensions: VideoDimensions
    ) -> CGRect {
        guard containerSize.width > 0,
              containerSize.height > 0,
              videoDimensions.width > 0,
              videoDimensions.height > 0 else {
            return .zero
        }

        let containerAspect = containerSize.width / containerSize.height
        let videoAspect = CGFloat(videoDimensions.width) / CGFloat(videoDimensions.height)

        let targetSize: CGSize
        if containerAspect > videoAspect {
            // Pillarbox (black bars left & right)
            let height = containerSize.height
            let width = height * videoAspect
            targetSize = CGSize(width: width, height: height)
        } else {
            // Letterbox (black bars top & bottom)
            let width = containerSize.width
            let height = width / videoAspect
            targetSize = CGSize(width: width, height: height)
        }

        let originX = (containerSize.width - targetSize.width) * 0.5
        let originY = (containerSize.height - targetSize.height) * 0.5
        return CGRect(origin: CGPoint(x: originX, y: originY), size: targetSize)
    }

    /// Maps a point in AppKit NSView coordinates (origin at bottom-left unless `isFlipped == true`)
    /// into normalized Windows screen coordinates `(x, y)` in `[0.0, 1.0]` with top-left `(0, 0)`.
    /// Returns `nil` when the point lies inside letterbox/pillarbox black bars (unless `clampToEdge` is true).
    public static func normalizedPoint(
        viewPoint: CGPoint,
        containerSize: CGSize,
        videoDimensions: VideoDimensions,
        isFlippedView: Bool = false,
        clampToEdge: Bool = false
    ) -> CGPoint? {
        let contentRect = effectiveVideoRect(
            containerSize: containerSize,
            videoDimensions: videoDimensions
        )
        guard contentRect.width > 0, contentRect.height > 0 else {
            return nil
        }

        // Convert to top-left origin coordinates.
        let topLeftY = isFlippedView ? viewPoint.y : (containerSize.height - viewPoint.y)
        let pt = CGPoint(x: viewPoint.x, y: topLeftY)

        if !clampToEdge && !contentRect.contains(pt) {
            return nil
        }

        let rawX = (pt.x - contentRect.minX) / contentRect.width
        let rawY = (pt.y - contentRect.minY) / contentRect.height
        let nx = min(max(rawX, 0.0), 1.0)
        let ny = min(max(rawY, 0.0), 1.0)
        return CGPoint(x: nx, y: ny)
    }
}
