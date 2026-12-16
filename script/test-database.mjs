import { execFile, spawn } from "node:child_process";
import { randomBytes } from "node:crypto";
import { once } from "node:events";
import { setTimeout as delay } from "node:timers/promises";
import { fileURLToPath } from "node:url";
import { promisify } from "node:util";

const root = fileURLToPath(new URL("../", import.meta.url));
const run = promisify(execFile);
const password = randomBytes(24).toString("hex");
const exportFixture = `CREATE TABLE export_probe (id INT PRIMARY KEY, title VARCHAR(32), amount DECIMAL(30,8));
    INSERT INTO export_probe VALUES ${Array.from({ length: 1031 }, (_, index) =>
        `(${index + 1}, ${["NULL", "''", "'O''Brien'", "'=example'"][index % 4]}, 12345678901234567890.12345678)`).join(",")};`;
const visual = process.argv.includes("--visual");
const mysql57 = process.argv.includes("--mysql57");
const privileges = process.argv.includes("--privileges");
if (privileges && (visual || process.argv.includes("--ui"))) {
    throw new Error("Run --privileges separately from --ui or --visual");
}
const mysql = (prefix) => ({
    [prefix + "_USER"]: "luma",
    [prefix + "_DATABASE"]: "luma",
    [prefix + "_PASSWORD"]: password,
    [prefix + "_ROOT_PASSWORD"]: randomBytes(24).toString("hex"),
});
const fixtures = [
    {
        engine: "ELASTICSEARCH",
        image: "docker.elastic.co/elasticsearch/elasticsearch:8.19.10",
        port: 9200,
        env: {
            "discovery.type": "single-node",
            "xpack.security.enabled": "true",
            "xpack.security.http.ssl.enabled": "false",
            "xpack.security.autoconfiguration.enabled": "false",
            ELASTIC_PASSWORD: password,
            ES_JAVA_OPTS: "-Xms512m -Xmx512m",
        },
        ready: [
            "sh", "-c",
            'echo "user = elastic:$ELASTIC_PASSWORD" | curl -K - -fsS --max-time 2 http://127.0.0.1:9200/_cluster/health',
        ],
    },
    {
        engine: "MYSQL",
        image: mysql57 ? "mysql:5.7.44" : "mysql:8.4.11",
        port: 3306,
        env: mysql("MYSQL"),
        command: ["--skip-log-bin", "--character-set-server=utf8mb4", "--collation-server=utf8mb4_general_ci"],
        ready: ["mysqladmin", "ping", "-h", "127.0.0.1", "--silent"],
    },
    {
        engine: "MARIADB",
        image: "mariadb:11.4",
        port: 3306,
        env: mysql("MARIADB"),
        ready: ["healthcheck.sh", "--connect", "--innodb_initialized"],
    },
    {
        engine: "POSTGRES",
        image: "postgres:17-alpine",
        port: 5432,
        env: { POSTGRES_DB: "luma", POSTGRES_USER: "luma", POSTGRES_PASSWORD: password },
        ready: ["pg_isready", "-h", "127.0.0.1", "-U", "luma", "-d", "luma"],
    },
    {
        engine: "REDIS",
        image: "redis:7.4.11-alpine",
        port: 6379,
        env: { REDISCLI_AUTH: password },
        command: ["sh", "-c", 'echo "requirepass $REDISCLI_AUTH" | redis-server -'],
        ready: ["redis-cli", "-e", "PING"],
    },
].filter(({ engine }) => {
    if (privileges) return engine === "MYSQL" || engine === "MARIADB";
    return !visual || ["MYSQL", "REDIS", "ELASTICSEARCH"].includes(engine);
});

const containers = [];
const testEnv = {
    ...process.env,
    CARGO_TARGET_DIR: "target/database-tests",
    CARGO_INCREMENTAL: "0",
    CARGO_PROFILE_DEV_DEBUG: "0",
    CARGO_PROFILE_TEST_DEBUG: "0",
    LUMA_DATABASE_TEST_PASSWORD: password,
};
let interrupted = false;
let cargo;
for (const signal of ["SIGINT", "SIGTERM"]) {
    process.on(signal, () => {
        interrupted = true;
        cargo?.kill();
    });
}

