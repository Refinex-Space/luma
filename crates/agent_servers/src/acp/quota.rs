use acp_thread::AuthRequired;
use agent_client_protocol::{ErrorCode, v2::schema as acp};
use anyhow::{Error, Result};
use chrono::{DateTime, Local};
use futures::FutureExt as _;
use gpui::{App, FutureExt as _, Task};
use std::time::Duration;
use ui::t;

const REQUEST_TIMEOUT: Duration = Duration::from_secs(8);
const MAX_ROWS: usize = 12;

pub(super) fn query<Response>(
    mut auth: Option<watch::Receiver<Option<acp::AuthStatusResponse>>>,
    send: impl FnOnce() -> Response,
    cx: &App,
) -> Task<Result<Vec<String>>>
where
    Response: Future<Output = agent_client_protocol::Result<acp::QuotaStatusResponse>> + 'static,
{
    if auth.as_mut().is_some_and(|auth| {
        auth.borrow()
            .as_ref()
            .is_some_and(|snapshot| snapshot.state == acp::AuthState::Unauthenticated)
    }) {
        return Task::ready(Err(authentication_required()));
    }
    let response = send().with_timeout(REQUEST_TIMEOUT, cx.background_executor());
    cx.foreground_executor().spawn(async move {
        let status = response
            .await
            .map_err(|_| Error::msg(t("Quota request timed out")))?
            .map_err(|error| match error.code {
                ErrorCode::AUTH_REQUIRED => authentication_required(),
                ErrorCode::QUOTA_EXCEEDED => Error::msg(t("Quota exceeded")),
                _ if agent_client_protocol::is_incoming_transport_closed(&error)
                    || agent_client_protocol::is_connection_terminated(&error) =>
                {
                    Error::msg(t("Disconnected"))
                }
                _ => Error::msg(t("Failed to load quota")),
            })?;
        // A quota response doesn't identify the account. Don't attribute a late
        // snapshot to a new login, even if it came from the same process.
        if auth
            .as_mut()
            .is_some_and(|auth| auth.changed().now_or_never().is_some())
        {
            return Err(Error::msg(t("Failed to load quota")));
        }
        Ok(lines(status))
    })
}

fn authentication_required() -> Error {
    Error::new(AuthRequired::new()).context(t("Authentication Required"))
}

fn lines(status: acp::QuotaStatusResponse) -> Vec<String> {
    let mut lines = Vec::new();
    for pool in status.pools.into_iter().take(MAX_ROWS) {
        let name = label(pool.label.as_deref());
        let state = match pool.state {
            Some(acp::QuotaPoolState::Available) => Some(t("Available")),
            Some(acp::QuotaPoolState::Exhausted) => Some(t("Quota exceeded")),
            Some(_) => Some(t("Unavailable")),
            None => None,
        };
        if pool.meters.is_empty()
            && let Some(state) = state
        {
            lines.push(
                [name.as_deref(), Some(state)]
                    .into_iter()
                    .flatten()
                    .collect::<Vec<_>>()
                    .join(" · "),
            );
        }
        for meter in pool.meters.into_iter().take(MAX_ROWS - lines.len()) {
            let mut details = meter_details(&meter);
            if let Some(state) = state
                && (details.is_empty()
                    || !matches!(pool.state, Some(acp::QuotaPoolState::Available)))
                && !details.iter().any(|detail| detail == state)
            {
                details.push(state.to_owned());
            }
            if details.is_empty() {
                continue;
            }
            let window = label(meter.label.as_deref()).or_else(|| label(meter.window.as_deref()));
            lines.push(
                name.iter()
                    .chain(window.iter())
                    .chain(&details)
                    .map(String::as_str)
                    .collect::<Vec<_>>()
                    .join(" · "),
            );
        }
        if lines.len() == MAX_ROWS {
            break;
        }
    }
    lines
}

fn label(value: Option<&str>) -> Option<String> {
    let mut value = util::truncate_and_trailoff(value?, 32);
    value.retain(|character| {
        !character.is_control()
            && !matches!(character, '\u{2028}'..='\u{202e}' | '\u{2066}'..='\u{2069}')
    });
    let value = value.trim();
    (!value.is_empty()).then(|| util::redact::redact_command(value))
}

fn number(value: f64) -> String {
    let text = value.to_string();
    if text.len() > 16 {
        format!("{value:.4e}")
    } else {
        text
    }
}

