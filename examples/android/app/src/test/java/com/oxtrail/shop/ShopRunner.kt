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
            // Long enough for a send refused while Oxtrail is unreachable to be retried.
            repeat(10) {
                Shop.flush()
                shadowOf(Looper.getMainLooper()).idleFor(java.time.Duration.ofSeconds(1))
                Thread.sleep(1_000)
            }
        }
    }
}
