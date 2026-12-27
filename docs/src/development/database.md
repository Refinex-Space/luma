# Database internals

[Using Database](../database.md) covers the panel and console. The desktop binary links both crates. A saved profile never causes a database connection at startup.

## Execution path {#execution-path}

`zed::initialize_panels` installs the panel for local projects. The workspace owns its source list, active sessions and current object pages. `database_ui` uses the local app database for non-secret fields and GPUI platform credential APIs for secrets, including development builds. The default development credentials provider can write a file. Changing a connection target changes the credential lookup key.

`database_core` has no GPUI dependency. An immutable `Source` contains the engine, target, UUID and safety flags. `Session` binds this snapshot to a grant and a revocation flag. A session represents access to a data source. Ordinary requests use short connections. A manual transaction pins a connection to the console and session. At most three transactions can be open. Expiration after 180 seconds of inactivity triggers a rollback attempt. Session changes invalidate the old transaction. SQL console cancellation uses the SQLite progress handler, a scoped PostgreSQL backend cancellation, or MySQL/MariaDB KILL QUERY on a checked connection and query marker.

`Request::prepare` classifies a typed operation, checks session access and records the decision. The UI asks for confirmation before a change. It executes the same owned request once and checks the session again. New connections use account permissions. Legacy production and read-only sources reject writes until protection is explicitly removed and saved. Administrative operations outside driver allowlists fail closed. Generic SQL changes can affect many rows. A WHERE clause does not prove a change is small.

The local app database directory holds `database-audit.log` and one rotated file. Entries include a timestamp, request ID, source ID, session ID, actor, risk and phase. No query, bound value or row is written. An approved dispatch without a final outcome requires independent verification. The log is local and mutable. It cannot replace server-side auditing.

MySQL and MariaDB keep a grant-free instance catalog from `information_schema.SCHEMATA` with a bound filter and pagination. The panel expands a configured default database on initial connect. Each expanded database has its own catalog request, cursor history and metadata. A single virtual list renders visible database, table, column and routine rows. The tree and the selected database share the saved endpoint for credential lookup. Schema and routine operations use the exact branch session.

The toolbar tracks one active database. Changing or collapsing that database revokes the previous grant. MySQL and MariaDB use an opaque session UUID as the Agent source ID for each grant. An old tool request cannot resolve to a database authorized later on the same server. Native consoles use a separate grant-free session per target, and keep independent execution state. An explicit grant change invalidates native targets for that database. Disconnecting or editing the connection closes all its branches and native targets.

