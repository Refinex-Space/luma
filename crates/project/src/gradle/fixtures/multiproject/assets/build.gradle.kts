plugins {
    base
}

val assetDependencies by configurations.creating {
    isCanBeResolved = true
    isCanBeConsumed = false
}

dependencies {
    add(assetDependencies.name, libs.commons.app)
}

val bundleAssets by tasks.registering(Zip::class) {
    group = "distribution"
    from("src/main/assets")
    from(assetDependencies) {
        into("lib")
    }
}

tasks.assemble {
    dependsOn(bundleAssets)
}
