# Protocol changes

`build.rs` compiles the import graph rooted at `proto/zed.proto` into `OUT_DIR/zed.messages.rs`. Add new schema files to that graph. For new messages, check the `messages!`, `request_messages!`, `lsp_messages!` and `entity_messages!` registrations in `src/proto.rs`.

Run `cargo check --locked -p proto` from the repository root to regenerate and type-check the bindings.
