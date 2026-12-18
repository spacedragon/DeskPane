import CoreVideo
import Foundation

/// Copy a single decoded 420f frame into a small independent Metal surface.
/// Never keep the decoder pool's full-resolution IOSurface alive in standby.
public func standbyThumbnail(from source: CVPixelBuffer) -> CVPixelBuffer? {
    let width = CVPixelBufferGetWidth(source)
    let height = CVPixelBufferGetHeight(source)
    let format = kCVPixelFormatType_420YpCbCr8BiPlanarFullRange
    guard CVPixelBufferGetPixelFormatType(source) == format,
          width >= 2, height >= 2, width.isMultiple(of: 2), height.isMultiple(of: 2)
    else { return nil }

    // Bound the longest side even for portrait and ultrawide displays.
    let divisor = max(480, width, height)
    let w = max(2, width * 240 / divisor * 2)
    let h = max(2, height * 240 / divisor * 2)
    let attrs: [CFString: Any] = [
        kCVPixelBufferIOSurfacePropertiesKey: [:],
        kCVPixelBufferMetalCompatibilityKey: true
    ]
    var buffer: CVPixelBuffer?
    guard CVPixelBufferCreate(kCFAllocatorDefault, w, h, format, attrs as CFDictionary, &buffer)
            == kCVReturnSuccess, let output = buffer,
          CVPixelBufferLockBaseAddress(source, .readOnly) == kCVReturnSuccess else { return nil }
    defer { CVPixelBufferUnlockBaseAddress(source, .readOnly) }
    guard CVPixelBufferLockBaseAddress(output, []) == kCVReturnSuccess else { return nil }
    defer { CVPixelBufferUnlockBaseAddress(output, []) }

    // Sample the centre of each cell, keeping interleaved Cb/Cr pairs together.
    for plane in 0...1 {
        guard let src = CVPixelBufferGetBaseAddressOfPlane(source, plane),
              let dst = CVPixelBufferGetBaseAddressOfPlane(output, plane) else { return nil }
        let step = plane + 1
        let srcStride = CVPixelBufferGetBytesPerRowOfPlane(source, plane)
        let dstStride = CVPixelBufferGetBytesPerRowOfPlane(output, plane)
        for y in 0..<(h / step) {
            let sy = (2 * y + 1) * height / (2 * h)
            let input = src.advanced(by: sy * srcStride).assumingMemoryBound(to: UInt8.self)
            let row = dst.advanced(by: y * dstStride).assumingMemoryBound(to: UInt8.self)
            for x in 0..<(w / step) {
                let sx = (2 * x + 1) * width / (2 * w)
                row[x * step] = input[sx * step]
                if plane == 1 { row[x * step + 1] = input[sx * step + 1] }
            }
        }
    }
    return output
}
