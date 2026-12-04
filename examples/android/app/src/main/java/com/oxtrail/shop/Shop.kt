package com.oxtrail.shop

import android.content.Context
import android.util.Log
import com.posthog.PostHog
import com.posthog.PostHogFeatureFlagsCallback
import com.posthog.PostHogFeatureFlagsLoaded
import com.posthog.android.PostHogAndroid
import com.posthog.android.PostHogAndroidConfig
import io.sentry.Sentry
import io.sentry.android.core.SentryAndroid
import io.sentry.protocol.User

/** What the shop sends to Oxtrail, through posthog-android and Sentry's Android SDK as any app would use them. */
object Shop {
    private var run = ""

    /**
     * Every event carries `shop_run` = [run]. With `replay`, posthog-android records screenshots when the
     * project's remote config asks it to. An empty `sentryDsn` leaves Sentry off.
     */
    fun start(
        context: Context,
        host: String,
        token: String,
        run: String,
        sentryDsn: String,
        debug: Boolean = false,
        replay: Boolean = false,
    ) {
        val config = PostHogAndroidConfig(projectToken = token, host = host)
        config.flushAt = 1
        config.debug = debug
        config.sessionReplay = replay
        config.logs.serviceName = "android-shop"
        config.logs.flushAt = 1
        PostHogAndroid.setup(context, config)
        this.run = run
        PostHog.register("shop_run", run)

        SentryAndroid.init(context) { options ->
            options.dsn = sentryDsn
            options.isDebug = debug
            // Errors only: no session updates, and no ANR reports from a slow emulator.
            options.isEnableAutoSessionTracking = false
            options.isAnrEnabled = false
        }
        shareUser()
    }

    /** Makes Sentry's user PostHog's distinct ID, so both SDKs' reports count one user. */
    private fun shareUser() {
        Sentry.setUser(User().apply { id = PostHog.distinctId() })
    }

    /** A property of every JSON type but null, which posthog-android's `Map<String, Any>` can't hold. */
    fun addToCart() {
        val properties =
            mapOf(
                "product" to "Oxtrail mug",
                "price" to 12,
                "weight_kg" to 0.5,
                "in_stock" to true,
                "colours" to listOf("orange", "black"),
                "size" to mapOf("height_cm" to 9.5, "handle" to true),
            )
        PostHog.capture("add_to_cart", properties = properties)
        PostHog.logger.info("Added to cart", mapOf("product" to "Oxtrail mug"))
    }

    fun viewCart() {
        PostHog.screen("Cart")
    }

    /** Always fails, as the payment provider is down: the failure goes to PostHog, to Sentry and to logcat. */
    fun checkOut() {
        try {
            chargeCard()
        } catch (error: IllegalStateException) {
            PostHog.captureException(error)
            Sentry.captureException(error)
            PostHog.logger.error("Payment failed", mapOf("reason" to error.message.orEmpty()))
            Log.e("Shop", "Payment failed: ${error.message}")
        }
    }

    fun signIn(email: String) {
        PostHog.identify(
            email,
            userProperties = mapOf("email" to email, "plan" to "pro"),
            userPropertiesSetOnce = mapOf("signup_platform" to "android"),
        )
        PostHog.register("signed_in", true)
        shareUser()
    }

    fun linkLoyaltyCard(email: String) {
        PostHog.alias("loyalty-$email")
    }

    fun shopForCompany() {
        PostHog.group("company", "oxtrail", mapOf("name" to "Oxtrail", "plan" to "enterprise", "seats" to 12))
    }

    /** `reset` forgets the person, the group and the super properties: the run's tag goes back on. */
    fun signOut() {
        PostHog.unregister("signed_in")
        PostHog.logger.warn("Signed out")
        PostHog.reset()
        PostHog.register("shop_run", run)
        shareUser()
    }

    /** Signs [userId] in on the pro plan, as [signIn] does, and calls [loaded] once posthog-android has their flags. */
    fun loadFlags(userId: String, loaded: () -> Unit) {
        PostHog.identify(userId, userProperties = mapOf("plan" to "pro"))
        PostHog.reloadFeatureFlags(
            object : PostHogFeatureFlagsCallback {
                override fun loaded(flags: PostHogFeatureFlagsLoaded) = loaded()
            },
        )
    }

    /** Reports the flags tests/e2e/flags.ts makes as `flags_read`: new-checkout's state and payload, button-color's variant. */
    fun reportFlags() {
        val rollout = PostHog.getFeatureFlagResult("new-checkout")
        val variant = PostHog.getFeatureFlagResult("button-color")
        val properties = mutableMapOf<String, Any>("rollout" to (rollout?.enabled ?: false))
        variant?.variant?.let { properties["variant"] = it }
        rollout?.payload?.let { properties["payload"] = it }
        PostHog.capture("flags_read", properties = properties)
    }

    fun flush() {
        PostHog.flush()
        Sentry.flush(5_000)
    }

    /** Stands for a payment provider that is down. */
    private fun chargeCard(): Nothing = throw IllegalStateException("Payment provider unreachable")
}
