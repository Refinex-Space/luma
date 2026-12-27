use futures::{AsyncRead, AsyncReadExt as _};
use gpui::BackgroundExecutor;
use http_client::{
    AsyncBody, HttpClient, HttpRequestExt as _, RedirectPolicy, Request, Response, StatusCode,
    http::{HeaderValue, header},
};
use serde::{Deserialize, de::DeserializeOwned};
use std::{
    path::Path,
    sync::Arc,
    time::{Duration, Instant},
};
use util::command::{Command, Stdio};

pub const CLIENT_ID: Option<&str> = option_env!("LUMA_GITHUB_CLIENT_ID");

const REQUEST_TIMEOUT: Duration = Duration::from_secs(20);
const PAGE_SIZE: usize = 20;
const MAX_RESPONSE_BYTES: u64 = 2 * 1024 * 1024;

#[derive(Clone)]
pub enum Session {
    Device(String),
    Cli(BackgroundExecutor),
}

pub struct DeviceCode {
    pub user_code: String,
    device_code: String,
    client_id: &'static str,
    started: Instant,
    expires_in: Duration,
    interval: Duration,
}

#[derive(Clone, Deserialize)]
pub struct Account {
    pub login: String,
    pub id: u64,
}

#[derive(Clone, Deserialize)]
pub struct Repository {
    pub full_name: String,
    pub private: bool,
}

