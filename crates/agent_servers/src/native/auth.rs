use super::{Connection, NativeProvider, acp, codex::string, launch, wire::Wire};
use acp_thread::AgentConnection;
use anyhow::{Context as _, Result, anyhow, bail, ensure};
use futures::channel::oneshot;
use gpui::{App, Task};
use serde_json::{Value, json};
use std::{
    rc::Rc,
    sync::atomic::{AtomicU64, Ordering},
    time::Duration,
};
use uuid::Uuid;

const BROWSER: &str = "chatgpt";
const DEVICE: &str = "chatgptDeviceCode";
const API_KEY: &str = "apiKey";

pub(super) fn methods() -> Vec<acp::AuthMethod> {
    vec![
        acp::AuthMethod::Agent(acp::AuthMethodAgent::new(
            BROWSER,
            ui::t("Sign in with ChatGPT"),
        )),
        acp::AuthMethod::Agent(acp::AuthMethodAgent::new(
            DEVICE,
            ui::t("Use a device code"),
        )),
        acp::AuthMethod::Agent(
            acp::AuthMethodAgent::new(API_KEY, ui::t("Use Codex API key")).description(ui::t(
                "Uses the API key already configured in the Codex CLI. API usage is billed separately.",
            )),
        ),
    ]
}

impl NativeProvider {
    pub fn changes_codex_home(
        connection: &dyn AgentConnection,
        method: Option<&acp::AuthMethodId>,
    ) -> bool {
        connection.agent_id() == Self::Codex.id()
            && method.is_none_or(|method| method.0.as_ref() != API_KEY)
    }

    /// The code belongs to the initiating view, even when multiple windows
    /// share a connection. Never put it in shared authentication status.
    pub fn authenticate_device_code(
        connection: &Rc<dyn AgentConnection>,
        method: &acp::AuthMethodId,
        code: oneshot::Sender<String>,
        cx: &mut App,
    ) -> Option<Task<Result<()>>> {
        if method.0.as_ref() != DEVICE {
            return None;
        }
        let connection = connection.clone().downcast::<Connection>()?;
        if connection.provider != Self::Codex || connection.closed.get() {
            return None;
        }
        Some(launch::authenticate(
            connection.project.clone(),
            Action::Device(code),
            cx,
        ))
    }
}

// The Codex home is shared by every native connection in this process. A
// mutation (odd generation) may have succeeded even if its reply was lost.
static IDENTITY_EPOCH: AtomicU64 = AtomicU64::new(0);

pub(super) fn identity_epoch() -> u64 {
    IDENTITY_EPOCH.load(Ordering::Acquire)
}

pub(super) struct AccountChange;

impl AccountChange {
    pub(super) fn begin(epoch: u64) -> Result<Self> {
        ensure!(
            epoch.is_multiple_of(2),
            ui::t("A Codex account change is already in progress.")
        );
        IDENTITY_EPOCH
            .compare_exchange(
                epoch,
                epoch.wrapping_add(1),
                Ordering::AcqRel,
                Ordering::Acquire,
            )
            .map_err(|_| anyhow!(ui::t("The Codex account changed. Reopen the session.")))?;
        Ok(Self)
    }
}

impl Drop for AccountChange {
    fn drop(&mut self) {
        IDENTITY_EPOCH.fetch_add(1, Ordering::Release);
    }
}

#[derive(PartialEq)]
enum Identity {
    ChatGpt(String),
    ApiKey,
}

#[derive(PartialEq)]
pub(super) struct Account {
    instance: Uuid,
    epoch: u64,
    identity: Identity,
    pub(super) workspace_id: Option<String>,
    workspace_name: Option<String>,
    backend_origin: Option<String>,
    pub(super) plan: Option<String>,
}

pub(super) async fn account(wire: &mut Wire) -> Result<Account> {
    let epoch = identity_epoch();
    let result = read(wire).await?;
    let account = parse_account(&result, wire.instance_id())?;
    ensure!(
        account.epoch == epoch && account.is_current(),
        ui::t("The Codex account changed. Reopen the session.")
    );
    Ok(account)
}

async fn read(wire: &mut Wire) -> Result<Value> {
    wire.call("account/read", json!({"refreshToken":false}))
        .await
}

