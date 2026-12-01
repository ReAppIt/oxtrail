import PostHog

/// What the example shop does through posthog-ios; the app's buttons and shop-runner share it.
public enum Shop {
    public static func start(host: String, token: String, debug: Bool = false) {
        let config = PostHogConfig(projectToken: token, host: host)
        config.flushAt = 1
        config.flushIntervalSeconds = 1
        config.debug = debug
        PostHogSDK.shared.setup(config)
    }

    public static func addToCart() {
        PostHogSDK.shared.capture("add_to_cart", properties: ["product": "Oxtrail mug", "price": 12])
    }

    public static func signIn(email: String) {
        PostHogSDK.shared.identify(email, userProperties: ["email": email])
    }

    public static func flush() {
        PostHogSDK.shared.flush()
    }
}