#[derive(Clone)]
pub struct Page {
    pub repositories: Vec<Repository>,
    pub has_next: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Error {
    Denied,
    Expired,
    Unavailable,
    Network,
    RateLimited,
    Unauthorized,
    AccountChanged,
}

pub async fn begin(http: Arc<dyn HttpClient>) -> Result<DeviceCode, Error> {
    let client_id = CLIENT_ID
        .filter(|id| !id.is_empty())
        .ok_or(Error::Unavailable)?;
    request_code(http.as_ref(), client_id).await
}

async fn request_code(http: &dyn HttpClient, client_id: &'static str) -> Result<DeviceCode, Error> {
    #[derive(Deserialize)]
    struct Code {
        user_code: String,
        device_code: String,
        verification_uri: String,
        expires_in: u64,
        interval: u64,
    }

    let started = Instant::now();
    let code: Code = post_form(
        http,
        "https://github.com/login/device/code",
        &[("client_id", client_id)],
    )
    .await?;
    if code.verification_uri != "https://github.com/login/device"
        || code.device_code.is_empty()
        || code.user_code.len() != 9
        || !code.user_code.bytes().enumerate().all(|(index, byte)| {
            if index == 4 {
                byte == b'-'
            } else {
                byte.is_ascii_uppercase() || byte.is_ascii_digit()
            }
        })
    {
        return Err(Error::Unavailable);
    }
    Ok(DeviceCode {
        client_id,
        user_code: code.user_code,
        device_code: code.device_code,
        started,
        expires_in: Duration::from_secs(code.expires_in.min(900)),
        interval: Duration::from_secs(code.interval.clamp(1, 900)),
    })
}

pub async fn poll(
    http: Arc<dyn HttpClient>,
    code: DeviceCode,
    executor: BackgroundExecutor,
) -> Result<Session, Error> {
    #[derive(Deserialize)]
    struct Token {
        access_token: Option<String>,
        error: Option<String>,
        interval: Option<u64>,
        scope: Option<String>,
    }

    let remaining = code.expires_in.saturating_sub(code.started.elapsed());
    if remaining.is_zero() {
        return Err(Error::Expired);
    }

    smol::future::or(
        async {
            executor.timer(remaining).await;
            Err(Error::Expired)
        },
        async {
            let mut interval = code.interval;
            loop {
                executor.timer(interval).await;
                let token: Token = post_form(
                    http.as_ref(),
                    "https://github.com/login/oauth/access_token",
                    &[
                        ("client_id", code.client_id),
                        ("device_code", &code.device_code),
                        ("grant_type", "urn:ietf:params:oauth:grant-type:device_code"),
                    ],
                )
                .await?;
                match token.error.as_deref() {
                    Some("authorization_pending") => continue,
                    Some("slow_down") => {
                        interval = (interval + Duration::from_secs(5)).max(Duration::from_secs(
                            token.interval.unwrap_or_default().min(900),
                        ));
                    }
                    Some("access_denied") => return Err(Error::Denied),
                    Some("expired_token" | "incorrect_device_code") => return Err(Error::Expired),
                    Some(_) => return Err(Error::Unavailable),
                    None => {
                        // GitHub App user tokens have no OAuth scopes. App permissions
                        // (only Metadata: read) are configured at registration.
                        if token.scope.is_some_and(|scope| !scope.is_empty()) {
                            return Err(Error::Denied);
                        }
                        return token
                            .access_token
                            .filter(|token| !token.is_empty())
                            .map(Session::Device)
                            .ok_or(Error::Unavailable);
                    }
                }
            }
        },
    )
    .await
}

async fn post_form<T: DeserializeOwned>(
    http: &dyn HttpClient,
    url: &'static str,
    fields: &[(&str, &str)],
) -> Result<T, Error> {
    let body = serde_urlencoded::to_string(fields).map_err(|_| Error::Unavailable)?;
    let response = send(
        http,
        Request::post(url)
            .header(header::ACCEPT, "application/json")
            .header(header::CONTENT_TYPE, "application/x-www-form-urlencoded"),
        body.into(),
    )
    .await?;
    serde_json::from_slice(response.body()).map_err(|_| Error::Unavailable)
}

async fn read_body(reader: impl AsyncRead + Unpin) -> Result<Vec<u8>, Error> {
    let mut body = Vec::new();
    reader
        .take(MAX_RESPONSE_BYTES + 1)
        .read_to_end(&mut body)
        .await
        .map_err(|_| Error::Network)?;
    if body.len() as u64 > MAX_RESPONSE_BYTES {
        return Err(Error::Network);
    }
    Ok(body)
}

async fn send(
    http: &dyn HttpClient,
    request: http_client::Builder,
    body: AsyncBody,
) -> Result<Response<Vec<u8>>, Error> {
    let request = request
        .header(header::USER_AGENT, "Luma")
        .follow_redirects(RedirectPolicy::NoFollow)
        .timeout(REQUEST_TIMEOUT)
        .body(body)
        .map_err(|_| Error::Unavailable)?;
    let response = http.send(request).await.map_err(|_| Error::Network)?;
    check_status(&response)?;
    let (parts, reader) = response.into_parts();
    Ok(Response::from_parts(parts, read_body(reader).await?))
}

fn check_status<T>(response: &Response<T>) -> Result<(), Error> {
    let headers = response.headers();
    match response.status() {
        StatusCode::OK => Ok(()),
        StatusCode::UNAUTHORIZED => Err(Error::Unauthorized),
        StatusCode::TOO_MANY_REQUESTS => Err(Error::RateLimited),
        StatusCode::FORBIDDEN
            if headers.contains_key(header::RETRY_AFTER)
                || headers
                    .get("x-ratelimit-remaining")
                    .is_some_and(|value| value == "0") =>
        {
            Err(Error::RateLimited)
        }
        StatusCode::FORBIDDEN => Err(Error::Denied),
        _ => Err(Error::Network),
    }
}

enum Endpoint {
    User,
    Repositories(u32),
}

impl Endpoint {
    fn url(&self) -> String {
        match self {
            Self::User => "https://api.github.com/user".to_owned(),
            Self::Repositories(page) => {
                format!("https://api.github.com/user/repos?per_page={PAGE_SIZE}&page={page}")
            }
        }
    }
}

async fn get(
    http: &dyn HttpClient,
    session: &Session,
    endpoint: Endpoint,
) -> Result<Response<Vec<u8>>, Error> {
    match session {
        Session::Cli(executor) => cli_request(endpoint, executor.clone()).await,
        Session::Device(token) => {
            let mut authorization = HeaderValue::from_str(&format!("Bearer {token}"))
                .map_err(|_| Error::Unauthorized)?;
            authorization.set_sensitive(true);
            send(
                http,
                Request::get(endpoint.url())
                    .header(header::ACCEPT, "application/vnd.github+json")
                    .header(header::AUTHORIZATION, authorization),
                AsyncBody::empty(),
            )
            .await
        }
    }
}

fn valid_login(login: &str) -> bool {
    !login.is_empty()
        && login.len() <= 100
        && login
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'_'))
}

