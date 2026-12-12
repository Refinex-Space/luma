# Database tests

PostgreSQL integration tests apply SQLx migrations from `migrations/` and compare checksums. Add a migration for changes to an applied schema.

SQLite tests include a specific snapshot from `migrations.sqlite/` by filename in `tests/integration/db_tests.rs`. Adding a second file there alone has no effect. Neither test database proves a production migration was applied.
