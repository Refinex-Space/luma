// Run with Node 24. The Metal replay prepares its own copy and never edits the tracked example.
import assert from "node:assert/strict";
import { execFileSync, spawnSync } from "node:child_process";
import { cpSync, existsSync, mkdirSync, mkdtempSync, readFileSync, realpathSync, writeFileSync } from "node:fs";
import { homedir } from "node:os";
import { dirname, join, resolve } from "node:path";
import { pathToFileURL } from "node:url";

const sample = resolve(import.meta.dirname, "../crates/zed/tests/fixtures/ide-workbench");
const service = "shop/src/main/java/shop/OrderService.java";
const checkout = "ui/Checkout.tsx";
const report = "shop/target/surefire-reports/shop.OrderServiceTest.txt";
const read = path => readFileSync(path, "utf8");
const which = name => realpathSync(execFileSync("/usr/bin/which", [name], { encoding: "utf8" }).trim());
const environment = home => ({
    HOME: home, LANG: "en_US.UTF-8", PATH: "/usr/bin:/bin",
    GIT_CONFIG_GLOBAL: "/dev/null", GIT_CONFIG_NOSYSTEM: "1", MAVEN_SKIP_RC: "1",
    JAVA_HOME: process.env.JAVA_HOME ?? dirname(dirname(which("java"))),
    MAVEN_OPTS: "-Duser.home=" + home,
});
function git(directory, ...args) {
    return execFileSync("git", args, {
        cwd: join(directory, "orders"), encoding: "utf8", env: environment(directory),
    });
}

function checkTypes(directory, failing) {
    const result = spawnSync(which("tsc"), ["--pretty", "false", "--project", "ui"], {
        cwd: join(directory, "orders"), encoding: "utf8", timeout: 30_000,
        env: { ...environment(directory), PATH: dirname(process.execPath) + ":/usr/bin:/bin" },
    });
    if (result.error) throw result.error;
    if (failing) {
        assert.notEqual(result.status, 0, result.stderr || result.stdout);
        assert.match(result.stdout.trim(), /^ui\/Checkout\.tsx\(4,24\): error TS2322: [^\n]+$/);
    } else {
        assert.equal(result.status, 0, result.stderr || result.stdout);
    }
    writeFileSync(join(directory, failing ? "before-tsc.log" : "after-tsc.log"), result.stdout + result.stderr);
}

function test(directory, failing) {
    const home = join(directory, "offline");
    const args = ["-B", "--no-transfer-progress", "-Dstyle.color=never",
        "-Dsurefire.failIfNoSpecifiedTests=false", "-Dtest=OrderServiceTest", "test"];
    if (failing) {
        // Resolve only the required public artifacts, exclusively from the local cache.
        // Never pass the developer's Maven settings or repository to the IDE or language servers.
        const cache = pathToFileURL(join(homedir(), ".m2/repository")).href.replaceAll("&", "&amp;");
        const settings = join(directory, "local-cache.xml");
        writeFileSync(settings, "<settings><mirrors><mirror><id>local-cache</id><mirrorOf>*</mirrorOf>"
            + "<url>" + cache + "</url></mirror></mirrors></settings>");
        args.unshift("-s", settings, "-Dmaven.repo.local=" + join(directory, "seed"));
    } else {
        args.unshift("-o");
    }
    const result = spawnSync(which("mvn"), args, {
        cwd: join(directory, "orders"), env: environment(home), encoding: "utf8", timeout: 60_000,
    });
    if (result.error) throw result.error;
    const log = result.stdout + result.stderr;
    writeFileSync(join(directory, failing ? "before-maven.log" : "after-maven.log"), log);
    assert.equal(result.status, failing ? 1 : 0, log.slice(-1800));
    if (failing) {
        assert.match(log, /OrderServiceTest\.emptyOrder:\d+ expected: <0> but was: <1200>/, log.slice(-1800));
        assert.match(log, /Tests run: 2, Failures: 1, Errors: 0, Skipped: 0/);
        cpSync(join(directory, "seed"), join(home, ".m2/repository"), {
            recursive: true, filter: path => !path.endsWith("_remote.repositories"),
        });
        writeFileSync(join(home, ".m2/settings.xml"), "<settings><offline>true</offline></settings>");
    }
}

