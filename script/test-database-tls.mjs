import { execFile, spawn } from "node:child_process";
import { randomBytes, randomUUID } from "node:crypto";
import { once } from "node:events";
import { mkdtemp, rm } from "node:fs/promises";
import { tmpdir } from "node:os";
import { join } from "node:path";
import { setTimeout as delay } from "node:timers/promises";
import { fileURLToPath } from "node:url";
import { promisify } from "node:util";

const root = fileURLToPath(new URL("../", import.meta.url));
const run = promisify(execFile);
const mysql = "mysql:8.4.11";
const redis = "redis:7.4.11-alpine";
const password = randomBytes(24).toString("hex");
const containers = [];
let volume;
let scratch;
let cargo;
let interrupted = false;
for (const signal of ["SIGINT", "SIGTERM"]) {
    process.on(signal, () => {
        interrupted = true;
        cargo?.kill();
    });
}

async function docker(args, env = {}) {
    try {
        const { stdout } = await run("docker", args, {
            cwd: root, env: { ...process.env, ...env }, timeout: 120_000, windowsHide: true,
        });
        return stdout.trim();
    } catch {
        throw new Error(`docker ${args[0]} failed`);
    }
}

async function certificates() {
    // Keep private keys in Docker. Only the two public roots are copied to the test process.
    const name = `luma-tls-${randomUUID()}`;
    await docker(["volume", "create", name]);
    volume = name;
    await docker([
        "run", "--rm", "--pull=never", "--network", "none", "--volume", `${volume}:/tls`,
        "--entrypoint", "sh", mysql, "-ec", `
        for ca in trusted unrelated; do
            openssl req -x509 -newkey rsa:2048 -noenc -days 1 -subj "/CN=$ca" \
                -addext 'basicConstraints=critical,CA:TRUE' \
                -keyout "/tmp/$ca.key" -out "/tls/$ca.pem"
        done
        openssl req -newkey rsa:2048 -noenc -subj /CN=localhost \
            -keyout /tls/server.key -out /tmp/server.csr
        printf '%s\\n' 'subjectAltName=DNS:localhost' 'extendedKeyUsage=serverAuth' > /tmp/extensions
        openssl x509 -req -days 1 -in /tmp/server.csr -out /tls/server.pem \
            -CA /tls/trusted.pem -CAkey /tmp/trusted.key -set_serial 10 -extfile /tmp/extensions
        chmod 644 /tls/server.key
        `,
    ]);
}

async function start(image, ports, env, command, ready) {
    if (interrupted) throw new Error("Interrupted");
    const id = await docker([
        "run", "--rm", "--pull=never", "--detach", "--volume", `${volume}:/tls:ro`,
        ...ports.flatMap(port => ["--publish", `127.0.0.1::${port}`]),
        ...Object.keys(env).flatMap(key => ["--env", key]), image, ...command,
    ], env);
    if (!/^[0-9a-f]{64}$/.test(id)) throw new Error(`Invalid container ID for ${image}`);
    containers.push(id);
    const deadline = Date.now() + 120_000;
    while (!interrupted && Date.now() < deadline) {
        try {
            await docker(["exec", id, ...ready]);
            console.log(`Ready ${image} with TLS`);
            return id;
        } catch {
            if (await docker(["inspect", "-f", "{{.State.Running}}", id]) !== "true") break;
            await delay(500);
        }
    }
    throw new Error(`${image} did not become ready`);
}

async function port(id, number) {
    const binding = await docker(["port", id, `${number}/tcp`]);
    const match = /^127\.0\.0\.1:(\d+)$/.exec(binding);
    if (!match) throw new Error("Expected loopback port");
    return match[1];
}

