plugins {
    id("com.android.application")
}

android {
    namespace = "com.oxtrail.shop"
    compileSdk = 36

    defaultConfig {
        applicationId = "com.oxtrail.shop"
        minSdk = 24
        targetSdk = 36
        versionCode = 1
        versionName = "1.0"
        // `./gradlew installDebug -PoxtrailHost=… -PoxtrailToken=phc_… -PsentryDsn=… -PrunId=…` points the app at your server;
        // `-PflagsUser=…` makes it read tests/e2e/flags.ts' flags as that user at launch.
        val host = providers.gradleProperty("oxtrailHost").getOrElse("http://10.0.2.2:8000")
        val token = providers.gradleProperty("oxtrailToken").getOrElse("")
        val sentryDsn = providers.gradleProperty("sentryDsn").getOrElse("")
        val runId = providers.gradleProperty("runId").getOrElse("manual")
        val flagsUser = providers.gradleProperty("flagsUser").getOrElse("")
        buildConfigField("String", "OXTRAIL_HOST", "\"$host\"")
        buildConfigField("String", "OXTRAIL_TOKEN", "\"$token\"")
        buildConfigField("String", "SENTRY_DSN", "\"$sentryDsn\"")
        buildConfigField("String", "RUN_ID", "\"$runId\"")
        buildConfigField("String", "FLAGS_USER", "\"$flagsUser\"")
    }

    buildFeatures {
        buildConfig = true
    }

    compileOptions {
        sourceCompatibility = JavaVersion.VERSION_17
        targetCompatibility = JavaVersion.VERSION_17
    }

    testOptions {
        unitTests.isIncludeAndroidResources = true
        unitTests.all { test ->
            // The runner sends events to whatever OXTRAIL_HOST is, so it never counts as up to date.
            test.outputs.upToDateWhen { false }
            // Robolectric fetches its Android from Maven Central at run time; the mirror is kinder to CI.
            test.systemProperty("robolectric.dependency.repo.url", "https://maven-central.storage-download.googleapis.com/maven2/")
            test.testLogging {
                events("failed")
                showStandardStreams = true
                exceptionFormat = org.gradle.api.tasks.testing.logging.TestExceptionFormat.FULL
                // Also under --quiet, as the e2e spec runs it: a failed runner says why.
                quiet {
                    events("failed")
                    exceptionFormat = org.gradle.api.tasks.testing.logging.TestExceptionFormat.FULL
                }
            }
        }
    }
}

dependencies {
    implementation("com.posthog:posthog-android:4.2.2")
    implementation("io.sentry:sentry-android:8.65.0")

    testImplementation("junit:junit:4.13.2")
    testImplementation("androidx.test:core:1.7.0")
    testImplementation("org.robolectric:robolectric:4.18.1")
}
