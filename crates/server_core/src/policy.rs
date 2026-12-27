use std::{path::Path, sync::LazyLock};

use anyhow::{Result, ensure};
use regex::bytes::Regex;

pub(crate) const EDIT_STAGING_PREFIX: &str = ".luma-edit-";

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Review {
    Routine,
    Privileged,
    Delete,
    Service,
    Script,
    Replace,
    Publish,
    Policy,
}

pub fn is_staging_path(path: &Path) -> bool {
    path.components().any(|part| {
        let name = part.as_os_str().as_encoded_bytes();
        let starts_with = |prefix: &[u8]| {
            name.get(..prefix.len())
                .is_some_and(|start| start.eq_ignore_ascii_case(prefix))
        };
        if starts_with(b".luma-transfer-") || starts_with(EDIT_STAGING_PREFIX.as_bytes()) {
            return true;
        }
        // Older versions staged edits next to the original as .luma-<UUID>.tmp.
        starts_with(b".luma-")
            && part.as_os_str().to_str().is_some_and(|name| {
                name.trim_end_matches(['.', ' '])
                    .to_ascii_lowercase()
                    .strip_prefix(".luma-")
                    .and_then(|name| name.strip_suffix(".tmp"))
                    .is_some_and(|id| uuid::Uuid::try_parse(id).is_ok())
            })
    })
}

pub fn private_path(path: &Path) -> bool {
    if is_staging_path(path) {
        return true;
    }
    path.components().any(|part| {
        let Some(name) = part.as_os_str().to_str() else {
            return true;
        };
        let name = name.trim_end_matches(['.', ' ']).to_ascii_lowercase();
        matches!(
            name.as_str(),
            ".git"
                | ".hg"
                | ".svn"
                | ".ssh"
                | ".aws"
                | ".gnupg"
                | ".kube"
                | ".config"
                | ".docker"
                | ".npmrc"
                | ".netrc"
                | ".pypirc"
                | ".git-credentials"
                | ".gitconfig"
                | ".bash_history"
                | ".zsh_history"
                | ".env"
                | ".envrc"
                | "credentials"
                | "credentials.json"
                | "secrets"
                | "shadow"
                | "gshadow"
                | "master.passwd"
                | "environ"
                | "authorized_keys"
                | "kubeconfig"
                | "kubelet.conf"
                | "auth.json"
                | "application-secret.yml"
        ) || [
            ".env.",
            "id_rsa",
            "id_dsa",
            "id_ed25519",
            "id_ecdsa",
            "ssh_host_",
        ]
        .iter()
        .any(|prefix| name.starts_with(prefix))
            || [
                ".key",
                ".pem",
                ".p12",
                ".pfx",
                ".jks",
                ".keystore",
                ".kdbx",
                ".crt",
                ".cer",
                ".der",
                ".ppk",
                ".tfstate",
                ".env",
            ]
            .iter()
            .any(|extension| name.ends_with(extension))
            || name.chars().any(unsafe_character)
    })
}

fn unsafe_character(ch: char) -> bool {
    ch.is_control()
        || matches!(ch, '\u{061c}' | '\u{200b}'..='\u{200f}' | '\u{2028}'..='\u{202e}' | '\u{2060}'..='\u{206f}' | '\u{feff}')
}

pub fn remote_path(value: &str) -> Result<&str> {
    ensure!(
        value.starts_with('/')
            && !value.starts_with("//")
            && value.len() <= 4096
            && !value.contains(['\\', '\0'])
            && !value.chars().any(unsafe_character)
            && !value
                .split('/')
                .any(|part| matches!(part, ".." | ".") || part.contains(':')),
        "Use an absolute Linux path without traversal or controls."
    );
    Ok(value)
}

