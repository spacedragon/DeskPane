import CoreMedia
import CoreVideo
import Foundation

/// Generates genuine 8-bit NV12 (`420v`) CVPixelBuffers at 60 fps with a moving bar and frame
/// sequence counter so preview rendering, letterboxing, resize, signal-loss handling, and FPS
/// telemetry can be verified even without physical HDMI capture hardware attached.
public final class TestPatternVideoSource: VideoSource {
    public static let deviceId = "deskpane-test-pattern-nv12"

    public var onFrame: ((VideoFrame) -> Void)?
    public var onSignalStateChange: ((VideoSignalState) -> Void)?

    public private(set) var currentSignalState: VideoSignalState = .idle {
        didSet {
            if currentSignalState != oldValue {
                onSignalStateChange?(currentSignalState)
            }
        }
    }

    public private(set) var stats = VideoStats()

    public let dimensions: VideoDimensions
    public let targetFPS: Double
    public let outputPixelFormat: OSType

    private let queue = DispatchQueue(
        label: "com.deskpane.video.testpattern",
        qos: .userInteractive,
        autoreleaseFrequency: .workItem
    )
    private var timer: DispatchSourceTimer?
    private var pool: CVPixelBufferPool?
    private var baseYPlane: [UInt8] = []
    private var baseUVPlane: [UInt8] = []

    /// Exposed internally for deterministic queue draining in lifecycle unit tests.
    internal var testingQueue: DispatchQueue { queue }
    private var sequence: UInt64 = 0
    private var fpsStartNs: UInt64 = 0
    private var fpsCount: UInt64 = 0

    public init(
        dimensions: VideoDimensions = VideoDimensions(width: 1920, height: 1080),
        targetFPS: Double = 60.0,
        outputPixelFormat: OSType = kCVPixelFormatType_420YpCbCr8BiPlanarVideoRange
    ) {
        self.dimensions = dimensions
        self.targetFPS = targetFPS
        self.outputPixelFormat = outputPixelFormat
        preparePoolAndBasePattern()
    }

