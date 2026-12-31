"""Offline acceptance tests. Use a prepared bundle and a JDK on PATH for the synthetic Java dependency."""

import argparse
import json
import os
from pathlib import Path
import shutil
import subprocess
import tempfile
import time
from zipfile import ZipFile


def save(path, text):
    path.parent.mkdir(parents=True, exist_ok=True)
    path.write_bytes(text.encode("utf-8"))


class Engine:
    def __init__(self, bundle, directory, bridge, *, trace_plugins=False):
        self.project = directory / "项目 with spaces"
        self.project.mkdir()
        work = directory / "work"
        work.mkdir()
        suffix = ".exe" if os.name == "nt" else ""
        java = bundle / "jre/bin" / ("java" + suffix)
        self.java_home = bundle / "jre"
        node = bundle / "node/bin" / ("node" + suffix)
        env = {key: os.environ[key] for key in ("SystemRoot", "WINDIR", "LANG", "LC_ALL") if key in os.environ}
        env.update({key: str(work) for key in ("HOME", "USERPROFILE", "TEMP", "TMP", "TMPDIR")})
        env["PATH"] = os.pathsep.join((str(node.parent), str(java.parent)))
        classpath = os.pathsep.join((str(bridge), str(bundle / "server/sonarlint-ls.jar")))
        self.started = time.monotonic()
        self.classes = work / "classes.log"
        trace = ["-Xlog:class+load=info:file=classes.log"] if trace_plugins else []
        self.process = subprocess.Popen([
            java, *trace, "-Xmx512m", "-XX:ActiveProcessorCount=2", "-Dfile.encoding=UTF-8",
            "-Djava.awt.headless=true", "-Dsonarlint.telemetry.disabled=true",
            "-Dsonarlint.monitoring.enabled=false", f"-Duser.home={work}", f"-Djava.io.tmpdir={work}",
            "-cp", classpath, "LumaAnalyzer", bundle / "analyzers", work, node,
        ], cwd=work, env=env, stdin=subprocess.PIPE, stdout=subprocess.PIPE, encoding="utf-8")
        self.serial = 0

    def scan(self, language, name, text, expected=None, *, rules=None, test=False, error=False,
             unsaved=False, properties=None):
        self.serial += 1
        path = self.project / name
        if not unsaved:
            save(path, text)
        request = dict(id=self.serial, root=str(self.project), path=str(path), language=language,
                       text=text, test=test, rules=rules or {}, properties=properties or {})
        start = self.started if self.serial == 1 else time.monotonic()
        print(json.dumps(request), file=self.process.stdin, flush=True)
        result = json.loads(self.process.stdout.readline())
        keys = sorted({issue["rule"] for issue in result["issues"]})
        print(f"{self.serial:02} {name} {(time.monotonic() - start) * 1000:.0f} ms",
              result["error"] or result["degraded"] or "ok", *keys, flush=True)
        assert result["id"] == self.serial
        assert bool(result["error"]) == error
        if error:
            assert not result["issues"] and text not in result["error"]
        if expected:
            assert expected in keys
        return result

    def close(self):
        self.process.stdin.close()
        try:
            assert self.process.wait(timeout=30) == 0
        finally:
            if self.process.poll() is None:
                self.process.kill()
                self.process.wait()
            self.process.stdout.close()


def check_python(engine):
    rule = "python:S139"
    text = 'print("😀") # trailing comment\r\n'
    enable = {rule: {"enabled": True}}
    response = engine.scan("py", "example.py", text, rule, rules=enable)
    issue = next(item for item in response["issues"] if item["rule"] == rule)
    assert issue["range"] == [0, 12, 0, 30]
    assert issue["severity"] == "MINOR" and issue["kind"] == "CODE_SMELL"
    assert "Noncompliant" in issue["description"] and "<p>" not in issue["description"]
    assert issue["name"] and issue["message"] and issue["impacts"]
    edits = issue["fixes"][0]["edits"]
    assert len(edits) == 2
    content = text.encode("utf-16-le")
    for edit in sorted(edits, key=lambda edit: edit["range"], reverse=True):
        line, start, end_line, end = edit["range"]
        assert line == end_line == 0
        content = content[:2 * start] + edit["text"].encode("utf-16-le") + content[2 * end:]
    fixed = content.decode("utf-16-le")
    assert fixed == '# trailing comment\nprint("😀")\r\n'
    assert not engine.scan("py", "example.py", fixed, rules=enable, unsaved=True)["issues"]
    assert not engine.scan("py", "example.py", text, rules={rule: {"enabled": False}})["issues"]
    pattern = {rule: {"enabled": True, "parameters": {"legalTrailingCommentPattern": ".*"}}}
    assert not engine.scan("py", "example.py", text, rules=pattern)["issues"]
    engine.scan("py", "broken.py", "def invalid(:\n", error=True)
    engine.scan("py", "bad_rule.py", text, rules={rule: {"enabled": True, "parameters": {"bad": "1"}}}, error=True)
    assert not engine.scan("py", "clean.py", 'print("ok")\n')["issues"]
    engine.scan("py", "../outside.py", "print(42)", unsaved=True, error=True)


