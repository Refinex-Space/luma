// The directory override must run in a fresh process before any default path is cached.
#[test]
fn existing_profile_is_used_in_place() -> std::io::Result<()> {
    let root = paths::set_custom_data_dir(".");
    assert_eq!(root.canonicalize()?, std::fs::canonicalize(".")?);
    assert_eq!(paths::data_dir(), root);
    assert_eq!(paths::settings_file(), &root.join("config/settings.json"));
    assert_eq!(paths::database_dir(), &root.join("db"));
    assert_eq!(paths::extensions_dir(), &root.join("extensions"));
    if cfg!(target_os = "macos") {
        assert_eq!(
            paths::logs_dir(),
            &paths::home_dir().join("Library/Logs/Luma")
        );
    } else {
        assert_eq!(paths::logs_dir(), &root.join("logs"));
    }
    Ok(())
}
