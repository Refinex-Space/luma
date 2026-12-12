use super::register_zed_scheme;
use anyhow::Result;
use gpui::{AppContext as _, AsyncApp, Context, PromptLevel, Window, actions};
use release_channel::ReleaseChannel;
use std::ops::Deref;
use std::path::PathBuf;
use util::ResultExt;
use workspace::notifications::simple_message_notification::MessageNotification;
use workspace::notifications::{DetachAndPromptErr, NotificationId};
use workspace::{Toast, Workspace, ui};

actions!(
    cli,
    [
        /// Installs the Luma CLI tool to the system PATH.
        InstallCliBinary,
    ]
);

/// Attempts to install the CLI symlink. Returns the installed path on success,
/// or `None` if the user dismissed the macOS administrator authentication
/// prompt. Returns an error if the install could not be completed, most
/// commonly because the user is not an admin.
async fn install_script(cx: &AsyncApp) -> Result<Option<PathBuf>> {
    let cli_path = cx.update(|cx| cx.path_for_auxiliary_executable("cli"))?;
    let channel = cx.update(|cx| ReleaseChannel::global(cx));
    let command = match channel {
        ReleaseChannel::Stable => "luma".to_string(),
        _ => format!("luma-{}", channel.dev_name()),
    };
    let link_path = PathBuf::from("/usr/local/bin").join(command);

    match smol::fs::symlink_metadata(&link_path).await {
        Ok(metadata) => {
            anyhow::ensure!(
                metadata.is_symlink(),
                "{} already exists",
                link_path.display()
            );
            if smol::fs::read_link(&link_path).await? == cli_path {
                return Ok(Some(link_path));
            }
            smol::fs::remove_file(&link_path).await.log_err();
        }
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
        Err(error) => return Err(error.into()),
    }

    if smol::fs::unix::symlink(&cli_path, &link_path)
        .await
        .log_err()
        .is_some()
    {
        return Ok(Some(link_path));
    }

    // Let AppleScript quote paths from the bundle before passing them to a privileged shell.
    let output = smol::process::Command::new("/usr/bin/osascript")
        .args([
            "-e", "on run argv",
            "-e", r#"do shell script "mkdir -p /usr/local/bin && ln -sfn " & quoted form of item 1 of argv & " " & quoted form of item 2 of argv with administrator privileges"#,
            "-e", "end run",
        ])
        .arg(cli_path)
        .arg(&link_path)
        .output()
        .await?;

    if output.status.success() {
        return Ok(Some(link_path));
    }

    // osascript reports "User canceled." (error -128) when the administrator
    // prompt is dismissed. Treat that as a cancellation rather than a failure
    // so we don't show an error the user already chose to avoid.
    let stderr = String::from_utf8_lossy(&output.stderr);
    if stderr.contains("User canceled") || stderr.contains("-128") {
        return Ok(None);
    }

    // The privileged write failed, most commonly because the user is not an
    // admin.
    anyhow::bail!("error running osascript: {}", stderr.trim());
}

pub fn install_cli_binary(window: &mut Window, cx: &mut Context<Workspace>) {
    cx.spawn_in(window, async move |workspace, cx| {
        if cfg!(any(target_os = "linux", target_os = "freebsd")) {
            let prompt = cx.prompt(
                PromptLevel::Warning,
                ui::t("Luma CLI"),
                Some(ui::t("For local installs, add ~/.local/bin to your PATH. For other packages, check your package manager's CLI path.")),
                &[ui::t("OK")],
            );
            cx.background_spawn(prompt).detach();
            return Ok(());
        }
        let path = match install_script(cx.deref()).await {
            Ok(Some(path)) => path,
            // The user dismissed the administrator prompt; nothing to do.
            Ok(None) => return Ok(()),
            Err(error) => {
                log::error!("failed to install Luma CLI: {error:#}");
                workspace.update(cx, |workspace, cx| {
                    struct CliInstallFailed;

                    workspace.show_notification(
                        NotificationId::unique::<CliInstallFailed>(),
                        cx,
                        |cx| {
                            cx.new(|cx| {
                                MessageNotification::new(
                                    ui::t("Link Contents/MacOS/cli inside the Luma app to a directory on your PATH."),
                                    cx,
                                )
                                .with_title(ui::t("Could not install the Luma CLI"))
                            })
                        },
                    );
                })?;
                return Ok(());
            }
        };

        workspace.update_in(cx, |workspace, _, cx| {
            struct InstalledLumaCli;

            workspace.show_toast(
                Toast::new(
                    NotificationId::unique::<InstalledLumaCli>(),
                    ui::t("Installed the Luma CLI at {}").replace("{}", &path.to_string_lossy()),
                ),
                cx,
            )
        })?;
        register_zed_scheme(cx).await.log_err();
        Ok(())
    })
    .detach_and_prompt_err(ui::t("Could not install the Luma CLI"), window, cx, |_, _, _| None);
}
