use anyhow::{Result, bail, ensure};
use async_trait::async_trait;
use collections::HashMap;
use dap::{
    DebugRequest, StartDebuggingRequestArguments,
    adapters::{
        DapDelegate, DebugAdapter, DebugAdapterBinary, DebugAdapterName, DebugTaskDefinition,
    },
};
use gpui::AsyncApp;
use serde_json::{Value, json};
use std::{path::PathBuf, sync::Arc};
use task::{DebugScenario, ZedDebugConfig};

pub(crate) struct JavaAdapter;

#[async_trait(?Send)]
impl DebugAdapter for JavaAdapter {
    fn name(&self) -> DebugAdapterName {
        dap::JAVA_JDT.into()
    }

    fn adapter_language_name(&self) -> Option<language::LanguageName> {
        Some("Java".into())
    }

    async fn config_from_zed_format(&self, config: ZedDebugConfig) -> Result<DebugScenario> {
        let DebugRequest::Launch(launch) = config.request else {
            bail!("Use a Java attach configuration with an explicit local JDWP port");
        };
        let main = launch.program.trim();
        ensure!(
            !main.is_empty() && !main.contains(['/', '\\', ':']),
            "Enter a fully qualified Java main class"
        );
        Ok(DebugScenario {
            adapter: self.name().into(),
            label: config.label,
            build: None,
            tcp_connection: None,
            config: json!({"request":"launch","mainClass":main,"args":launch.args,"env":launch.env,"cwd":launch.cwd,"stopOnEntry":config.stop_on_entry.unwrap_or(false)}),
        })
    }

    async fn get_binary(
        &self,
        _: &Arc<dyn DapDelegate>,
        definition: &DebugTaskDefinition,
        binary: Option<PathBuf>,
        args: Option<Vec<String>>,
        env: Option<HashMap<String, String>>,
        _: &mut AsyncApp,
    ) -> Result<DebugAdapterBinary> {
        ensure!(
            binary.is_none()
                && args.is_none()
                && env.is_none()
                && definition.tcp_connection.is_none(),
            "Java debug sessions use the active JDT LS, without binary or TCP overrides"
        );
        // The project must resolve the module and obtain a fresh authenticated
        // endpoint after the picker closes. Never cache that endpoint in a task.
        Ok(DebugAdapterBinary {
            command: None,
            arguments: Vec::new(),
            envs: HashMap::default(),
            cwd: None,
            connection: None,
            request_args: StartDebuggingRequestArguments {
                request: self.request_kind(&definition.config).await?,
                configuration: definition.config.clone(),
            },
        })
    }

    fn dap_schema(&self) -> Value {
        json!({
            "type":"object",
            "properties":{
                "projectName":{"type":"string","description":"Imported JDT project name"},
                "moduleDirectory":{"type":"string","description":"Project-relative module directory"},
                "jdkVersion":{"type":"integer","minimum":8,"description":"Required major version of an installed JDK"},
                "mainClass":{"type":"string"},
                "stopOnEntry":{"type":"boolean"},
                "cwd":{"type":["string","null"]},
                "args":{"type":"array","items":{"type":"string"}},
                "vmArgs":{"type":"array","items":{"type":"string"}},
                "env":{"type":"object","additionalProperties":{"type":"string"}},
                "hostName":{"const":"127.0.0.1"},
                "port":{"type":"integer","minimum":1,"maximum":65535},
                "test":{"type":"object","properties":{
                    "scope":{"enum":["method","class","package","module","failed"]},
                    "names":{"type":"array","items":{"type":"string"}},
                    "integration":{"type":"boolean"}
                },"required":["scope"],"additionalProperties":false}
            },
            "oneOf":[
                {"properties":{"request":{"const":"launch"}},"required":["request","mainClass"]},
                {"properties":{"request":{"const":"launch"}},"required":["request","projectName","test"]},
                {"properties":{"request":{"const":"attach"}},"required":["request","projectName","port"]}
            ]
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn java_config_keeps_class_and_argument_boundaries() -> Result<()> {
        let config = ZedDebugConfig {
            label: "Demo".into(),
            adapter: dap::JAVA_JDT.into(),
            stop_on_entry: Some(true),
            request: DebugRequest::Launch(task::LaunchRequest {
                program: "org.example.Main".into(),
                args: vec!["two words".into(), "".into()],
                ..Default::default()
            }),
        };
        let scenario = smol::block_on(JavaAdapter.config_from_zed_format(config))?;
        assert_eq!(scenario.config["mainClass"], "org.example.Main");
        assert_eq!(scenario.config["args"], json!(["two words", ""]));
        assert_eq!(scenario.config["stopOnEntry"], true);
        assert!(scenario.build.is_none() && scenario.tcp_connection.is_none());
        Ok(())
    }
}
