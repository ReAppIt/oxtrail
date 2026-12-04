// swift-tools-version:6.0
// posthog-ios and sentry-cocoa, unchanged. ShopFeatures is what the example shop does: App/Shop.xcodeproj is the
// iPhone app around it, and shop-runner and flags-runner run it on macOS without a simulator.
import PackageDescription

let package = Package(
    name: "OxtrailExample",
    platforms: [.macOS(.v13), .iOS(.v16)],
    products: [.library(name: "ShopFeatures", targets: ["ShopFeatures"])],
    dependencies: [
        .package(url: "https://github.com/PostHog/posthog-ios.git", exact: "4.2.1"),
        .package(url: "https://github.com/getsentry/sentry-cocoa.git", exact: "9.35.0"),
    ],
    targets: [
        .target(
            name: "ShopFeatures",
            dependencies: [
                .product(name: "PostHog", package: "posthog-ios"),
                .product(name: "Sentry-Dynamic", package: "sentry-cocoa"),
            ]
        ),
        .executableTarget(name: "shop-runner", dependencies: ["ShopFeatures"]),
        .executableTarget(name: "flags-runner", dependencies: ["ShopFeatures"]),
    ]
)
