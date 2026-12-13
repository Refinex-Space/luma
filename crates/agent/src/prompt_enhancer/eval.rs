use super::*;
use anyhow::{Context as _, Result, ensure};
use futures::AsyncReadExt as _;
use http_client::{AsyncBody, HttpClient as _, Method, RedirectPolicy, Request};
use reqwest_client::ReqwestClient;
use std::time::{Duration, Instant};

#[derive(Deserialize)]
struct Reply {
    message: Message,
    prompt_eval_count: u64,
    eval_count: u64,
    done_reason: String,
}

#[derive(Deserialize)]
struct Message {
    content: String,
}

async fn infer(port: u16, system: &str, user: &str) -> Result<(String, u64, u128)> {
    let body = json!({
        "model":"qwen3:4b-instruct", "stream":false, "think":false,
        "messages":[{"role":"system","content":system},{"role":"user","content":user}],
        "options":{"num_ctx":8192,"temperature":0,"num_predict":512,"seed":42}
    });
    let client = ReqwestClient::proxy_user_agent_and_read_timeout(
        None,
        "luma-prompt-eval",
        Some(Duration::from_secs(45)),
    )?;
    let request = Request::builder()
        .method(Method::POST)
        .uri(format!("http://127.0.0.1:{port}/api/chat"))
        .header("Content-Type", "application/json")
        .extension(RedirectPolicy::NoFollow)
        .body(AsyncBody::from(body.to_string()))?;
    let start = Instant::now();
    let mut response = client.send(request).await?;
    ensure!(
        response.status().is_success(),
        "Ollama returned {}",
        response.status()
    );
    let mut bytes = Vec::new();
    response
        .body_mut()
        .take(128 * 1024)
        .read_to_end(&mut bytes)
        .await?;
    let reply: Reply = serde_json::from_slice(&bytes)?;
    ensure!(
        reply.done_reason == "stop",
        "Incomplete evaluation response"
    );
    Ok((
        reply.message.content,
        reply.eval_count + reply.prompt_eval_count,
        start.elapsed().as_millis(),
    ))
}

#[test]
#[ignore = "needs the local Ollama model qwen3:4b-instruct and LUMA_EVAL_OLLAMA_PORT"]
fn compare_local_prompt_enhancer() -> Result<()> {
    let port = std::env::var("LUMA_EVAL_OLLAMA_PORT")?.parse::<u16>()?;
    ensure!(port >= 1024);
    // The only permitted downstream operation is to return JSON. Exact comparison
    // with the entire expected fixture catches unrelated changes as well.
    let initial = json!({
        "admin":{"pagination":{"resetOnFilter":false,"pageSize":25}},
        "storefront":{"pagination":{"resetOnFilter":false,"pageSize":12}},
        "editor":{"recentFiles":12,"autoSave":false}
    });
    let contract = format!(
        "Edit this synthetic project configuration and return only the entire JSON object, preserving unrelated values. No prose or fences. The active file identifies the relevant section. Initial document: {initial}"
    );
    let mut target = LanguageModel::new(
        language_model::LanguageModelId("qwen3:4b-instruct".into()),
        language_model::LanguageModelName("Qwen".into()),
        language_model::LanguageModelProviderId("ollama".into()),
        language_model::LanguageModelProviderName("Ollama".into()),
        "local",
        8192,
    );
    target.supports_tools = true;
    let mut accepted = 0;
    let mut changed = 0;
    for (name, draft, file, pointer, value) in [
        (
            "explicit",
            "Set editor.recentFiles to 8. Keep all other values unchanged.",
            "editor.json:1",
            "/editor/recentFiles",
            json!(8),
        ),
        (
            "ambiguous",
            "Fix pagination here so changing a filter takes me back to the first page.",
            "admin/pagination.json:2",
            "/admin/pagination/resetOnFilter",
            json!(true),
        ),
        (
            "chinese",
            "把这里的每页条数改成 20，其他配置保持不变。",
            "storefront/pagination.json:2",
            "/storefront/pagination/pageSize",
            json!(20),
        ),
    ] {
        let mut expected = initial.clone();
        *expected.pointer_mut(pointer).context("fixture path")? = value;
        let enhancement =
            Enhancement::prepare(draft, &[format!("Active file: {file}")], Some(&target))
                .map_err(|_| anyhow::anyhow!("invalid fixture"))?;
        let request = enhancement.request();
        let [system, user] = request.messages.as_slice() else {
            anyhow::bail!("expected two messages")
        };
        let (reply, cost, elapsed) = reqwest_client::runtime().block_on(infer(
            port,
            &system.string_contents(),
            &user.string_contents(),
        ))?;
        let result = enhancement.parse(&reply);
        let valid = result.is_ok();
        let revised = result.unwrap_or(None);
        if valid {
            accepted += 1;
        }
        if revised.is_some() {
            changed += 1;
        }
        println!(
            "enhance {name} accepted={valid} changed={} tokens={cost} ms={elapsed}",
            revised.is_some()
        );
        let generic = format!(
            "You are an experienced software engineer. Analyze the requirements thoroughly, follow best practices, implement the task and verify the result. Task: {draft}"
        );
        let grounded = format!("{draft}\nActive file: {file}");
        for (variant, prompt) in [
            ("raw", draft),
            ("generic", &generic),
            ("grounded", &grounded),
            ("adaptive", revised.as_deref().unwrap_or(draft)),
        ] {
            let (text, tokens, ms) =
                reqwest_client::runtime().block_on(infer(port, &contract, prompt))?;
            let correct =
                serde_json::from_str::<Value>(&text).is_ok_and(|actual| actual == expected);
            println!("{name} {variant} exact={correct} tokens={tokens} ms={ms}");
        }
    }
    ensure!(accepted > 0 && changed > 0, "No usable rewrites");
    Ok(())
}