async function docker(args, env = {}) {
    const { stdout } = await run("docker", args, {
        cwd: root,
        env: { ...process.env, ...env },
        windowsHide: true,
    });
    return stdout.trim();
}

async function start({ engine, image, port, env, command = [] }) {
    console.log(`Starting ${image}`);
    const id = await docker([
        "run", "--rm", "--detach", "--publish", `127.0.0.1::${port}`,
        ...(mysql57 && engine === "MYSQL" ? ["--platform", "linux/amd64"] : []),
        ...Object.keys(env).flatMap((name) => ["--env", name]), image, ...command,
    ], env);
    if (!/^[0-9a-f]{64}$/.test(id)) throw new Error(`Invalid container ID for ${image}`);
    containers.push(id);
    const binding = await docker(["port", id, `${port}/tcp`]);
    const match = /^127\.0\.0\.1:(\d+)$/.exec(binding);
    if (!match) throw new Error(`Unexpected port binding for ${image}`);
    testEnv[`LUMA_DATABASE_TEST_${engine}_PORT`] = match[1];
}

async function ready({ image, ready }, id) {
    const deadline = Date.now() + 120_000;
    while (!interrupted && Date.now() < deadline) {
        try {
            await docker(["exec", id, ...ready]);
            console.log(`Ready ${image}`);
            return;
        } catch {
            if (await docker(["inspect", "-f", "{{.State.Running}}", id]) !== "true") break;
            await delay(1000);
        }
    }
    throw new Error(`${image} did not become ready`);
}