    private func preparePoolAndBasePattern() {
        let width = dimensions.width
        let height = dimensions.height
        guard width > 0 && height > 0 else { return }

        let poolAttrs: [CFString: Any] = [
            kCVPixelBufferPoolMinimumBufferCountKey: 4
        ]
        let pbAttrs: [CFString: Any] = [
            kCVPixelBufferPixelFormatTypeKey: outputPixelFormat,
            kCVPixelBufferWidthKey: width,
            kCVPixelBufferHeightKey: height,
            kCVPixelBufferIOSurfacePropertiesKey: [:],
            kCVPixelBufferMetalCompatibilityKey: true
        ]
        var createdPool: CVPixelBufferPool?
        if CVPixelBufferPoolCreate(
            kCFAllocatorDefault,
            poolAttrs as CFDictionary,
            pbAttrs as CFDictionary,
            &createdPool
        ) == kCVReturnSuccess {
            self.pool = createdPool
        }

        // Pre-render SMPTE-inspired top color bars + dark studio grid once so 4K60 per-frame
        // generation is a fast memcpy + sweep bar draw.
        let barRGB: [(Double, Double, Double)] = [
            (235, 235, 235),
            (235, 235, 16),
            (16, 235, 235),
            (16, 235, 16),
            (235, 16, 235),
            (235, 16, 16),
            (16, 16, 235),
            (32, 36, 44)
        ]

        let isFullRange = (outputPixelFormat == kCVPixelFormatType_420YpCbCr8BiPlanarFullRange)
        func rgbToYCbCr(_ r: Double, _ g: Double, _ b: Double) -> (UInt8, UInt8, UInt8) {
            if isFullRange {
                let y = 0.299 * r + 0.587 * g + 0.114 * b
                let cb = 128.0 - 0.168736 * r - 0.331264 * g + 0.5 * b
                let cr = 128.0 + 0.5 * r - 0.418688 * g - 0.081312 * b
                return (
                    UInt8(clamping: Int(y.rounded())),
                    UInt8(clamping: Int(cb.rounded())),
                    UInt8(clamping: Int(cr.rounded()))
                )
            } else {
                let y = 16.0 + (65.481 * r + 128.553 * g + 24.966 * b) / 255.0
                let cb = 128.0 + (-37.797 * r - 74.203 * g + 112.0 * b) / 255.0
                let cr = 128.0 + (112.0 * r - 93.786 * g - 18.214 * b) / 255.0
                return (
                    UInt8(clamping: Int(y.rounded())),
                    UInt8(clamping: Int(cb.rounded())),
                    UInt8(clamping: Int(cr.rounded()))
                )
            }
        }

        let barYUV = barRGB.map { rgbToYCbCr($0.0, $0.1, $0.2) }
        let barBandHeight = (height * 28) / 100
        let barCount = barYUV.count
        let bgLuma: UInt8 = isFullRange ? 24 : 28
        let gridLuma: UInt8 = isFullRange ? 62 : 68

        baseYPlane = [UInt8](repeating: bgLuma, count: width * height)
        baseUVPlane = [UInt8](repeating: 128, count: width * max(1, height / 2))

        for row in 0..<height {
            let rowOffset = row * width
            if row < barBandHeight {
                for barIdx in 0..<barCount {
                    let x0 = (barIdx * width) / barCount
                    let x1 = ((barIdx + 1) * width) / barCount
                    let yVal = barYUV[barIdx].0
                    for x in x0..<x1 {
                        baseYPlane[rowOffset + x] = yVal
                    }
                }
            } else {
                let isHLine = (row % 120) < 2
                let rowLuma: UInt8 = isHLine ? gridLuma : bgLuma
                baseYPlane.withUnsafeMutableBufferPointer { buf in
                    _ = memset(buf.baseAddress!.advanced(by: rowOffset), Int32(rowLuma), width)
                }
                var x = 0
                while x < width {
                    baseYPlane[rowOffset + x] = gridLuma
                    if x + 1 < width {
                        baseYPlane[rowOffset + x + 1] = gridLuma
                    }
                    x += 120
                }
            }
        }

        let uvHeight = height / 2
        let uvBarHeight = barBandHeight / 2
        for uvRow in 0..<uvHeight {
            let rowOffset = uvRow * width
            if uvRow < uvBarHeight {
                for barIdx in 0..<barCount {
                    let x0 = ((barIdx * width) / barCount) & ~1
                    let x1 = (((barIdx + 1) * width) / barCount) & ~1
                    let cb = barYUV[barIdx].1
                    let cr = barYUV[barIdx].2
                    var x = x0
                    while x + 1 < x1 {
                        baseUVPlane[rowOffset + x] = cb
                        baseUVPlane[rowOffset + x + 1] = cr
                        x += 2
                    }
                }
            } else {
                var x = 0
                while x + 1 < width {
                    baseUVPlane[rowOffset + x] = 136
                    baseUVPlane[rowOffset + x + 1] = 122
                    x += 2
                }
            }
        }
    }

    deinit {
        let activeTimer = timer
        queue.async {
            activeTimer?.cancel()
        }
    }

    public func start() {
        queue.async { [weak self] in
            guard let self else { return }
            self.timer?.cancel()
            let fmtLabel = (self.outputPixelFormat == kCVPixelFormatType_420YpCbCr8BiPlanarFullRange)
                ? "NV12-420f-Test"
                : "NV12-Test"
            self.currentSignalState = .active(
                dimensions: self.dimensions,
                nominalFPS: self.targetFPS,
                pixelFormat: fmtLabel
            )
            let intervalNs = UInt64((1_000_000_000.0 / max(1.0, self.targetFPS)).rounded())
            let t = DispatchSource.makeTimerSource(queue: self.queue)
            t.schedule(deadline: .now(), repeating: .nanoseconds(Int(intervalNs)))
            t.setEventHandler { [weak self] in
                self?.emitFrame()
            }
            t.resume()
            self.timer = t
        }
    }

    public func stop() {
        queue.async { [weak self] in
            guard let self else { return }
            self.timer?.cancel()
            self.timer = nil
            self.currentSignalState = .idle
        }
    }

    public func simulateSignalLoss(reason: String = "HDMI cable unplugged") {
        queue.async { [weak self] in
            guard let self else { return }
            self.timer?.cancel()
            self.timer = nil
            self.currentSignalState = .signalLost(reason: reason)
        }
    }

