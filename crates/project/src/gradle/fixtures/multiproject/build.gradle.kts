plugins {
    base
}

tasks.build {
    dependsOn(":app:build", ":core:build", ":assets:build")
}
