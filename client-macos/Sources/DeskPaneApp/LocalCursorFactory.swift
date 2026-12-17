import AppKit
import DeskPaneCore

/// Resolves `LocalCursorAppearance` values into AppKit `NSCursor` instances without ever calling
/// the global process-wide `NSCursor.hide()` / `NSCursor.unhide()` APIs.
///
/// - `.systemDefault` maps to `NSCursor.arrow`.
/// - `.hidden` maps to a single reusable 1x1 fully transparent `NSCursor` (Plan 1: `.remoteOnly`).
/// - `.custom(RemoteCursorShape)` maps semantic system shapes or cached RGBA bitmaps to native
///   `NSCursor` instances (ready for future Plan 2: `.localSynced`).
final class LocalCursorFactory {
    private lazy var transparentCursor: NSCursor = Self.makeTransparentCursor()
    private var cachedCustomShapeId: UInt64?
    private var cachedCustomCursor: NSCursor?

    func cursor(for appearance: LocalCursorAppearance) -> NSCursor {
        switch appearance {
        case .systemDefault:
            return .arrow
        case .hidden:
            return transparentCursor
        case let .custom(shape):
            return customCursor(for: shape)
        }
    }

    private func customCursor(for shape: RemoteCursorShape) -> NSCursor {
        if cachedCustomShapeId == shape.shapeId, let cached = cachedCustomCursor {
            return cached
        }
        let resolved: NSCursor
        switch shape.payload {
        case let .system(systemShape):
            resolved = Self.systemCursor(for: systemShape)
        case let .bitmap(bitmap):
            resolved = Self.makeBitmapCursor(from: bitmap) ?? .arrow
        }
        cachedCustomShapeId = shape.shapeId
        cachedCustomCursor = resolved
        return resolved
    }

    private static func makeTransparentCursor() -> NSCursor {
        guard let rep = NSBitmapImageRep(
            bitmapDataPlanes: nil,
            pixelsWide: 1,
            pixelsHigh: 1,
            bitsPerSample: 8,
            samplesPerPixel: 4,
            hasAlpha: true,
            isPlanar: false,
            colorSpaceName: .deviceRGB,
            bytesPerRow: 4,
            bitsPerPixel: 32
        ), let bitmapData = rep.bitmapData else {
            let fallbackImage = NSImage(size: NSSize(width: 1, height: 1))
            return NSCursor(image: fallbackImage, hotSpot: .zero)
        }

        let buffer = UnsafeMutableBufferPointer(start: bitmapData, count: 4)
        buffer.initialize(repeating: 0)

        let image = NSImage(size: NSSize(width: 1, height: 1))
        image.addRepresentation(rep)
        return NSCursor(image: image, hotSpot: .zero)
    }

    private static func systemCursor(for shape: RemoteCursorSystemShape) -> NSCursor {
        switch shape {
        case .arrow, .wait:
            return .arrow
        case .iBeam:
            return .iBeam
        case .pointingHand:
            return .pointingHand
        case .crosshair:
            return .crosshair
        case .resizeHorizontal:
            return .resizeLeftRight
        case .resizeVertical:
            return .resizeUpDown
        case .resizeDiagonalNWSE, .resizeDiagonalNESW:
            return .arrow
        case .move:
            return .openHand
        case .notAllowed:
            return .operationNotAllowed
        }
    }

    private static func makeBitmapCursor(from bitmap: RemoteCursorBitmap) -> NSCursor? {
        guard bitmap.isValid else { return nil }
        guard let rep = NSBitmapImageRep(
            bitmapDataPlanes: nil,
            pixelsWide: bitmap.width,
            pixelsHigh: bitmap.height,
            bitsPerSample: 8,
            samplesPerPixel: 4,
            hasAlpha: true,
            isPlanar: false,
            colorSpaceName: .deviceRGB,
            bytesPerRow: bitmap.width * 4,
            bitsPerPixel: 32
        ), let bitmapData = rep.bitmapData else {
            return nil
        }

        bitmap.rgbaData.copyBytes(to: bitmapData, count: bitmap.rgbaData.count)

        let scale = CGFloat(bitmap.scale)
        let pointSize = NSSize(
            width: CGFloat(bitmap.width) / scale,
            height: CGFloat(bitmap.height) / scale
        )
        let image = NSImage(size: pointSize)
        image.addRepresentation(rep)

        let hotSpot = NSPoint(
            x: min(max(0, CGFloat(bitmap.hotspotX) / scale), pointSize.width),
            y: min(max(0, CGFloat(bitmap.hotspotY) / scale), pointSize.height)
        )
        return NSCursor(image: image, hotSpot: hotSpot)
    }
}
