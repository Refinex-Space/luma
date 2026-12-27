use anyhow::{Context as _, Result, ensure};
use gpui::App;
use project::{Project, trusted_worktrees::TrustedWorktrees};
use serde::{Deserialize, Serialize};
use serde_json::Value;

pub fn trusted_project(project: &Project, cx: &App) -> bool {
    project.is_local()
        && !project.is_shared()
        && !TrustedWorktrees::has_restricted_worktrees(&project.worktree_store(), cx)
}

#[derive(Clone, Copy, Debug, Deserialize, Serialize, PartialEq)]
#[serde(rename_all = "snake_case")]
enum Action {
    Open,
    Snapshot,
    Inspect,
    Click,
    Hover,
    Type,
    Select,
    Scroll,
    Key,
    Drag,
    Screenshot,
    Diagnostics,
    Performance,
    Emulate,
    Annotations,
    Resolve,
    Navigate,
    Reload,
}

#[derive(Deserialize, Serialize)]
#[serde(deny_unknown_fields, rename_all = "camelCase")]
struct BrowserInput {
    action: Action,
    #[serde(rename = "ref")]
    reference: Option<String>,
    selector: Option<String>,
    /// Replacement for type, up to 4096 characters.
    text: Option<String>,
    /// Option value for select.
    value: Option<String>,
    /// Destination ref for drag.
    to: Option<String>,
    /// Single key, e.g. Enter or ArrowDown.
    key: Option<String>,
    /// Viewport coordinates for inspect/screenshot, relative pixels for scroll.
    x: Option<f64>,
    y: Option<f64>,
    /// Region size for inspect/screenshot, or viewport size (100–4096) for emulate.
    /// Omit all arguments to reset emulation.
    width: Option<u32>,
    height: Option<u32>,
    mobile: Option<bool>,
    device_scale_factor: Option<f64>,
    /// Annotation ID from annotations, required for resolve.
    id: Option<String>,
    /// resolved (default) or open.
    status: Option<String>,
    /// Absolute HTTP(S) URL. For open use localhost, 127.0.0.1 or [::1] with
    /// the server's real port. Navigate is restricted to the current origin.
    url: Option<String>,
}

impl BrowserInput {
    fn web_url(&self) -> Result<url::Url> {
        let url = url::Url::parse(self.url.as_deref().context("Missing browser URL")?)?;
        ensure!(
            matches!(url.scheme(), "https" | "http")
                && url.username().is_empty()
                && url.password().is_none()
                && url.port() != Some(0)
                && url.as_str().len() <= 8192,
            "Use an HTTP(S) URL without credentials"
        );
        if self.action == Action::Open {
            ensure!(
                matches!(url.host_str(), Some("localhost" | "127.0.0.1" | "[::1]")),
                "Only loopback development pages can be opened"
            );
        }
        Ok(url)
    }

    fn request(&self) -> Result<Value> {
        let mut request = serde_json::to_value(self)?;
        let fields = request
            .as_object_mut()
            .context("Expected a browser request")?;
        fields.retain(|_, value| !value.is_null());
        let target = self.reference.is_some() ^ self.selector.is_some();
        let point = self.x.is_some() && self.y.is_some();
        let size = self.width.is_some_and(|width| width > 0)
            && self.height.is_some_and(|height| height > 0);
        let only = |allowed: &[&str]| {
            fields
                .keys()
                .all(|field| field == "action" || allowed.contains(&field.as_str()))
        };
        let valid = match self.action {
            Action::Snapshot
            | Action::Diagnostics
            | Action::Performance
            | Action::Annotations
            | Action::Reload => fields.len() == 1,
            Action::Inspect => {
                (target && fields.len() == 2)
                    || (point && (fields.len() == 3 || (size && fields.len() == 5)))
            }
            Action::Click | Action::Hover => target && fields.len() == 2,
            Action::Type => {
                target
                    && fields.len() == 3
                    && self
                        .text
                        .as_ref()
                        .is_some_and(|text| text.chars().count() <= 4096)
            }
            Action::Select => {
                target
                    && fields.len() == 3
                    && self
                        .value
                        .as_ref()
                        .is_some_and(|value| value.chars().count() <= 512)
            }
            Action::Drag => target && fields.len() == 3 && self.to.is_some(),
            Action::Key => self.key.is_some() && only(&["key", "ref"]),
            Action::Scroll => {
                (self.x.is_some() || self.y.is_some())
                    && !(self.reference.is_some() && self.selector.is_some())
                    && only(&["x", "y", "ref", "selector"])
            }
            Action::Screenshot => {
                fields.len() == 1
                    || (self.reference.is_some() && fields.len() == 2)
                    || (point && size && fields.len() == 5)
            }
            Action::Emulate => {
                fields.len() == 1
                    || (self.width.zip(self.height).is_some_and(|(width, height)| {
                        (100..=4096).contains(&width) && (100..=4096).contains(&height)
                    }) && self
                        .device_scale_factor
                        .is_none_or(|scale| (1.0..=3.0).contains(&scale))
                        && only(&["width", "height", "mobile", "deviceScaleFactor"]))
            }
            Action::Resolve => {
                self.id.is_some()
                    && matches!(self.status.as_deref(), None | Some("open" | "resolved"))
                    && only(&["id", "status"])
            }
            Action::Open | Action::Navigate => fields.len() == 2 && self.web_url().is_ok(),
        };
        ensure!(
            valid
                && self
                    .selector
                    .as_ref()
                    .is_none_or(|selector| selector.chars().count() <= 512),
            "Invalid arguments for this browser action"
        );
        ensure!(
            request.to_string().len() <= 32 * 1024,
            "Browser request too large"
        );
        Ok(request)
    }
}

