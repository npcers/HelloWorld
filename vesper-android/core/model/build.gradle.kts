plugins {
    id("org.jetbrains.kotlin.jvm")
}

kotlin {
    jvmToolchain(17)
}

dependencies {
    testImplementation("org.junit.jupiter:junit-jupiter:5.10.2")
    testRuntimeOnly("org.junit.platform:junit-platform-launcher")
}

tasks.test {
    useJUnitPlatform()
    // 纯逻辑单测：不依赖 Android SDK，可在任何 JVM 上跑
    testLogging {
        events("passed", "skipped", "failed")
        showStandardStreams = false
    }
}