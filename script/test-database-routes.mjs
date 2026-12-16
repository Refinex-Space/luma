import { execFile, spawn } from "node:child_process";
import { randomBytes, randomInt } from "node:crypto";
import { once } from "node:events";
import { access, mkdtemp, readFile, rm, writeFile } from "node:fs/promises";
import { tmpdir } from "node:os";
import { join } from "node:path";
import { setTimeout as delay } from "node:timers/promises";
import { fileURLToPath } from "node:url";
import { promisify } from "node:util";

const root = fileURLToPath(new URL("../", import.meta.url));
const exec = promisify(execFile);
const containers = [];
const password = randomBytes(24).toString("hex");
const env = {
    ...process.env,
    CARGO_TARGET_DIR: "target/database-tests",
    CARGO_INCREMENTAL: "0",
    CARGO_PROFILE_DEV_DEBUG: "0",
    CARGO_PROFILE_TEST_DEBUG: "0",
    LUMA_DATABASE_TEST_ROUTING: "isolated",
    LUMA_DATABASE_TEST_PASSWORD: password,
};
const redis = "redis:7.4.11-alpine";
let interrupted = false;
let cargo;
let agent;
let scratch;

for (const signal of ["SIGINT", "SIGTERM"]) {
    process.on(signal, () => {
        interrupted = true;
        cargo?.kill();
    });
}

async function command(program, args, environment = process.env) {
    try {
        const { stdout } = await exec(program, args, {
            cwd: root, env: environment, timeout: 120_000, windowsHide: true,
        });
        return stdout.trim();
    } catch {
        // Tool errors can contain command input, key material or environment details.
        throw new Error(`${program} ${args[0] ?? ""} failed`);
    }
}

const docker = (args) => command("docker", args);
async function start(args, extra = {}) {
    if (interrupted) throw new Error("Interrupted");
    const id = await command("docker", [
        "run", "--detach", "--rm", ...Object.keys(extra).flatMap(key => ["--env", key]), ...args,
    ], { ...process.env, ...extra });
    if (!/^[0-9a-f]{64}$/.test(id)) throw new Error("Missing Docker container ID");
    containers.push(id);
    return id;
}

async function waitFor(label, probe) {
    const deadline = Date.now() + 120_000;
    while (!interrupted && Date.now() < deadline) {
        try {
            if (await probe()) return;
        } catch {
            // The test service may not yet accept connections.
        }
        await delay(500);
    }
    throw new Error(`${label} did not become ready`);
}

async function test(name, filter = `route_tests::live_routes_${name}`) {
    cargo = spawn("cargo", [
        "test", "--locked", "-p", "database_core", "--lib", filter,
        "--", "--ignored",
    ], { cwd: root, env, stdio: ["ignore", "pipe", "inherit"] });
    let result = "";
    cargo.stdout.setEncoding("utf8").on("data", text => { result += text; });
    const [status] = await once(cargo, "close");
    cargo = undefined;
    process.stdout.write(result.replaceAll(password, "[redacted]"));
    if (status !== 0 || interrupted || !result.includes("test result: ok. 1 passed")) {
        throw new Error(`${name} route test failed`);
    }
}

async function cluster() {
    const base = randomInt(18000, 40000);
    const ports = [base, base + 1, base + 2];
    const id = await start([
        ...ports.flatMap(port => ["--publish", `127.0.0.1:${port}:${port}`]),
        redis, "sh", "-ec", `
        for port in $PORTS; do
            mkdir -p "/tmp/node-$port"
            printf 'requirepass %s\\nmasterauth %s\\n' "$REDISCLI_AUTH" "$REDISCLI_AUTH" |
                redis-server - --port "$port" --dir "/tmp/node-$port" --cluster-enabled yes \\
                --cluster-announce-ip 127.0.0.1 --cluster-announce-port "$port" \\
                --cluster-node-timeout 5000 --appendonly no --save '' &
        done
        wait
        `,
    ], { REDISCLI_AUTH: password, PORTS: ports.join(" ") });
    await waitFor("Redis primaries", async () => {
        for (const port of ports) {
            const ping = await docker(["exec", id, "redis-cli", "-p", String(port), "PING"]);
            if (ping !== "PONG") return false;
        }
        return true;
    });
    await docker(["exec", id, "redis-cli", "--cluster", "create",
        ...ports.map(port => `127.0.0.1:${port}`), "--cluster-replicas", "0", "--cluster-yes"]);
    await waitFor("Redis Cluster", async () => {
        for (const port of ports) {
            const info = await docker(["exec", id, "redis-cli", "-p", String(port), "CLUSTER", "INFO"]);
            if (!info.includes("cluster_state:ok") || !info.includes("cluster_slots_ok:16384")) return false;
        }
        return true;
    });
    env.LUMA_DATABASE_TEST_CLUSTER_PORTS = ports.join(",");
    await test("cluster");
    await test("cluster key workflow", "redis_driver::key::tests::live_routes_cluster_key_workbench");
}

async function mappedPort(id, port) {
    const result = await docker(["port", id, `${port}/tcp`]);
    const match = /^127\.0\.0\.1:(\d+)$/.exec(result);
    if (!match) throw new Error("SSH fixture must only expose loopback ports");
    return match[1];
}