/// Builds a browser request without consulting a thread, permission profile or shared tab.
pub fn validated_request(action: &str, mut arguments: Value) -> Result<Value> {
    let fields = arguments.as_object_mut().context("invalid_arguments")?;
    ensure!(
        !fields.contains_key("action") && !fields.values().any(Value::is_null),
        "invalid_arguments"
    );
    fields.insert("action".into(), action.into());
    serde_json::from_value::<BrowserInput>(arguments)
        .map_err(anyhow::Error::from)
        .and_then(|input| input.request())
        .map_err(|_| anyhow::anyhow!("invalid_arguments"))
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn shared_browser_action_cannot_be_overridden_or_extended() -> Result<()> {
        assert_eq!(
            validated_request("click", json!({"selector": "#review"}))?,
            json!({"action": "click", "selector": "#review"})
        );
        for arguments in [
            json!({"action": "click", "ref": "a"}),
            json!({"ref": null}),
            json!({"session": "another"}),
            json!({"approved": true}),
            json!({"sharedTab": "another"}),
            json!({"copyVisible": true}),
            json!([]),
        ] {
            assert!(validated_request("snapshot", arguments).is_err());
        }
        assert!(validated_request("open", json!({"url":"https://example.com"})).is_err());
        assert!(validated_request("type", json!({"ref":"a","text":"x".repeat(4097)})).is_err());
        assert!(validated_request("click", json!({"ref":"x".repeat(32*1024)})).is_err());
        assert!(validated_request("evaluate", json!({})).is_err());
        Ok(())
    }

    #[test]
    fn browser_actions_accept_only_scoped_parameters() {
        let request = |value| serde_json::from_value::<BrowserInput>(value)?.request();
        for invalid in [
            json!({"action":"open"}),
            json!({"action":"open","url":"https://example.com/"}),
            json!({"action":"open","url":"http://localhost.example.com:3000/"}),
            json!({"action":"open","url":"http://user@localhost:8080/"}),
            json!({"action":"open","url":"file:///tmp/index.html"}),
            json!({"action":"open","url":"http://127.0.0.1:0/"}),
            json!({"action":"open","url":"http://localhost:5173/", "ref":"a"}),
            json!({"action":"evaluate", "code":"1"}),
            json!({"action":"snapshot", "tab":1}),
            json!({"action":"snapshot", "text":"hidden"}),
            json!({"action":"inspect", "ref":"a", "selector":"b"}),
            json!({"action":"type", "ref":"a", "text":"x".repeat(4097)}),
            json!({"action":"navigate", "url":"file:///tmp/test"}),
            json!({"action":"navigate", "url":"https://test@example.com"}),
            json!({"action":"emulate", "width":320, "height":5000}),
            json!({"action":"resolve", "id":"a", "status":"delete"}),
            json!({"action":"screenshot", "x":0, "y":0}),
        ] {
            assert!(request(invalid).is_err());
        }
        for valid in [
            json!({"action":"open","url":"http://localhost:5173/"}),
            json!({"action":"open","url":"https://[::1]:3000/app"}),
            json!({"action":"open","url":"http://127.0.0.1:8000/"}),
            json!({"action":"snapshot"}),
            json!({"action":"click","ref":"a"}),
            json!({"action":"drag","selector":"#source","to":"e2"}),
            json!({"action":"resolve","id":"a","status":"open"}),
            json!({"action":"emulate","width":390,"height":844,"deviceScaleFactor":2.0}),
            json!({"action":"screenshot","ref":"a"}),
        ] {
            assert_eq!(request(valid.clone()).expect("valid action"), valid);
        }
    }
}
