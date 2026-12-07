plugins {
    // 本机 Gradle 是 8.4，AGP 8.3.x 与之匹配；升级 AGP 需要同步升级 Gradle
    id("com.android.application") version "8.3.2" apply false
    id("org.jetbrains.kotlin.android") version "1.9.24" apply false
}
