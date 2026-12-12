# Luma UI strings

Translate static English copy with `ui::t` before interpolating user data. Keep the English key and Simplified Chinese value on one tab-separated line in `crates/i18n/src/zh-CN.tsv`. Preserve placeholders and encode line breaks as `\n`.

Command palette names use a separate catalog in `crates/command_palette/src/commands.zh-CN.tsv`. Run `node script/check-i18n.mjs` at the repository root. It checks literal calls and default actions, so verify dynamically generated labels separately.
