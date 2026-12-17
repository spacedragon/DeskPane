import CoreMedia
import CoreVideo
import Foundation

/// Result of building a display-ready `CMSampleBuffer` from a `CVPixelBuffer`.
public enum VideoSampleBufferBuildResult {
    case success(CMSampleBuffer)
    case failure(OSStatus)
}

/// Builds display-ready `CMSampleBuffer` instances from `CVPixelBuffer` frames while safely
/// caching `CMVideoFormatDescription`.
///
/// Before reusing a cached `CMVideoFormatDescription`, this builder always verifies
/// `CMVideoFormatDescriptionMatchesImageBuffer` so mid-stream pixel-buffer attachment changes
/// (such as UVC capture cards attaching SD color tags on frame 1 and omitting them on frame 2+)
/// rebuild the format description instead of failing silently with `-12743`
/// (`kCMSampleBufferError_InvalidMediaFormat`).
public struct VideoSampleBufferBuilder {
    public private(set) var formatDescription: CMVideoFormatDescription?
    public private(set) var lastDimensions: VideoDimensions?
    public private(set) var formatRebuildCount: UInt64 = 0

    public init() {}

    public mutating func reset() {
        formatDescription = nil
        lastDimensions = nil
    }

    public mutating func makeSampleBuffer(
        for pixelBuffer: CVPixelBuffer,
        dimensions: VideoDimensions
    ) -> VideoSampleBufferBuildResult {
        let needsRebuild: Bool
        if let existing = formatDescription,
           lastDimensions == dimensions,
           CMVideoFormatDescriptionMatchesImageBuffer(existing, imageBuffer: pixelBuffer) {
            needsRebuild = false
        } else {
            needsRebuild = true
        }

        if needsRebuild {
            var newDesc: CMVideoFormatDescription?
            let descStatus = CMVideoFormatDescriptionCreateForImageBuffer(
                allocator: kCFAllocatorDefault,
                imageBuffer: pixelBuffer,
                formatDescriptionOut: &newDesc
            )
            guard descStatus == noErr, let createdDesc = newDesc else {
                formatDescription = nil
                lastDimensions = nil
                return .failure(descStatus == noErr ? OSStatus(-1) : descStatus)
            }
            formatDescription = createdDesc
            lastDimensions = dimensions
            formatRebuildCount &+= 1
        }

        guard let desc = formatDescription else {
            return .failure(OSStatus(-1))
        }

        var timing = CMSampleTimingInfo(
            duration: .invalid,
            presentationTimeStamp: .invalid,
            decodeTimeStamp: .invalid
        )
        var sampleBuffer: CMSampleBuffer?
        let status = CMSampleBufferCreateReadyWithImageBuffer(
            allocator: kCFAllocatorDefault,
            imageBuffer: pixelBuffer,
            formatDescription: desc,
            sampleTiming: &timing,
            sampleBufferOut: &sampleBuffer
        )
        guard status == noErr, let sb = sampleBuffer else {
            return .failure(status == noErr ? OSStatus(-1) : status)
        }

        if let attachments = CMSampleBufferGetSampleAttachmentsArray(sb, createIfNecessary: true) {
            let dict = unsafeBitCast(CFArrayGetValueAtIndex(attachments, 0), to: CFMutableDictionary.self)
            CFDictionarySetValue(
                dict,
                Unmanaged.passUnretained(kCMSampleAttachmentKey_DisplayImmediately).toOpaque(),
                Unmanaged.passUnretained(kCFBooleanTrue).toOpaque()
            )
        }

        return .success(sb)
    }
}
