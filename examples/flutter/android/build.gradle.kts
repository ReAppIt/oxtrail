allprojects {
    repositories {
        google()
        // Google's mirror of Maven Central first: Maven Central rate-limits CI runners.
        maven("https://maven-central.storage-download.googleapis.com/maven2/")
        mavenCentral()
    }
}

// posthog_flutter asks for any posthog-android 4.x: every project, the plugin's own build too, gets the one examples/android pins.
subprojects {
    listOf("com.android.application", "com.android.library").forEach { android ->
        plugins.withId(android) {
            dependencies.constraints.add("implementation", "com.posthog:posthog-android:4.2.2")
        }
    }
}

val newBuildDir: Directory =
    rootProject.layout.buildDirectory
        .dir("../../build")
        .get()
rootProject.layout.buildDirectory.value(newBuildDir)

subprojects {
    val newSubprojectBuildDir: Directory = newBuildDir.dir(project.name)
    project.layout.buildDirectory.value(newSubprojectBuildDir)
}
subprojects {
    project.evaluationDependsOn(":app")
}

tasks.register<Delete>("clean") {
    delete(rootProject.layout.buildDirectory)
}
