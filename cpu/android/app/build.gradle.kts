plugins {
    id("com.android.application")
    id("org.jetbrains.kotlin.android")
}

android {
    namespace = "dev.cpugfx"
    compileSdk = 35

    defaultConfig {
        applicationId = "dev.cpugfx"
        minSdk = 26
        targetSdk = 35
        versionCode = 1
        versionName = "0.1.0"

        ndk {
            // The engine is aarch64-only; there is no 32-bit fallback.
            abiFilters += listOf("arm64-v8a")
        }
    }

    buildTypes {
        release {
            isMinifyEnabled = false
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

    sourceSets["main"].jniLibs.srcDirs("src/main/jniLibs")
}

// Build the Rust cdylib with cargo-ndk and drop it where AGP looks for JNI
// libraries. Skip with `-PskipCargo` when the .so was copied in by hand.
if (!project.hasProperty("skipCargo")) {
    val repoRoot = rootProject.projectDir.parentFile
    val cargoNdk = tasks.register<Exec>("cargoNdk") {
        group = "build"
        description = "Builds gfx-android for arm64-v8a with cargo-ndk"
        workingDir = repoRoot
        commandLine(
            "cargo", "ndk",
            "-t", "arm64-v8a",
            "-o", "android/app/src/main/jniLibs",
            "build", "--release", "-p", "nexarch-android-bridge", "-p", "gfx-android",
        )
    }
    tasks.named("preBuild") { dependsOn(cargoNdk) }
}