pub(super) fn parse_account(result: &Value, instance: Uuid) -> Result<Account> {
    let account = &result["account"];
    let text = |value: &Value| {
        value
            .as_str()
            .filter(|s| !s.trim().is_empty())
            .map(str::to_owned)
    };
    let identity = match account["type"].as_str() {
        Some(BROWSER) => Identity::ChatGpt(
            text(&result["userId"])
                .context(ui::t("Codex could not verify the signed-in ChatGPT user."))?,
        ),
        Some(API_KEY) => Identity::ApiKey,
        _ => {
            return Err(acp_thread::AuthRequired::new()
                .with_description(ui::t(
                    "Sign in with ChatGPT or use an API key configured in the Codex CLI. API usage is billed separately.",
                ).to_owned())
                .into());
        }
    };
    let routing = &result["workspaceRouting"];
    let workspace_id = if routing.is_null() {
        None
    } else {
        Some(
            text(&routing["chatgptAccountId"])
                .context(ui::t("Codex could not verify the ChatGPT workspace."))?,
        )
    };
    let chatgpt = matches!(identity, Identity::ChatGpt(_));
    Ok(Account {
        instance,
        epoch: identity_epoch(),
        identity,
        workspace_id,
        workspace_name: text(&account["workspaceName"]),
        backend_origin: text(&routing["backendOrigin"]),
        plan: if chatgpt {
            text(&account["planType"])
        } else {
            None
        },
    })
}

impl Account {
    pub(super) fn is_current(&self) -> bool {
        self.epoch.is_multiple_of(2) && self.epoch == identity_epoch()
    }

    pub(super) fn ssh_profile(&self) -> Option<[u8; 32]> {
        use sha2::{Digest as _, Sha256};
        let Identity::ChatGpt(user) = &self.identity else {
            return None;
        };
        let workspace = self.workspace_id.as_ref().or(self.workspace_name.as_ref());
        let scope = serde_json::to_vec(&(user, workspace, &self.backend_origin)).ok()?;
        Some(Sha256::digest(scope).into())
    }

    pub(super) fn is_chatgpt(&self) -> bool {
        matches!(self.identity, Identity::ChatGpt(_))
    }

    fn same_owner(&self, previous: &Self) -> bool {
        // API keys have no stable principal ID. This comparison only allows
        // repeated reads on the same wire without a change of credentials.
        self.instance == previous.instance
            && self.epoch == previous.epoch
            && self.is_current()
            && self.identity == previous.identity
    }

    pub(super) fn identity_matches(&self, previous: &Self) -> bool {
        self.same_owner(previous)
            && self.workspace_id == previous.workspace_id
            && self.backend_origin == previous.backend_origin
            && (self.workspace_id.is_some() || self.workspace_name == previous.workspace_name)
    }

    pub(super) fn routing_ready_matches(&self, previous: &Self) -> bool {
        self.is_chatgpt()
            && self.same_owner(previous)
            && previous.workspace_id.is_none()
            && self.workspace_id.is_some()
            && (previous.workspace_name.is_none() || self.workspace_name == previous.workspace_name)
    }
}

pub(super) enum Action {
    Browser,
    Device(oneshot::Sender<String>),
    ApiKey,
    Logout,
}

impl Action {
    pub(super) fn login(method: acp::AuthMethodId) -> Result<Self> {
        match method.0.as_ref() {
            BROWSER => Ok(Self::Browser),
            API_KEY => Ok(Self::ApiKey),
            _ => bail!("Unsupported Codex sign-in method or missing device code recipient"),
        }
    }
}

pub(super) struct Challenge {
    pub(super) url: String,
    pub(super) code: Option<String>,
}

pub(super) fn login_details(result: &Value) -> Result<(String, String)> {
    let url_field = match result["type"].as_str() {
        Some(BROWSER) => "authUrl",
        Some(DEVICE) => "verificationUrl",
        _ => bail!("Unexpected Codex authentication method"),
    };
    let text = string(result, url_field)?;
    let url = http_client::Url::parse(&text).map_err(|_| anyhow!("Invalid Codex login URL"))?;
    ensure!(
        text.len() <= 16_384
            && !text.chars().any(char::is_control)
            && url.scheme() == "https"
            && url.host_str() == Some("auth.openai.com")
            && url.port().is_none()
            && url.username().is_empty()
            && url.password().is_none(),
        "Unexpected Codex login origin"
    );
    Ok((string(result, "loginId")?, url.to_string()))
}