async function test(env) {
    cargo = spawn("cargo", [
        "test", "--locked", "-p", "database_core", "--test", "tls", "--", "--ignored",
    ], {
        cwd: root,
        env: {
            ...process.env, ...env,
            CARGO_TARGET_DIR: "target/database-tests",
            CARGO_INCREMENTAL: "0",
            CARGO_PROFILE_DEV_DEBUG: "0",
            CARGO_PROFILE_TEST_DEBUG: "0",
            LUMA_DATABASE_TEST_TLS: "isolated",
            LUMA_DATABASE_TEST_PASSWORD: password,
        },
        stdio: ["ignore", "pipe", "pipe"],
    });
    let output = "";
    for (const stream of [cargo.stdout, cargo.stderr]) {
        stream.setEncoding("utf8").on("data", text => { output += text; });
    }
    const [code] = await once(cargo, "close");
    process.stdout.write(output.replaceAll(password, "[redacted]"));
    if (code !== 0 || !output.includes("test result: ok. 2 passed")) {
        throw new Error("TLS tests failed");
    }
}

try {
    const host = process.env.DOCKER_CONTEXT || !process.env.DOCKER_HOST
        ? await docker(["context", "inspect", "--format", "{{.Endpoints.docker.Host}}"])
        : process.env.DOCKER_HOST;
    if (!host.startsWith("unix://") && !host.startsWith("npipe:////./pipe/")) {
        throw new Error("Use a local Docker engine");
    }
    await certificates();
    const redisId = await start(redis, [6379, 6380], { REDISCLI_AUTH: password }, [
        "sh", "-ec", `printf 'requirepass %s\\n' "$REDISCLI_AUTH" | redis-server - \
            --tls-port 6380 --tls-cert-file /tls/server.pem --tls-key-file /tls/server.key \
            --tls-ca-cert-file /tls/trusted.pem --tls-auth-clients no`,
    ], ["redis-cli", "-e", "--tls", "--cacert", "/tls/trusted.pem", "-p", "6380", "PING"]);
    const mysqlId = await start(mysql, [3306], {
        MYSQL_USER: "luma", MYSQL_DATABASE: "luma", MYSQL_PASSWORD: password,
        MYSQL_ROOT_PASSWORD: randomBytes(24).toString("hex"),
    }, [
        "--ssl-ca=/tls/trusted.pem", "--ssl-cert=/tls/server.pem", "--ssl-key=/tls/server.key",
    ], [
        "sh", "-ec", 'MYSQL_PWD="$MYSQL_PASSWORD" mysql -h 127.0.0.1 -u luma --ssl-mode=VERIFY_CA --ssl-ca=/tls/trusted.pem -e "SELECT 1"',
    ]);
    scratch = await mkdtemp(join(tmpdir(), "luma-tls-"));
    for (const file of ["trusted.pem", "unrelated.pem"]) {
        await docker(["cp", `${redisId}:/tls/${file}`, join(scratch, file)]);
    }
    if (interrupted) throw new Error("Interrupted");
    if (!process.argv.includes("--fixtures-only")) {
        await test({
            LUMA_DATABASE_TEST_TRUSTED_CA: join(scratch, "trusted.pem"),
            LUMA_DATABASE_TEST_UNRELATED_CA: join(scratch, "unrelated.pem"),
            LUMA_DATABASE_TEST_REDIS_PORT: await port(redisId, 6380),
            LUMA_DATABASE_TEST_REDIS_PLAIN_PORT: await port(redisId, 6379),
            LUMA_DATABASE_TEST_MYSQL_PORT: await port(mysqlId, 3306),
        });
    }
} catch (error) {
    console.error(interrupted ? "Interrupted" : error.message);
    process.exitCode = 1;
} finally {
    if (containers.length) {
        await docker(["rm", "--force", "--volumes", ...containers]).catch(() => {
            console.error("Check fixture containers", ...containers);
            process.exitCode = 1;
        });
    }
    if (volume) {
        await docker(["volume", "rm", volume]).catch(() => {
            console.error("Check fixture volume", volume);
            process.exitCode = 1;
        });
    }
    if (scratch) await rm(scratch, { recursive: true, force: true });
}
