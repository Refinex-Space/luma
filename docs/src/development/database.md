# Database internals

[Using Database](../database.md) covers the panel and console. The desktop binary links both crates. A saved profile never causes a database connection at startup.

## Execution path {#execution-path}

`zed::initialize_panels` installs the panel for local projects. The workspace owns its source list, active sessions and current object pages. `database_ui` uses the local app database for non-secret fields and GPUI platform credential APIs for secrets, including development builds. The default development credentials provider can write a file. Changing a connection target changes the credential lookup key.

`database_core` has no GPUI dependency. An immutable `Source` contains the engine, target, UUID and safety flags. `Session` binds this snapshot to a grant and a revocation flag. A session represents access to a data source. Ordinary requests use short connections. A manual transaction pins a connection to the console and session. At most three transactions can be open. Expiration after 180 seconds of inactivity triggers a rollback attempt. Session changes invalidate the old transaction. SQL console cancellation uses the SQLite progress handler, a scoped PostgreSQL backend cancellation, or MySQL/MariaDB KILL QUERY on a checked connection and query marker.

`Request::prepare` classifies a typed operation, checks session access and records the decision. The UI asks for confirmation before a change. It executes the same owned request once and checks the session again. New connections use account permissions. Legacy production and read-only sources reject writes until protection is explicitly removed and saved. Administrative operations outside driver allowlists fail closed. Generic SQL changes can affect many rows. A WHERE clause does not prove a change is small.

The local app database directory holds `database-audit.log` and one rotated file. Entries include a timestamp, request ID, source ID, session ID, actor, risk and phase. No query, bound value or row is written. An approved dispatch without a final outcome requires independent verification. The log is local and mutable. It cannot replace server-side auditing.

MySQL and MariaDB connections without a default database query `information_schema.SCHEMATA` with pagination and a bound filter. Selecting a database creates a new session with no grant. The original endpoint determines credential lookup. The selected database determines query history, editor state and write approval. Replacing the session closes the previous one and invalidates cached results.

SQLx uses native TLS for SQL connections. The locked rustls adapter in SQLx 0.8.6 does not recognize the newer hostname mismatch error in CA-only mode. The legacy booleans retain their credential digest bytes. A custom CA path and each additional TLS mode have distinct keys. Windows OpenSSH forwarding uses a reserved loopback port with exclusive binding and checks the connected process ID. Linux and macOS use a private Unix socket.

## Drivers and limits {#drivers}

| Driver        | Local fixture                       | Notes                                                                                                                  |
| ------------- | ----------------------------------- | ---------------------------------------------------------------------------------------------------------------------- |
| SQLite        | Temporary file using bundled SQLite | File must exist. Reads open read-only. Progress handler interrupts work.                                               |
| PostgreSQL    | postgres:17-alpine                  | Current schema, read-only transaction and statement timeout.                                                           |
| MySQL         | mysql:5.7.44 and mysql:8.4.11       | Current database. Grid editing, import and manual transaction writes require InnoDB and verifiable trigger visibility. |
| MariaDB       | mariadb:11.4                        | Distinct engine selection and tests using the MySQL protocol.                                                          |
| Redis         | redis:7.4.11-alpine                 | Single node or allowlisted cluster. SCAN and bounded ranges for strings, hashes, lists, sets, sorted sets and streams. |
| Elasticsearch | Elasticsearch 8.19.10               | Restricted REST paths, mapping changes and Query DSL. Document changes use version checks.                             |

SQL uses dialect-aware parsing and AST validation. The editor uses the registered SQL grammar when available and falls back to dialect token highlighting. The completion provider analyzes the current statement and resolves references from a catalog independent of the side panel filter. It caps catalog traversal at 10,000 objects and a 2 MiB name budget. Column lookups run in pairs with a 512 KiB budget. Incomplete metadata suppresses unprovable errors. Column requests share a bounded cache of 32 tables per connection. Refresh, disconnect and grant changes invalidate outstanding suggestions. On eligible tables the row editor verifies live column metadata, binds original values and requires a single matching row. Triggers, foreign keys, policies and privileges still need review. Use a dedicated account, particularly for views, functions and remote connections.

The execution limit is six in-flight dispatches. The client waits up to 15 seconds for the driver. Server work can outlive the wait. Pages allow 200 rows and 512 KiB of retained row data. Cells and command text have a 16 KiB limit. Driver buffers, server work and transient allocations can exceed these limits. SCAN counts are hints. Offset pages can move under concurrent changes. Ordering without a unique key is not guaranteed.

