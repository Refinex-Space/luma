"""Regenerate native reports in a temporary Maven project and compare their diagnostics.

Run from the repository root with JDK 17 and Maven 3.9. The default is offline.
--prepare populates a private Maven Central cache without copying any sources.
"""
import argparse
import hashlib
import json
import os
from pathlib import Path
import shutil
import subprocess
import sys
import tempfile
from xml.etree import ElementTree


FIXTURE = Path(__file__).resolve().parent
WORK = FIXTURE.parents[3] / "target" / "t19-sources"
REPOSITORY = WORK / "repository"
JAVA_SOURCE = Path("src/main/java/sample/QualitySample.java")
CENTRAL = """<settings>
  <mirrors>
    <mirror>
      <id>public-maven-central</id>
      <url>https://repo.maven.apache.org/maven2/</url>
      <mirrorOf>*</mirrorOf>
    </mirror>
  </mirrors>
</settings>"""
SKINS = """<dependencies>
  <dependency>
    <groupId>org.apache.maven.skins</groupId>
    <artifactId>maven-fluido-skin</artifactId>
    <version>2.0.0-M9</version>
  </dependency>
  <dependency>
    <groupId>org.apache.maven.skins</groupId>
    <artifactId>maven-default-skin</artifactId>
    <version>1.3</version>
  </dependency>
</dependencies>"""
GOALS = (
    "com.github.spotbugs:spotbugs-maven-plugin:4.9.3.0:spotbugs",
    "org.apache.maven.plugins:maven-pmd-plugin:3.26.0:pmd",
    "org.apache.maven.plugins:maven-checkstyle-plugin:3.6.0:check",
)
LEGACY = "org.apache.maven.plugins:maven-pmd-plugin:3.21.2:pmd"
PINS = {
    "spotbugs-4.9.3.jar": "710e8b98f1ae23cdb71aaaf07e8d71fb63b44f2bbbaa1df3c3ba0de62aba6ec9",
    "spotbugs-maven-plugin-4.9.3.0.jar": "6ec416eb2684c321a0834811d8a0e2f2abf8a697ae2381c276155aa34fcb735c",
    "checkstyle-9.3.jar": "0463e304980f5460b964f481ccc25a10fb253b60100c19e50fc992892895977f",
    "maven-checkstyle-plugin-3.6.0.jar": "2e88e24b0313e32ac9cc2a0466f569c74988413dfdd87c6347a3ac9d4c570db1",
    "maven-pmd-plugin-3.26.0.jar": "7fb6ccbce16ae9898aef99b92466b4fbbdce961ef6db11c01058274710e80911",
    "maven-pmd-plugin-3.21.2.jar": "5ae2ad9fb498c7c4611640d6e6ae15e74fa38333f933f42137bce033de3382f2",
    "pmd-core-7.7.0.jar": "154a77eb6f32b00270c65f9796318252b0f25e5f394b1935b456fb8dc0de3563",
    "pmd-java-7.7.0.jar": "95160f77a5ec3da2a3b5f4fe8968d0bfed8155c4ab583e530c49b7c9944eb968",
    "pmd-core-6.55.0.jar": "6d04fc99a3f74a537c067d0d29e66249dca088fa41b728d467eec36fd867218d",
    "pmd-java-6.55.0.jar": "7dd04ff31d4964d6027f13c0468170d4e0ba2e2685033ed524b59ac08acfdc46",
}


def verify_cache():
    pending = PINS.copy()
    for jar in REPOSITORY.rglob("*.jar"):
        if jar.name in PINS:
            if jar.is_symlink() or hashlib.sha256(jar.read_bytes()).hexdigest() != PINS[jar.name]:
                raise SystemExit(f"Analyzer checksum mismatch for {jar.name}")
            pending.pop(jar.name, None)
    if pending:
        raise SystemExit("Missing cached artifacts. Run once with --prepare to populate this isolated cache.")
    print(f"Verified {len(PINS)} analyzer and plugin SHA-256 checksums")


def snapshot(text, name, directory=None):
    def normalize_path(value):
        if directory is None:
            return value
        return Path(value).resolve().relative_to(directory).as_posix()

    if name.endswith(".json"):
        data = json.loads(text)
        data.pop("timestamp", None)
        for file in data["files"]:
            file["filename"] = normalize_path(file["filename"])
        return data
    root = ElementTree.fromstring(text)
    if root.tag == "BugCollection":
        # JDK annotations and the profiling section vary with runtime and host.
        return (
            root.get("version"),
            [(issue.get("type"), issue.get("priority"), issue.get("rank"), issue.get("category"),
              issue.get("cweid"), issue.findtext("LongMessage"), issue.findtext("ShortMessage"),
              [line.attrib for line in issue.findall("SourceLine")])
             for issue in root.findall("BugInstance")],
            [(pattern.get("type"), pattern.findtext("Details", "").strip())
             for pattern in root.findall("BugPattern")],
            root.find("Errors").attrib,
        )
    root.attrib.pop("timestamp", None)
    for file in root.findall("{*}file"):
        file.set("name", normalize_path(file.get("name")))
    return [(element.tag, element.attrib, (element.text or "").strip()) for element in root.iter()]


