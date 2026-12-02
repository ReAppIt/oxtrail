import Foundation
import PostHog
import Sentry

/// What the example shop does through posthog-ios and sentry-cocoa; the app's buttons and shop-runner share it.
public enum Shop {
    /// With `replay` (iOS only), posthog-ios records screenshots once the project's remote config asks it to.
    /// Without a `sentryDsn`, Sentry stays off.
    public static func start(
        host: String,
        token: String,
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

    public static func addToCart() {
        PostHogSDK.shared.capture("add_to_cart", properties: ["product": "Oxtrail mug", "price": 12])
        PostHogSDK.shared.captureLog("Added to cart", level: .info, attributes: ["product": "Oxtrail mug"])
    }

    /// Always fails, as the payment provider is down: the error goes to PostHog and to Sentry.
    public static func checkOut() {
        do {
            try chargeCard()
        } catch {
            PostHogSDK.shared.captureException(error)
            SentrySDK.capture(error: error)
        }
    }

    public static func signIn(email: String) {
        PostHogSDK.shared.identify(email, userProperties: ["email": email])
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
