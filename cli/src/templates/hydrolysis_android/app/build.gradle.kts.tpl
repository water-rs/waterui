plugins {
    id("com.android.application")
    // --- begin waterui gradle plugins ---
    // --- end waterui gradle plugins ---
}

// =============================================================================
// WaterUI Rust Build Integration
// =============================================================================
// This task builds the Rust library for all Android targets using `water build`.
// It runs before the Android build and copies the .so files to jniLibs.
//
// When invoked by `water run`, the Rust build is skipped (water run already
// builds the library). Set WATERUI_SKIP_RUST_BUILD=1 to skip.

// Skip Rust build when invoked by `water run`
val skipRustBuild = System.getenv("WATERUI_SKIP_RUST_BUILD") == "1"

// Android ABI to water CLI architecture mapping
val abiToArch = mapOf(
    "arm64-v8a" to "arm64",
    "armeabi-v7a" to "armv7",
    "x86_64" to "x86-64",
    "x86" to "x86"
)

// Default ABIs to build (can be overridden by setting WATERUI_ANDROID_ABIS env var)
val targetAbis = (System.getenv("WATERUI_ANDROID_ABIS") ?: "arm64-v8a,x86_64")
    .split(",")
    .map { it.trim() }
    .filter { it.isNotEmpty() }

// Resolve the user project root from the generated backend project location.
val projectRoot = rootProject.projectDir.resolve("{{ ctx.hydrolysis_android_project_root() }}").canonicalFile

// Determine build type from Gradle's build variant
val isRelease = gradle.startParameter.taskNames.any {
    it.contains("Release", ignoreCase = true)
}

// Create build tasks only when not invoked by `water run`
val buildRustTasks = if (skipRustBuild) {
    logger.lifecycle("Skipping Rust build (managed by water run)")
    emptyList()
} else {
    targetAbis.mapNotNull { abi ->
        val arch = abiToArch[abi] ?: run {
            logger.warn("Unknown ABI: $abi, skipping")
            return@mapNotNull null
        }

        tasks.register<Exec>("buildRust_$abi") {
            description = "Build WaterUI Rust library for $abi"
            group = "build"

            workingDir = projectRoot

            val waterCmd = if (System.getProperty("os.name").lowercase().contains("windows")) {
                listOf("cmd", "/c", "water")
            } else {
                listOf("water")
            }

            // Output directory for this ABI's library
            val outputDir = file("src/main/jniLibs/$abi")

            val args = mutableListOf<String>()
            args.addAll(waterCmd)
            args.add("build")
            args.add("--platform")
            args.add("android")
            args.add("--backend")
            args.add("hydrolysis")
            args.add("--arch")
            args.add(arch)
            args.add("--path")
            args.add(projectRoot.absolutePath)
            args.add("--output-dir")
            args.add(outputDir.absolutePath)

            if (isRelease) {
                args.add("--release")
            }

            commandLine = args

            // Always run - Cargo handles incremental builds internally
            outputs.upToDateWhen { false }
        }
    }
}

// Umbrella task that builds all targets
val buildRustLibraries = tasks.register("buildRustLibraries") {
    description = "Build WaterUI Rust libraries for all Android targets"
    group = "build"
    if (!skipRustBuild) {
        dependsOn(buildRustTasks)
    }
}

// Hook into Android build - run Rust build before compiling
tasks.matching { it.name.startsWith("compile") && it.name.contains("Kotlin") }.configureEach {
    dependsOn(buildRustLibraries)
}

// Also run before native library packaging
tasks.matching { it.name.startsWith("merge") && it.name.contains("JniLibFolders") }.configureEach {
    dependsOn(buildRustLibraries)
}

// =============================================================================

android {
    namespace = "{{ ctx.android_package_name() }}"
    compileSdk = 37

    defaultConfig {
        applicationId = "{{ ctx.android_package_name() }}"
        minSdk = {{ ctx.hydrolysis_android_min_api_level() }}
        targetSdk = 37
        versionCode = 1
        versionName = "1.0"

        // Filter ABIs to include only the ones we're building for
        // This is set by the CLI via WATERUI_ANDROID_ABIS environment variable
        ndk {
            abiFilters += targetAbis
        }
    }

{% if let Some(signing) = ctx.android_signing() %}
    // Signing from `[signing.android]` in Water.toml. The passwords are
    // read from the environment at build time and never written to the project.
    signingConfigs {
{% if let Some(debug) = signing.debug %}
        getByName("debug") {
            storeFile = projectRoot.resolve("{{ debug.keystore }}")
            keyAlias = "{{ debug.key_alias }}"
            storePassword = System.getenv("{{ debug.store_password_env }}")
            keyPassword = System.getenv("{{ debug.key_password_env }}")
        }
{% endif %}
{% if let Some(release) = signing.release %}
        create("release") {
            storeFile = projectRoot.resolve("{{ release.keystore }}")
            keyAlias = "{{ release.key_alias }}"
            storePassword = System.getenv("{{ release.store_password_env }}")
            keyPassword = System.getenv("{{ release.key_password_env }}")
        }
{% endif %}
    }
{% endif %}
    buildTypes {
{% if let Some(signing) = ctx.android_signing() %}{% if signing.debug.is_some() %}
        debug {
            signingConfig = signingConfigs.getByName("debug")
        }
{% endif %}{% endif %}
        release {
{% if let Some(signing) = ctx.android_signing() %}{% if signing.release.is_some() %}
            if (System.getenv("{{ signing.unsigned_env }}") != "1") {
                signingConfig = signingConfigs.getByName("release")
            }
{% endif %}{% endif %}
            isMinifyEnabled = true
            isShrinkResources = true
            proguardFiles(getDefaultProguardFile("proguard-android-optimize.txt"), "proguard-rules.pro")
        }
    }
    buildFeatures {
        // `BuildConfig.DEBUG` gates the dev-server URL intent extra.
        buildConfig = true
    }
    compileOptions {
        sourceCompatibility = JavaVersion.VERSION_{{ ctx.android_jdk_version() }}
        targetCompatibility = JavaVersion.VERSION_{{ ctx.android_jdk_version() }}
    }
    sourceSets {
        getByName("main") {
            jniLibs.directories.add("src/main/jniLibs")
        }
    }
    packaging {
        resources {
            excludes += "/META-INF/{AL2.0,LGPL2.1}"
        }
    }
}

dependencies {
    // --- begin waterui android classpath dependencies ---
    // --- end waterui android classpath dependencies ---

    // The host and painter come from the pinned checkout this project
    // `includeBuild`s; the substitutions are declared in settings.gradle.kts.
    implementation("dev.waterui.hydrolysis:host")
    implementation("{{ ctx.hydrolysis_android_painter_dependency() }}")
{% if ctx.hydrolysis_android_has_system_webview()? %}    // The system-WebView bridge, from the same pinned checkout.
    implementation("dev.waterui.hydrolysis:webview")
{% endif %}

    implementation("androidx.core:core-ktx:1.19.0")
    // The launch screen: the platform SplashScreen API on 31+, backported below.
    implementation("androidx.core:core-splashscreen:1.2.0")
    // `MainActivity` extends `HydrolysisActivity`, a ComponentActivity.
    implementation("androidx.activity:activity-ktx:1.13.0")
}