To add an engine, implement classification and execution for its supported operations. Validate identifiers, TLS and authentication, define cancellation behavior and bound the decoded result. Add a source form, command examples, safe actions, negative authorization tests and an isolated engine fixture. Keep unsupported actions unavailable.

## Native Agent {#native-agent}

`agent/src/tools/database_tool.rs` defines one typed tool. Root threads use the native tool registry and profile settings. Restricted workspaces cannot use it. The bridge resolves a local project to a panel without a dependency from Agent back to the UI. The database skill loads on demand.

Use `list` to discover explicit grants. Use `catalog`, `describe`, `browse` and `query` with the returned source ID. Use `show` to open a returned page. Use `read_result` with the result ID and result cursor to read another sample of a cached page. The cache retains up to eight pages per panel and checks thread and session IDs. Disconnecting or changing grants invalidates prior results. `open_console` creates an editable draft. `request_change` requires a separate local review even when the tool permission is set to allow.

Model output samples at most 20 rows and 24 columns with a 4 KiB value budget before JSON encoding. Labels and JSON fields are screened for sensitive names. Detection is heuristic. An alias or a free-text value can hide sensitive data. The current grant covers the source, so restrict the underlying account if narrower access is needed.

## Reproduce locally {#tests}

Run the following from the repository root. The integration command uses Node and a local Docker engine for development only. It publishes random loopback ports, creates disposable credentials and stops its own containers on exit. The optional `--ui` suite exercises native GPUI tool dispatch with real local databases and a memory-backed test credential provider. It never requires a production connection. The optional `--mysql57` switch replaces the MySQL 8 fixture with MySQL 5.7.44 and requires support for linux/amd64 containers. The fixtures use UTF-8 by default and exercise legacy latin1 column edits separately. The network tests also reject endpoints without a trusted TLS identity. They do not install a trust root.

```sh
cargo build --locked -p zed --bin zed
cargo test --locked -p database_core
node script/test-database.mjs --ui
node script/test-database.mjs --ui --mysql57
node script/test-database-routes.mjs
node script/test-database-tls.mjs
cargo test --locked -p database_ui --lib console::
cargo test --locked -p agent --lib database_tool
cargo test --locked -p zed --bin zed test_database_panel_coexists_with_outline
```

The SQLite bridge test uses an isolated project with a Java record and a MyBatis mapper. It compares the projected metadata with the fixture, resolves a misspelled column, opens a corrected draft and runs the corrected read. The test supplies the tool calls deterministically. It does not assess a model’s reasoning or parse arbitrary Java projects.

## Dependencies and design references {#dependencies}

The desktop crates use GPL-3.0-or-later. SQLx 0.8.6 is MIT or Apache-2.0. redis 1.8.4 is BSD-3-Clause. sqlparser 0.64 and sqlparser_derive 0.7 are Apache-2.0. arcstr 1.2 is Apache-2.0, MIT or Zlib. combine 4.6.10 is MIT. The CSV reader uses csv 1.4 and csv-core 0.1 under MIT or Unlicense. Redis slot routing uses the existing crc crate for XMODEM checksums. Elasticsearch uses the workspace fork of reqwest. The Docker images are test fixtures and are not bundled.