def check_java_review(engine):
    fixture = Path(__file__).parent / "fixtures/sonar/ReviewCases.java"
    source = fixture.read_text(encoding="utf-8")
    name = "src/main/java/sample/ReviewCases.java"
    rules = {"java:S2095", "java:S2274", "java:S2245"}
    enabled = engine.scan("java", name, source, rules={key: {"enabled": True} for key in rules})
    findings = {issue["rule"]: issue for issue in enabled["issues"]}
    assert rules <= findings.keys()
    assert findings["java:S2245"]["kind"] == "SECURITY_HOTSPOT"
    for key in rules:
        assert findings[key]["range"]
    muted = engine.scan("java", name, source, rules={key: {"enabled": False} for key in rules})
    assert rules.isdisjoint(issue["rule"] for issue in muted["issues"])


def check_first_language(bundle, bridge, first):
    java = {"org.sonar.plugins.java.JavaPlugin", "org.sonar.java.se.plugin.JavaSEPlugin"}
    python = {"org.sonar.plugins.python.PythonPlugin"}
    unrelated = {"org.sonar.plugins.javascript.JavaScriptPlugin", "org.sonarsource.kotlin.plugin.KotlinPlugin"}
    initial, later = (java, python) if first == "java" else (python, java)
    check_first, check_later = (check_java_review, check_python) if first == "java" else (check_python, check_java_review)
    with tempfile.TemporaryDirectory() as tmp:
        engine = Engine(bundle, Path(tmp).resolve(), bridge, trace_plugins=True)
        try:
            check_first(engine)
            loaded = engine.classes.read_text(encoding="utf-8", errors="replace")
            assert all(f" {name} source:" in loaded for name in initial)
            assert not any(f" {name} source:" in loaded for name in later | unrelated), first
            check_later(engine)
            switched = engine.classes.read_text(encoding="utf-8", errors="replace")
            assert all(f" {name} source:" in switched for name in later)
            check_first(engine)
            again = engine.classes.read_text(encoding="utf-8", errors="replace")
            for name in initial | later:
                assert again.count(f" {name} source:") == switched.count(f" {name} source:")
        finally:
            engine.close()
    print(f"Passed {engine.serial} requests starting with {first}")


