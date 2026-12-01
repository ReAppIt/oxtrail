// swift-tools-version:6.0
// posthog-ios, unchanged. ShopFeatures is what the example shop does: App/Shop.xcodeproj is the iPhone
// app around it, and shop-runner runs it on macOS without a simulator.
import PackageDescription

let package = Package(
    name: "OxtrailExample",
    platforms: [.macOS(.v13), .iOS(.v16)],
    products: [.library(name: "ShopFeatures", targets: ["ShopFeatures"])],
    dependencies: [.package(url: "https://github.com/PostHog/posthog-ios.git", exact: "4.2.1")],
    targets: [
        .target(name: "ShopFeatures", dependencies: [.product(name: "PostHog", package: "posthog-ios")]),
        .executableTarget(name: "shop-runner", dependencies: ["ShopFeatures"]),
    ]
)