fn challenge(method: &str, result: &Value) -> Result<Challenge> {
    ensure!(result["type"] == method, "Mismatched Codex sign-in method");
    let (_, url) = login_details(result)?;
    let code = if method == DEVICE {
        let code = string(result, "userCode")?;
        ensure!(
            code.len() <= 64
                && code
                    .bytes()
                    .all(|byte| byte.is_ascii_alphanumeric() || byte == b'-'),
            "Invalid Codex device code"
        );
        Some(code)
    } else {
        None
    };
    Ok(Challenge { url, code })
}

pub(super) async fn reuse_api_key(wire: &mut Wire) -> Result<()> {
    let epoch = identity_epoch();
    let result = read(wire).await?;
    ensure!(
        epoch.is_multiple_of(2) && epoch == identity_epoch(),
        ui::t("The Codex account changed. Reopen the session.")
    );
    ensure!(
        result["account"]["type"] == API_KEY,
        ui::t("Set up an API key in the Codex CLI, then retry. API usage is billed separately.")
    );
    Ok(())
}

pub(super) async fn logout(wire: &mut Wire) -> Result<()> {
    let result = wire.call("account/logout", json!({})).await;
    let current = read(wire).await?;
    ensure!(
        result.is_ok_and(|reply| reply.is_object())
            && current.get("account").is_some_and(Value::is_null),
        ui::t("Codex could not confirm sign-out. Check your account in the Codex CLI.")
    );
    Ok(())
}

async fn cancel(wire: &mut Wire, id: &str) -> Result<()> {
    let reply = wire
        .call("account/login/cancel", json!({"loginId":id}))
        .await;
    // A completion can race cancellation. Read back even after notFound;
    // neither a late sign-in nor the previous account authorizes a retry.
    let current = read(wire).await?;
    ensure!(
        reply.is_ok_and(|reply| reply["status"] == "canceled")
            && current
                .get("account")
                .is_some_and(|value| value.is_null() || value.is_object()),
        ui::t("Codex could not confirm cancellation. Check your account in the Codex CLI.")
    );
    Ok(())
}

async fn completed(wire: &mut Wire, id: &str) -> Result<bool> {
    loop {
        let frame = wire.next().await?;
        if let Some(id) = frame.get("id") {
            wire.reject(id).await?;
        } else if frame["method"] == "account/login/completed" && frame["params"]["loginId"] == id {
            return Ok(frame["params"]["success"] == true);
        }
    }
}