async function ssh() {
    if (process.platform === "win32") throw new Error("Run the SSH fixture on macOS or Linux");
    scratch = await mkdtemp(join(process.platform === "darwin" ? "/tmp" : tmpdir(), "luma-route-"));
    const key = join(scratch, "identity");
    env.SSH_AUTH_SOCK = join(scratch, "agent.sock");
    env.LUMA_DATABASE_TEST_KNOWN_HOSTS = join(scratch, "known_hosts");
    await command("ssh-keygen", ["-q", "-t", "ed25519", "-N", "", "-f", key], env);
    agent = spawn("ssh-agent", ["-D", "-a", env.SSH_AUTH_SOCK], { env, stdio: "ignore" });
    await once(agent, "spawn");
    await waitFor("Temporary SSH agent", async () => {
        await access(env.SSH_AUTH_SOCK);
        return true;
    });
    await command("ssh-add", ["-q", key], env);
    const publicKey = (await readFile(`${key}.pub`, "utf8")).trim().split(" ").slice(0, 2).join(" ");
    // The target database is reachable exclusively inside the SSH server's network namespace.
    const db = await start([
        "--publish", "127.0.0.1::2222", "--publish", "127.0.0.1::2223",
        redis, "sh", "-ec", 'printf "requirepass %s\\n" "$REDISCLI_AUTH" | redis-server - --bind 127.0.0.1',
    ], { REDISCLI_AUTH: password });
    const namespace = ["--network", `container:${db}`];
    const postgres = await start([...namespace, "postgres:17-alpine", "-c", "listen_addresses=127.0.0.1"], {
        POSTGRES_DB: "luma", POSTGRES_USER: "luma", POSTGRES_PASSWORD: password,
        POSTGRES_INITDB_ARGS: "--auth-host=scram-sha-256",
    });
    const mysql = await start([...namespace, "mysql:8.4.11", "--bind-address=127.0.0.1"], {
        MYSQL_USER: "luma", MYSQL_DATABASE: "luma", MYSQL_PASSWORD: password,
        MYSQL_ROOT_PASSWORD: randomBytes(24).toString("hex"),
    });
    const maria = await start([...namespace, "mariadb:11.4", "--port=3307", "--bind-address=127.0.0.1"], {
        MARIADB_USER: "luma", MARIADB_DATABASE: "luma", MARIADB_PASSWORD: password,
        MARIADB_ROOT_PASSWORD: randomBytes(24).toString("hex"),
    });
    await waitFor("SSH database targets", async () => {
        await docker(["exec", postgres, "pg_isready", "-h", "127.0.0.1", "-U", "luma", "-d", "luma"]);
        await docker(["exec", mysql, "mysqladmin", "ping", "-h", "127.0.0.1", "--silent"]);
        await docker(["exec", maria, "mariadb-admin", "ping", "-h", "127.0.0.1", "-P", "3307", "--silent"]);
        return true;
    });
    const server = await start([
        "--network", `container:${db}`, "--entrypoint", "sh", "testcontainers/sshd:1.3.0", "-ec", `
        adduser -D luma
        printf 'luma:%s\\n' "$UNUSED_PASSWORD" | chpasswd
        mkdir -p /home/luma/.ssh
        printf '%s\\n' "$CLIENT_KEY" > /home/luma/.ssh/authorized_keys
        chown -R luma:luma /home/luma/.ssh
        chmod 700 /home/luma/.ssh
        chmod 600 /home/luma/.ssh/authorized_keys
        ssh-keygen -q -t ed25519 -N '' -f /tmp/host
        exec /usr/sbin/sshd -D -e -f /dev/null -h /tmp/host -p 2222 -p 2223 \\
            -o PasswordAuthentication=no -o KbdInteractiveAuthentication=no \\
            -o PermitRootLogin=no -o AllowUsers=luma -o AuthenticationMethods=publickey \\
            -o AllowTcpForwarding=local -o AllowAgentForwarding=no \\
            -o 'PermitOpen=127.0.0.1:6379 127.0.0.1:5432 127.0.0.1:3306 127.0.0.1:3307'
        `,
    ], { CLIENT_KEY: publicKey, UNUSED_PASSWORD: randomBytes(32).toString("hex") });
    const trusted = await mappedPort(db, 2222);
    const mismatch = await mappedPort(db, 2223);
    await waitFor("OpenSSH server", async () => {
        const ready = await docker(["exec", server, "sh", "-c",
            "test -f /tmp/host.pub && nc -z 127.0.0.1 2222 && nc -z 127.0.0.1 2223 && echo ready"]);
        return ready === "ready";
    });
    const hostKey = (await docker(["exec", server, "cat", "/tmp/host.pub"])).split(" ").slice(0, 2).join(" ");
    await writeFile(env.LUMA_DATABASE_TEST_KNOWN_HOSTS,
        `[127.0.0.1]:${trusted} ${hostKey}\n[127.0.0.1]:${mismatch} ${publicKey}\n`, { mode: 0o600 });
    env.LUMA_DATABASE_TEST_SSH_PORT = trusted;
    env.LUMA_DATABASE_TEST_SSH_MISMATCH_PORT = mismatch;
    await test("ssh");
}

try {
    const host = process.env.DOCKER_CONTEXT || !process.env.DOCKER_HOST
        ? await docker(["context", "inspect", "--format", "{{.Endpoints.docker.Host}}"])
        : process.env.DOCKER_HOST;
    if (!host.startsWith("unix://") && !host.startsWith("npipe:////./pipe/")) {
        throw new Error("Use a local Docker engine");
    }
    if (process.argv.includes("--ssh-only") && process.argv.includes("--cluster-only")) {
        throw new Error("Select one suite or omit both flags");
    }
    if (!process.argv.includes("--ssh-only")) await cluster();
    if (!process.argv.includes("--cluster-only")) await ssh();
} catch (error) {
    console.error(interrupted ? "Interrupted" : error.message);
    process.exitCode = 1;
} finally {
    agent?.kill();
    if (scratch) await rm(scratch, { recursive: true });
    for (const id of containers.reverse()) {
        try {
            await docker(["stop", "--time", "3", id]);
        } catch {
            console.error("Check cleanup of the route fixture", id);
            process.exitCode = 1;
        }
    }
}
