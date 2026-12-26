plugins {
    id("com.android.library") version "9.5.3"
}

android {
    namespace = "io.github.danzig666.kybisis"
    compileSdk = 36
    defaultConfig {
        minSdk = 26
        consumerProguardFiles("consumer-rules.pro")
    }
}

dependencies {
    // Calls the Rust library.
    api("net.java.dev.jna:jna:5.19.1@aar")
    testImplementation("net.java.dev.jna:jna:5.19.1")
    testImplementation("junit:junit:4.13.2")
}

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