fn valid_full_name(full_name: &str) -> bool {
    full_name.split_once('/').is_some_and(|(owner, name)| {
        valid_login(owner)
            && !matches!(name, "" | "." | "..")
            && name.len() <= 100
            && name
                .bytes()
                .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'_' | b'.'))
    })
}

fn parse_account(response: Response<Vec<u8>>) -> Result<Account, Error> {
    let account: Account = serde_json::from_slice(response.body()).map_err(|_| Error::Network)?;
    if !valid_login(&account.login) || account.id == 0 {
        return Err(Error::Network);
    }
    Ok(account)
}

pub async fn account(http: Arc<dyn HttpClient>, session: Session) -> Result<Account, Error> {
    parse_account(get(http.as_ref(), &session, Endpoint::User).await?)
}

pub async fn repositories(
    http: Arc<dyn HttpClient>,
    session: Session,
    account_id: u64,
    page: u32,
) -> Result<Page, Error> {
    if page == 0 {
        return Err(Error::Unavailable);
    }
    let response = match &session {
        Session::Cli(executor) => {
            checked_cli_page(account_id, page, |endpoint| {
                cli_request(endpoint, executor.clone())
            })
            .await?
        }
        Session::Device(_) => get(http.as_ref(), &session, Endpoint::Repositories(page)).await?,
    };
    let repositories: Vec<Repository> =
        serde_json::from_slice(response.body()).map_err(|_| Error::Network)?;
    if repositories.len() > PAGE_SIZE
        || repositories
            .iter()
            .any(|repo| !valid_full_name(&repo.full_name))
    {
        return Err(Error::Network);
    }
    let has_next = page < u32::MAX
        && response
            .headers()
            .get_all(header::LINK)
            .iter()
            .filter_map(|value| value.to_str().ok())
            .flat_map(|value| value.split([',', ';']))
            .any(|parameter| parameter.trim() == r#"rel="next""#);
    Ok(Page {
        repositories,
        has_next,
    })
}

async fn checked_cli_page<F: std::future::Future<Output = Result<Response<Vec<u8>>, Error>>>(
    account_id: u64,
    page: u32,
    request: impl Fn(Endpoint) -> F,
) -> Result<Response<Vec<u8>>, Error> {
    // gh resolves the active account afresh for each invocation.
    if parse_account(request(Endpoint::User).await?)?.id != account_id {
        return Err(Error::AccountChanged);
    }
    let response = request(Endpoint::Repositories(page)).await?;
    if parse_account(request(Endpoint::User).await?)?.id != account_id {
        return Err(Error::AccountChanged);
    }
    Ok(response)
}

fn cli_command(program: &Path, endpoint: Endpoint) -> Result<Command, Error> {
    let mut command = Command::new(program);
    command
        .current_dir(program.parent().ok_or(Error::Unavailable)?)
        .env_clear()
        .env("GH_NO_UPDATE_NOTIFIER", "1")
        .env("GH_NO_EXTENSION_UPDATE_NOTIFIER", "1")
        .env("GH_TELEMETRY", "false")
        .env("GH_PROMPT_DISABLED", "1")
        .env("NO_COLOR", "1")
        .args([
            "api",
            "--hostname",
            "github.com",
            "--method",
            "GET",
            "--include",
        ])
        // Absolute URLs also bypass any api_host override in the gh configuration.
        .arg(endpoint.url())
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .kill_on_drop(true);

    #[cfg(windows)]
    let keys = ["USERPROFILE", "APPDATA", "LOCALAPPDATA", "SystemRoot"];
    #[cfg(not(windows))]
    let keys = ["HOME", "DBUS_SESSION_BUS_ADDRESS", "XDG_RUNTIME_DIR"];
    for key in keys {
        if let Some(value) = std::env::var_os(key) {
            command.env(key, value);
        }
    }
    Ok(command)
}

async fn cli_request(
    endpoint: Endpoint,
    executor: BackgroundExecutor,
) -> Result<Response<Vec<u8>>, Error> {
    #[cfg(windows)]
    let candidates = [r"C:\Program Files\GitHub CLI\gh.exe"];
    #[cfg(not(windows))]
    let candidates = [
        "/opt/homebrew/bin/gh",
        "/usr/local/bin/gh",
        "/usr/bin/gh",
        "/opt/local/bin/gh",
    ];
    let program = candidates
        .iter()
        .map(Path::new)
        .find(|path| path.is_file())
        .ok_or(Error::Unavailable)?;
    let mut child = cli_command(program, endpoint)?
        .spawn()
        .map_err(|_| Error::Unavailable)?;
    smol::future::or(
        async {
            executor.timer(REQUEST_TIMEOUT).await;
            Err(Error::Network)
        },
        async {
            let output = read_body(child.stdout.take().ok_or(Error::Unavailable)?).await?;
            let status = child.status().await.map_err(|_| Error::Network)?;
            if status.code() == Some(4) {
                return Err(Error::Unauthorized);
            }
            let response = parse_cli_response(&output)?;
            if !status.success() {
                return Err(Error::Network);
            }
            Ok(response)
        },
    )
    .await
}

fn parse_cli_response(output: &[u8]) -> Result<Response<Vec<u8>>, Error> {
    let text = std::str::from_utf8(output).map_err(|_| Error::Network)?;
    let (headers, body) = text
        .split_once("\r\n\r\n")
        .or_else(|| text.split_once("\n\n"))
        .ok_or(Error::Network)?;
    let mut lines = headers.lines();
    let status = lines
        .next()
        .and_then(|line| line.strip_prefix("HTTP/"))
        .and_then(|line| line.split_whitespace().nth(1))
        .and_then(|code| code.parse::<StatusCode>().ok())
        .ok_or(Error::Network)?;
    let mut response = Response::builder().status(status);
    for line in lines {
        let (key, value) = line.split_once(':').ok_or(Error::Network)?;
        response = response.header(key, value.trim());
    }
    let response = response
        .body(body.as_bytes().to_vec())
        .map_err(|_| Error::Network)?;
    check_status(&response)?;
    Ok(response)
}

#[cfg(test)]
mod tests {
    use super::*;
    use http_client::{FakeHttpClient, Method, RequestTimeout};
    use std::sync::atomic::{AtomicUsize, Ordering};

    const CODE: &str = r#"{"device_code":"test","user_code":"ABCD-1234","verification_uri":"https://github.com/login/device","interval":5,"expires_in":90}"#;

    fn check_request(request: &Request<AsyncBody>) {
        assert_eq!(
            request.extensions().get::<RedirectPolicy>(),
            Some(&RedirectPolicy::NoFollow)
        );
        assert_eq!(
            request.extensions().get::<RequestTimeout>(),
            Some(&RequestTimeout(REQUEST_TIMEOUT))
        );
    }

    #[gpui::test]
    async fn device_flow_obeys_poll_interval_and_slow_down(executor: BackgroundExecutor) {
        let polls = Arc::new(AtomicUsize::new(0));
        let http = FakeHttpClient::create({
            let polls = polls.clone();
            move |request| {
                let polls = polls.clone();
                async move {
                    check_request(&request);
                    assert_eq!(request.method(), Method::POST);
                    assert!(!request.headers().contains_key(header::AUTHORIZATION));
                    let url = request.uri().to_string();
                    let mut body = String::new();
                    request.into_body().read_to_string(&mut body).await?;
                    let payload = match url.as_str() {
                        "https://github.com/login/device/code" => {
                            assert_eq!(body, "client_id=test");
                            CODE
                        }
                        "https://github.com/login/oauth/access_token" => {
                            assert_eq!(
                                body,
                                "client_id=test&device_code=test&grant_type=urn%3Aietf%3Aparams%3Aoauth%3Agrant-type%3Adevice_code"
                            );
                            match polls.fetch_add(1, Ordering::SeqCst) {
                                0 => r#"{"error":"authorization_pending"}"#,
                                1 => r#"{"error":"slow_down","interval":12}"#,
                                _ => r#"{"access_token":"example","scope":""}"#,
                            }
                        }
                        _ => anyhow::bail!("unexpected URL"),
                    };
                    Ok(Response::new(payload.into()))
                }
            }
        });
        let code = request_code(http.as_ref(), "test").await.expect("code");
        assert_eq!(code.user_code, "ABCD-1234");
        let task = executor.spawn(poll(http, code, executor.clone()));
        executor.run_until_parked();
        for (seconds, expected) in [(4, 0), (1, 1), (5, 2), (11, 2), (1, 3)] {
            executor.advance_clock(Duration::from_secs(seconds));
            executor.run_until_parked();
            assert_eq!(polls.load(Ordering::SeqCst), expected);
        }
        assert!(matches!(task.await, Ok(Session::Device(token)) if token == "example"));
    }

    #[gpui::test]
    async fn device_flow_cancellation_and_expiry_stop_polling(executor: BackgroundExecutor) {
        let http = FakeHttpClient::create(|request| async move {
            assert_eq!(request.uri(), "https://github.com/login/device/code");
            Ok(Response::new(CODE.into()))
        });
        let code = request_code(http.as_ref(), "test").await.expect("code");
        let task = executor.spawn(poll(http.clone(), code, executor.clone()));
        executor.run_until_parked();
        drop(task);
        executor.run_until_parked();
        executor.advance_clock(Duration::from_secs(6));

        let mut code = request_code(http.as_ref(), "test").await.expect("code");
        code.expires_in = Duration::from_secs(2);
        let task = executor.spawn(poll(http, code, executor.clone()));
        executor.run_until_parked();
        executor.advance_clock(Duration::from_secs(3));
        assert!(matches!(task.await, Err(Error::Expired)));
    }

    #[gpui::test]
    async fn device_flow_rejects_denial_expiry_and_oauth_scopes(executor: BackgroundExecutor) {
        for (reply, expected) in [
            (r#"{"error":"access_denied"}"#, Error::Denied),
            (r#"{"error":"expired_token"}"#, Error::Expired),
            (
                r#"{"access_token":"example","scope":"repo"}"#,
                Error::Denied,
            ),
        ] {
            let http = FakeHttpClient::create(move |request| async move {
                let body = if request.uri().path() == "/login/device/code" {
                    CODE
                } else {
                    reply
                };
                Ok(Response::new(body.into()))
            });
            let code = request_code(http.as_ref(), "test").await.expect("code");
            let task = executor.spawn(poll(http, code, executor.clone()));
            executor.run_until_parked();
            executor.advance_clock(Duration::from_secs(5));
            assert_eq!(task.await.err(), Some(expected));
        }
    }

    #[gpui::test]
    async fn account_and_pages_never_follow_server_urls() {
        let http = FakeHttpClient::create(|request| async move {
            check_request(&request);
            assert_eq!(request.method(), Method::GET);
            assert!(
                request
                    .headers()
                    .get(header::AUTHORIZATION)
                    .is_some_and(|value| value.is_sensitive() && value == "Bearer example")
            );
            Ok(match request.uri().to_string().as_str() {
                "https://api.github.com/user" => Response::new(r#"{"login":"octocat","id":42}"#.into()),
                "https://api.github.com/user/repos?per_page=20&page=1" => Response::builder()
                    .header(header::LINK, r#"<https://example.invalid>; rel="next""#)
                    .body(r#"[{"full_name":"octocat/.github","private":true,"html_url":"https://example.invalid"}]"#.into())?,
                "https://api.github.com/user/repos?per_page=20&page=2" => Response::new("[]".into()),
                _ => anyhow::bail!("unexpected URL"),
            })
        });
        let session = Session::Device("example".into());
        let user = account(http.clone(), session.clone())
            .await
            .expect("account");
        assert_eq!(user.id, 42);
        assert_eq!(user.login, "octocat");
        let first = repositories(http.clone(), session.clone(), user.id, 1)
            .await
            .expect("page 1");
        assert!(first.has_next);
        let repository = first.repositories.first().expect("repository");
        assert_eq!(repository.full_name, "octocat/.github");
        assert!(repository.private);
        let last = repositories(http, session, user.id, 2)
            .await
            .expect("page 2");
        assert!(!last.has_next);
        assert!(last.repositories.is_empty());
    }

    #[gpui::test]
    async fn cli_rejects_account_changes_before_or_during_page_load() {
        for changed_at in [0, 2] {
            let calls = AtomicUsize::new(0);
            let calls = &calls;
            let result = checked_cli_page(1, 2, |endpoint| async move {
                let index = calls.fetch_add(1, Ordering::SeqCst);
                let body = match endpoint {
                    Endpoint::User if index == changed_at => r#"{"id":2,"login":"another"}"#,
                    Endpoint::User => r#"{"id":1,"login":"test"}"#,
                    Endpoint::Repositories(2) => "[]",
                    Endpoint::Repositories(_) => return Err(Error::Unavailable),
                };
                Ok(Response::new(body.as_bytes().to_vec()))
            })
            .await;
            assert_eq!(result.err(), Some(Error::AccountChanged));
            assert_eq!(calls.load(Ordering::SeqCst), changed_at + 1);
        }
    }

    #[test]
    fn cli_uses_only_fixed_get_arguments_and_recognizes_http_errors() {
        let command =
            cli_command(Path::new("/usr/bin/gh"), Endpoint::Repositories(3)).expect("command");
        assert_eq!(
            command.get_args().collect::<Vec<_>>(),
            [
                "api",
                "--hostname",
                "github.com",
                "--method",
                "GET",
                "--include",
                "https://api.github.com/user/repos?per_page=20&page=3",
            ]
        );
        let response = parse_cli_response(b"HTTP/2.0 200 OK\nLink: <url>; rel=\"next\"\r\n\r\n[]")
            .expect("response");
        assert_eq!(response.body(), b"[]");
        assert!(response.headers().contains_key(header::LINK));
        for (headers, expected) in [
            (
                "302 Found\r\nLocation: https://example.invalid",
                Error::Network,
            ),
            ("401 Unauthorized", Error::Unauthorized),
            ("403 Forbidden", Error::Denied),
            (
                "403 Forbidden\r\nX-RateLimit-Remaining: 0",
                Error::RateLimited,
            ),
            ("429 Too Many Requests", Error::RateLimited),
        ] {
            let output = format!("HTTP/2.0 {headers}\r\n\r\n{{}}");
            assert_eq!(parse_cli_response(output.as_bytes()).err(), Some(expected));
        }
    }

    #[test]
    fn reject_unsafe_repository_paths() {
        for name in [
            "", "a", "/b", "a/", "a/.", "a/..", "../b", "a/b/c", "a/b#c", "a/b?c", "a/%2E",
            "a/b\\c", "a/b\n",
        ] {
            assert!(!valid_full_name(name));
        }
        assert!(valid_full_name("org-name/repo_1.test"));
    }
}
