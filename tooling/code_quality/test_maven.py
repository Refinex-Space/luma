"""Offline MavenModel checks. Optional --spring and --petclinic fixtures contain Maven classpaths.json."""

import argparse
import json
from pathlib import Path
import subprocess
import tempfile
from zipfile import ZipFile


PROBE = """import java.nio.file.Path;
import java.util.*;

/**
 * Exercise the same package-private entry point as the analyzer.
 *
 * @author refinex
 */
class Probe {
    /**
     * Emit source levels, missing context and one class path entry per line.
     *
     * @param args worktree, module, test flag, and optional offline repository
     */
    public static void main(String[] args) {
        var properties = new HashMap<String, String>();
        var libraries = new LinkedHashSet<String>();
        var missing = new LinkedHashSet<String>();
        MavenModel.resolve(Path.of(args[0]), Path.of(args[1]), Boolean.parseBoolean(args[2]),
                args.length == 4 ? Path.of(args[3]) : null, properties, libraries, missing);
        System.out.println(properties.get("sonar.java.source") + "/" + properties.get("sonar.java.target"));
        System.out.println(String.join(", ", missing));
        libraries.forEach(System.out::println);
    }
}
"""


def inspect(classes, root, module, repository=None, test=False):
    args = ["java", "-Xmx128m", "-cp", classes, "Probe", root, module, str(test)]
    if repository:
        args.append(repository)
    result = subprocess.run(args, capture_output=True, check=True, text=True, timeout=12)
    levels, missing, *libraries = result.stdout.splitlines()
    return levels, missing, list(map(Path, libraries))


def check_spring(classes, fixture, project_directory):
    root = fixture / project_directory
    baseline = json.loads((fixture / "classpaths.json").read_text())
    for name, classpath in baseline.items():
        module, _, kind = name.rpartition("-")
        local = root / module / "target"
        outputs = {local / "classes", local / "test-classes"}
        expected = [fixture / entry for entry in classpath if fixture / entry not in outputs]
        levels, missing, actual = inspect(classes, root, root / module, fixture / "repository", kind == "test")
        assert levels == "8/8" and not missing, (name, levels, missing)
        assert set(expected) == set(actual), (name, set(expected) - set(actual), set(actual) - set(expected))
        assert expected == actual, (name, "classpath order", [p.name for p in actual])
        print(name, len(actual), "entries match Maven")


def write(path, content):
    path.parent.mkdir(parents=True, exist_ok=True)
    path.write_text(content, encoding="utf-8")


def coordinate(name, version=""):
    suffix = f"<version>{version}</version>" if version else ""
    return f"<groupId>demo.io</groupId><artifactId>{name}</artifactId>{suffix}"


def dependency(name, version="", extra=""):
    return f"<dependency>{coordinate(name, version)}{extra}</dependency>"


def project(name, version="1", dependencies="", extra=""):
    return (f"<project>{coordinate(name, version)}{extra}"
            f"<dependencies>{dependencies}</dependencies></project>")


