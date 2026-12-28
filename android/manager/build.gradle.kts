plugins {
    id("com.android.application")
    id("org.jetbrains.kotlin.plugin.compose")
}

fun given(name: String): String? = System.getenv(name)?.takeIf { it.isNotBlank() }

android {
    namespace = "io.github.danzig666.kybisis.manager"
    compileSdk {
        version = release(37) { minorApiLevel = 1 }
    }
    defaultConfig {
        applicationId = "io.github.danzig666.kybisis.manager"
        minSdk = 26
        targetSdk = 37
        // Android installs a newer version over an older one, and never the other way round.
        versionCode = given("KYBISIS_BUILD")?.toInt() ?: 1
        versionName = "0.1"
    }
    buildFeatures { compose = true }
    signingConfigs {
        given("KYBISIS_KEYSTORE")?.let { path ->
            create("own") {
                storeFile = file(path)
                storeType = "pkcs12"
                storePassword = given("KYBISIS_KEYSTORE_PASSWORD")
                keyAlias = "kybisis"
                keyPassword = given("KYBISIS_KEYSTORE_PASSWORD")
            }
        }
    }
    buildTypes {
        release {
            isMinifyEnabled = true
            proguardFiles(getDefaultProguardFile("proguard-android-optimize.txt"))
            // The key for tests is another one on each computer, so such a build does not replace an installed one.
            signingConfig = signingConfigs.findByName("own") ?: signingConfigs.getByName("debug")
        }
    }
    testOptions { unitTests.isIncludeAndroidResources = true }
    sourceSets { getByName("test") { kotlin.srcDir("../testing") } }
}

dependencies {
    implementation(project(":panel"))
    val compose = platform("androidx.compose:compose-bom:2026.12.00")
    implementation(compose)
    implementation("androidx.compose.material3:material3")
    implementation("androidx.activity:activity-compose:1.13.1")
    implementation("androidx.lifecycle:lifecycle-viewmodel-compose:2.11.1")

    debugImplementation("androidx.compose.ui:ui-test-manifest")
    testImplementation(compose)
    testImplementation("androidx.compose.ui:ui-test-junit4")
    testImplementation("org.robolectric:robolectric:4.18.1")
    testImplementation("net.java.dev.jna:jna:5.19.1")
    testImplementation("junit:junit:4.13.2")
}