The [Zed proposal](https://github.com/zed-industries/zed/pull/50877) separates connection management, rendering and tools. Luma keeps protocol code independent of GPUI and uses the current native thread registry. [Oxyn](https://github.com/so-keyldzn/oxyn) separates driver contracts from the application. [DataGrip query consoles](https://www.jetbrains.com/help/datagrip/query-consoles.html), [introspection](https://www.jetbrains.com/help/datagrip/introspection.html) and [AI permissions](https://www.jetbrains.com/help/datagrip/settings-database-ai-tools.html) informed the target binding, object discovery and sharing decisions. No client source or proprietary assets were imported.

## Alternatives considered {#alternatives}

The [reference panel](https://github.com/so-keyldzn/zed/tree/feature/database-viewer-panel) uses three GPL-3.0-or-later crates. Its connection manager expects a different credentials API, and its result grid separates DML preview from application. In Luma, the panel and the native tool share request classification and approval, and the grid rechecks the original row under a transaction. Luma's local Zed base uses different GPUI and Agent APIs. We did not merge the fork.

| Reference                                                                                                                                  | Observation from public manifests and documentation                               | Luma decision                                                         |
| ------------------------------------------------------------------------------------------------------------------------------------------ | --------------------------------------------------------------------------------- | --------------------------------------------------------------------- |
| [Oxyn](https://github.com/so-keyldzn/oxyn)                                                                                                 | GPL-3.0-or-later application, four Apache-2.0 driver contract crates and SQLx 0.9 | Keep the current SQLx 0.8 lock and share SQLite linkage with the IDE. |
| [Tusk](https://github.com/alpcanaydin/tusk)                                                                                                | MIT, SQLx 0.8, gpui-kit 0.6, virtualized tables                                   | Use Luma's existing GPUI table and editor.                            |
| [dbdelve](https://github.com/ShayanAbbas1/dbdelve)                                                                                         | GPL-3.0-only, gpui-pre 0.3.9, tokio-postgres and rusqlite                         | Reuse the workspace runtime and avoid a second SQLite binding.        |
| [Locus](https://github.com/sao-coding/locus)                                                                                               | AGPL-3.0-only, gpui-kit 0.9.1 and separate protocol crates                        | Keep source-specific behavior and default production restrictions.    |
| [DBeaver](https://github.com/dbeaver/dbeaver) and [DbGate](https://github.com/dbgate/dbgate)                                               | Apache-2.0 and GPL-3.0 respectively. Object editors, plans and change previews    | Show the target and request before applying changes.                  |
| [Beekeeper Studio](https://github.com/beekeeper-studio/beekeeper-studio) and [Redis Insight](https://github.com/RedisInsight/RedisInsight) | Mixed GPL/commercial source and SSPL terms respectively                           | Study public workflows only. Avoid bundling either runtime.           |

These repositories were not marked archived at the December 2026 review. This is a source review, not a benchmark of the reference clients. SQLx provides a common Tokio and TLS path for four engines. Separate mysql_async, rust-postgres and rusqlite clients would add overlapping protocols. The Elasticsearch adapter uses a small set of REST routes with redirect and response limits. A larger API surface would warrant reevaluating the official client. The local SQL parser supports completion without starting a language server.

[DataGrip's data editor](https://www.jetbrains.com/help/datagrip/data-editor-and-viewer.html) separates staging from [submission](https://www.jetbrains.com/help/datagrip/submitting-and-reverting-changes.html). [Plans](https://www.jetbrains.com/help/datagrip/query-execution-plan.html), [diagrams](https://www.jetbrains.com/help/datagrip/diagrams.html) and [schema comparison](https://www.jetbrains.com/help/datagrip/schema-comparison-and-migration.html) have separate workflows. Luma uses separate native items for diagrams, schema comparison and import review. All changes still pass through the shared request gate. [Native AI tools](https://www.jetbrains.com/help/ai-assistant/use-ai-with-databases.html) and [MCP integrations](https://www.jetbrains.com/help/datagrip/mcp-server.html) also have different exposure boundaries. Luma only registers the native tool.

### Resolution and external Agent boundaries {#resolution}

The editor maps byte ranges and qualified SQL names to symbols. [IntelliJ’s reference contract](https://github.com/JetBrains/intellij-community/blob/cca144039ad99b046d902b58972a920f9307bb0c/platform/core-api/src/com/intellij/psi/PsiReference.java) and [Postgres Language Server’s catalog-aware completions](https://github.com/supabase-community/postgres-language-server/blob/15717ce2d98a9dede3c78ca0b2dff2aca98eef7c/crates/pgls_completions/src/complete.rs) informed that separation. Luma uses sqlparser and GPUI diagnostic sets. The resolver discards replies after a buffer revision, source session or schema refresh changes.

[DataGrip navigation](https://www.jetbrains.com/help/datagrip/code-editor-navigation.html) and [inspections](https://www.jetbrains.com/help/datagrip/running-inspections.html) informed the definition, reference and problem actions. Reference search scans open documents in the same session. An explicit routine search also requests a bounded page of visible candidate definitions from the current schema. The local resolver filters out comments and strings, retains positions and fingerprints, then revalidates the definition on click. Incomplete results are marked. The native Agent cannot request routine bodies.

The external bridge only appends an explicitly reviewed schema snapshot to an unchanged, idle ACP draft. The [MCP-over-ACP proposal](https://agentclientprotocol.com/rfds/mcp-over-acp) alone cannot establish authorization for an incoming tool request. The bridge does not start a listener or grant remote control.
