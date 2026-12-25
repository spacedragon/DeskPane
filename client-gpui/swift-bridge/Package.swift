// swift-tools-version: 5.10
import PackageDescription

let package = Package(
    name: "DeskPaneMacBridge",
    platforms: [
        .macOS(.v13)
    ],
    products: [
        .library(
            name: "DeskPaneMacBridge",
            type: .dynamic,
            targets: ["DeskPaneMacBridge"]
        )
    ],
    dependencies: [
        .package(path: "../../client-macos")
    ],
    targets: [
        .target(
            name: "DeskPaneMacBridge",
            dependencies: [
                .product(name: "DeskPaneCore", package: "client-macos")
            ],
            path: "Sources/DeskPaneMacBridge",
            linkerSettings: [
                .linkedFramework("Accelerate"),
                .linkedFramework("AppKit"),
                .linkedFramework("AVFoundation"),
                .linkedFramework("AudioToolbox"),
                .linkedFramework("CoreAudio"),
                .linkedFramework("CoreMedia"),
                .linkedFramework("CoreVideo"),
                .linkedFramework("Foundation"),
                .linkedFramework("ImageIO"),
                .linkedFramework("IOSurface"),
                .linkedFramework("VideoToolbox")
            ]
        )
    ]
)
