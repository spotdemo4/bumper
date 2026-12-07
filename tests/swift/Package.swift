// swift-tools-version:5.9
import PackageDescription

let package = Package(
    name: "SwiftTemplate",
    products: [
        .library(name: "SwiftTemplate", targets: ["SwiftTemplate"]),
    ],
    dependencies: [
        .package(url: "https://github.com/apple/swift-argument-parser.git", from: "1.2.3"),
    ],
    targets: [
        .target(name: "SwiftTemplate"),
    ]
)
