import XCTest

@testable import ProvenanceCapture

final class CameraTests: XCTestCase {
    /// capturePhoto raises an uncatchable Objective-C exception with no active
    /// video connection, so takePhoto must throw first.
    func testShutterOnACameraThatNeverStartedThrows() async {
        do {
            _ = try await Camera().takePhoto()
            XCTFail("a camera that never started took a photo")
        } catch {
            XCTAssertNotNil(error as? CaptureError)
        }
    }
}
