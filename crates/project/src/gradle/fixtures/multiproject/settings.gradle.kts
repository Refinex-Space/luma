dependencyResolutionManagement {
    repositories {
        mavenCentral()
    }
}

rootProject.name = "multiproject"
include(":app", ":core", ":assets")