def fixture_jdk():
    # SpotBugs 4.9.3 also reads classes from the runtime. Compiling the sample
    # with --release 17 alone is insufficient when Maven itself runs on JDK 25.
    candidates = [os.environ.get("JAVA_HOME")]
    if sys.platform == "darwin":
        result = subprocess.run(
            ["/usr/libexec/java_home", "-v", "17"], capture_output=True, text=True
        )
        if result.returncode == 0:
            candidates.append(result.stdout.strip())
    javac = shutil.which("javac")
    if javac:
        candidates.append(Path(javac).resolve().parents[1])
    for candidate in filter(None, candidates):
        jdk = Path(candidate).resolve()
        release = jdk / "release"
        compiler = jdk / "bin" / ("javac.exe" if os.name == "nt" else "javac")
        if compiler.is_file() and release.is_file() and 'JAVA_VERSION="17.' in release.read_text():
            return jdk
    raise SystemExit("Set JAVA_HOME to a JDK 17 installation for the offline analyzer fixture.")


def run(jdk, directory, prepare, legacy=False):
    maven = shutil.which("mvn")
    if not maven:
        raise SystemExit("Maven is required")
    for name in ("home", "tmp", ".mvn"):
        (directory / name).mkdir()
    home = directory / "home"
    temp = directory / "tmp"
    environment = {
        "HOME": str(home), "USERPROFILE": str(home), "JAVA_HOME": str(jdk),
        "TMPDIR": str(temp), "TEMP": str(temp), "TMP": str(temp), "MAVEN_SKIP_RC": "true",
        "PATH": os.pathsep.join((str(jdk / "bin"), os.defpath)),
        "JAVA_TOOL_OPTIONS": (
            f'"-Duser.home={home}" "-Djava.io.tmpdir={temp}" '
            "-Duser.language=en -Duser.country=US -Dfile.encoding=UTF-8"
        ),
    }
    if os.name == "nt":
        environment["SystemRoot"] = os.environ["SystemRoot"]
    pom = (FIXTURE / "pom.xml").read_text(encoding="utf-8")
    settings = directory / "settings.xml"
    settings.write_text(CENTRAL, encoding="utf-8")
    command = [
        maven, "-C", "-B", "-ntp", "-gs", settings, "-s", settings,
        f"-Dmaven.repo.local={REPOSITORY}",
    ]
    if prepare:
        # Site rendering needs the two skins even in offline mode.
        pom = pom.replace("</project>", f"{SKINS}</project>")
        command.extend(["-Dspotbugs.skip=true", "-Dpmd.skip=true", "-Dcheckstyle.skip=true", *GOALS, LEGACY])
    else:
        if legacy:
            pom = pom.replace("3.26.0", "3.21.2")
        source = directory / JAVA_SOURCE
        source.parent.mkdir(parents=True)
        shutil.copyfile(FIXTURE / JAVA_SOURCE, source)
        subprocess.run(
            [jdk / "bin" / ("javac.exe" if os.name == "nt" else "javac"),
             "--release", "17", "-proc:none", "-encoding", "UTF-8",
             "-g", "-d", "target/classes", JAVA_SOURCE],
            cwd=directory, env=environment, check=True,
        )
        command.extend(["-o", *([LEGACY] if legacy else GOALS)])
    (directory / "pom.xml").write_text(pom, encoding="utf-8")
    subprocess.run(command, cwd=directory, env=environment, check=True, timeout=600)
    if prepare:
        return
    names = ["pmd.xml", "pmd.json"] if legacy else ["spotbugsXml.xml", "checkstyle-result.xml", "pmd.xml", "pmd.json"]
    for name in names:
        fixture = name.replace("pmd.", "pmd-6.") if legacy else name
        raw = (directory / "target" / name).read_text(encoding="utf-8")
        expected = (FIXTURE / fixture).read_text(encoding="utf-8")
        if snapshot(raw, name, directory) != snapshot(expected, name):
            raise SystemExit(f"Diagnostic mismatch in {fixture}")
        print(f"Offline Maven diagnostics matched {fixture}")


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--prepare", action="store_true", help="Fetch published tools from Maven Central")
    args = parser.parse_args()
    WORK.mkdir(parents=True, exist_ok=True)
    jdk = fixture_jdk()
    if args.prepare:
        with tempfile.TemporaryDirectory(dir=WORK) as directory:
            run(jdk, Path(directory), prepare=True)
    verify_cache()
    for legacy in (False, True):
        with tempfile.TemporaryDirectory(dir=WORK) as directory:
            run(jdk, Path(directory), prepare=False, legacy=legacy)


if __name__ == "__main__":
    main()