def check_java(engine):
    root = engine.project
    save(root / "pom.xml", "<project><modules><module>base</module><module>app</module></modules></project>")
    save(root / "base/pom.xml", """<project><groupId>demo</groupId><artifactId>base</artifactId>
      <properties><maven.compiler.source>1.8</maven.compiler.source></properties></project>""")
    java8 = "package demo; public class Base { public int f(int x) { return x/x; } }"
    rule = "java:S1764"
    result = engine.scan("java", "base/src/main/java/demo/Base.java", java8, rule)
    assert "JDK 8" in result["degraded"]
    assert next(issue for issue in result["issues"] if issue["rule"] == rule)["related"]
    save(root / "records/build.gradle.kts", 'sourceCompatibility = JavaVersion.VERSION_17\nerror("Never run")\n')
    java17 = "package demo; public record Pair(int x) { public int f() { return x/x; } }"
    result = engine.scan("java", "records/src/main/java/demo/Pair.java", java17, rule)
    assert "JDK 17" in result["degraded"]
    save(root / "patterns/.settings/org.eclipse.jdt.core.prefs", "org.eclipse.jdt.core.compiler.source=21\n")
    java21 = """package demo; public record Pair(int x) {
        public int f(Object o) { return switch(o) {case Pair(int y) -> y/y; default -> 0;}; }
    }"""
    result = engine.scan("java", "patterns/src/main/java/demo/Pair.java", java21, rule)
    assert result["degraded"] == "Java context missing compiled classes"
    engine.scan("java", "Broken.java", "public class Broken { public int f() { retu", error=True)
    save(root / "bad/pom.xml", '<!DOCTYPE project [<!ENTITY blocked "test">]><project/>')
    result = engine.scan("java", "bad/Base.java", java8, rule)
    assert "project metadata" in result["degraded"]
    save(root / "base/Lib.java", "package demo; public class Lib { @Deprecated public static int old() {return 1;} }")
    classes = root / "base/target/classes"
    subprocess.run([shutil.which("javac"), "--release", "8", "-Xlint:-options", "-proc:none", "-d", classes,
                    root / "base/Lib.java"], cwd=root, check=True)
    for directory in ("classes", "test-classes"):
        (root / "app/target" / directory).mkdir(parents=True)
    pom = """<project><properties><maven.compiler.release>21</maven.compiler.release></properties>
        <dependencies><dependency><groupId>demo</groupId><artifactId>base</artifactId>{scope}</dependency>
        </dependencies></project>"""
    save(root / "app/pom.xml", pom.format(scope=""))
    app = "package demo; public class App { public int call() { return Lib.old(); } }"
    deprecated = "java:S1874"

    def analyze(test=False):
        path = f"app/src/{'test' if test else 'main'}/java/demo/App.java"
        result = engine.scan("java", path, app, rules={deprecated: {"enabled": True}}, test=test)
        return deprecated in {issue["rule"] for issue in result["issues"]}, result["degraded"]

    assert analyze() == (True, None)
    hidden = root / "base/hidden"
    classes.rename(hidden)
    found, degraded = analyze()
    assert not found and "dependency outputs" in degraded
    hidden.rename(classes)
    assert analyze() == (True, None)
    save(root / "app/pom.xml", pom.format(scope="<scope>test</scope>"))
    assert not analyze()[0]
    assert analyze(test=True)[0]
    save(root / "records/build.gradle.kts", """sourceCompatibility = JavaVersion.VERSION_17
dependencies {
    implementation(project(":base"))
}
error("Never run")
""")
    engine.scan("java", "records/src/main/java/demo/App.java", app, deprecated, rules={deprecated: {"enabled": True}})
    save(root / "patterns/.classpath", '<classpath><classpathentry kind="lib" path="../base/target/classes"/></classpath>')
    engine.scan("java", "patterns/App.java", app, deprecated, rules={deprecated: {"enabled": True}})
    save(root / "patterns/.classpath", '<classpath><classpathentry kind="lib" path="../../"/></classpath>')
    result = engine.scan("java", "patterns/App.java", app, rules={deprecated: {"enabled": True}})
    assert "classpath entries" in result["degraded"]
    assert not any(issue["rule"] == deprecated for issue in result["issues"])
    save(root / "pom.xml", """<project><groupId>demo</groupId><artifactId>parent</artifactId>
        <properties><maven.compiler.release>17</maven.compiler.release></properties></project>""")
    save(root / "child/pom.xml", """<project><parent><groupId>demo</groupId><artifactId>parent</artifactId>
        </parent><artifactId>child</artifactId></project>""")
    result = engine.scan("java", "child/Pair.java", java17, rule)
    assert "JDK 17" in result["degraded"]

    cache = root.parent / "gradle-cache"
    entry = cache / "demo/base/1.0" / ("a" * 40)
    entry.mkdir(parents=True)
    with ZipFile(entry / "base-1.0.jar", "w") as jar:
        jar.write(classes / "demo/Lib.class", "demo/Lib.class")
    save(root / "external/build.gradle", """sourceCompatibility = '1.8'
dependencies {
    testImplementation 'demo:base:1.0'
}
throw new Error("Must not execute")
""")
    options = {"luma.gradle.cache": str(cache)}

    def from_cache(test):
        result = engine.scan("java", "external/App.java", app, test=test, properties=options,
                             rules={deprecated: {"enabled": True}})
        return deprecated in {issue["rule"] for issue in result["issues"]}

    assert not from_cache(False)
    assert from_cache(True)
    extra = entry.parent / ("b" * 40)
    shutil.copytree(entry, extra)
    assert not from_cache(True)
    extra.rename(cache / "removed")
    if os.name != "nt":
        outside = cache.parent / "outside"
        entry.rename(outside)
        entry.symlink_to(outside, target_is_directory=True)
        assert not from_cache(True)

    source = "base/src/main/java/demo/Base.java"
    result = engine.scan("java", source, java8, rule, properties={"luma.jdk.8": str(engine.java_home)})
    assert "matching JDK 8" in result["degraded"]
    if jdk := os.environ.get("LUMA_TEST_JDK_8"):
        result = engine.scan("java", source, java8, rule, properties={"luma.jdk.8": jdk})
        assert result["degraded"] is None, result["degraded"]
        # Integer(int) was marked for removal after Java 8. This checks that the
        # analyzer used the selected API surface, independently of the status text.
        constructor = java8.replace("int f", "Integer f").replace("x/x", "new Integer(x)")
        engine.scan("java", source, constructor, "java:S5738")
        result = engine.scan("java", source, constructor, properties={"luma.jdk.8": jdk})
        assert not any(issue["rule"] == "java:S5738" for issue in result["issues"])


