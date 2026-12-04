package com.oxtrail.shop

import android.app.Application
import android.os.Looper
import androidx.test.core.app.ApplicationProvider
import com.posthog.PostHog
import com.posthog.android.PostHogAndroid
import com.posthog.android.PostHogAndroidConfig
import com.posthog.surveys.OnPostHogSurveyClosed
import com.posthog.surveys.OnPostHogSurveyResponse
import com.posthog.surveys.OnPostHogSurveyShown
import com.posthog.surveys.PostHogDisplaySurvey
import com.posthog.surveys.PostHogSurveyResponse
import com.posthog.surveys.PostHogSurveysDelegate
import org.junit.Assume.assumeTrue
import org.junit.Test
import org.junit.runner.RunWith
import org.robolectric.RobolectricTestRunner
import org.robolectric.Shadows.shadowOf
import org.robolectric.annotation.Config
import java.net.URI
import java.time.Duration

/** A surveys delegate that draws nothing: it keeps what posthog-android hands it, for the test to answer. */
private class RecordingDelegate : PostHogSurveysDelegate {
    class Rendered(
        val survey: PostHogDisplaySurvey,
        val shown: OnPostHogSurveyShown,
        val respond: OnPostHogSurveyResponse,
        val closed: OnPostHogSurveyClosed,
    )

    @Volatile var rendered: Rendered? = null

    override fun renderSurvey(
        survey: PostHogDisplaySurvey,
        onSurveyShown: OnPostHogSurveyShown,
        onSurveyResponse: OnPostHogSurveyResponse,
        onSurveyClosed: OnPostHogSurveyClosed,
    ) {
        rendered = Rendered(survey, onSurveyShown, onSurveyResponse, onSurveyClosed)
    }

    override fun cleanupSurveys() {}
}

/**
 * Answers SURVEY_ID, a launched popover of a rating and an open question, as posthog-android hands it to a
 * surveys delegate: shown, rated 4, then the text in SURVEY_ANSWER. Sends to OXTRAIL_HOST with OXTRAIL_TOKEN.
 */
@RunWith(RobolectricTestRunner::class)
@Config(application = Application::class, sdk = [35])
class SurveyRunner {
    @Test
    fun survey() {
        val host = System.getenv("OXTRAIL_HOST")
        val token = System.getenv("OXTRAIL_TOKEN")
        val surveyId = System.getenv("SURVEY_ID")
        assumeTrue(
            "set OXTRAIL_HOST, OXTRAIL_TOKEN and SURVEY_ID to run",
            !host.isNullOrEmpty() && !token.isNullOrEmpty() && !surveyId.isNullOrEmpty(),
        )
        val delegate = RecordingDelegate()
        val config = PostHogAndroidConfig(projectToken = token!!, host = host!!)
        config.flushAt = 1
        config.debug = System.getenv("POSTHOG_DEBUG") == "1"
        config.surveysConfig.surveysDelegate = delegate
        PostHogAndroid.setup(ApplicationProvider.getApplicationContext(), config)

        fun aSecond() {
            shadowOf(Looper.getMainLooper()).idleFor(Duration.ofSeconds(1))
            Thread.sleep(1_000)
        }
        // The survey comes with the remote config, and is handed over on the main looper.
        val deadline = System.nanoTime() + Duration.ofSeconds(60).toNanos()
        while (delegate.rendered == null) {
            check(System.nanoTime() < deadline) { "posthog-android handed no survey to the delegate within 60 s" }
            aSecond()
        }
        val rendered = delegate.rendered!!
        check(rendered.survey.id == surveyId) { "the delegate got survey ${rendered.survey.id}, not $surveyId" }
        check(rendered.survey.questions.size == 2) { "the survey has ${rendered.survey.questions.size} questions, not 2" }

        rendered.shown(rendered.survey)
        val next = rendered.respond(rendered.survey, 0, PostHogSurveyResponse.Rating(4))
        check(next?.questionIndex == 1 && !next.isSurveyCompleted) { "after the rating, no second question" }
        val last = rendered.respond(rendered.survey, 1, PostHogSurveyResponse.Text(System.getenv("SURVEY_ANSWER") ?: "From Android"))
        check(last?.isSurveyCompleted == true) { "after the open question, the survey isn't complete" }
        rendered.closed(rendered.survey)

        // posthog-android says nothing when its queue is sent: the e2e proxy at OXTRAIL_DELIVERED says what Oxtrail accepted.
        val delivered = System.getenv("OXTRAIL_DELIVERED")
        if (delivered == null) {
            // Nothing can confirm delivery without the proxy: flush for a few seconds.
            repeat(5) {
                PostHog.flush()
                aSecond()
            }
            return
        }
        val sent = System.nanoTime() + Duration.ofMinutes(2).toNanos()
        while (true) {
            PostHog.flush()
            val report = runCatching { URI(delivered).toURL().readText() }.getOrElse { "no answer from $delivered: $it" }
            if (report == "delivered") break
            check(System.nanoTime() < sent) { "posthog-android hasn't delivered the survey's events within 2 minutes: $report" }
            aSecond()
        }
    }
}
