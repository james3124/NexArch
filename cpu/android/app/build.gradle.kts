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
            if (project.hasProperty("signingStoreFile")) {
                storeFile = file(project.property("signingStoreFile") as String)
                storePassword = project.property("signingStorePassword") as String
                keyAlias = project.property("signingKeyAlias") as String
                keyPassword = project.property("signingKeyPassword") as String
            }
        }
    }

    buildTypes {
        release {
            signingConfig = signingConfigs.getByName("release")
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
// libraries. Skip with `-PskipCargo` when the .so was copied in by hand.
if (!project.hasProperty("skipCargo")) {
    val repoRoot = rootProject.projectDir.parentFile
    val cargoNdk = tasks.register<Exec>("cargoNdk") {
        group = "build"
        description = "Builds nexarch-android-bridge for arm64-v8a with cargo-ndk"
        workingDir = repoRoot
        // 16 KB page-size alignment for newer devices (plan §18.4).
        environment("RUSTFLAGS", "-C link-arg=-Wl,-z,max-page-size=16384")
        commandLine(
            "cargo", "ndk",
            "-t", "arm64-v8a",
            "-o", "android/app/src/main/jniLibs",
            "build", "--release", "-p", "nexarch-android-bridge",
        )
    }
    tasks.named("preBuild") { dependsOn(cargoNdk) }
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
    ksp(libs.androidx.room.compiler)
    debugImplementation(libs.androidx.compose.ui.tooling)
    testImplementation(libs.junit)
    testImplementation(libs.robolectric)
    testImplementation(libs.androidx.test.core)
    androidTestImplementation(libs.androidx.test.ext.junit)
}

ksp {
    arg("room.schemaLocation", "$projectDir/schemas")
}
