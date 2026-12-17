// swift-tools-version: 5.10
import PackageDescription

let package = Package(
    name: "DeskPaneClient",
    platforms: [
        .macOS(.v13)
    ],
    products: [
        .library(name: "DeskPaneCore", targets: ["DeskPaneCore"]),
        .executable(name: "DeskPaneApp", targets: ["DeskPaneApp"]),
        .executable(name: "DeskPaneCLI", targets: ["DeskPaneCLI"])
    ],
    targets: [
        .target(
            name: "DeskPaneAudioAtomics",
            path: "Sources/DeskPaneAudioAtomics",
            publicHeadersPath: "include"
        ),
        .target(
            name: "DeskPaneCore",
            dependencies: ["DeskPaneAudioAtomics"],
            path: "Sources/DeskPaneCore",
            linkerSettings: [
                .linkedFramework("CoreAudio"),
                .linkedFramework("AudioToolbox"),
                .linkedFramework("VideoToolbox")
            ]
        ),
        .executableTarget(
            name: "DeskPaneApp",
            dependencies: ["DeskPaneCore"],
            path: "Sources/DeskPaneApp"
        ),
        .executableTarget(
            name: "DeskPaneCLI",
            dependencies: ["DeskPaneCore"],
            path: "Sources/DeskPaneCLI"
        ),
        .testTarget(
            name: "DeskPaneCoreTests",
            dependencies: ["DeskPaneCore"],
            path: "Tests/DeskPaneCoreTests"
        )
    ]
)