pub fn shell_command(directory: &str, command: &str) -> Result<String> {
    remote_path(directory)?;
    ensure!(
        !command.trim().is_empty()
            && command.len() <= 32 * 1024
            && command
                .chars()
                .all(|ch| ch == '\n' || ch == '\t' || !unsafe_character(ch)),
        "Invalid SSH command or invisible control character."
    );
    ensure!(
        !contains_credential(command),
        "Do not include credentials in SSH commands."
    );
    let directory = directory.replace('\'', "'\\''");
    // A leading cd joined with && would still run later commands on a failed cd.
    Ok(format!("cd '{directory}' || exit 1\n{command}"))
}

fn flags(values: &[&str], allowed: &str) -> bool {
    values.iter().all(|value| {
        value
            .strip_prefix('-')
            .is_some_and(|rest| !rest.is_empty() && rest.chars().all(|ch| allowed.contains(ch)))
    })
}

fn simple_name(value: &str) -> bool {
    !value.is_empty()
        && !value.starts_with('-')
        && value
            .bytes()
            .all(|ch| ch.is_ascii_alphanumeric() || b"._@-".contains(&ch))
}

fn count(value: &str) -> bool {
    value
        .parse::<u32>()
        .is_ok_and(|count| count > 0 && count <= 10_000)
}

fn service_status(arguments: &[&str]) -> bool {
    let mut arguments = arguments
        .iter()
        .copied()
        .filter(|arg| !matches!(*arg, "--no-pager" | "--full" | "-l"));
    matches!(
        arguments.next(),
        Some(
            "status" | "is-active" | "is-enabled" | "is-failed" | "list-units" | "list-unit-files"
        )
    ) && arguments.all(simple_name)
}

fn journal(arguments: &[&str]) -> bool {
    let mut arguments = arguments.iter().copied();
    while let Some(flag) = arguments.next() {
        match flag {
            "--no-pager" | "-b" | "-k" | "-e" | "-x" | "--utc" | "-xe" => {}
            "-u" | "--unit" | "-p" | "--priority" if arguments.next().is_some_and(simple_name) => {}
            "-n" | "--lines" if arguments.next().is_some_and(count) => {}
            _ => return false,
        }
    }
    true
}

fn docker(arguments: &[&str]) -> bool {
    match arguments {
        ["compose", "ps", rest @ ..] => rest
            .iter()
            .all(|arg| matches!(*arg, "-a" | "--all" | "-q") || simple_name(arg)),
        ["compose", "logs", rest @ ..] => {
            let mut arguments = rest.iter().copied();
            while let Some(value) = arguments.next() {
                match value {
                    "--no-color" | "--timestamps" | "-t" => {}
                    "--tail" | "-n" if arguments.next().is_some_and(count) => {}
                    _ if simple_name(value) || value.strip_prefix("--tail=").is_some_and(count) => {
                    }
                    _ => return false,
                }
            }
            true
        }
        ["ps", flags @ ..] => flags
            .iter()
            .all(|value| matches!(*value, "-a" | "--all" | "--no-trunc" | "-q")),
        ["version"] | ["info"] | ["--version"] | ["images"] | ["stats", "--no-stream"] => true,
        ["logs", container] | ["logs", "--timestamps", container] => simple_name(container),
        ["logs", "--tail", lines, container] => count(lines) && simple_name(container),
        _ => false,
    }
}

