# Settings and keymaps

- Change effective defaults in `settings/default.json`. The `initial_*.json` files seed newly created files. Keep the matching Rust settings documentation in sync. These assets allow comments.
- Keep action identifiers stable across platforms. For a new default action, check both its namespace and its action name in `crates/command_palette/src/commands.zh-CN.tsv`.
- Run `node script/check-i18n.mjs` from the repository root. For keymap changes also run `./script/check-keymaps` in Bash.
