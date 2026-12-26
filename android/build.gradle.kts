plugins {
    id("com.android.library") version "9.5.3" apply false
    id("com.android.application") version "9.5.3" apply false
    // Decides which Kotlin the Android plugin uses. The compiler of Compose has to be of the same.
    id("org.jetbrains.kotlin.android") version "2.4.21" apply false
    id("org.jetbrains.kotlin.plugin.compose") version "2.4.21" apply false
}

subprojects {
    tasks.withType<Test>().configureEach {
        // The tests run on this computer, with its own build of the library and a real server.
        val programs = rootDir.resolve("../target/debug").canonicalPath
        systemProperty("jna.library.path", programs)
        systemProperty("kybisis.programs", programs)
        testLogging {
            events("passed", "skipped", "failed")
            exceptionFormat = org.gradle.api.tasks.testing.logging.TestExceptionFormat.FULL
        }
    }
}