fn meter_details(meter: &acp::QuotaMeter) -> Vec<String> {
    let mut details = Vec::new();
    if let Some(percent) = meter
        .used_percent
        .filter(|value| value.is_finite() && *value >= 0.)
    {
        details.push(format!("{} {}%", t("Usage"), number(percent)));
    }
    let unit = label(meter.unit.as_deref()).map_or_else(String::new, |unit| format!(" {unit}"));
    let used = meter.used.filter(|value| value.is_finite()).map(number);
    let limit = meter.limit.filter(|value| value.is_finite()).map(number);
    match (used, limit) {
        (Some(used), Some(limit)) => details.push(format!("{used}/{limit}{unit}")),
        (Some(used), None) => details.push(format!("{} {used}{unit}", t("Usage"))),
        (None, Some(limit)) => details.push(format!("{} {limit}{unit}", t("Limit"))),
        (None, None) => {}
    }
    if let Some(remaining) = meter.remaining.filter(|value| value.is_finite()) {
        details.push(format!("{} {}{unit}", t("Remaining"), number(remaining)));
    }
    match meter.status {
        Some(acp::QuotaMeterStatus::Exceeded) => details.push(t("Quota exceeded").to_owned()),
        Some(acp::QuotaMeterStatus::Warning) => details.push(t("Warning").to_owned()),
        Some(acp::QuotaMeterStatus::Ok) if details.is_empty() => {
            details.push(t("Available").to_owned())
        }
        _ => {}
    }
    if let Some(timestamp) = meter.resets_at.as_deref()
        && let Ok(reset) = DateTime::parse_from_rfc3339(timestamp)
    {
        let local = reset.with_timezone(&Local);
        details.push(format!(
            "{} {}",
            t("Resets"),
            local.format("%Y-%m-%d %H:%M %:z")
        ));
    }
    details
}

#[cfg(test)]
mod tests {
    use super::*;
    use gpui::TestAppContext;
    use serde_json::json;

    #[test]
    fn quota_preserves_reported_values_and_limits_untrusted_text() {
        let meter = json!({
            "meterId":"private", "label":"5h\r\n\u{202e}window", "usedPercent":102.75,
            "used":205.5, "limit":200, "remaining":0, "unit":"credits",
            "resetsAt":"not a timestamp", "_meta":{"token":"private"}
        });
        let status = serde_json::from_value(json!({"pools":[{
            "poolId":"private", "label":"X".repeat(4096), "description":"private",
            "meters":vec![meter; MAX_ROWS+1]
        }]}))
        .expect("quota status");
        let rows = lines(status);
        assert_eq!(rows.len(), MAX_ROWS);
        for row in rows {
            assert!(row.chars().count() < 160);
            assert!(!row.chars().any(char::is_control));
            assert!(!row.contains('\u{202e}') && !row.contains("private"));
            assert!(!row.contains("not a timestamp"));
            assert!(
                row.contains("102.75%")
                    && row.contains("205.5/200 credits")
                    && row.contains("0 credits")
            );
        }
    }

    #[test]
    fn quota_does_not_infer_missing_values() {
        let status = serde_json::from_value(json!({"pools":[
            {"poolId":"unreported", "meters":[{"meterId":"none"}]},
            {"poolId":"unknown", "state":"future_state", "meters":[]},
            {"poolId":"balance", "meters":[{"meterId":"balance","remaining":12.5,"unit":"USD"}]}
        ]}))
        .expect("quota status");
        assert_eq!(
            lines(status),
            [
                t("Unavailable").to_owned(),
                format!("{} 12.5 USD", t("Remaining"))
            ]
        );
    }

    #[gpui::test]
    async fn quota_timeout_and_errors_do_not_expose_provider_data(cx: &mut TestAppContext) {
        let pending = cx.update(|cx| query(None, std::future::pending, cx));
        cx.run_until_parked();
        cx.executor().advance_clock(REQUEST_TIMEOUT);
        assert_eq!(
            pending.await.expect_err("timeout").to_string(),
            t("Quota request timed out")
        );

        let result = cx
            .update(|cx| {
                query(
                    None,
                    || {
                        std::future::ready(Err(agent_client_protocol::Error::quota_exceeded()
                            .data(json!({"token":"private"}))))
                    },
                    cx,
                )
            })
            .await
            .expect_err("limited");
        assert_eq!(result.to_string(), t("Quota exceeded"));
        assert!(!format!("{result:?}").contains("private"));
    }

