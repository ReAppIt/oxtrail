package com.oxtrail.shop

import android.app.Application
import android.os.Looper
import android.widget.Button
import android.widget.EditText
import androidx.test.core.app.ActivityScenario
import androidx.test.core.app.ApplicationProvider
import org.junit.Assume.assumeTrue
import org.junit.Test
import org.junit.runner.RunWith
import org.robolectric.RobolectricTestRunner
import org.robolectric.Shadows.shadowOf
import org.robolectric.annotation.Config
import org.robolectric.shadows.ShadowLog
import java.net.URI
import java.time.Duration

/**
 * Taps through the shop on the JVM (Robolectric, no emulator) as maestro/shop.yaml does on a device, sending to
 * OXTRAIL_HOST with OXTRAIL_TOKEN, tagged with RUN_ID, and the failed checkout to Sentry's SDK with SENTRY_DSN.
 */
@RunWith(RobolectricTestRunner::class)
@Config(application = Application::class, sdk = [35])
class ShopRunner {
    @Test
    fun shop() {
        val host = System.getenv("OXTRAIL_HOST")
        val token = System.getenv("OXTRAIL_TOKEN")
        assumeTrue("set OXTRAIL_HOST and OXTRAIL_TOKEN to run", !host.isNullOrEmpty() && !token.isNullOrEmpty())
        val run = System.getenv("RUN_ID") ?: System.currentTimeMillis().toString(36)
        val debug = System.getenv("POSTHOG_DEBUG") == "1"
        if (debug) ShadowLog.stream = System.err

        Shop.start(ApplicationProvider.getApplicationContext(), host!!, token!!, run, System.getenv("SENTRY_DSN") ?: "", debug)
        ActivityScenario.launch(MainActivity::class.java).use { scenario ->
            scenario.onActivity { activity ->
                fun tap(id: Int) = activity.findViewById<Button>(id).performClick()
                tap(R.id.add_to_cart)
                tap(R.id.view_cart)
                tap(R.id.check_out)
                activity.findViewById<EditText>(R.id.email).setText("android-$run@example.com")
                tap(R.id.sign_in)
                tap(R.id.link_card)
                tap(R.id.shop_for_company)
                tap(R.id.add_to_cart)
                tap(R.id.sign_out)
                tap(R.id.add_to_cart)
            }
            fun aSecond() {
                shadowOf(Looper.getMainLooper()).idleFor(Duration.ofSeconds(1))
                Thread.sleep(1_000)
            }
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
            val deadline = System.nanoTime() + Duration.ofMinutes(2).toNanos()
            while (true) {
                Shop.flush()
                val report = runCatching { URI(delivered).toURL().readText() }.getOrElse { "no answer from $delivered: $it" }
                if (report == "delivered") break
                check(System.nanoTime() < deadline) { "posthog-android hasn't delivered the shop within 2 minutes: $report" }
                aSecond()
            }
        }
    }
}
