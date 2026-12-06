pluginManagement {
    repositories {
        google()
        mavenCentral()
        gradlePluginPortal()
    }
}

dependencyResolutionManagement {
    repositoriesMode.set(RepositoriesMode.FAIL_ON_PROJECT_REPOS)
    repositories {
        google()
        mavenCentral()
    }
}

rootProject.name = "Vesper"
include(":app")
include(":core:model")
include(":core:layout")
include(":data:thumbnail")
include(":data:settings")
include(":data:media")
include(":feature:grid")