    #[gpui::test]
    async fn quota_rejects_signed_out_and_stale_accounts(cx: &mut TestAppContext) {
        let (mut sender, receiver) = watch::channel(Some(acp::AuthStatusResponse::new(
            acp::AuthState::Authenticated,
        )));
        let request = cx.update(|cx| {
            query(
                Some(receiver.clone()),
                || std::future::ready(Ok(acp::QuotaStatusResponse::new(vec![]))),
                cx,
            )
        });
        sender
            .send(Some(acp::AuthStatusResponse::new(
                acp::AuthState::Unauthenticated,
            )))
            .expect("sign out");
        assert!(request.await.is_err());
        let result = cx
            .update(|cx| {
                query(
                    Some(receiver),
                    || std::future::ready(Ok(acp::QuotaStatusResponse::new(vec![]))),
                    cx,
                )
            })
            .await
            .expect_err("signed out");
        assert!(result.is::<AuthRequired>());
    }

    #[cfg(unix)]
    #[gpui::test]
    async fn quota_stdio_is_negotiated_and_on_demand(cx: &mut TestAppContext) {
        use crate::acp::{connect, set_acp_beta};
        use collections::HashMap;
        use gpui::WeakEntity;
        use project::{
            AgentId, Project,
            agent_server_store::{AgentServerCommand, ResolvedAgentServerCommand},
        };
        cx.update(|cx| {
            let mut settings = settings::SettingsStore::test(cx);
            settings.register_setting::<feature_flags::FeatureFlagsSettings>();
            cx.set_global(settings);
            release_channel::init("0.0.0".parse().expect("version"), cx);
        });
        cx.executor().allow_parking();
        let directory = tempfile::tempdir().expect("project");
        let project = Project::example([directory.path()], &mut cx.to_async()).await;
        for (version, beta, advertised) in [
            (1, false, true),
            (1, true, true),
            (2, true, true),
            (1, false, false),
            (2, true, false),
        ] {
            cx.update(|cx| set_acp_beta(beta, cx));
            let mut capabilities = json!({});
            if advertised {
                capabilities["quota"] = json!({});
            }
            let init = if version == 1 {
                json!({"protocolVersion":1,"agentCapabilities":capabilities})
            } else {
                json!({"protocolVersion":2,"info":{"name":"test","version":"1"},"capabilities":capabilities})
            };
            let command = AgentServerCommand {
                path: "/bin/sh".into(),
                args: vec!["-c".into(), r#"
queries=0
while IFS= read -r request; do
    id=${request#*\"id\":}; id=${id%%,*}
    case "$request" in
        *'"method":"initialize"'*) response="\"result\":$INIT" ;;
        *'"method":"quota/status"'*)
            queries=$((queries+1))
            case "$queries" in
                1) response='"result":{"pools":[{"poolId":"plan","meters":[{"meterId":"short","label":"5h","usedPercent":37.5,"resetsAt":"2026-12-13T12:00:00Z"}]}]}' ;;
                2) response='"result":{"pools":[]}' ;;
                3) response='"error":{"code":-32000,"message":"private","data":{"credential":"private"}}' ;;
                4) response='"error":{"code":-32603,"message":"private"}' ;;
                *) exit 42 ;;
            esac ;;
        *) exit 43 ;;
    esac
    printf '{"jsonrpc":"2.0","id":%s,%s}\n' "$id" "$response"
done
"#.into()],
                env: Some(HashMap::from_iter([("INIT".into(), init.to_string())])),
            };
            let connection = cx
                .spawn({
                    let project = project.clone();
                    async move |mut cx| {
                        connect(
                            AgentId::new("quota-test"),
                            project,
                            ResolvedAgentServerCommand::without_installation_lease(command),
                            WeakEntity::new_invalid(),
                            None,
                            HashMap::default(),
                            &mut cx,
                        )
                        .await
                    }
                })
                .await
                .expect("connect");
            let query = || cx.update(|cx| connection.quota_status(cx));
            let first = query();
            assert_eq!(first.is_some(), advertised, "v{version}, beta={beta}");
            if let Some(first) = first {
                let lines = first.await.expect("quota");
                assert_eq!(lines.len(), 1);
                let line = lines.first().expect("meter");
                assert!(line.contains("5h") && line.contains("37.5%") && line.contains("2026"));
                assert!(
                    query()
                        .expect("query")
                        .await
                        .expect("empty status")
                        .is_empty()
                );
                let error = query().expect("query").await.expect_err("login required");
                assert!(error.is::<acp_thread::AuthRequired>());
                assert!(!format!("{error:?}").contains("private"));
                let error = query().expect("query").await.expect_err("request failed");
                assert_eq!(error.to_string(), ui::t("Failed to load quota"));
                assert!(!format!("{error:?}").contains("private"));
            }
            connection.shutdown();
        }
    }
}
