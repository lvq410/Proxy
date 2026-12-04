plugins {
    id("com.android.application")
    id("org.jetbrains.kotlin.android")
}

android {
    namespace = "com.lv.proxy"
    compileSdk = 34

    defaultConfig {
        applicationId = "com.lv.proxy"
        minSdk = 24
        targetSdk = 34
        versionCode = 2000000
        versionName = "2.0.0"
        // 目前只出 arm64；32 位机器需要在 NDK 里另外编一个 target 再放进 assets
        ndk {
            abiFilters += listOf("arm64-v8a")
        }
    }

    buildTypes {
        debug {
            isMinifyEnabled = false
            // 调试包允许 run-as，便于把日志/配置捞出来
            isDebuggable = true
        }
        release {
            isMinifyEnabled = false
            // 这个 App 只给自己用，保留 debuggable 以便 adb run-as 排障。
            // 若要分发给他人，把这里改成 false 并去掉 proxy123 的默认签名。
            isDebuggable = true
            proguardFiles(
                getDefaultProguardFile("proguard-android-optimize.txt"),
                "proguard-rules.pro"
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

    // assets 里的二进制不能被压缩：APK 的压缩会破坏可执行文件
    androidResources {
        noCompress += listOf("proxy")
    }

    packaging {
        resources {
            excludes += "/META-INF/{AL2.0,LGPL2.1}"
        }
    }

    // 签名：默认用 debug key，方便直接安装调试
    signingConfigs {
        create("simple") {
            storeFile = file("keystore/simple.jks")
            storePassword = "proxy123"
            keyAlias = "proxy"
            keyPassword = "proxy123"
        }
    }
    buildTypes.getByName("release") {
        signingConfig = signingConfigs.getByName("simple")
    }
}

dependencies {
    implementation("androidx.core:core-ktx:1.13.1")
    implementation("androidx.appcompat:appcompat:1.7.0")
    implementation("com.google.android.material:material:1.12.0")
}