/// Only literal argument lists with known effects qualify as routine. The risk level
/// selects the review warning, never whether a shared command needs approval.
pub fn classify(command: &str) -> Review {
    let words: Vec<_> = command.split_ascii_whitespace().collect();
    let Some((name, args)) = words.split_first() else {
        return Review::Script;
    };
    let literal = command
        .bytes()
        .all(|ch| ch.is_ascii_alphanumeric() || b"-+_./:@% =".contains(&ch));
    let routine = literal
        && match *name {
            "id" | "whoami" | "pwd" | "uptime" | "hostname" | "nproc" | "date" | "lsblk"
            | "lscpu" => args.is_empty(),
            "df" => flags(args, "ahHiTkPm"),
            "free" => flags(args, "bkmghtw"),
            "uname" => flags(args, "asnrvmpio"),
            "ps" => matches!(args, [] | ["-e"] | ["-A"]),
            "ss" => flags(args, "ltnupax"),
            "ls" => args.iter().all(|value| {
                if value.starts_with('-') {
                    flags(&[value], "lahAtdrSi")
                } else {
                    !private_path(Path::new(value))
                }
            }),
            "systemctl" => service_status(args),
            "journalctl" => journal(args),
            "docker" => docker(args),
            "nginx" => matches!(args, ["-v"] | ["-V"] | ["-t"]),
            "ip" => matches!(
                args,
                ["addr"] | ["addr", "show"] | ["route"] | ["route", "show"] | ["link", "show"]
            ),
            _ => false,
        };
    if routine {
        return Review::Routine;
    }
    match name.rsplit('/').next() {
        Some("sudo" | "su" | "doas" | "pkexec") => Review::Privileged,
        Some("rm" | "rmdir" | "shred" | "truncate" | "unlink") => Review::Delete,
        Some(
            "systemctl" | "service" | "nginx" | "docker" | "apt" | "apt-get" | "dnf" | "yum"
            | "apk" | "reboot" | "shutdown",
        ) => Review::Service,
        _ => Review::Script,
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum PathOperation {
    CreateDirectory,
    ReadLines { tail: bool, lines: usize },
    Metadata,
}

/// The caller must verify the actual type and canonical path on the connected endpoint.
pub fn path_operation(
    command: &str,
    directory: &str,
    home: &Path,
    production: bool,
) -> Option<(PathOperation, String)> {
    if !command
        .bytes()
        .all(|ch| ch.is_ascii_alphanumeric() || b" _@-./%".contains(&ch))
    {
        return None;
    }
    let words: Vec<_> = command.split_ascii_whitespace().collect();
    let (operation, name) = match words.as_slice() {
        ["mkdir", name] => (PathOperation::CreateDirectory, *name),
        ["stat", name] | ["du", "-sh" | "-hs" | "-s", name] => (PathOperation::Metadata, *name),
        ["du", "-sh" | "-hs" | "-s"] => (PathOperation::Metadata, "."),
        ["stat", "-c", "%a" | "%s" | "%y" | "%U" | "%G" | "%F", name] => {
            (PathOperation::Metadata, *name)
        }
        [program @ ("head" | "tail"), name] => (
            PathOperation::ReadLines {
                tail: *program == "tail",
                lines: 10,
            },
            *name,
        ),
        [program @ ("head" | "tail"), "-n", value, name] if count(value) => (
            PathOperation::ReadLines {
                tail: *program == "tail",
                lines: value.parse().ok()?,
            },
            *name,
        ),
        _ => return None,
    };
    if name.starts_with('-') || name.contains("//") || name.ends_with('/') && name != "/" {
        return None;
    }
    let path = if name == "." {
        directory.to_owned()
    } else if name.starts_with('/') {
        name.to_owned()
    } else {
        format!(
            "{}/{}",
            directory.trim_end_matches('/'),
            name.strip_prefix("./").unwrap_or(name)
        )
    };
    let target = Path::new(remote_path(&path).ok()?);
    if private_path(target)
        || ["/proc", "/dev", "/sys", "/run"]
            .iter()
            .any(|dir| target.starts_with(dir))
        || (operation == PathOperation::CreateDirectory
            && upload_review(home, target, false, production) != Review::Routine)
    {
        return None;
    }
    Some((operation, path))
}

pub fn upload_review(home: &Path, target: &Path, replacing: bool, production: bool) -> Review {
    if replacing {
        return Review::Replace;
    }
    if production || !["/home", "/tmp"].iter().any(|dir| target.starts_with(dir)) {
        return Review::Publish;
    }
    let ordinary = (target.starts_with("/tmp")
        || home.starts_with("/home") && target.starts_with(home))
        && target != home
        && target != Path::new("/tmp")
        && !private_path(target)
        && target.components().all(|part| {
            part.as_os_str().to_str().is_some_and(|name| {
                !name.starts_with('.')
                    && !matches!(
                        name,
                        "bin" | "sbin" | "public_html" | "www" | "cgi-bin" | "htdocs" | "wwwroot"
                    )
            })
        });
    if ordinary {
        Review::Routine
    } else {
        Review::Publish
    }
}

static CREDENTIAL: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r#"(?ix-u)
        -----\s*(?:BEGIN|END)\s+[A-Z0-9\x20-]*(?:PRIVATE\s+KEY|CERTIFICATE)
        |--(?:password|passwd|passphrase|token|secret|api[_-]?key|access[_-]?key|private[_-]?key|user)\s+\S
        |(?:authorization|cookie|password|passwd|passphrase|token|secret|api[_-]?key|access[_-]?key|private[_-]?key)[\x20\t"']*[:=]
        |\b(?:bearer|basic)\s+[a-z0-9+/_=-]{6,}
        |\b[a-z][a-z0-9+.\-]*://[^\s/]+@
        |\b(?:gh[pousr]_|github_pat_|sk-|AKIA|xox[baprs]-)[a-z0-9_-]{12,}
        |\beyJ[a-z0-9_-]+\.[a-z0-9_-]+\.
    "#).expect("valid credential pattern")
});

pub fn contains_credential(text: &str) -> bool {
    CREDENTIAL.is_match(text.as_bytes())
}

static ANSI: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"(?-u)\x1b\[[0-?]*[ -/]*[@-~]").expect("valid ANSI control pattern")
});

