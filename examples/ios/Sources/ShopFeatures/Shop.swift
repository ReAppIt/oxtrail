import Foundation
import PostHog
import Sentry

/// What the example shop does through posthog-ios and sentry-cocoa; the app's buttons and shop-runner share it.
public enum Shop {
    nonisolated(unsafe) private static var run = ""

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
