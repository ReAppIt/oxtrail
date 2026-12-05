import Foundation
import PostHog
import Sentry

/// What the example shop does through posthog-ios and sentry-cocoa; the app's buttons and shop-runner share it.
public enum Shop {
    nonisolated(unsafe) private static var run = ""
    nonisolated(unsafe) private static var output: Pipe?

    /// Appends stdout and stderr to `name` in the app's Caches folder, each line stamped with the UTC time: an app
    /// Maestro launches on a simulator has no console, and posthog-ios's debug log is `print`.
    public static func keepOutput(in name: String) {
        let url = FileManager.default.urls(for: .cachesDirectory, in: .userDomainMask)[0].appendingPathComponent(name)
        if !FileManager.default.fileExists(atPath: url.path) {
            FileManager.default.createFile(atPath: url.path, contents: nil)
        }
        guard let file = try? FileHandle(forWritingTo: url) else { return }
        _ = try? file.seekToEnd()
        let pipe = Pipe()
        output = pipe
        // Line by line, as on a console: stdio holds a pipe's output until a full buffer otherwise.
        setvbuf(stdout, nil, _IOLBF, 0)
        dup2(pipe.fileHandleForWriting.fileDescriptor, STDOUT_FILENO)
        dup2(pipe.fileHandleForWriting.fileDescriptor, STDERR_FILENO)
        pipe.fileHandleForReading.readabilityHandler = { output in
            let time = Date().formatted(Date.ISO8601FormatStyle(includingFractionalSeconds: true))
            let text = String(decoding: output.availableData, as: UTF8.self)
            let lines = text.split(separator: "\n").map { "\(time) \($0)\n" }.joined()
            try? file.write(contentsOf: Data(lines.utf8))
        }
    }

    /// Every event carries `shop_run` = `run`. With `replay` (iOS only), posthog-ios records screenshots once the
    /// project's remote config asks it to. Without a `sentryDsn`, Sentry stays off.
    public static func start(
        host: String,
        token: String,
        run: String,
        sentryDsn: String? = nil,
        debug: Bool = false,
        replay: Bool = false
    ) {
        let config = PostHogConfig(projectToken: token, host: host)
        config.flushAt = 1
        config.flushIntervalSeconds = 1
        config.debug = debug
        config.logs.serviceName = "ios-shop"
        config.logs.flushAt = 1
        #if os(iOS)
            config.sessionReplay = replay
        #endif
        PostHogSDK.shared.setup(config)
        Shop.run = run
        PostHogSDK.shared.register(["shop_run": run])

        guard let sentryDsn, !sentryDsn.isEmpty else { return }
        SentrySDK.start { options in
            options.dsn = sentryDsn
            options.debug = debug
            // Errors only: no session updates, app hang or watchdog reports, or events for failed requests.
            options.enableAutoSessionTracking = false
            options.enableAppHangTracking = false
            options.enableWatchdogTerminationTracking = false
            options.enableCaptureFailedRequests = false
        }
        shareUser()
    }

    /// Makes Sentry's user PostHog's distinct ID, so both SDKs' reports count one user.
    private static func shareUser() {
        SentrySDK.setUser(User(userId: PostHogSDK.shared.getDistinctId()))
    }

    /// A property of every JSON type but null, which posthog-ios drops before sending.
    public static func addToCart() {
        let properties: [String: Any] = [
            "product": "Oxtrail mug",
            "price": 12,
            "weight_kg": 0.5,
            "in_stock": true,
            "colours": ["orange", "black"],
            "size": ["height_cm": 9.5, "handle": true],
        ]
        PostHogSDK.shared.capture("add_to_cart", properties: properties)
        PostHogSDK.shared.captureLog("Added to cart", level: .info, attributes: ["product": "Oxtrail mug"])
    }

    public static func viewCart() {
        PostHogSDK.shared.screen("Cart")
    }

    /// Always fails, as the payment provider is down: the error goes to PostHog and to Sentry.
    public static func checkOut() {
        do {
            try chargeCard()
        } catch {
            PostHogSDK.shared.captureException(error)
            SentrySDK.capture(error: error)
            PostHogSDK.shared.captureLog("Payment failed", level: .error, attributes: ["reason": "\(error)"])
        }
    }

    public static func signIn(email: String) {
        PostHogSDK.shared.identify(
            email,
            userProperties: ["email": email, "plan": "pro"],
            userPropertiesSetOnce: ["signup_platform": "ios"]
        )
        PostHogSDK.shared.register(["signed_in": true])
        shareUser()
    }

    /// Signs `userId` in on the pro plan, as `signIn` does, and calls `loaded` once posthog-ios has their flags.
    public static func loadFlags(userId: String, loaded: @escaping @Sendable () -> Void) {
        PostHogSDK.shared.identify(userId, userProperties: ["plan": "pro"])
        PostHogSDK.shared.reloadFeatureFlags { _ in loaded() }
    }

    /// `loadFlags`, then `reportFlags`: for an app's async code.
    public static func readFlags(userId: String) async {
        await withCheckedContinuation { (loaded: CheckedContinuation<Void, Never>) in
            loadFlags(userId: userId) { loaded.resume() }
        }
        reportFlags()
    }

    /// Reports the flags tests/e2e/flags.ts makes as `flags_read`: new-checkout's state and payload, button-color's variant.
    public static func reportFlags() {
        let rollout = PostHogSDK.shared.getFeatureFlagResult("new-checkout")
        let variant = PostHogSDK.shared.getFeatureFlagResult("button-color")
        var properties: [String: Any] = ["rollout": rollout?.enabled ?? false]
        properties["variant"] = variant?.variant
        properties["payload"] = rollout?.payload
        PostHogSDK.shared.capture("flags_read", properties: properties)
    }

    public static func linkLoyaltyCard(email: String) {
        PostHogSDK.shared.alias("loyalty-\(email)")
    }

    public static func shopForCompany() {
        PostHogSDK.shared.group(
            type: "company",
            key: "oxtrail",
            groupProperties: ["name": "Oxtrail", "plan": "enterprise", "seats": 12]
        )
    }

    /// `reset` forgets the person, the group and the super properties: the run's tag goes back on.
    public static func signOut() {
        PostHogSDK.shared.unregister("signed_in")
        PostHogSDK.shared.captureLog("Signed out", level: .warn)
        PostHogSDK.shared.reset()
        PostHogSDK.shared.register(["shop_run": run])
        shareUser()
    }

    public static func flush() {
        PostHogSDK.shared.flush()
        SentrySDK.flush(timeout: 5)
    }

    /// Stands for a payment provider that is down.
    private static func chargeCard() throws {
        throw PaymentError()
    }
}

/// What the payment provider answers when it is down: both SDKs read its description as the message.
struct PaymentError: LocalizedError, CustomStringConvertible {
    var errorDescription: String? { description }
    var description: String { "Payment provider unreachable" }
}
