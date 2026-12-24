plugins {
    alias(libs.plugins.android.application)
    alias(libs.plugins.kotlin.android)
    alias(libs.plugins.kotlin.compose)
}

// Only the released APK looks for updates, so it never replaces one built from someone's own source. The same
// variable as on the desktop.
val oficial = System.getenv("MKV_LIVE_OFICIAL") == "1"

android {
    namespace = "com.n0.irohlive.demo"
    compileSdk = 35

    defaultConfig {
        // The namespace stays com.n0.irohlive.demo: the JNI symbol names depend on it.
        applicationId = "com.mkv.live"
        minSdk = 26
        targetSdk = 34
        versionCode = 5
        versionName = "1.0.0"
        buildConfigField("boolean", "OFFICIAL", "$oficial")
        // `scripts/assinar.sh` reads this from the manifest: R8 drops the field above.
        manifestPlaceholders["compilacao"] = if (oficial) "oficial" else "propria"
        // REQUEST_INSTALL_PACKAGES up to this API level: none of ours in a build that does not update itself.
        manifestPlaceholders["instalarAte"] = if (oficial) 10000 else 1

        ndk {
            // arm64-v8a only: a handset. Gradle packages whichever `.so` files are
            // present under `src/main/jniLibs`.
            abiFilters += listOf("arm64-v8a")
        }
    }

    buildTypes {
        release {
            // Without R8 the dex ships all of Compose. The default rules keep `native` methods and their class by name.
            isMinifyEnabled = true
            isShrinkResources = true
            proguardFiles(getDefaultProguardFile("proguard-android-optimize.txt"))
            // The key every installed copy already has: another one would force an uninstall first.
            // shortcut: the debug key of the PC that builds the release (~/.android/debug.keystore, back it up), own key if the app goes to a store.
            signingConfig = signingConfigs.getByName("debug")
        }
    }

    // The release lint needs artifacts the offline build does not have.
    lint {
        checkReleaseBuilds = false
    }

    buildFeatures {
        compose = true
        // The code screen shows the version.
        buildConfig = true
    }

    compileOptions {
        sourceCompatibility = JavaVersion.VERSION_17
        targetCompatibility = JavaVersion.VERSION_17
    }

    kotlinOptions {
        jvmTarget = "17"
    }
}

dependencies {
    implementation(libs.core.ktx)
    implementation(libs.lifecycle.runtime)
    implementation(libs.coroutines.android)

    implementation(libs.activity.compose)
    implementation(platform(libs.compose.bom))
    implementation(libs.compose.ui)
    implementation(libs.compose.ui.graphics)
    implementation(libs.compose.material3)

    testImplementation(libs.junit)
}
