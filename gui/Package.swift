// swift-tools-version:5.10
import PackageDescription

let package = Package(
    name: "Seek",
    platforms: [.macOS(.v14)],
    targets: [
        .executableTarget(
            name: "Seek",
            path: "Sources/Seek",
            linkerSettings: [
                .linkedFramework("AppKit"),
                .linkedFramework("Carbon"),
                .linkedFramework("Quartz"),
                .linkedFramework("ServiceManagement"),
            ]
        )
    ]
)