try {
    const host = process.env.DOCKER_CONTEXT || !process.env.DOCKER_HOST
        ? await docker(["context", "inspect", "--format", "{{.Endpoints.docker.Host}}"])
        : process.env.DOCKER_HOST;
    if (!host.startsWith("unix://") && !host.startsWith("npipe:////./pipe/")) {
        throw new Error("Use a local Docker engine to run database integration tests");
    }
    for (const fixture of fixtures) {
        if (interrupted) throw new Error("Interrupted");
        await start(fixture);
    }
    for (const [index, fixture] of fixtures.entries()) await ready(fixture, containers[index]);
    if (interrupted) throw new Error("Interrupted");
    const suites = [["database_core", testEnv.CARGO_TARGET_DIR]];
    if (privileges) {
        // Keep the global SELECT fixture separate from the ordinary least-privilege suite.
        for (const [index, {engine}] of fixtures.entries()) {
            const client = engine === "MYSQL" ? "mysql" : "mariadb";
            await docker([
                "exec", containers[index], "sh", "-c",
                'export MYSQL_PWD="$' + engine + '_ROOT_PASSWORD"; exec ' + client + ' -uroot -e "$1"',
                "seed",
                `CREATE DATABASE admin_case;
                 CREATE DATABASE Admin_case;
                 CREATE TABLE admin_case.target (id INT);
                 CREATE TABLE admin_case.Target (id INT);
                 CREATE TABLE Admin_case.target (id INT);
                 GRANT SELECT ON *.* TO 'luma'@'%';
                 GRANT TRIGGER ON admin_case.target TO 'luma'@'%';`,
            ]);
        }
        testEnv.LUMA_DATABASE_TEST_TRIGGER_CASE = "1";
        testEnv.LUMA_DATABASE_TEST_DUMP_GLOBAL_SELECT = "1";
    }
    if (process.argv.includes("--ui") || visual) {
        for (const engine of visual ? ["MYSQL"] : ["MYSQL", "MARIADB"]) {
            const container = containers[fixtures.findIndex((fixture) => fixture.engine === engine)];
            const client = engine === "MYSQL" ? "mysql" : "mariadb";
            await docker([
                "exec", container, "sh", "-c",
                'export MYSQL_PWD="$' + engine + '_ROOT_PASSWORD"; exec ' + client + ' -uroot -e "$1"',
                "seed",
                `CREATE DATABASE luma_secondary;
                 CREATE TABLE luma.target_probe (marker INT, primary_field INT);
                 INSERT INTO luma.target_probe VALUES (17, 1);
                 CREATE TABLE luma_secondary.target_probe (marker INT, secondary_field INT);
                 INSERT INTO luma_secondary.target_probe VALUES (29, 2);
                 GRANT SELECT ON luma_secondary.* TO 'luma'@'%';
                 GRANT CREATE, ALTER, DROP, SELECT, INSERT ON lumaadminfixture.* TO 'luma'@'%';
                 ${visual ? "" : "CREATE DATABASE luma_dump; GRANT ALL ON luma_dump.* TO 'luma'@'%';"}
                 USE luma;
                 ${visual ? "" : exportFixture}`,
            ]);
        }
        const elastic = containers[fixtures.findIndex(({ engine }) => engine === "ELASTICSEARCH")];
        const documents = Array.from({ length: 257 }, (_, serial) =>
            JSON.stringify({ index: { _id: String(serial) } }) + "\n" + JSON.stringify({
                serial,
                title: "Order " + String(serial).padStart(3, "0"),
                amount: (serial * 121 + 99) / 100,
                active: serial % 2 === 0,
                customer: {
                    id: serial % 20,
                    city: serial % 7 === 0 ? undefined : ["Shanghai", "Chengdu", "Tokyo"][serial % 3],
                },
            })
        ).join("\n") + "\n";
        const uploaded = await docker(["exec", elastic, "sh", "-c",
            'echo "user = elastic:$ELASTIC_PASSWORD" | curl -K - -fsS --max-time 15 -H "Content-Type: application/x-ndjson" --data-binary "$1" "http://127.0.0.1:9200/export_docs/_bulk?refresh=true&filter_path=errors"',
            "seed", documents]);
        if (JSON.parse(uploaded).errors !== false) throw new Error("Failed to prepare export fixture");
        if (visual) {
            testEnv.VISUAL_TEST_OUTPUT_DIR ||= fileURLToPath(new URL("../target/database-visual/", import.meta.url));
            if (process.platform !== "darwin") throw new Error("Search captures require macOS and Metal");
            const database = containers[fixtures.findIndex(({ engine }) => engine === "MYSQL")];
            await docker([
                "exec", database, "sh", "-c",
                'export MYSQL_PWD="$MYSQL_ROOT_PASSWORD"; exec mysql -uroot -e "$1"',
                "seed",
                `CREATE DATABASE warehouse;
                 GRANT SELECT ON warehouse.* TO 'luma'@'%';
                 CREATE TABLE warehouse.def_user (id INT PRIMARY KEY, NATIVE_NAME VARCHAR(64), city VARCHAR(64)) CHARACTER SET utf8mb4;
                 INSERT INTO warehouse.def_user VALUES (101, CONVERT(0xE69D8EE5B0A7 USING utf8mb4), 'Chengdu');
                 ${Array.from({length: 80}, (_, index) => "CREATE TABLE warehouse.inventory_" + String(index).padStart(3, "0") + " (id INT PRIMARY KEY);").join("\n")}
                 INSERT INTO warehouse.inventory_000 VALUES (7);
                 CREATE TABLE luma.customers (id INT PRIMARY KEY, name VARCHAR(100));
                 CREATE TABLE luma.orders (id INT PRIMARY KEY, customer_id INT, total DECIMAL(10,2));
                 INSERT INTO luma.orders VALUES (1, 100, 42.25);
                 INSERT INTO luma.orders VALUES ${Array.from({length: 254}, (_, i) =>
                    "(" + (i + 2) + "," + (i % 7 === 0 ? "NULL" : String(101 + (i % 8))) + "," + ((i * 131 + 99) / 100).toFixed(2) + ")").join(",")};
                 CREATE DEFINER='luma'@'%' PROCEDURE luma.adjust_order(IN delta INT, INOUT amount INT, OUT doubled INT)
                     SET amount = amount + delta, doubled = amount * 2;
                 CREATE TABLE luma_secondary.orders (id INT PRIMARY KEY, region TEXT);
                 INSERT INTO luma_secondary.orders VALUES (29, 'Shanghai');
                 CREATE VIEW luma.open_orders AS SELECT * FROM luma.orders;
                 CREATE PROCEDURE luma.order_report() SELECT 1;
                 CREATE FUNCTION luma.order_total() RETURNS INT DETERMINISTIC RETURN 1;`,
            ]);
            const redis = containers[fixtures.findIndex(({ engine }) => engine === "REDIS")];
            for (const command of [
                ["HSET", "store:customer:42", "city", "Chengdu"],
                ["SET", "store:customer:265", "active"],
                ["RPUSH", "store:customer:history", "order"],
                ["SET", "store:product:27", "stock"],
            ]) await docker(["exec", redis, "redis-cli", "-e", ...command]);
            suites.length = 0;
        } else {
            const redis = containers[fixtures.findIndex(({ engine }) => engine === "REDIS")];
            await docker(["exec", redis, "redis-cli", "-e", "RPUSH", "export_queue",
                ...Array.from({ length: 257 }, (_, index) => `item-${index}`)]);
            const postgres = containers[fixtures.findIndex(({ engine }) => engine === "POSTGRES")];
            await docker([
                "exec", postgres, "psql", "-U", "luma", "-d", "luma", "-v", "ON_ERROR_STOP=1", "-c",
                `${exportFixture}
                 CREATE FUNCTION demo_echo(message text) RETURNS text LANGUAGE sql AS $$ SELECT message $$;
                 CREATE FUNCTION demo_echo(INOUT amount integer, OUT doubled integer) LANGUAGE sql AS $$ SELECT amount + 1, amount * 2 $$;
                 CREATE PROCEDURE demo_target() LANGUAGE plpgsql AS $$ BEGIN NULL; END $$;
                 CREATE PROCEDURE demo_caller() LANGUAGE plpgsql AS $$ BEGIN CALL demo_target(); END $$;
                 CREATE PROCEDURE demo_noise() LANGUAGE plpgsql AS $$ BEGIN
                   /* CALL demo_target(); */
                   PERFORM 'CALL demo_target();';
                 END $$;`,
            ]);
            testEnv.LUMA_DATABASE_TEST_ROUTINES = "1";
            testEnv.LUMA_DATABASE_TEST_ADMIN = "1";
            testEnv.LUMA_DATABASE_TEST_DUMP_DATABASE = "1";
        }
        suites.push(["database_ui", "target/database-regression"]);
    }
    for (const [name, directory] of suites) {
        if (interrupted) throw new Error("Interrupted");
        const options = privileges
            ? ["--lib", "--", "--ignored", "sql::admin::tests::admin_mysql_and_mariadb", "sql::dump::tests::mysql_and_mariadb_round_trip_and_stop_at_first_error"]
            : visual
            ? ["--lib", "database_search_visual", "--", "--ignored", "--test-threads=1"]
            : ["--", "--include-ignored", "--skip", "live_routes_", "--skip", "database_search_visual"];
        // The integration tests exercise a process-wide limit of six database requests.
        if (name === "database_core") options.push("--test-threads=4");
        cargo = spawn("cargo", ["test", "--locked", "-p", name, ...options], {
            cwd: root, env: { ...testEnv, CARGO_TARGET_DIR: directory }, stdio: "inherit",
        });
        const [code] = await once(cargo, "close");
        process.exitCode = code ?? 1;
        if (code !== 0) break;
    }
} catch (error) {
    console.error(interrupted ? "Interrupted" : error.message);
    process.exitCode = 1;
} finally {
    if (containers.length) {
        try {
            await docker(["stop", "--time", "5", ...containers]);
        } catch {
            console.error("Check fixture cleanup with docker ps -a for", containers.join(" "));
            process.exitCode = 1;
        }
    }
}
