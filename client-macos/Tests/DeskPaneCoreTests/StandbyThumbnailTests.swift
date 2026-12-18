import CoreVideo
import XCTest
@testable import DeskPaneCore

final class StandbyThumbnailTests: XCTestCase {
    private func makeBuffer(_ width: Int, _ height: Int,
                            format: OSType = kCVPixelFormatType_420YpCbCr8BiPlanarFullRange) throws -> CVPixelBuffer {
        var pb: CVPixelBuffer?
        XCTAssertEqual(CVPixelBufferCreate(kCFAllocatorDefault, width, height, format, nil, &pb), kCVReturnSuccess)
        return try XCTUnwrap(pb)
    }

    func testCopiesBothPlanesAndDoesNotKeepSourceStorage() throws {
        let src = try makeBuffer(1920, 1080)
        CVPixelBufferLockBaseAddress(src, [])
        for plane in 0...1 {
            let p = try XCTUnwrap(CVPixelBufferGetBaseAddressOfPlane(src, plane))
            let stride = CVPixelBufferGetBytesPerRowOfPlane(src, plane)
            for y in 0..<(1080 / (plane + 1)) {
                let row = p.advanced(by: y * stride).assumingMemoryBound(to: UInt8.self)
                for x in 0..<1920 { row[x] = UInt8(truncatingIfNeeded: x + y + 10 * plane) }
            }
        }
        CVPixelBufferUnlockBaseAddress(src, [])
        let thumb = try XCTUnwrap(standbyThumbnail(from: src))
        XCTAssertEqual(CVPixelBufferGetWidth(thumb), 480)
        XCTAssertEqual(CVPixelBufferGetHeight(thumb), 270)
        XCTAssertNotNil(CVPixelBufferGetIOSurface(thumb))
        CVPixelBufferLockBaseAddress(thumb, .readOnly)
        defer { CVPixelBufferUnlockBaseAddress(thumb, .readOnly) }
        let luma = try XCTUnwrap(CVPixelBufferGetBaseAddressOfPlane(thumb, 0)).assumingMemoryBound(to: UInt8.self)
        let uv = try XCTUnwrap(CVPixelBufferGetBaseAddressOfPlane(thumb, 1)).assumingMemoryBound(to: UInt8.self)
        XCTAssertEqual(luma[0], 4)
        XCTAssertEqual(luma[269 * CVPixelBufferGetBytesPerRowOfPlane(thumb, 0) + 479],
                       UInt8(truncatingIfNeeded: 1078 + 1918))
        XCTAssertEqual(uv[0], 16)
        XCTAssertEqual(uv[1], 17)
    }

    func testPortraitSmallAndUnsupported() throws {
        let thumb = try XCTUnwrap(standbyThumbnail(from: makeBuffer(1080, 1920)))
        XCTAssertEqual(CVPixelBufferGetWidth(thumb), 270)
        XCTAssertEqual(CVPixelBufferGetHeight(thumb), 480)
        let small = try XCTUnwrap(standbyThumbnail(from: makeBuffer(62, 38)))
        XCTAssertEqual(CVPixelBufferGetWidth(small), 62)
        XCTAssertEqual(CVPixelBufferGetHeight(small), 38)
        XCTAssertNil(try standbyThumbnail(from: makeBuffer(64, 48, format: kCVPixelFormatType_32BGRA)))
    }
}
