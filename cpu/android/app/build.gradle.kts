plugins {
    alias(libs.plugins.android.application)
    alias(libs.plugins.kotlin.android)
    alias(libs.plugins.kotlin.compose)
    alias(libs.plugins.ksp)
}

android {
    namespace = "dev.nexarch"
    compileSdk = 35

    defaultConfig {
        applicationId = "dev.nexarch"
        minSdk = 26
        targetSdk = 35
        versionCode = 1
        versionName = "0.1.0"
        testInstrumentationRunner = "androidx.test.runner.AndroidJUnitRunner"

        ndk {
            // The engine is aarch64-only; there is no 32-bit fallback.
            abiFilters += listOf("arm64-v8a")
        }
    }

    // Must be declared before buildTypes, which looks this config up by name.
    signingConfigs {
        create("release") {
            // Injected from CI secrets / local properties; absent
            // values leave the config empty and AGP ships unsigned.
            // All four properties must be present (partial sets are
            // ignored rather than failing configuration).
            val signingProps = listOf(
                "signingStoreFile", "signingStorePassword",
                "signingKeyAlias", "signingKeyPassword",
            )
            if (signingProps.all { project.hasProperty(it) }) {
                storeFile = file(project.property("signingStoreFile") as String)
                storePassword = project.property("signingStorePassword") as String
                keyAlias = project.property("signingKeyAlias") as String
                keyPassword = project.property("signingKeyPassword") as String
            } else if (project.hasProperty("debugSigning")) {
                // §18.4 local fallback: ~/.android/debug.keystore,
                // only when explicitly requested with -PdebugSigning.
                storeFile = file(
                    System.getProperty("user.home") + "/.android/debug.keystore",
                )
                storePassword = "android"
                keyAlias = "androiddebugkey"
                keyPassword = "android"
            }
        }
    }

    buildTypes {
        release {
            // Attach the signing config only when it is populated;
            // an assigned-but-empty config makes packageRelease fail
            // ("missing required property storeFile"), while no
            // config at all ships the planned unsigned artifact
            // (§18.5: unsigned until signing lands).
            val releaseSigning = signingConfigs.getByName("release")
            if (releaseSigning.storeFile != null) {
                signingConfig = releaseSigning
            }
            isMinifyEnabled = true
            isShrinkResources = true
            proguardFiles(
                getDefaultProguardFile("proguard-android-optimize.txt"),
                "proguard-rules.pro",
            )
        }
    }

    compileOptions {
        sourceCompatibility = JavaVersion.VERSION_17
        targetCompatibility = JavaVersion.VERSION_17
    }

    kotlinOptions {
        jvmTarget = "17"
    }

    buildFeatures {
        compose = true
    }

    sourceSets["main"].jniLibs.srcDirs("src/main/jniLibs")
    packaging {
        jniLibs {
            // Load .so directly from the APK (fast install, 16 KB-page safe).
            useLegacyPackaging = false
        }
    }
}

// Build the Rust cdylib with cargo-ndk and drop it where AGP looks for JNI
// libraries. Per-variant (plan §18.3): debug uses the cargo dev profile,
// release uses --release. Skip with `-PskipCargo` when the .so was
// copied in by hand (CI builds it once, then passes -PskipCargo).
if (!project.hasProperty("skipCargo")) {
    val repoRoot = rootProject.projectDir.parentFile
    fun cargoNdkTask(variant: String, release: Boolean) =
        tasks.register<Exec>("cargoNdk$variant") {
            group = "build"
            description = "Builds nexarch-android-bridge for arm64-v8a ($variant)"
            workingDir = repoRoot
            // 16 KB page-size alignment for newer devices (plan §18.4).
            environment("RUSTFLAGS", "-C link-arg=-Wl,-z,max-page-size=16384")
            val cmd = mutableListOf(
                "cargo", "ndk",
                "-t", "arm64-v8a",
                // -P (capital) = cargo-ndk platform API level; matches
                // minSdk 26 (libnativewindow stub exists only at 26+).
                // Lowercase -p would be the package selector.
                "-P", "26",
                "-o", "android/app/src/main/jniLibs",
                "build",
            )
            if (release) cmd += "--release"
            cmd += listOf("-p", "nexarch-android-bridge")
            commandLine(cmd)
        }
    val debugTask = cargoNdkTask("Debug", release = false)
    val releaseTask = cargoNdkTask("Release", release = true)
    tasks.named("preDebugBuild") { dependsOn(debugTask) }
    tasks.named("preReleaseBuild") { dependsOn(releaseTask) }
}

dependencies {
    implementation(libs.androidx.core.ktx)
    implementation(libs.androidx.activity.compose)
    implementation(libs.androidx.lifecycle.runtime.ktx)
    implementation(libs.androidx.lifecycle.viewmodel.compose)
    implementation(libs.androidx.navigation.compose)
    implementation(platform(libs.androidx.compose.bom))
    implementation(libs.androidx.compose.ui)
    implementation(libs.androidx.compose.material3)
    implementation(libs.kotlinx.coroutines.android)
    implementation(libs.androidx.room.runtime)
    implementation(libs.androidx.room.ktx)
    implementation(libs.androidx.datastore.preferences)
    implementation(libs.androidx.documentfile)
    ksp(libs.androidx.room.compiler)
    debugImplementation(libs.androidx.compose.ui.tooling)
    debugImplementation(libs.androidx.compose.ui.tooling.preview)
    debugImplementation(libs.androidx.compose.ui.test.manifest)
    testImplementation(libs.junit)
    testImplementation(libs.robolectric)
    testImplementation(libs.androidx.test.core)
    androidTestImplementation(libs.androidx.test.ext.junit)
    // The BOM platform on implementation does not constrain the
    // androidTest configuration; without this ui-test-junit4
    // resolves with an empty version.
    androidTestImplementation(platform(libs.androidx.compose.bom))
    androidTestImplementation(libs.androidx.compose.ui.test.junit4)
}

// room.schemaLocation intentionally unset while exportSchema=false
// (see NexDatabase); re-add together when schema JSONs are committed.