The table designer validates one typed change at a time. The plan quotes identifiers, validates literal defaults and a restricted CHECK expression tree, and compares live metadata on the execution connection after approval. Foreign keys require a matching complete unique key. PostgreSQL locks involved tables within a transaction. The [SQLite rebuild](https://www.sqlite.org/lang_altertable.html) runs inside an immediate transaction, checks storage classes, values, row identity, sequences and foreign keys, and recreates supported indexes and triggers. Unsupported structures such as generated columns or WITHOUT ROWID tables prevent a rebuild.

For [MySQL MODIFY](https://dev.mysql.com/doc/refman/8.4/en/alter-table.html) and MariaDB, the designer checks strict mode and preserves supported column attributes from the original definition. It rejects an unrecognized definition. There is a short race between comparison and implicit-commit DDL. Identical metadata cannot reliably distinguish every replacement table. These dedicated operations leave ordinary SQL and Agent permissions unchanged.

Routine calls use dedicated signature and call operations. PostgreSQL resolves overloads from [pg_proc](https://www.postgresql.org/docs/current/catalog-pg-proc.html), checks identity and definition again and explicitly casts bound inputs. [MySQL CALL](https://dev.mysql.com/doc/refman/8.4/en/call.html) and MariaDB calls use connection-local variables for OUT and INOUT parameters on a private connection. The UI separates named output from the first ordinary result set. Remaining results are drained. The signature check cannot exclude concurrent DDL between verification and invocation. The Agent cannot call routines or receive their result pages. The MySQL fixture disables binary logging to let its test account create functions without server administration privileges.

The result grid uses page identity and local type flags for copying and exporting. Full export accepts a local user's original read-only operation and rechecks its result columns. SQL uses a single stream on a separate read connection. SQL and Redis batches flush at 128 rows or about 256 KiB, with an 8 MiB decoded row limit. Redis can buffer a full command reply before applying that limit. Hashes and sets track member digests to detect duplicates during [SCAN](https://redis.io/docs/latest/commands/scan/). Length and type checks cannot detect every concurrent edit.

[Elasticsearch pagination](https://www.elastic.co/guide/en/elasticsearch/reference/8.19/paginate-search-results.html) uses a point in time, search_after and a shard document tie-breaker. Each response is capped at 8 MiB. A sorted search also tracks document numbers in up to 16,384 sparse 4,096-bit blocks. A duplicate, partial response, early termination or mismatched total fails the export. The worker tries to close the latest snapshot even when the receiver goes away. If close cannot be confirmed, the worker records the failure. Network loss can leave a snapshot until its one-minute keep-alive expires.

A bounded channel feeds a buffered temporary file in the destination directory. After the read and write agree on the row count, the writer synchronizes the file, checks session and cancellation state, and publishes without replacement. The 15-minute deadline applies to the full database read. Audit records include the target digest prefix and the published row count. CSV protections are retained during import. The normal import limits still apply to JSON arrays.

SQLx uses native TLS for SQL connections. The locked rustls adapter in SQLx 0.8.6 does not recognize the newer hostname mismatch error in CA-only mode. The legacy booleans retain their credential digest bytes. A custom CA path and each additional TLS mode have distinct keys. Windows OpenSSH forwarding uses a reserved loopback port with exclusive binding and checks the connected process ID. Linux and macOS use a private Unix socket.

### Object search

`Operation::Search` requires a local user. [DataGrip’s object navigation](https://www.jetbrains.com/help/datagrip/database-explorer.html) informed the separation between browsing a filtered page and locating an object across catalogs. MySQL and MariaDB use one parameterized [metadata query](https://dev.mysql.com/doc/refman/26.10/en/information-schema-introduction.html) per page with name predicates on each catalog branch. The search never fetches routine bodies. PostgreSQL limits results to the active schema and visible relations.

[Redis SCAN](https://redis.io/docs/latest/commands/scan/) can return empty batches with nonzero cursors and repeat keys. The driver filters key names before reading types and expiry, reuses a connection for up to 20 scans and checks a 250 ms budget between batches. A regular expression uses the existing Rust regex dependency with bounded compilation. The panel debounces input for 200 ms, deduplicates Redis keys, and limits automatic fetching to eight requests per round. Continuing a search reuses its cursor. Clearing input, closing the window or changing the session abandons pending results. A request already sent may finish.

## Object navigation and query lifetime {#query-lifetime}

[DataGrip query consoles](https://www.jetbrains.com/help/datagrip/query-consoles.html) and the [DBeaver navigator](https://dbeaver.com/docs/dbeaver/Database-Navigator/) informed the separation of a query identity from its tab and the active catalog. The panel has one inline search per selected instance. Search results and the object tree use the remaining flex height, with a virtual list for the rows. Selecting a hit checks the session and input again.

The workspace retains query consoles through a release listener. The panel has a weak handle to the directory to avoid retaining itself through the console. Reopening activates an existing item across panes or restores that same entity. Deleting checks the original target again, removes the item, drops its reference to the shared metadata target and requests rollback for a live transaction. An explicit disconnect invalidates the source. Full catalog refresh can retire targets for vanished databases. Filtered or partial catalogs cannot prove absence.

[DataGrip data editor settings](https://www.jetbrains.com/help/datagrip/settings-tools-database-data-views.html) informed alternating rows and value presentation. Selection, clipboard and export operate on the actual cells. SQL editor diagnostics are cleared when input changes and rebuilt only for the current text and metadata revision.

Query names belong to the live console. Duplicate and open-file operations create new drafts without executing them. Save writes to a temporary file beside the destination, checks the editor snapshot and publishes without overwriting. The file contains the editor text and no generated connection metadata.

### Browsing and pagination

The [DataGrip data editor](https://www.jetbrains.com/help/datagrip/explore-data-in-data-editor.html) informed the separation of server filters and local result search. The server validates table and column names against metadata, binds typed values, and appends available primary-key columns to the sort order. A native browse page carries a private origin tied to its session, result ID, object, schema and view options. Full export validates that origin, starts at offset zero and applies the same conditions. A missing or changed origin blocks the export. The projection wizard uses its own explicit read.

The console revalidates the original SELECT and each translated page as read-only statements. Only plain numeric terminal limits are rewritten. Manual transactions cannot request these fresh reads. Each result retains its executed SQL and previous offsets independently. The client installs a new page only after verifying its target, active result, cancellation state and column names.

[Redis Insight](https://redis.io/docs/latest/develop/connect/insight/) informed the typed key editor. A private connection holds [WATCH](https://redis.io/docs/latest/develop/using-commands/transactions/) from inspection through approval and MULTI/EXEC. The mutation plan checks the database, hash slot, value type, expiry and command restrictions. A cancelled inspection releases its connection. The raw console and Agent do not inherit this write interface.

[Discover](https://www.elastic.co/docs/explore-analyze/discover/document-explorer) informed the Elasticsearch document grid. It derives operators from the mapping and generates restricted single-index search requests. Missing fields, explicit nulls and unavailable source are distinct. The page window uses live reads. Only the separate full export uses a point in time.

## Native management and transfer {#native-management}

[Navicat's import workflow](https://www.navicat.com/manual/online_manual/en/navicat_18/win_manual/import_wizard.html) separates mapping from execution. A file snapshot is mapped before the first batch. Each approval uses the existing checked import path. The [export workflow](https://www.navicat.com/manual/online_manual/en/navicat_18/win_manual/export_wizard.html) led to a separate table wizard that reuses the result stream and file publication checks.

MySQL and MariaDB management plans use a local, grant-free session. The UI freezes inputs for approval. Core rechecks the target, engine, metadata and permissions on the execution connection. [MySQL implicit commits](https://dev.mysql.com/doc/refman/8.4/en/implicit-commit.html) make duplicate-with-data a two-step operation. [CREATE TABLE LIKE](https://dev.mysql.com/doc/refman/8.4/en/create-table-like.html) does not copy foreign keys. A failed second step can leave the first change in place. A confirmed or uncertain database deletion retires that database's native query bindings.

The SQL file path is separate from console execution. It validates the file in advance, retains its approved snapshot, and logs a digest, progress and final outcome. It never enables arbitrary client commands. Each DML statement locks and checks its target before execution. Cascading changes, trigger visibility and [partial privilege revocation](https://dev.mysql.com/doc/refman/8.4/en/partial-revokes.html) require care. Lack of global visibility may prevent DELETE and indexed UPDATE even with ordinary write privileges.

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

The execution limit is six in-flight dispatches. The integration harness uses four core test threads so multi-request cases can share the same capacity limit. The client waits up to 15 seconds for the driver. Server work can outlive the wait. Pages allow 200 rows and 512 KiB of retained row data. Cells and command text have a 16 KiB limit. Driver buffers, server work and transient allocations can exceed these limits. SCAN counts are hints. Offset pages can move under concurrent changes. Ordering without a unique key is not guaranteed.

To add an engine, implement classification and execution for its supported operations. Validate identifiers, TLS and authentication, define cancellation behavior and bound the decoded result. Add a source form, command examples, safe actions, negative authorization tests and an isolated engine fixture. Keep unsupported actions unavailable.

## Shared database access in Chat {#native-agent}

The `luma_resources_v1` handler in `agent_servers/src/resources.rs` checks the session, project, connection generation and action. `database_ui/src/integration.rs` binds the current chat to the selected source and access level. A restricted project cannot use the share. See [Resource calls in Chat](./agent-runtimes.md#resource-service).

Start with `database.list` and use the returned `reference` for one source. The operations include `database.catalog`, `database.describe`, `database.browse` and `database.query`. Use `database.read_result` for a cached page or `database.open_console` for an editable draft. A `database.request_change` requires a separate local review. Changing or disconnecting a source invalidates its grant. A result view uses the approved snapshot.

Model output samples at most 20 rows and 24 columns with a 4 KiB value budget before JSON encoding. Labels and JSON fields are screened for sensitive names. Detection is heuristic. An alias or a free-text value can hide sensitive data. The current grant covers the source, so restrict the underlying account if narrower access is needed.

## Reproduce locally {#tests}

Run the following from the repository root. The integration command uses Node and a local Docker engine for development only. It publishes random loopback ports, creates disposable credentials and stops its own containers on exit. The optional `--ui` suite exercises native GPUI tool dispatch with real local databases and a memory-backed test credential provider. It never requires a production connection. The optional `--mysql57` switch replaces the MySQL 8 fixture with MySQL 5.7.44 and requires support for linux/amd64 containers. The fixtures use UTF-8 by default and exercise legacy latin1 column edits separately. The network tests also reject endpoints without a trusted TLS identity. They do not install a trust root.

```sh
cargo build --locked -p zed --bin zed
cargo test --locked -p database_core
node script/test-database.mjs --ui
node script/test-database.mjs --ui --mysql57
node script/test-database.mjs --visual
node script/test-database.mjs --privileges
node script/test-database.mjs --privileges --mysql57
node script/test-database-routes.mjs
node script/test-database-tls.mjs
cargo test --locked -p database_ui --lib console::
cargo test --locked -p agent_servers --lib resources::
cargo test --locked -p database_ui --lib console::execution::tests::legacy_database_policy_can_revoke_an_approval_in_progress
cargo test --locked -p zed --bin zed test_database_panel_coexists_with_outline
```

The separate `--privileges` suite starts only disposable MySQL and MariaDB containers. Within those fixtures the test account receives global SELECT and a table-specific TRIGGER grant. The suite checks case-sensitive database and table names and compares an ordinary write with a cascading change. The main suite runs without global SELECT.

On macOS with Metal, `--visual` renders the native GPUI workspace in Chinese against local MySQL, Redis and Elasticsearch fixtures. It exercises simultaneous database branches, same-name tables, menus, saved query identities, filters, paging, key management and document details. It writes screenshots to `target/database-visual/` or `VISUAL_TEST_OUTPUT_DIR`. Use `LUMA_DATABASE_VISUAL_TALL=1` to check the 920-pixel viewport with 80 inventory tables and a Unicode query fixture. The visual check uses an offscreen window. It does not exercise system focus, native dialogs or OS-level input.

Set `LUMA_DATABASE_MILLION_ROWS=1` for the SQLite export test to write and check 1,000,003 rows instead of 100,003. Allow about 300 MiB of scratch space in addition to build artifacts. The test also cancels a second export and verifies competing-file and session revocation behavior.

The SQLite bridge test uses an isolated project with a Java record and a MyBatis mapper. It compares the projected metadata with the fixture, resolves a misspelled column, opens a corrected draft and runs the corrected read. The test supplies the tool calls deterministically. It does not assess a model’s reasoning or parse arbitrary Java projects.

## Dependencies and design references {#dependencies}

The desktop crates use GPL-3.0-or-later. SQLx 0.8.6 is MIT or Apache-2.0. redis 1.8.4 is BSD-3-Clause. sqlparser 0.64 and sqlparser_derive 0.7 are Apache-2.0. arcstr 1.2 is Apache-2.0, MIT or Zlib. combine 4.6.10 is MIT. The CSV reader uses csv 1.4 and csv-core 0.1 under MIT or Unlicense. Redis slot routing uses the existing crc crate for XMODEM checksums. Elasticsearch uses the workspace fork of reqwest. The Docker images are test fixtures and are not bundled.

The [Zed proposal](https://github.com/zed-industries/zed/pull/50877) separates connection management, rendering and tools. Luma keeps protocol code independent of GPUI and binds shared resources to the current chat. [Oxyn](https://github.com/so-keyldzn/oxyn) separates driver contracts from the application. [DataGrip query consoles](https://www.jetbrains.com/help/datagrip/query-consoles.html), [introspection](https://www.jetbrains.com/help/datagrip/introspection.html) and [AI permissions](https://www.jetbrains.com/help/datagrip/settings-database-ai-tools.html) informed the target binding, object discovery and sharing decisions. No client source or proprietary assets were imported.

The toolbar follows the current schema model in [DataGrip](https://www.jetbrains.com/help/datagrip/quick-start-guide.html). The object editor combines [Navicat’s object-specific controls](https://www.navicat.com/en/products/navicat-for-mysql) with a [DDL preview](https://www.jetbrains.com/help/datagrip/create-and-modify-dialogs.html). The grid uses the accessed cell as the starting point for [format-aware copying](https://dbeaver.com/docs/dbeaver/Data-Viewing-and-Editing/). The Redis and Elasticsearch editors use the key and request concepts from [Redis Insight](https://redis.io/docs/latest/develop/connect/insight/) and [Kibana Console](https://www.elastic.co/docs/explore-analyze/query-filter/tools/console).

## Alternatives considered {#alternatives}

The [reference panel](https://github.com/so-keyldzn/zed/tree/feature/database-viewer-panel) uses three GPL-3.0-or-later crates. Its connection manager expects a different credentials API, and its result grid separates DML preview from application. In Luma, the panel and the resource handler share request classification and approval, and the grid rechecks the original row under a transaction. Luma's local Zed base uses different GPUI and Agent APIs. We did not merge the fork.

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
