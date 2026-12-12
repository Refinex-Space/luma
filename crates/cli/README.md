# Cli

## Testing

You can test your changes to the `cli` crate by first building the Luma desktop binary:

```
cargo build -p zed
```

And then building and running the `cli` crate with the following parameters:

```
 cargo run -p cli -- --luma ./target/debug/zed.exe
```
