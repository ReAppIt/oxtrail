package com.oxtrail.shop

import android.app.Application
import android.os.Looper
import androidx.test.core.app.ApplicationProvider
import org.junit.Assume.assumeTrue
import org.junit.Test
import org.junit.runner.RunWith
import org.robolectric.RobolectricTestRunner
import org.robolectric.Shadows.shadowOf
import org.robolectric.annotation.Config
import java.net.URI
import java.time.Duration
import java.util.concurrent.atomic.AtomicBoolean

/**
 * Reads the flags tests/e2e/flags.ts makes, as DISTINCT_ID, through posthog-android against OXTRAIL_HOST with
 * OXTRAIL_TOKEN, and reports them as `flags_read`.
 */
@RunWith(RobolectricTestRunner::class)
@Config(application = Application::class, sdk = [35])
class FlagsRunner {
    @Test
    fun flags() {
        val host = System.getenv("OXTRAIL_HOST")
        val token = System.getenv("OXTRAIL_TOKEN")
        val user = System.getenv("DISTINCT_ID")
        assumeTrue(
            "set OXTRAIL_HOST, OXTRAIL_TOKEN and DISTINCT_ID to run",
            !host.isNullOrEmpty() && !token.isNullOrEmpty() && !user.isNullOrEmpty(),
        )
        Shop.start(ApplicationProvider.getApplicationContext(), host!!, token!!, "flags", "", System.getenv("POSTHOG_DEBUG") == "1")

        fun aSecond() {
            shadowOf(Looper.getMainLooper()).idleFor(Duration.ofSeconds(1))
            Thread.sleep(1_000)
        }
        val loaded = AtomicBoolean(false)
        Shop.loadFlags(user!!) { loaded.set(true) }
        val deadline = System.nanoTime() + Duration.ofSeconds(60).toNanos()
        while (!loaded.get()) {
            check(System.nanoTime() < deadline) { "posthog-android loaded no flags within 60 s" }
            aSecond()
        }
        Shop.reportFlags()

        // posthog-android says nothing when its queue is sent: the e2e proxy at OXTRAIL_DELIVERED says what Oxtrail accepted.
        val delivered = System.getenv("OXTRAIL_DELIVERED")
        if (delivered == null) {
            // Nothing can confirm delivery without the proxy: flush for a few seconds.
            repeat(5) {
                Shop.flush()
                aSecond()
            }
            return
        }
        val sent = System.nanoTime() + Duration.ofMinutes(2).toNanos()
        while (true) {
            Shop.flush()
            val report = runCatching { URI(delivered).toURL().readText() }.getOrElse { "no answer from $delivered: $it" }
            if (report == "delivered") break
            check(System.nanoTime() < sent) { "posthog-android hasn't delivered flags_read within 2 minutes: $report" }
            aSecond()
        }
    }
}
