# Luma Database

Open a local project, then run {#action database::ToggleFocus} in **Find Action**. Database is a built-in preview. You can connect to an existing SQLite file, MySQL, MariaDB, PostgreSQL, Redis or Redis Cluster, or Elasticsearch. No Agent account or external server is needed to use the panel.

## Connect {#connect}

1. Choose an engine in the empty panel or use **+ → Data source**. The name is optional. Use the gear button to manage saved connections.
2. For SQLite, choose an existing file. For other engines, enter the host and port separately, then supply the credentials for that server.
   - **MySQL and MariaDB** list the databases visible to your account under the connection. A configured default database expands automatically on first connect. Click a database name or its arrow to expand or collapse it in place. You can keep several databases open at once. Expand a table to see its columns, or open **Procedures and functions** under the same database.
   - **PostgreSQL** uses the username as the database name when the field is empty. If that database does not exist, enter an accessible database explicitly.
   - **Redis** defaults to password authentication. Select **No auth** for an unauthenticated instance or **ACL** for a named user. Under **Advanced**, the optional database number defaults to 0. Changing to **No auth** removes the stored password on save.
   - **Elasticsearch** accepts an optional index. Leave the username empty to use an API key.
3. Choose a transport under **SSH / TLS** or **Security**. New SQL and Redis connections start with plain TCP. Remote connections without full identity verification require explicit risk confirmation before testing or saving. Use verified TLS or SSH on untrusted networks.
4. Choose **Test connection**, then **Save**. Saving does not connect. Click the source to load its objects. Use the source menu to edit or duplicate it. A blank password reuses a saved credential only for the same target. Duplicating a source excludes the credential.
5. Type in the search field below the connection to find objects. Open an object or right-click it for its structure, data and available actions. Refresh after schema changes. Disconnect to revoke Agent access.

The panel saves connection fields in local workspace state. Passwords and API keys use the operating system credential store. Never put credentials in names, connection URLs, console text or Agent messages.

### TLS modes {#tls-modes}

| Mode            | Behavior                                                                                             |
| --------------- | ---------------------------------------------------------------------------------------------------- |
| Disabled        | Plain TCP without encryption. Redis passwords and commands can be visible on the network.            |
| Preferred       | Request TLS and allow plaintext if the server lacks TLS. Server identity is unchecked.               |
| Required        | Require encryption without verifying the server certificate.                                         |
| Verify CA       | Verify the certificate chain without matching the hostname.                                          |
| Verify identity | Verify the certificate chain and the host. Use the DNS name or IP address listed in the certificate. |

MySQL, MariaDB and PostgreSQL offer all five modes. Redis offers disabled or verified TLS. Remote Elasticsearch requires verified TLS. For private certificate authorities, select a local PEM CA file under the verification mode. Changing the transport or CA path requires re-entering saved credentials. A failed verification never triggers a plaintext retry.

### SSH and Redis Cluster {#routes}

For SSH on Windows, macOS or Linux, first verify the remote host key in OpenSSH and load your key into your local SSH agent. Windows uses the system OpenSSH Client and its SSH agent. Choose a network SQL engine or Redis, use the database port with host `127.0.0.1`, then set the SSH host, port and user under **SSH / TLS**. Luma forwards to the SSH server's loopback interface. It rejects unknown or changed host keys. This mode cannot be combined with database TLS, Redis Cluster or Elasticsearch.

Redis Cluster always uses database 0. Enter one primary on the first tab. Enable **Redis Cluster** under **SSH / TLS** and list the other primaries as comma-separated `host:port` pairs. Use the addresses reported by the server. Refresh the list after a topology change. The key browser scans each primary. A raw SCAN command scans the selected node.

## Find objects and keys {#find-objects}

Type in the search field under a connected source. The object tree gives way to a list of matches. Use Up and Down to select a match, then press Enter to open it. Press Escape or clear the field to return to the tree. With multiple saved connections, the separate filter button in the panel header narrows the list of connections.

The highlighted database is the target of the connection toolbar. Expanding another database makes it active once its tables load. To activate an already expanded database, right-click it and choose **Set as active database**. Changing or collapsing the active database revokes its Agent grant. SQL tabs keep their own targets.

The terminal icon on the connection row creates a query for the highlighted database. Right-click a particular database to start a query for it without changing the highlighted database.

- **MySQL and MariaDB** search the visible databases on this instance, including tables, views, procedures and functions. Search for `orders` to compare matches across databases or `reporting.orders` to limit the search to one database. Exact object names and prefixes appear first. Choosing a database reveals it in the tree. Choosing a table, view or routine opens the matching object under the database shown in the search result. Other tabs keep their own targets.
- **PostgreSQL** searches the current schema. **SQLite** searches the current file. **Elasticsearch** searches index names within the connection scope.
- **Redis** matches key names in the selected logical database. Use `cart` for a substring, `cart:*` for a prefix, or `cart:??` for two trailing characters. Enable the regular expression button to use patterns such as `^cart:[0-9]+$`. In this mode matching happens locally on scanned keys. Searching does not fetch values. **Stop** pauses the scan and **Continue search** uses the next cursor. A scan of a changing keyspace is not a snapshot.

Search terms are limited to 256 bytes. Results accumulate up to 4,000 entries or 2 MiB of labels. Refine the search if the list is truncated.

## Run a request {#run}

Right-click a source or database and choose **New query**. Each invocation opens a fresh numbered console. From a table, the same command starts a new draft with a limited SELECT. Click a table name to browse immediately. Expand the chevron to see column names and types, then click a field to jump to its definition.

**Query windows** lists consoles by target database under the connection. Click a row to focus its existing tab or reopen it with the same draft and results. The context menu distinguishes two actions.

- **Close Tab** hides the tab and keeps the console in the workspace, including any open transaction. The transaction idle timeout still applies.
- **Delete query window** discards the draft and results and attempts to roll back an open transaction. Stop a running query or export first. Other consoles remain available.

Right-click a query to rename it or create a duplicate. The duplicate opens on the same database with an independent editor, empty results and no open transaction. Clear the name to return to the numbered title.

The directory lives in memory. Before disconnecting, editing the connection, changing its grant or closing the workspace, use **SQL drafts → Save SQL draft as…** to keep your work. This writes the entire editor, including literal values and comments, as plain text to a new file. Check it for secrets. Luma leaves existing files untouched.

Choose **Open SQL as draft…** from the connection or SQL drafts menu to open a regular UTF-8 `.sql` file up to 1 MiB in a new console. Opening a draft never runs it. If prompted, review the effect of converting line endings to LF on multiline strings. The normal execution limits still apply.

In MySQL and MariaDB, the selector next to **Run** changes the current tab's database. Type to filter the list and use the arrow keys and Enter to choose. Click outside the selector or press Escape to dismiss it. Check the database in the tab before running SQL. Switching preserves the draft and clears its previous results. If the new database cannot be opened, the original target stays selected. Finish any active transaction or row edit before switching. Disconnecting or changing the connection invalidates its tabs.

Use {#action database::RunQuery} for the selection or the statement at the cursor. Use {#action database::RunScript} for the entire SQL editor. A script can contain up to 16 statements and 16 KiB. Review each change separately. Click a result tab above the grid to revisit a statement. Drag the separator to resize the editor and results. Double-click it to reset the split. On failure, the remaining statements are skipped. Previously committed changes remain in the database. The execution policy rejects comments, arbitrary functions and EXPLAIN ANALYZE.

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

Use {#action database::GoToDefinition} to open a referenced table, field or routine. Use {#action database::FindReferences} to navigate up to 128 matches in open consoles for the same source. For a routine, this action also checks visible caller definitions in the current schema, including routines you have not opened. Click a match to open the caller at the exact location. PostgreSQL, MySQL and MariaDB also expose **Procedures and functions** in the source tree. Click a name to view its read-only definition. Dynamic SQL inside a routine may not resolve.

To execute a routine, right-click it and choose **Run procedure…** or **Run function…**. For an overloaded PostgreSQL routine, select the signature by its input types. Enter values for IN and INOUT parameters. Select NULL for a null argument. OUT parameters need no input. The dialog shows named outputs separately from the first ordinary result set.

Review the target, signature and arguments before approving. Even a function can have side effects. Each call uses a separate connection and requires its own approval. Calls support up to 128 simple parameters and 16 KiB of input values in total. Default and variadic parameters, unsupported types and ambiguous signatures prevent execution. Avoid concurrent changes to routine definitions. Read-only and production profiles cannot run routines.

The clock opens up to 50 recent successful query templates per target. Opening a template creates a draft. Replace placeholders before running it. SQL values, Redis arguments and Elasticsearch request bodies are omitted. Use **Clear query history** to remove templates for this target. Removing the source also clears its current history. History remains disabled for legacy production sources.

### Results {#results}

Click a SQL table or view to open the data grid. Choose **SQL** to show or hide its editor. The grid and the editor keep separate conditions. Use **Explain query** in the editor for a read plan.

- **Filter and sort** queries the whole table on the server. Combine up to four conditions with AND and choose up to three sort columns in priority order. Right-click a cell to filter by its value, including NULL. Column headings show active filters and sort directions. Use the clear button to remove the filter and sort together.
- Use the page size menu to choose 25, 50, 100 or 200 rows. The byte limit can shorten a page. Use the arrows to change pages or return to the first page. Refresh keeps the current offset and conditions.
- **Find in this page** searches the loaded cells only. With focus in the grid use Cmd+F on macOS or Ctrl+F elsewhere, then Enter or Shift+Enter to move between matching cells. Escape returns focus to the grid.
- For an eligible read-only SELECT in autocommit mode, use the arrows beside the result range to continue reading. Each result in a script keeps its own position. Luma reissues the original statement, preserving a simple numeric LIMIT and OFFSET. Subsequent edits to the SQL do not affect that result. For other queries, specify the desired range yourself.

Each page is a new read. Use an ORDER BY that uniquely orders the rows. If data changes between reads, you may see the same row twice or miss a row.

Right-click a value, row number or column heading for copy options. **Copy row as INSERT** quotes identifiers for the active SQL dialect and preserves SQL NULL and numeric values. For joins, aliases and other ambiguous projections, specify a target table and check the output column names before using the SQL. Copying does not run it.

Choose **Export results** in the grid toolbar or the right-click menu, then select a scope and format.

- **Current page · new file only** saves the displayed result. Check the row count and truncation indicator. Incomplete cells and binary previews cannot be saved.
- **All rows · re-run read** opens a new read for the selected result. Check the original query and target in the prompt. Editing the console does not change the export. A SQL query keeps its own LIMIT and OFFSET. Browsing a table starts at the first row. For filtered tables, **All matching rows · re-run read** keeps the applied conditions and sort order across all pages. Finish any manual transaction first. The new read may see changes since the preview.

Use JSON for an array of records that distinguishes NULL from empty strings. CSV includes headers, represents NULL as `\N`, doubles an initial backslash and adds an apostrophe to text that might be treated as a spreadsheet formula. The CSV importer keeps these protections as text. SQL results can also be saved as INSERT statements. Check the target table and column names before executing the file. Duplicate column names can prevent export.

Choose a new filename. The row count advances while writing. **Cancel export** stops a full export. Existing files are never replaced. A failed or cancelled export does not publish a partial file. A full read times out after 15 minutes. SQL and Redis exports reject rows above 8 MiB and unsupported binary data.

For Redis, browse a single key to export its contents from the beginning. Hashes and sets support up to 262,144 members. Use a quiet period if you need a consistent copy. Edits that leave the length unchanged can go undetected.

For Elasticsearch, use a single concrete index with metadata access. A full search opens a new snapshot, keeps the filter, sort, projection and `from`, and ignores the preview `size`. Use fixed dates in place of `now`. Narrow the search if a response exceeds 8 MiB or the sorted search exceeds the duplicate detection budget.

### Inspect a Redis key {#redis-key}

Right-click a key and choose **Manage key…** to inspect its type, length, remaining lifetime and values. You can edit a string, add or edit hash fields, update or append list values, change set membership and sorted set scores, or append and remove stream entries. Review an entry before removal. Removing the last member of some collections deletes the key.

Set an expiry in seconds, remove the expiry or rename a key without replacing an existing key. Cluster renames must stay in the same hash slot. String edits preserve the remaining expiry. Review the command and approve each change once. Deletion also requires the exact key name. If another client changes the key or it expires, reload before trying again. Binary or incomplete previews and connections without WATCH support are read-only.

**Commands** opens common reads in a new console. Put one command per line and run the line at the cursor or select a single command.

```text
SCAN 0 MATCH cache:* COUNT 100
TTL cache:example
LRANGE recent 0 19
```

### Explore Elasticsearch documents {#explore-documents}

Click a concrete index to open its document grid. Use **Fields** to search the loaded mapping and choose up to 16 columns. Select a field and condition to filter, then add more conditions to narrow the results. Up to 20 conditions are combined with AND. Available comparisons and sorting depend on the mapping. Fields under a nested mapping are display-only.

Open a row to inspect its document. Copy is available only for a complete original JSON document. The grid reads live pages within a 10,000-hit window. Narrow the search to go further. **Open DSL in console** carries the request into an editable draft. Check the offset before exporting a full search.

Right-click an index to see its mapping or open a search. **Requests** offers common Query DSL examples. Check the index and field names in the draft. Start each request with a method and path on one line and an optional JSON object below. Run one request at the cursor or select it explicitly. Substitute your index for books.

```text
POST /books/_search
{"size":10,"query":{"match_all":{}}}
```

## Review changes {#review}

New connections use the database account’s permissions for supported operations. To remove protection on a connection saved by an older version, edit it, choose **Use account permissions…**, confirm and save. Reconnect after editing the configuration. Review the target and exact request before choosing **Apply once**. The decision applies to a single request.

- SQL changes execute one statement at a time. UPDATE and DELETE require a WHERE clause. Use an INSERT statement to add a row. Cell editing and row deletion are restricted to eligible base tables with verifiable primary keys and original values. The editor shows the original row alongside the new value. For supported DECIMAL and NUMERIC columns on MySQL, MariaDB and PostgreSQL, use a decimal point and stay within the declared precision and scale. Values that require rounding are rejected. Refresh on a conflict.
- Redis accepts selected key, value and expiry operations. SET can replace a value and its expiry.
- Elasticsearch creates documents without overwriting an existing ID. Update and delete require the original sequence number and primary term. Index deletion and bulk operations are unavailable.

Choose **Begin** to keep a transaction open in one SQL console. Review individual changes, then **Commit** or **Roll back**. A failed manual transaction must be rolled back. DDL is blocked inside manual transactions. MySQL and MariaDB require eligible InnoDB tables and permission to inspect triggers for manual writes, grid edits and imports. Deleting the query window, disconnecting or remaining idle for three minutes initiates rollback. The Agent and table editor do not join your transaction.

**Stop** requests cancellation for SQL console statements. Only an acknowledgement from the driver confirms interruption. A timed-out request or a cancelled wait can still have changed the database. Check independently before retrying.

## Explore structure and import {#structure}

Open a connected SQL source's menu. **ER Diagram** shows relationships found in metadata. **Compare schemas** compares the selected source with a second connected SQL source. The comparison is read-only. Both views support up to 64 tables and 1,500 columns.

Right-click a regular table and choose **Design table…**. Select a column to rename or drop, add a column, rename the table or select columns in order to create an index.

- **Modify column** changes an existing type, nullability or literal default. For example, widen `VARCHAR(40)` to `VARCHAR(120)` or `DECIMAL(10,2)` to `DECIMAL(14,2)`. MySQL, MariaDB and PostgreSQL accept supported lossless widening. SQLite may rebuild the table and verifies the stored values before committing.
- **Constraints** adds or removes a primary key, unique constraint, foreign key or CHECK. Select composite key columns in order, up to 16. For a foreign key, specify a matching unique key in the referenced table and choose update and delete actions. For a CHECK, use a condition such as `quantity >= 0 AND price >= 0`. The designer rejects unsupported expressions and engines that cannot enforce the condition, including MySQL 5.7.

Choose **Preview SQL** and review one change at a time. Dropping a column removes its data. Cascading actions may later modify or delete related rows. The designer refuses changes when it cannot preserve attributes or verify dependencies. MySQL and MariaDB DDL can commit implicitly. Avoid concurrent schema changes and refresh if a preview becomes stale. Verify the actual structure before retrying an interrupted operation.

### Import and export wizards {#transfer-wizards}

Right-click a table and select **Import wizard…** or choose **Import data** from a writable source or result toolbar. Check the selected table. Choose a regular UTF-8 CSV with a header or a JSON array of flat objects. A file can contain up to 1 MiB, 10,000 rows and 64 columns. Exact column names match automatically. Assign each remaining file column to a destination or explicitly skip it. Check the sample fields and the generated INSERT before approving.

Each approval inserts up to 100 rows and 16 KiB of SQL in its own transaction. The next preview shows the range still awaiting review. The column mapping locks after the first successful batch. Previously committed batches stay in the database if a later batch fails or is cancelled. Check the last completed range before resuming. Unsupported table types, triggers and unsafe conflict policies can prevent import.

Choose **Export wizard…** for a table or view. Select the output columns and choose CSV, JSON or SQL INSERT. The wizard reads all rows on a separate connection. A table dump also includes the table definition.

### Manage MySQL and MariaDB objects {#manage-mysql}

Right-click a database or regular table to work on that object. Check the target and review the generated SQL. System databases and protected sources have fewer actions.

| Action                        | Behavior                                                                                                                                                                    |
| ----------------------------- | --------------------------------------------------------------------------------------------------------------------------------------------------------------------------- |
| New database, Edit database   | Choose the default character set and a matching server collation. Editing these defaults leaves existing columns unchanged.                                                 |
| New table                     | Create an InnoDB table with up to 128 columns. Select types, required values, a primary key and eligible auto-increment columns. Use **Design table…** for further changes. |
| Rename table                  | Review the old and new names. Check dependent views, routines and application queries.                                                                                      |
| Duplicate table               | Choose structure only or include data. Foreign keys and triggers are excluded. If copying data fails, a new empty table may remain.                                         |
| Truncate table                | Permanently removes all rows and resets auto-increment.                                                                                                                     |
| Delete table, Delete database | Removes the named object and its contents. A database may include objects hidden by your permissions.                                                                       |

Truncation and deletion require typing the exact target and confirming the SQL separately. DDL can commit implicitly. Avoid concurrent schema edits. If the outcome is unknown, refresh and check the server before retrying.

### Dump and run SQL files {#sql-files}

Right-click a MySQL or MariaDB database or table and choose **Dump SQL file**. Select **Structure only** or **Structure and data** and choose a new path. The database option includes up to 4,096 visible InnoDB base tables. It excludes the database itself, views, triggers, routines and events. Unsupported definitions, incomplete dependencies, cycles or a statement larger than 16 KiB can prevent a dump. Keep the file secure.

To restore, select an existing compatible target database and choose **Run SQL file…**. Inspect the target, statements and change summary before approving. The runner checks the whole UTF-8 file first and supports up to 64 MiB, 250,000 statements and 16 KiB per statement. For larger files, use a compatible client configured for UTC, utf8mb4, STRICT_ALL_TABLES and NO_AUTO_VALUE_ON_ZERO.

The runner accepts ordinary comments and a restricted subset of SQL. It rejects executable comments, database switches, cross-database targets, transaction control, DROP and TRUNCATE. Writes require eligible InnoDB tables and sufficient metadata visibility to check triggers and possible cascades. Each statement commits separately. If execution stops, check the completed count and the reported statement before continuing.

## Check Java mappings using cached metadata {#java-mapping-cache}

Open [Java Persistence](languages/java.md#java-persistence) from a saved Java
or XML file. Entity, attribute and query details can show how a mapping
compares with the catalog already visible in the Database panel.

The comparison uses only the selected, active relational database. It does
not connect, read credentials, send SQL or grant access to an Agent. A closed
connection, an incomplete catalog, an unverified schema or a production
connection cannot establish a match. An object missing from a complete
cached page may still exist outside the account's visibility.

When a table or column is already loaded and matches an explicit mapping,
choose **Show in Database**. You can also select the table or column from
[Go to Related Symbol](languages/java.md#java-related) at its Java declaration.
Luma selects the existing tree entry without changing filters or opening
a data grid. Press Esc to return to the editor. If you disconnect or switch
databases, repeat the lookup after loading the new catalog.

To update the comparison, refresh the catalog in the Database panel and
expand the table to load its columns. After a database switch or session
change, the view waits for metadata from the new selection. Inferred names
stay unverified when the cache cannot confirm them.

## Share a database with one chat {#agent}

1. Open a connected Codex, Claude Code, OpenCode or compatible ACP conversation in a trusted local project. Keep the conversation open and select a connected database.
2. Choose the sparkle button. Check the database and recipient. **Metadata only** permits structure discovery. **Include data** also permits bounded reads and change proposals. Redis key names require data access. Production sources remain unavailable.
3. Review each request. For SQL, a metadata grant exposes object names, column names and normalized types. When the original fields cannot be verified, including ad hoc queries and document reads, review the sample before sharing it. This also applies to cached pages. The console can open a draft without running it.
4. Review the destination and full statement in Luma before approving any change. A different statement requires a new approval. If a change was interrupted, check the database before trying again.

Use **Revoke** or **Session details → Tools → Stop sharing** to remove this conversation's access. The database console and other conversations keep their own state. Reconnecting requires a new grant. Revocation cannot recall data already sent.

To add a reviewed snapshot, right-click a table and choose **Agent → Preview schema for external Agent**. A snapshot grants no tool access. For an authorized source, select a SQL fragment of up to 2,048 characters and choose **Add selection to Agent**, or use the result grid's separate sharing action. Review the text before adding it to your draft. If the target or draft changes, preview again. You control when to send it. Sensitive field detection cannot identify all personal information or renamed columns.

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