pub(super) async fn sign_in(
    wire: &mut Wire,
    device: bool,
    present: oneshot::Sender<Challenge>,
    canceled: impl Future<Output = ()>,
    timeout: Duration,
) -> Result<()> {
    let method = if device { DEVICE } else { BROWSER };
    let reply = wire
        .call("account/login/start", json!({"type":method}))
        .await
        .map_err(|error| {
            if device && error.is::<super::wire::Rejection>() {
                anyhow!(ui::t(
                    "Codex rejected device sign-in. Try signing in with your browser."
                ))
            } else {
                error
            }
        })?;
    let id = string(&reply, "loginId")?;
    let executor = wire.executor.clone();
    let result = smol::future::or(
        async {
            canceled.await;
            Err(anyhow!(ui::t("Codex sign-in canceled.")))
        },
        smol::future::or(
            async {
                executor.timer(timeout).await;
                Err(anyhow!(ui::t("Codex sign-in timed out.")))
            },
            async {
                present
                    .send(challenge(method, &reply)?)
                    .map_err(|_| anyhow!("Sign-in view closed"))?;
                completed(wire, &id).await
            },
        ),
    )
    .await;
    match result {
        Ok(true) => {
            let current = read(wire).await?;
            ensure!(
                parse_account(&current, wire.instance_id())?.is_chatgpt(),
                ui::t("Codex could not verify ChatGPT sign-in.")
            );
            Ok(())
        }
        Ok(false) => bail!(ui::t("Codex could not complete ChatGPT sign-in.")),
        Err(error) => {
            cancel(wire, &id).await?;
            Err(error)
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn changing_workspace_invalidates_same_user_and_plan() -> Result<()> {
        let instance = Uuid::from_u128(1);
        let read = |workspace: &str| {
            parse_account(
                &json!({
                    "userId":"user", "account":{"type":"chatgpt","planType":"plus"},
                    "workspaceRouting":{"chatgptAccountId":workspace}
                }),
                instance,
            )
        };
        let first = read("first")?;
        assert!(first.identity_matches(&read("first")?));
        assert!(!first.identity_matches(&read("second")?));
        Ok(())
    }

    #[test]
    fn accepts_managed_api_key_without_chatgpt_sign_in() -> Result<()> {
        let instance = Uuid::from_u128(1);
        let managed = json!({"account":{"type":"apiKey"}});
        let account = parse_account(&managed, instance)?;
        assert!(!account.is_chatgpt());
        assert!(account.plan.is_none());
        assert!(account.identity_matches(&parse_account(&managed, instance)?));
        assert!(!account.identity_matches(&parse_account(&managed, Uuid::from_u128(2))?));
        Ok(())
    }

    #[test]
    fn initial_routing_only_refines_a_verified_owner() -> Result<()> {
        let instance = Uuid::from_u128(1);
        let mut result = json!({
            "account":{"type":"chatgpt","email":"same@example.invalid"},
            "userId":null
        });
        assert!(parse_account(&result, instance).is_err());
        result["userId"] = json!("person");
        let initial = parse_account(&result, instance)?;
        result["workspaceRouting"] = json!({"chatgptAccountId":"workspace"});
        let routed = parse_account(&result, instance)?;
        assert!(!routed.identity_matches(&initial));
        assert!(routed.routing_ready_matches(&initial));
        assert!(!initial.routing_ready_matches(&routed));
        result["userId"] = json!("other");
        assert!(!parse_account(&result, instance)?.routing_ready_matches(&initial));
        result["workspaceRouting"] = json!({});
        assert!(parse_account(&result, instance).is_err());
        let expired = parse_account(&json!({"account":null}), instance)
            .err()
            .context("expected sign-in")?;
        assert!(expired.is::<acp_thread::AuthRequired>());
        Ok(())
    }

    #[test]
    fn device_login_requires_the_requested_method_and_official_origin() {
        let mut reply = json!({
            "type":DEVICE, "loginId":"attempt", "userCode":"TEST-ONLY",
            "verificationUrl":"https://auth.openai.com/codex/device"
        });
        assert!(challenge(DEVICE, &reply).is_ok());
        assert!(challenge(BROWSER, &reply).is_err());
        for url in [
            "https://auth.openai.com.invalid",
            "http://auth.openai.com",
            "https://auth.openai.com:8443",
            "https://user@auth.openai.com",
        ] {
            reply["verificationUrl"] = json!(url);
            assert!(challenge(DEVICE, &reply).is_err());
        }
        reply["verificationUrl"] = json!("https://auth.openai.com/codex/device");
        reply["userCode"] = json!("TEST\nONLY");
        assert!(challenge(DEVICE, &reply).is_err());
    }

    fn fixture(scenario: &str) -> Result<Wire> {
        let mut command = std::process::Command::new(which::which("node")?);
        command.env_clear().arg("-e").arg(r#"
            const scenario = process.argv[1], calls = [];
            const send = value => console.log(JSON.stringify(value));
            const complete = (loginId, success) => send({
                method: "account/login/completed", params: {loginId, success, error: "hidden-detail"}
            });
            require("node:readline").createInterface({input: process.stdin}).on("line", line => {
                const {id, method, params} = JSON.parse(line);
                const reply = result => send({id, result});
                if (method === "fixture/calls") return reply(calls);
                calls.push([method, params]);
                if (method === "account/login/start") {
                    if (scenario === "unsupported") return send({id, error: {code:-32602, message:"hidden-detail"}});
                    const device = params.type === "chatgptDeviceCode";
                    reply({type:params.type, loginId:"attempt", ...device
                        ? {verificationUrl:"https://auth.openai.com/codex/device", userCode:"TEST-ONLY"}
                        : {authUrl:"https://auth.openai.com/oauth/authorize"}});
                    complete(null, true);
                    complete("previous", true);
                    if (scenario === "timeout" || scenario === "cancel") return;
                    complete("attempt", scenario !== "failure");
                } else if (method === "account/login/cancel") {
                    reply({status:scenario === "late" ? "notFound" : "canceled"});
                } else if (method === "account/read") {
                    if (scenario === "api") return reply({account:{type:"apiKey"}});
                    if (scenario === "logout") return reply({account:null});
                    reply({account:{type:"chatgpt"}, userId:"person"});
                } else if (method === "account/logout") {
                    reply({});
                } else send({id, error:{code:-32601}});
            });
        "#).arg(scenario);
        Wire::spawn(launch::Launch {
            executor: super::super::tests::executor(),
            command,
            cwd: std::env::current_dir()?,
            executable: None,
            module: None,
        })
    }

    async fn verify(mut wire: Wire, calls: Value) -> Result<()> {
        assert_eq!(wire.call("fixture/calls", json!({})).await?, calls);
        wire.shutdown().await;
        Ok(())
    }

    #[test]
    fn login_completion_requires_matching_id_and_account_readback() -> Result<()> {
        smol::block_on(async {
            for scenario in ["browser", "device", "failure", "api", "unsupported"] {
                let mut wire = fixture(scenario)?;
                let device = scenario != "browser";
                let (present, challenge) = oneshot::channel();
                let result = sign_in(
                    &mut wire,
                    device,
                    present,
                    std::future::pending(),
                    Duration::from_secs(3),
                )
                .await;
                assert_eq!(result.is_ok(), matches!(scenario, "browser" | "device"));
                let method = if device { DEVICE } else { BROWSER };
                let mut expected = vec![json!(["account/login/start", {"type":method}])];
                if scenario == "unsupported" {
                    assert!(challenge.await.is_err());
                } else {
                    let code = challenge.await?.code;
                    assert_eq!(code.as_deref(), device.then_some("TEST-ONLY"));
                    if scenario != "failure" {
                        expected.push(json!(["account/read", {"refreshToken":false}]));
                    }
                }
                if let Err(error) = result {
                    let text = format!("{error:#}");
                    assert!(!text.contains("hidden-detail") && !text.contains("TEST-ONLY"));
                }
                verify(wire, json!(expected)).await?;
            }
            Ok(())
        })
    }

    #[test]
    fn cancellation_and_timeout_cancel_the_exact_attempt_then_reconcile() -> Result<()> {
        smol::block_on(async {
            for scenario in ["cancel", "late", "timeout"] {
                let mut wire = fixture(scenario)?;
                let (present, _challenge) = oneshot::channel();
                let canceled = async {
                    if scenario == "timeout" {
                        std::future::pending::<()>().await;
                    }
                };
                let result = sign_in(
                    &mut wire,
                    true,
                    present,
                    canceled,
                    Duration::from_millis(20),
                )
                .await;
                let error = result.expect_err("a canceled attempt never signs in");
                let message = match scenario {
                    "timeout" => ui::t("Codex sign-in timed out."),
                    "late" => ui::t(
                        "Codex could not confirm cancellation. Check your account in the Codex CLI.",
                    ),
                    _ => ui::t("Codex sign-in canceled."),
                };
                assert_eq!(error.to_string(), message);
                verify(
                    wire,
                    json!([
                        ["account/login/start", {"type":DEVICE}],
                        ["account/login/cancel", {"loginId":"attempt"}],
                        ["account/read", {"refreshToken":false}]
                    ]),
                )
                .await?;
            }
            Ok(())
        })
    }

    #[test]
    fn api_identity_never_starts_a_login_and_logout_requires_readback() -> Result<()> {
        smol::block_on(async {
            for scenario in ["api", "browser"] {
                let mut wire = fixture(scenario)?;
                assert_eq!(reuse_api_key(&mut wire).await.is_ok(), scenario == "api");
                verify(wire, json!([["account/read", {"refreshToken":false}]])).await?;
            }
            for scenario in ["logout", "browser"] {
                let mut wire = fixture(scenario)?;
                assert_eq!(logout(&mut wire).await.is_ok(), scenario == "logout");
                verify(
                    wire,
                    json!([
                        ["account/logout", {}],
                        ["account/read", {"refreshToken":false}]
                    ]),
                )
                .await?;
            }
            Ok(())
        })
    }
}
