package com.oxtrail.shop

import android.content.Context
import com.posthog.PostHog
import com.posthog.android.PostHogAndroid
import com.posthog.android.PostHogAndroidConfig

/** What the shop sends to Oxtrail, through posthog-android as any app would use it. */
object Shop {
    /** With `replay`, posthog-android records screenshots when the project's remote config asks it to. */
    fun start(context: Context, host: String, token: String, debug: Boolean = false, replay: Boolean = false) {
        val config = PostHogAndroidConfig(projectToken = token, host = host)
        config.flushAt = 1
        config.debug = debug
        config.sessionReplay = replay
        config.logs.serviceName = "android-shop"
        config.logs.flushAt = 1
        PostHogAndroid.setup(context, config)
    }

    fun addToCart() {
        PostHog.capture("add_to_cart", properties = mapOf("product" to "Oxtrail mug", "price" to 12))
        PostHog.logger.info("Added to cart", mapOf("product" to "Oxtrail mug"))
    }

    fun signIn(email: String) {
        PostHog.identify(email, userProperties = mapOf("email" to email))
    }

    fun flush() {
        PostHog.flush()
    }
}
