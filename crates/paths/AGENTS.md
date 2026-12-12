# User data isolation

The desktop binary is named `zed`, but the user directory namespace is `Luma` or `luma`. Keep project-local `.zed/` paths separate from user defaults. The build timing writer in `script/cargo-timing-info.js` resolves its data root independently.

Call `set_custom_data_dir` before any data or config lookup. Run `cargo test --locked -p paths --tests` to exercise the default and custom roots in separate processes.