function prepareProject(directory) {
    const root = join(directory, "orders");
    const home = join(directory, "offline");
    mkdirSync(home);
    mkdirSync(root);
    cpSync(sample, root, { recursive: true, filter: path => !path.endsWith("/target") });
    git(directory, "init", "-q", "--initial-branch=main");
    writeFileSync(join(root, ".git/info/exclude"), "target/\n.project\n.classpath\n.settings/\n");
    git(directory, "add", "--", "pom.xml", "policy", "shop", "ui");
    checkTypes(directory, true);
    test(directory, true);
}

export function prepareIdeSession(directory, springStage = resolve(directory, "../..")) {
    prepareProject(directory);
    const home = join(directory, "offline");
    const installed = join(homedir(), "Library/Application Support/Luma/languages/vtsls/node_modules/.bin/vtsls");
    const spring = process.env.LUMA_TEST_SPRING_JAR ?? resolve(springStage,
        "workflow-spring/extension/language-server/spring-boot-language-server-2.5.0-SNAPSHOT-exec.jar");
    assert(existsSync(spring) && existsSync(join(dirname(spring), "lib")),
        "Set LUMA_TEST_SPRING_JAR to the Spring Boot Tools executable JAR next to its lib directory");
    return {
        ...environment(home),
        LUMA_IDE_TEST_MAVEN: which("mvn"), LUMA_IDE_TEST_REPOSITORY: join(home, ".m2/repository"),
        LUMA_IDE_TEST_JDTLS: which("jdtls"), LUMA_IDE_TEST_NODE: process.execPath,
        LUMA_IDE_TEST_VTSLS: existsSync(installed) ? realpathSync(installed) : which("vtsls"),
        LUMA_TEST_SPRING_JAR: realpathSync(spring),
    };
}

export function verifyIdeSession(directory) {
    const root = join(directory, "orders");
    const source = read(join(sample, service));
    const before = "charge(Math.max(1, count), unitPrice)";
    const after = "charge(count, unitPrice)";
    assert.equal(read(join(root, service)), source.replace(before, after));
    assert.equal(read(join(root, checkout)), read(join(sample, checkout)).replace('"1200"', "{1200}"));
    assert.match(read(join(root, report)), /Tests run: 2, Failures: 0, Errors: 0, Skipped: 0/);
    checkTypes(directory, false);
    assert.equal(git(directory, "show", ":" + service), source);
    assert.deepEqual(git(directory, "diff", "--name-only").trim().split("\n"), [service, checkout]);
    assert.equal(git(directory, "diff", "--check"), "");
    const diff = git(directory, "diff", "--", service, checkout);
    assert(diff.includes("-        return " + before) && diff.includes("+        return " + after));
    writeFileSync(join(directory, "review.diff"), diff);
    writeFileSync(join(directory, "status.log"), git(directory, "status", "--short", "--branch"));
}

if (import.meta.main) {
    const output = resolve(execFileSync("git", ["rev-parse", "--git-path", "luma-agent-rebuild"],
        { encoding: "utf8" }).trim(), "09-ide");
    mkdirSync(output, { recursive: true });
    const directory = mkdtempSync(join(output, "workflow-local-"));
    console.log(directory);
    prepareProject(directory);
    for (const [file, before, after] of [[service, "Math.max(1, count)", "count"], [checkout, '"1200"', "{1200}"]]) {
        writeFileSync(join(directory, "orders", file), read(join(sample, file)).replace(before, after));
    }
    test(directory, false);
    verifyIdeSession(directory);
    console.log("Local compiler and Git checks passed. No IDE or agent involved.");
}