def check_languages(engine, analyzers):
    result = engine.scan("ts", "app.ts", "function test(x: number) { if (x === x) { return x; } }", "typescript:S6679",
                         unsaved=True)
    assert any(issue["fixes"] for issue in result["issues"])
    engine.scan("ts", "invalid.ts", "function () (( () => ", error=True)
    engine.scan("js", "app.js", "function test(x) { return x/x; }", "javascript:S1764")
    engine.scan("css", "app.css", "p { color: #foo; }", "css:S4647")
    engine.scan("xml", "app.xml", "<root> <!-- TODO: fix --> </root>", "xml:S1135")
    engine.scan("php", "app.php", "<?php function test($x) { return $x/$x; } ?>", "php:S1764")
    engine.scan("go", "app.go", "package demo\nfunc f(x int) int { return x/x }\n", "go:S1764")
    engine.scan("kotlin", "App.kt", "fun test(x: Int) = x / x", "kotlin:S1764")
    html = (analyzers / "sonarhtml.jar").exists()
    engine.scan("web", "app.html", '<html><body><img src="test"></body></html>',
                "Web:ImgWithoutAltCheck" if html else None, error=not html)
    iac = (analyzers / "sonariac.jar").exists()
    engine.scan("docker", "Dockerfile", "FROM ubuntu:latest\nRUN apt-get install curl\n",
                "docker:S6596" if iac else None, error=not iac)
    if iac:
        assert engine.scan("json", "settings.json", '{"color": "red"}')["degraded"]
        engine.scan("terraform", "main.tf", '# TODO: rename\nresource "example" "test" { }\n', "terraform:S1135")
        engine.scan("json", "cloudformation.json", """{"AWSTemplateFormatVersion":"2010-09-09",
          "Resources":{"Group":{"Type":"AWS::Logs::LogGroup","Properties":{"LogGroupName":"example"}}}}""",
                    "cloudformation:S6295")
        engine.scan("yaml", "deployment.yaml", """apiVersion: v1
kind: Pod
metadata:
  name: example
spec:
  containers:
  - name: nginx
    image: nginx:latest
    securityContext:
      privileged: true
""", "kubernetes:S6864")


def main():
    parser = argparse.ArgumentParser()
    parser.add_argument("bundle", type=Path)
    parser.add_argument("--bridge", type=Path, help="Override bridge.jar with compiled development classes")
    options = parser.parse_args()
    bundle = options.bundle.resolve()
    bridge = (options.bridge or bundle / "bridge.jar").resolve()
    for language in ("java", "py"):
        check_first_language(bundle, bridge, language)
    with tempfile.TemporaryDirectory() as tmp:
        engine = Engine(bundle, Path(tmp).resolve(), bridge)
        try:
            check_python(engine)
            check_java_review(engine)
            check_java(engine)
            check_languages(engine, bundle / "analyzers")
        finally:
            engine.close()
    print(f"Passed {engine.serial} offline requests")


if __name__ == "__main__":
    main()