def check_synthetic(classes, directory):
    root = directory / "work tree"
    repository = directory / "repository"
    module = root / "app"
    library = root / "parts/lib"
    output = library / "target/classes"
    output.mkdir(parents=True)

    def scan(test=False):
        levels, missing, paths = inspect(classes, root, module, repository, test)
        return levels, missing, set(paths)

    def rejected():
        _, reason, paths = scan()
        assert reason and not paths, (reason, paths)

    def artifact(name, version="1", dependencies="", extra=""):
        base = repository / "demo/io" / name / version / f"{name}-{version}"
        write(Path(f"{base}.pom"), project(name, version, dependencies, extra))
        jar = Path(f"{base}.jar")
        with ZipFile(jar, "w") as archive:
            archive.writestr("META-INF/MANIFEST.MF", "Manifest-Version: 1.0\n")
        return jar

    def managed(entries):
        return f"<dependencyManagement><dependencies>{entries}</dependencies></dependencyManagement>"

    def modules(*names):
        return "<modules>" + "".join(f"<module>{name}</module>" for name in names) + "</modules>"

    parent = f"<parent>{coordinate('root', '1')}</parent>"
    bom = dependency("platform", "1", "<type>pom</type><scope>import</scope>")
    artifact("platform", extra=managed(dependency("runtime", "1") + dependency("deep", "1")))
    write(root / "pom.xml", project("root", dependencies=dependency("shared", "1"), extra=(
        modules("app", "parts") + managed(bom + dependency("deep", "${selected}")) +
        "<properties><selected>1</selected><java.version>1.8</java.version>"
        "<maven.compiler.release>${java.version}</maven.compiler.release></properties>")))
    write(root / "parts/pom.xml", project("parts", extra=modules("lib")))
    write(library / "pom.xml", project("lib", dependencies=dependency("api", "1")))
    shared = artifact("shared")
    api = artifact("api", dependencies=(
        dependency("deep", "1") + dependency("optional", "1", "<optional>true</optional>") +
        dependency("private", "1", "<scope>provided</scope>") + dependency("excluded", "1")))
    deep = artifact("deep", "2")
    runtime = artifact("runtime")
    tests = artifact("tests")
    provided = artifact("provided")
    excluded = f"<exclusions><exclusion>{coordinate('excluded')}</exclusion></exclusions>"
    deps = (dependency("lib", "${project.version}", excluded) +
            dependency("runtime", extra="<scope>runtime</scope>") +
            dependency("tests", "1", "<scope>test</scope>") +
            dependency("provided", "1", "<scope>provided</scope>"))
    write(module / "pom.xml", project("app", dependencies=deps, extra=(
        parent + "<properties><selected>2</selected></properties>")))
    main = {shared, api, deep, provided, output}
    assert scan() == ("8/8", "", main), scan()
    assert scan(True) == ("8/8", "", main | {runtime, tests}), scan(True)
    for hidden in (tests, runtime):
        hidden.with_suffix(".pom").rename(hidden.with_suffix(".saved"))
        assert scan() == ("8/8", "", main)
        _, reason, paths = scan(True)
        assert "dependency POM" in reason and hidden not in paths
        hidden.with_suffix(".saved").rename(hidden.with_suffix(".pom"))
    output.rename(output.with_name("hidden"))
    assert "dependency outputs" in scan()[1]
    output.with_name("hidden").rename(output)
    deep.rename(deep.with_suffix(".hidden"))
    _, reason, paths = scan()
    assert "dependency JAR" in reason and deep not in paths
    deep.with_suffix(".hidden").rename(deep)
    assert scan() == ("8/8", "", main)

    # PetClinic's Thymeleaf paths disagree on an exclusion. Maven uses the first
    # winning branch, even if both paths resolve to the same version.
    common = artifact("common", dependencies=dependency("excluded", "1"))
    first = artifact("first", dependencies=dependency("common", "1", excluded))
    last = artifact("last", dependencies=dependency("common", "1"))
    write(module / "pom.xml", project("app", dependencies=dependency("first", "1") + dependency("last", "1")))
    assert scan() == ("null/null", "", {first, last, common}), scan()

    # A nearer path through a test dependency can select the subtree of a shared
    # compile dependency. Its test-only parent stays off the main classpath.
    visible = artifact("excluded")
    indirect = artifact("indirect", dependencies=dependency("first", "1"))
    write(module / "pom.xml", project("app", dependencies=(
        dependency("indirect", "1") + dependency("last", "1", "<scope>test</scope>"))))
    assert scan() == ("null/null", "", {indirect, first, common, visible}), scan()

    write(root / "pom.xml", project("root", extra=modules("app", "parts", "duplicate")))
    write(root / "duplicate/pom.xml", project("lib"))
    write(module / "pom.xml", project("app", dependencies=dependency("lib", "1")))
    rejected()

    write(root / "pom.xml", project("root", "${revision}", extra=modules("app", "parts") +
                                     "<properties><revision>1</revision></properties>"))
    inherited = f"<parent>{coordinate('root', '${revision}')}<relativePath>../../pom.xml</relativePath></parent>"
    write(library / "pom.xml", project("lib", "", extra=inherited))
    assert scan() == ("null/null", "", {output}), scan()

    write(root / "pom.xml", project("root", extra=modules("app", "test-tools")))
    write(module / "pom.xml", project("app", dependencies=dependency("test-tools", "1", "<scope>test</scope>")))
    assert scan() == ("null/null", "", set()), scan()
    assert "dependency POM" in scan(True)[1]
    write(root / "test-tools/pom.xml", "<project>")
    assert scan() == ("null/null", "", set()), scan()
    assert "dependency POM" in scan(True)[1]

    write(root / "pom.xml", project("root", extra=modules("app")))
    for invalid in ("../bridge", "..", "[1,2)", "${undefined}", "LATEST"):
        write(module / "pom.xml", project("app", dependencies=dependency("shared", invalid)))
        rejected()
    write(module / "pom.xml", project("app", dependencies=dependency("shared", "1")))
    assert inspect(classes, root, module)[1]
    write(shared.with_suffix(".pom"), project("different"))
    rejected()
    artifact("shared")
    try:
        shared.parent.rename(shared.parent.with_name("elsewhere"))
        shared.parent.symlink_to(shared.parent.with_name("elsewhere"), target_is_directory=True)
    except OSError as error:
        if getattr(error, "winerror", None) != 1314:
            raise
        print("symlink test unavailable without Windows symlink permission")
    else:
        rejected()

    artifact("platform", extra=managed(bom))
    for descriptor in ('<!DOCTYPE project [<!ENTITY x SYSTEM "file:///never">]><project>&x;</project>',
                       "<project>" + " " * (512 * 1024) + "</project>",
                       project("app", extra=managed(bom)),
                       project("app", extra=modules("../outside")),
                       project("app", extra=modules(*(str(index) for index in range(150)))),
                       project("app", extra="<parent>" + coordinate("app", "1") +
                               "<relativePath>pom.xml</relativePath></parent>"),
                       project("app", extra="<properties><java.version>${java.version}${java.version}"
                               "</java.version></properties>")):
        write(module / "pom.xml", descriptor)
        assert scan()[1]
    print("synthetic Maven checks passed")


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--spring", type=Path)
    parser.add_argument("--petclinic", type=Path)
    options = parser.parse_args()
    target = Path("target/maven-model-test").resolve()
    target.mkdir(parents=True, exist_ok=True)
    with tempfile.TemporaryDirectory(dir=target) as temp:
        classes = Path(temp)
        probe = classes / "Probe.java"
        write(probe, PROBE)
        subprocess.run(["javac", "--release", "17", "-proc:none", "-d", classes,
                        Path(__file__).with_name("MavenModel.java"), probe], check=True)
        check_synthetic(classes, classes)
        if options.spring:
            check_spring(classes, options.spring.resolve(), "complete")
        if options.petclinic:
            check_spring(classes, options.petclinic.resolve(), "project")


if __name__ == "__main__":
    main()