    private func emitFrame() {
        guard let pb = makeNV12TestBuffer(width: dimensions.width, height: dimensions.height, frameIndex: sequence) else {
            return
        }
        sequence &+= 1
        let nowNs = DispatchTime.now().uptimeNanoseconds
        if fpsStartNs == 0 { fpsStartNs = nowNs }
        fpsCount &+= 1
        let elapsed = nowNs &- fpsStartNs
        if elapsed >= 1_000_000_000 {
            stats.measuredFPS = Double(fpsCount) * 1_000_000_000.0 / Double(elapsed)
            fpsStartNs = nowNs
            fpsCount = 0
        }
        stats.receivedFrames &+= 1
        stats.lastDimensions = dimensions

        let pts = CMTime(value: CMTimeValue(sequence), timescale: CMTimeScale(max(1, Int32(targetFPS))))
        let frame = VideoFrame(
            sequence: sequence,
            pixelBuffer: pb,
            presentationTime: pts,
            captureHostTimeNs: nowNs,
            dimensions: dimensions
        )
        onFrame?(frame)
    }

    private func makeNV12TestBuffer(width: Int, height: Int, frameIndex: UInt64) -> CVPixelBuffer? {
        var pixelBuffer: CVPixelBuffer?
        let status: CVReturn
        if let pool {
            status = CVPixelBufferPoolCreatePixelBuffer(kCFAllocatorDefault, pool, &pixelBuffer)
        } else {
            let attrs: [CFString: Any] = [
                kCVPixelBufferIOSurfacePropertiesKey: [:],
                kCVPixelBufferMetalCompatibilityKey: true
            ]
            status = CVPixelBufferCreate(
                kCFAllocatorDefault,
                width,
                height,
                outputPixelFormat,
                attrs as CFDictionary,
                &pixelBuffer
            )
        }
        guard status == kCVReturnSuccess, let pb = pixelBuffer else { return nil }

        CVPixelBufferLockBaseAddress(pb, [])
        defer { CVPixelBufferUnlockBaseAddress(pb, []) }

        if let yBase = CVPixelBufferGetBaseAddressOfPlane(pb, 0) {
            let yStride = CVPixelBufferGetBytesPerRowOfPlane(pb, 0)
            let yPtr = yBase.assumingMemoryBound(to: UInt8.self)
            baseYPlane.withUnsafeBufferPointer { src in
                if let srcPtr = src.baseAddress, baseYPlane.count >= width * height {
                    if yStride == width {
                        memcpy(yPtr, srcPtr, width * height)
                    } else {
                        for row in 0..<height {
                            memcpy(yPtr.advanced(by: row * yStride), srcPtr.advanced(by: row * width), width)
                        }
                    }
                }
            }

            let barW = max(24, width / 32)
            let barX = Int((frameIndex * 18) % UInt64(max(1, width)))
            let barStartY = (height * 28) / 100
            let endX = min(width, barX + barW)
            let spanW = max(0, endX - barX)
            if spanW > 0 {
                for row in barStartY..<height {
                    memset(yPtr.advanced(by: row * yStride + barX), 235, spanW)
                }
            }

            let hSpan = max(1, height - barStartY - 24)
            let hBarY = barStartY + Int((frameIndex * 8) % UInt64(hSpan))
            for row in hBarY..<min(height, hBarY + 12) {
                memset(yPtr.advanced(by: row * yStride), 185, width)
            }
        }

        if let uvBase = CVPixelBufferGetBaseAddressOfPlane(pb, 1) {
            let uvStride = CVPixelBufferGetBytesPerRowOfPlane(pb, 1)
            let uvHeight = CVPixelBufferGetHeightOfPlane(pb, 1)
            let uvPtr = uvBase.assumingMemoryBound(to: UInt8.self)
            baseUVPlane.withUnsafeBufferPointer { src in
                if let srcPtr = src.baseAddress, baseUVPlane.count >= width * uvHeight {
                    if uvStride == width {
                        memcpy(uvPtr, srcPtr, width * uvHeight)
                    } else {
                        for row in 0..<uvHeight {
                            memcpy(uvPtr.advanced(by: row * uvStride), srcPtr.advanced(by: row * width), width)
                        }
                    }
                }
            }
        }
        return pb
    }
}
