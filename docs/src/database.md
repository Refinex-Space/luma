# Luma Database

Open a local project, then run {#action database::ToggleFocus} in the command palette. Database is a built-in preview. You can connect to an existing SQLite file, MySQL, MariaDB, PostgreSQL, Redis or Redis Cluster, or Elasticsearch. No Agent account or external server is needed to use the panel.

## Connect {#connect}

1. Choose an engine in the empty panel or use **+ → Data source**. The name is optional. Use the gear button to manage saved connections.
2. For SQLite, choose an existing file. For other engines, enter the host and port separately, then supply the credentials for that server.
   - **MySQL and MariaDB** accept a username and password without a default database. Expand the instance to browse databases visible to this account, then click a database to see tables and views. Use the back arrow beside the database name to switch. Switching closes the previous session, including Agent access. Open a new console for the selected database.
   - **PostgreSQL** uses the username as the database name when the field is empty. If that database does not exist, enter an accessible database explicitly.
   - **Redis** defaults to password authentication. Select **No auth** for an unauthenticated instance or **ACL** for a named user. Under **Advanced**, the optional database number defaults to 0. Changing to **No auth** removes the stored password on save.
   - **Elasticsearch** accepts an optional index. Leave the username empty to use an API key.
3. Choose a transport under **SSH / TLS** or **Security**. New SQL and Redis connections start with plain TCP. Remote connections without full identity verification require explicit risk confirmation before testing or saving. Use verified TLS or SSH on untrusted networks.
4. Choose **Test connection**, then **Save**. Saving does not connect. Click the source to load its objects. Use the source menu to edit or duplicate it. A blank password reuses a saved credential only for the same target. Duplicating a source excludes the credential.
5. Filter objects with the search field and magnifier. Open an object or right-click it for its structure, data and available actions. Refresh after schema changes. Disconnect to revoke Agent access.

The panel saves connection fields in local workspace state. Passwords and API keys use the operating system credential store. Never put credentials in names, connection URLs, console text or Agent messages.

### TLS modes {#tls-modes}

| Mode | Behavior |
| --- | --- |
| Disabled | Plain TCP without encryption. Redis passwords and commands can be visible on the network. |
| Preferred | Request TLS and allow plaintext if the server lacks TLS. Server identity is unchecked. |
| Required | Require encryption without verifying the server certificate. |
| Verify CA | Verify the certificate chain without matching the hostname. |
| Verify identity | Verify the certificate chain and the host. Use the DNS name or IP address listed in the certificate. |

MySQL, MariaDB and PostgreSQL offer all five modes. Redis offers disabled or verified TLS. Remote Elasticsearch requires verified TLS. For private certificate authorities, select a local PEM CA file under the verification mode. Changing the transport or CA path requires re-entering saved credentials. A failed verification never triggers a plaintext retry.

### SSH and Redis Cluster {#routes}

For SSH on Windows, macOS or Linux, first verify the remote host key in OpenSSH and load your key into your local SSH agent. Windows uses the system OpenSSH Client and its SSH agent. Choose a network SQL engine or Redis, use the database port with host `127.0.0.1`, then set the SSH host, port and user under **SSH / TLS**. Luma forwards to the SSH server's loopback interface. It rejects unknown or changed host keys. This mode cannot be combined with database TLS, Redis Cluster or Elasticsearch.

Redis Cluster always uses database 0. Enter one primary on the first tab. Enable **Redis Cluster** under **SSH / TLS** and list the other primaries as comma-separated `host:port` pairs. Use the addresses reported by the server. Refresh the list after a topology change. The key browser scans each primary. A raw SCAN command scans the selected node.

## Run a request {#run}

Choose **Console** on an expanded source. Check the target in the tab. Use {#action database::RunQuery} for the selection or the statement at the cursor. Use {#action database::RunScript} for the entire SQL editor. A script can contain up to 16 statements and 16 KiB. Review each change separately. Switch results with the arrows above the grid. On failure, the remaining statements are skipped. Previously committed changes remain in the database. The execution policy rejects comments, arbitrary functions and EXPLAIN ANALYZE.

```sql
SELECT 1 AS example
```

### SQL completion {#sql-completion}

Start typing a keyword, function or table name. After FROM or JOIN, the editor suggests objects in the loaded catalog. After a table alias and a dot, it looks up the real columns for that alias. Use Tab to accept a suggestion. You can also invoke {#action editor::ShowCompletions}. On macOS the input source shortcut can intercept Control+Space.

For example, with a books table and an orders table, type `o.` in the WHERE clause to see only order columns. Move back into the SELECT list and type `b.` to see book columns.

```sql
SELECT b.title, o.quantity
FROM books b
JOIN orders o ON o.book_id = b.id
WHERE o.quantity > 0
```

Refresh the source after changing the schema. Completion loads catalog pages independently of the side panel filter, resolves referenced tables in pairs and shows up to 128 suggestions. Derived tables and CTEs use explicit projection names. A wildcard projection may leave columns unknown.

**Format SQL** formats up to 16 statements together. It leaves the entire editor unchanged if any statement fails the safety or parse checks. The line and column indicator jumps to the syntax issue. The **Problems** control lists unknown objects, misspelled columns and ambiguous names. Select an issue to jump to the identifier. When a suggestion is available, **Apply quick fix** changes only that identifier. Undo restores the original text. Neither action runs the query. The checker skips uncertain conclusions when catalog information is incomplete. It does not execute your SQL.

Use {#action database::GoToDefinition} to open a referenced table, field or routine. Use {#action database::FindReferences} to navigate up to 128 matches in open consoles for the same source. For a routine, this action also checks visible caller definitions in the current schema, including routines you have not opened. Click a match to open the caller at the exact location. PostgreSQL, MySQL and MariaDB also expose **Procedures and functions** in the source tree. The definitions are read-only. Dynamic SQL inside a routine may not resolve.

The clock opens up to 50 recent successful query templates per target. Opening a template creates a draft. Replace placeholders before running it. SQL values, Redis arguments and Elasticsearch request bodies are omitted. Use **Clear query history** to remove templates for this target. Removing the source also clears its current history. History remains disabled for legacy production sources.

### Results {#results}

Use **Explain query** for a read plan. Browse a table for server-side paging. A query returns one bounded page. Select cells, rows or columns to copy them. Export writes the current page as JSON. SQL NULL is distinct from an empty string. Truncated values are incomplete.

For Redis, scan a pattern or read a bounded range. Run each command separately.

```text
SCAN 0 MATCH cache:* COUNT 100
TTL cache:example
LRANGE recent 0 19
```

For Elasticsearch, place the method and path on one line and an optional JSON object below. Substitute your index for books.

```text
POST /books/_search
{"size":10,"query":{"match_all":{}}}
```

## Review changes {#review}

New connections use the database account’s permissions for supported operations. To remove protection on a connection saved by an older version, edit it, choose **Use account permissions…**, confirm and save. Reconnect after editing the configuration. Review the target and exact request before choosing **Apply once**. The decision applies to a single request.

- SQL changes execute one statement at a time. UPDATE and DELETE require a WHERE clause. Use an INSERT statement to add a row. Cell editing and row deletion are restricted to eligible base tables with verifiable primary keys and original values. Refresh on a conflict.
- Redis accepts selected key, value and expiry operations. SET can replace a value and its expiry.
- Elasticsearch creates documents without overwriting an existing ID. Update and delete require the original sequence number and primary term. Index deletion and bulk operations are unavailable.

Choose **Begin** to keep a transaction open in one SQL console. Review individual changes, then **Commit** or **Roll back**. A failed manual transaction must be rolled back. DDL is blocked inside manual transactions. MySQL and MariaDB require eligible InnoDB tables and permission to inspect triggers for manual writes, grid edits and imports. Closing the console, disconnecting or remaining idle for three minutes initiates rollback. The Agent and table editor do not join your transaction.

**Stop** requests cancellation for SQL console statements. Only an acknowledgement from the driver confirms interruption. A timed-out request or a cancelled wait can still have changed the database. Check independently before retrying.

## Explore structure and import {#structure}

Open a connected SQL source's menu. **ER Diagram** shows relationships found in metadata. **Compare schemas** compares the selected source with a second connected SQL source. The comparison is read-only. Both views support up to 64 tables and 1,500 columns.

Choose **Import data** on a writable source. Pick a regular table and a UTF-8 CSV with a header or a JSON array of flat objects. Review the generated INSERT before approving. Each batch is limited to 100 rows, 64 columns and 16 KiB. Unsupported table types, triggers and unsafe conflict policies can prevent import.

## Work with the native Agent {#agent}

The sparkle button on a connected source controls access for native Agent threads in this workspace. **Metadata only** allows structure discovery. **Include data** also allows bounded reads and proposals for changes. Redis key names require data access. Each change still requires approval. Use **Revoke** or disconnect to stop further access.

A metadata grant shares SQL object and column names with normalized type information. DDL literals and trigger bodies stay out of automatic summaries. Where the original fields cannot be verified, including ad hoc SQL queries and document reads, review the actual sample before sharing it with the provider. This also applies to cached pages.

Open an editable native Agent thread before adding an object, query or selection. Review the preview before adding it to the draft. Tool output and sent drafts can reach your model provider and remain in session history. Sensitive field detection cannot identify all personal information or renamed columns. Share only data you are allowed to disclose. Revocation cannot recall content already sent.

For an external ACP conversation, right-click an eligible table and choose **Preview schema for external Agent**. Review the exact snapshot before adding it to an editable draft. The draft may be saved locally. You control when it is sent. External agents, terminals and MCP servers receive no Database grants. Their own filesystem and network access must be controlled separately.

## Panel settings {#settings}

```json [settings]
{
  "database_panel": {
    "button": true,
    "dock": "left",
    "default_width": 310
  }
}
```

See [Database internals and limitations](./development/database.md) for the driver matrix and test command.