// Redact before truncating. A tail may start in the middle of a private key, or the
// first line may be the continuation of a secret whose label is outside the window.
pub fn redact(text: &str, partial_first: bool, partial_last: bool, limit: usize) -> String {
    redact_from(text, partial_first, partial_last, limit, 0)
}

pub fn redact_log_tail(text: &str, partial_first: bool, limit: usize) -> String {
    // Keep the redactor's state across the cut. A key block can start before the last 500 lines.
    redact_from(
        text,
        partial_first,
        false,
        limit,
        text.lines().count().saturating_sub(500),
    )
}

fn redact_from(
    text: &str,
    partial_first: bool,
    partial_last: bool,
    limit: usize,
    skip: usize,
) -> String {
    let mut result = String::new();
    let mut block = false;
    let mut continuation = false;
    let mut lines = text.lines().enumerate().peekable();
    let marker = "[truncated]";
    while let Some((index, line)) = lines.next() {
        let plain = ANSI.replace_all(line.as_bytes(), &b""[..]);
        let plain = String::from_utf8_lossy(&plain);
        let cleaned: String = plain
            .chars()
            .filter(|ch| !unsafe_character(*ch) || *ch == '\t')
            .collect();
        let boundary = partial_first && index == 0 || partial_last && lines.peek().is_none();
        let credential = contains_credential(&cleaned);
        let begin = cleaned.contains("-----BEGIN ") && credential;
        let opaque = cleaned.split_ascii_whitespace().any(|word| {
            word.len() >= 40
                && word
                    .bytes()
                    .all(|ch| ch.is_ascii_alphanumeric() || b"+/=_-".contains(&ch))
        });
        let hidden =
            block || boundary || opaque || credential || continuation || plain.contains('\x1b');
        let trimmed = cleaned.trim_end();
        continuation = credential && trimmed.ends_with([':', '=', '|', '>'])
            || continuation && trimmed.is_empty();
        block = (block || begin) && !cleaned.contains("-----END ");
        let visible = if hidden { "[redacted]" } else { &cleaned };
        let newline = lines.peek().is_some() || text.ends_with('\n');
        if index < skip {
            continue;
        }
        if index - skip >= 500 || visible.len() + result.len() + usize::from(newline) > limit {
            if result.len() + marker.len() <= limit {
                result.push_str(marker);
            }
            break;
        }
        result.push_str(visible);
        if newline {
            result.push('\n');
        }
    }
    result
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn redacted_log_tails_keep_recent_events_and_carry_private_block_state() {
        let text = format!(
            "-----BEGIN PRIVATE KEY-----\n{}\n-----END PRIVATE KEY-----\nlatest event",
            "opaque\n".repeat(800)
        );
        let tail = redact_log_tail(&text, false, 32768);
        assert!(tail.ends_with("latest event"));
        assert!(!tail.contains("opaque"));
        assert_eq!(tail.lines().count(), 500);
    }

    #[test]
    fn staging_files_are_private_in_all_components() {
        for path in [
            "/srv/.luma-transfer-abc",
            "/srv/.luma-edit-abc/draft",
            ".luma-204e5759-3a0b-4246-8f35-108b3f2034b3.tmp",
            "folder/.LUMA-204E5759-3A0B-4246-8F35-108B3F2034B3.TMP. /child",
        ] {
            assert!(is_staging_path(Path::new(path)), "{path}");
            assert!(private_path(Path::new(path)), "{path}");
            assert_ne!(classify(&format!("ls {path}")), Review::Routine);
            assert!(
                path_operation(&format!("head {path}"), "/", Path::new("/home/test"), false)
                    .is_none()
            );
        }
        for path in [".luma-settings.tmp", ".luma-abc.tmp", "luma-edit-document"] {
            assert!(!is_staging_path(Path::new(path)), "{path}");
            assert!(!private_path(Path::new(path)), "{path}");
        }
    }

    #[test]
    fn safe_diagnostics_do_not_need_a_second_grant() {
        for command in [
            "uptime",
            "uname -a",
            "df -h",
            "free -m",
            "ls -al /srv/app",
            "ps -e",
            "journalctl --no-pager -u nginx -n 40",
            "docker logs --tail 40 api",
            "systemctl status docker --no-pager",
            "docker ps -a",
            "docker compose ps --all",
            "docker compose logs --no-color --tail 80 api",
            "docker compose logs --tail=50",
            "nginx -t",
            "ip route",
            "ss -lntp",
        ] {
            assert_eq!(classify(command), Review::Routine, "{command}");
        }
    }

    #[test]
    fn scripts_changes_and_side_effecting_options_require_review() {
        for command in [
            "rm old.log",
            "sudo apt install docker.io",
            "systemctl restart nginx",
            "systemctl --host=another status",
            "journalctl --vacuum-time=1s",
            "journalctl --rotate",
            "ss -K",
            "uname -a; id",
            "id\nrm file",
            "ls $(id)",
            "ls >output",
            "uname | sh",
            "python app.py",
            "./uptime",
            "docker run app",
            "docker compose logs --follow",
            "docker compose ps --format json",
            "docker compose up -d",
            "nginx -t -c /tmp/custom.conf",
            "nginx -s reload",
            "sudo nginx -t",
            "docker logs --help",
            "cat .env",
            "date -s 10:00",
            "find . -delete",
            "ls -la /root/.ssh",
            "ls -l >.profile",
            "ps aux && whoami",
        ] {
            assert_ne!(classify(command), Review::Routine, "{command}");
        }
    }

    #[test]
    fn remote_directory_and_payload_are_separate() {
        assert_eq!(
            shell_command("/srv/it's here;id", "pwd").expect("quoted"),
            "cd '/srv/it'\\''s here;id' || exit 1\npwd"
        );
        for directory in [
            "../tmp",
            "/../tmp",
            "/dir\nls",
            "//host",
            "/dir/./app",
            "/foo\\bar",
        ] {
            assert!(shell_command(directory, "uname").is_err());
        }
        assert!(shell_command("/", "uname\u{202e}").is_err());
        assert!(shell_command("/", "echo PASSWORD=example").is_err());
    }

    #[test]
    fn path_based_checks_require_exact_operands() {
        let home = Path::new("/home/deploy");
        let check = |command| path_operation(command, "/home/deploy", home, false);
        for command in [
            "stat /srv/site",
            "stat -c %s file",
            "du -sh",
            "du -s /srv",
            "head log",
            "tail -n 30 /var/log/app",
            "mkdir stage",
            "mkdir /tmp/stage",
        ] {
            assert!(check(command).is_some(), "{command}");
        }
        for command in [
            "mkdir /etc/nginx",
            "mkdir ../demo",
            "mkdir -m 700 test",
            "mkdir a b",
            "mkdir x >y",
            "head -c 1024 path",
            "tail -f file",
            "tail -n 123456 path",
            "stat -L link",
            "du -shL /home",
            "du -sh /sys",
            "head path; id",
        ] {
            assert!(check(command).is_none(), "{command}");
        }
        assert!(path_operation("mkdir stage", "/home/deploy", home, true).is_none());
    }

    #[test]
    fn private_and_critical_targets_do_not_become_routine() {
        for path in [
            "proj/.env.local",
            ".SSH/key",
            ".git/objects",
            "nested/id_rsa",
            "a.PEM",
            ".kube/config",
            "x/.aws/config",
        ] {
            assert!(private_path(Path::new(path)), "{path}");
        }
        let home = Path::new("/home/demo");
        assert_eq!(
            upload_review(home, Path::new("/home/demo/new/app.js"), false, false),
            Review::Routine
        );
        for path in [
            "/etc/nginx/app.conf",
            "/home/demo/.profile",
            "/home/demo/bin/app",
            "/var/www/site",
            "/root/app",
        ] {
            assert_eq!(
                upload_review(home, Path::new(path), false, false),
                Review::Publish
            );
        }
        assert_eq!(
            upload_review(home, Path::new("/tmp/app.js"), true, false),
            Review::Replace
        );
    }

    #[test]
    fn outputs_are_bounded_and_untrusted_content_is_never_unredacted_at_edges() {
        let text = "partial\nstatus ok\nAuthorization: Bearer synthetic\nDATABASE_URL=postgres://user:example@localhost/db\n-----BEGIN PRIVATE KEY-----\nprivate part\n-----END PRIVATE KEY-----\nmore results\ncut";
        let result = redact(text, true, true, 4096);
        assert!(result.contains("status ok") && result.contains("more results"));
        for sensitive in ["private part", "example", "synthetic", "partial", "cut"] {
            assert!(!result.contains(sensitive));
        }
        assert!(redact(&"ok\n".repeat(600), false, false, 4096).contains("[truncated]"));
    }
    #[test]
    fn ansi_and_split_log_secrets_are_redacted_before_sharing() {
        let output = redact(
            "pass\x1b[31mword\x1b[0m=synthetic\nAuthorization:\n  abcdefghijklmnop\nservice ok",
            false,
            false,
            256,
        );
        assert!(!output.contains("synthetic") && !output.contains("abcdefghijklmnop"));
        assert!(output.contains("service ok"));
        assert_eq!(redact("build 42", false, false, 32), "build 42");
        assert!(redact("hello world", false, false, 8).len() <= 8);
        assert!(redact("ok\n", false, false, 2).len() <= 2);
    }
    #[test]
    fn sensitive_argv_and_production_paths_are_not_routine() {
        for command in ["ps -ef", "ps aux", "ps -aux"] {
            assert_ne!(classify(command), Review::Routine);
        }
        let output = redact(
            "app --password synthetic\nservice --token other\n",
            false,
            false,
            128,
        );
        assert!(!output.contains("synthetic") && !output.contains("other"));
        for home in ["/var/www", "/etc", "/home/demo/public_html"] {
            assert_eq!(
                upload_review(
                    Path::new(home),
                    &Path::new(home).join("index.html"),
                    false,
                    false
                ),
                Review::Publish
            );
        }
        assert_eq!(
            upload_review(
                Path::new("/home/demo"),
                Path::new("/home/demo/new"),
                false,
                true
            ),
            Review::Publish
        );
    }
}
