package com.oxtrail.shop

import android.content.Context
import com.posthog.PostHog
import com.posthog.android.PostHogAndroid
import com.posthog.android.PostHogAndroidConfig
import io.sentry.Sentry
import io.sentry.android.core.SentryAndroid
import io.sentry.protocol.User

/** What the shop sends to Oxtrail, through posthog-android and Sentry's Android SDK as any app would use them. */
object Shop {
    /**
     * With `replay`, posthog-android records screenshots when the project's remote config asks it to.
     * An empty `sentryDsn` leaves Sentry off.
     */
    fun start(
        context: Context,
        host: String,
        token: String,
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

    fun addToCart() {
        PostHog.capture("add_to_cart", properties = mapOf("product" to "Oxtrail mug", "price" to 12))
        PostHog.logger.info("Added to cart", mapOf("product" to "Oxtrail mug"))
    }

    /** Always fails, as the payment provider is down: the failure goes to PostHog and to Sentry. */
    fun checkOut() {
        try {
            chargeCard()
        } catch (error: IllegalStateException) {
            PostHog.captureException(error)
            Sentry.captureException(error)
        }
    }

    fun signIn(email: String) {
        PostHog.identify(email, userProperties = mapOf("email" to email))
        shareUser()
    }

    fun flush() {
        PostHog.flush()
        Sentry.flush(5_000)
    }

    /** Stands for a payment provider that is down. */
    private fun chargeCard(): Nothing = throw IllegalStateException("Payment provider unreachable")
}
