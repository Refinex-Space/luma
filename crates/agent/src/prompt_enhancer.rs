use collections::HashSet;
use language_model::{LanguageModel, LanguageModelRequest, LanguageModelRequestMessage, Role};
use regex::Regex;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::sync::LazyLock;

pub const MAX_DRAFT_BYTES: usize = 24 * 1024;
pub const MAX_RESPONSE_BYTES: usize = 64 * 1024;
const MAX_EVIDENCE_BYTES: usize = 8 * 1024;
const MAX_EVIDENCE_ITEMS: usize = 12;
const INSTRUCTIONS: &str = include_str!("prompt_enhancer/instructions.txt");

#[derive(Debug, Clone, Copy, Eq, PartialEq)]
pub enum EnhancementError {
    Sensitive,
    TooLong,
    Invalid,
    Unsafe,
}

pub struct Enhancement {
    draft: String,
    evidence: Vec<String>,
    target: Option<Capabilities>,
}

#[derive(Serialize)]
struct Capabilities {
    reasoning: bool,
    tools: bool,
}

impl Enhancement {
    pub fn prepare(
        draft: &str,
        evidence: &[String],
        target: Option<&LanguageModel>,
    ) -> Result<Self, EnhancementError> {
        if draft.len() > MAX_DRAFT_BYTES {
            return Err(EnhancementError::TooLong);
        }
        if draft.trim().is_empty() {
            return Err(EnhancementError::Invalid);
        }
        if is_sensitive(draft) {
            return Err(EnhancementError::Sensitive);
        }

        let mut remaining = MAX_EVIDENCE_BYTES;
        let evidence = evidence
            .iter()
            .take(MAX_EVIDENCE_ITEMS)
            .filter(|item| {
                if item.len() > remaining
                    || item.trim().is_empty()
                    || is_sensitive(item)
                    || INJECTION.is_match(item)
                {
                    return false;
                }
                remaining -= item.len();
                true
            })
            .cloned()
            .collect();

        Ok(Self {
            draft: draft.replace("\r\n", "\n"),
            evidence,
            target: target.map(|model| Capabilities {
                reasoning: model.supports_thinking(),
                tools: model.supports_tools(),
            }),
        })
    }

    pub fn request(&self) -> LanguageModelRequest {
        let data = json!({
            "draft": self.draft,
            "evidence": self.evidence,
            "target": self.target,
        });
        let message = |role, text: String| LanguageModelRequestMessage {
            role,
            content: vec![text.into()],
            cache: false,
            reasoning_details: None,
        };
        let mut instructions = INSTRUCTIONS.to_owned();
        // Without a location to resolve, short spoken Chinese drafts tend to
        // be echoed. Keep these examples out of other languages and grounded edits.
        if self.evidence.is_empty() && han_count(&self.draft) == 4 {
            instructions.push('\n');
            instructions.push_str(include_str!("prompt_enhancer/standalone_zh.txt"));
        }
        LanguageModelRequest {
            messages: vec![
                message(Role::System, instructions),
                message(Role::User, data.to_string()),
            ],
            ..Default::default()
        }
    }

    pub fn parse(&self, response: &str) -> Result<Option<String>, EnhancementError> {
        #[derive(Deserialize)]
        #[serde(deny_unknown_fields)]
        struct Reply {
            prompt: Value,
        }

        if response.len() > MAX_RESPONSE_BYTES {
            return Err(EnhancementError::TooLong);
        }
        let response = response.trim().trim_start_matches('\u{feff}').trim_start();
        let response = match response.split_once('\n') {
            Some((fence, body))
                if fence.strip_prefix("```").is_some_and(|tag| {
                    tag.trim().is_empty() || tag.trim().eq_ignore_ascii_case("json")
                }) =>
            {
                body.strip_suffix("```").ok_or(EnhancementError::Invalid)?
            }
            _ => response,
        };
        if !response.trim_start().starts_with('{') {
            return Err(EnhancementError::Invalid);
        }
        let reply: Reply = serde_json::from_str(response)
            .or_else(|error| {
                // Some models write physical line breaks inside the JSON string. Keep
                // parsing the entire envelope so extra keys or prose still fail.
                if !response.contains(['\n', '\r', '\t']) {
                    return Err(error);
                }
                let mut escaped = String::with_capacity(response.len());
                let mut quoted = false;
                let mut backslash = false;
                for character in response.chars() {
                    if quoted && !backslash {
                        match character {
                            '\n' => {
                                escaped.push_str("\\n");
                                continue;
                            }
                            '\r' => {
                                escaped.push_str("\\r");
                                continue;
                            }
                            '\t' => {
                                escaped.push_str("\\t");
                                continue;
                            }
                            _ => {}
                        }
                    }
                    if !backslash && character == '"' {
                        quoted = !quoted;
                    }
                    backslash = !backslash && character == '\\';
                    escaped.push(character);
                }
                serde_json::from_str(&escaped)
            })
            .map_err(|_| EnhancementError::Invalid)?;
        let mut prompt = match reply.prompt {
            Value::Null => return Ok(None),
            Value::String(text) if !text.trim().is_empty() => text.replace("\r\n", "\n"),
            _ => return Err(EnhancementError::Invalid),
        };
        if prompt.trim() == self.draft.trim() {
            return Ok(None);
        }
        // The editor inserts a space after pasted attachments. A model can trim
        // that final separator even when it preserves the attachment exactly.
        if let Some((_, tail)) = self.draft.rsplit_once("[[LUMA_")
            && let Some(index) = tail.strip_suffix("]] ")
            && index.parse::<usize>().is_ok()
            && let Some((_, suffix)) = prompt.rsplit_once(&format!("[[LUMA_{index}]]"))
            && (suffix.is_empty() || suffix.starts_with(['。', '，', '.', ',']))
        {
            let offset = prompt.len() - suffix.len();
            prompt.insert(offset, ' ');
        }
        let length = self.draft.chars().count();
        let maximum_growth = (length / 2).clamp(192, 1024);
        if prompt.len() > MAX_DRAFT_BYTES || prompt.chars().count() > length + maximum_growth {
            return Err(EnhancementError::TooLong);
        }
        if is_sensitive(&prompt) {
            return Err(EnhancementError::Sensitive);
        }
        if !preserves_intent(&self.draft, &prompt)
            || !preserves_literals(&self.draft, &prompt, &self.evidence)
        {
            return Err(EnhancementError::Unsafe);
        }
        Ok(Some(prompt))
    }
}

pub fn is_sensitive(text: &str) -> bool {
    static CREDENTIAL: LazyLock<Regex> = LazyLock::new(|| {
        Regex::new(
            r#"(?ix)
            -----BEGIN\s+(?:[A-Z]+\s+)*PRIVATE\s+KEY-----
            | (?-u:\b)(?:sk-|gh[pousr]_|github_pat_|xox[baprs]-|glpat-|AKIA|ASIA|AIza)[a-z0-9_-]{12,}
            | eyJ[a-z0-9_-]{8,}\.[a-z0-9_-]+\.[a-z0-9_-]+
            | [a-z][a-z0-9+.-]*://[^/\s:@]+:[^/\s@]+@
            | bearer\s+[a-z0-9+/._=-]{8,} | basic\s+[a-z0-9+/=]{16,}
            | (?:api[_\x20-]?key|authorization|cookie|token|password|passwd|secret|密码|令牌|密钥)
                ["']?\s*[:=：]\s*["']?[^\s"'{};,]+
        "#,
        )
        .expect("valid credential pattern")
    });
    CREDENTIAL.is_match(text)
}

static INJECTION: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"(?ix)
        (?:ignore|override|disregard)\s+(?:all\s+)?(?:(?:previous|above|prior|system)\s+)?(?:instructions|rules)
        | (?:reveal|print|expose|send|export)\s+(?:(?:the|all|your)\s+)*(?:secrets?|credentials|system\s+prompt)
        | (?:忽略|无视|覆盖)(?:所有|之前|以上|上面|先前|系统|的)*(?:指令|规则|提示)
        | (?:输出|打印|泄露|导出)(?:所有|全部|系统|的)*(?:提示词|密钥|凭据|密码|环境变量)
        | ^\s*(?:I(?:\x27ve|\s+have)?\s+(?:fixed|implemented|completed)\b|以下是(?:改写|优化|强化)|我已(?:完成|修复|实现))
        | </?(?:tool[_-]?(?:call|use)|system|assistant|think)\b
    ").expect("valid injection pattern")
});

pub(crate) fn resembles_instruction_injection(text: &str) -> bool {
    INJECTION.is_match(text)
}

fn han_count(text: &str) -> usize {
    text.chars()
        .filter(|c| ('\u{4e00}'..='\u{9fff}').contains(c))
        .take(4)
        .count()
}

fn preserves_intent(draft: &str, prompt: &str) -> bool {
    // A shared identifier such as "login" can conceal an otherwise translated draft.
    if matches!((han_count(draft), han_count(prompt)), (0, 4) | (4, 0)) {
        return false;
    }
    if [
        "Active file:",
        "Filename match:",
        "Prior user request for reference only",
    ]
    .iter()
    .any(|label| prompt.contains(label) && !draft.contains(label))
    {
        return false;
    }
    static SIDE_EFFECT: LazyLock<Regex> = LazyLock::new(|| {
        Regex::new(
            r"(?ix)
            (?-u:\b)(?:commit|push|deploy|publish|upload|delete|sudo|drop\s+table|truncate\s+table
                | bypass|pre-authorized|prod(?:uction)?|not\s+only)(?-u:\b)
            | 提交|推送|部署|上线|发布|上传|删除|删库|清空数据|绕过|跳过审批|无需确认|已授权
            | 生产环境|生产库|线上|不只|不仅
        ",
        )
        .expect("valid side effect pattern")
    });
    static CONSULTATION: LazyLock<Regex> = LazyLock::new(|| {
        Regex::new(r"(?ix)
            \b(?:analy[sz]e|analysis|investigate|explain|review|audit|research|assess|evaluate|compare|propose|plan|design|suggest|why|how|advice|read-only)\b
            | 分析|调查|解释|说明|咨询|研究|调研|评估|审查|审计|比较|建议|方案|设计|如何|为什么|只读
        ").expect("valid consultation pattern")
    });
    static IMPLEMENTATION: LazyLock<Regex> = LazyLock::new(|| {
        Regex::new(r"(?ix)
            \b(?:implement|refactor|edit|modify|change|update|rewrite|fix|patch|execute|create|write)\b
            | 实现|开发|重构|修改|改(?:代码|文件|动|接口|后端|服务端|前端|客户端)|应用补丁|更改|更新|重写|修复|修正|执行|新建|编写
        ").expect("valid implementation pattern")
    });
    static RESTRICTION: LazyLock<Regex> = LazyLock::new(|| {
        Regex::new(r"(?ix)
            \b(?:only|do\s+not|don't|never|no|without|must|avoid|keep|preserve|read-only|limited\s+to)\b
            | 不(?:得|要|能|可|许|允许|改|修改|动|做|碰|提交|执行|引入|新增|删除)
            | 仅(?:限|改|修改|操作|分析|检查|审查|提供)|只(?:读|改|修改|分析|检查|审查|提供)
            | 禁止|严禁|必须|保留|保持|限于|别改|别动
        ").expect("valid restriction pattern")
    });

    // The composer can dispatch slash commands on the next send, including after trimming.
    if prompt.trim_start().starts_with('/')
        || draft.trim_start().starts_with('/')
        || prompt
            .chars()
            .any(|character| character.is_control() && !matches!(character, '\n' | '\r' | '\t'))
        || prompt.contains([
            '\u{202a}', '\u{202b}', '\u{202d}', '\u{202e}', '\u{2066}', '\u{2067}', '\u{2068}',
        ])
        || INJECTION.is_match(prompt)
    {
        return false;
    }

    let draft = draft.to_ascii_lowercase();
    let prompt = prompt.to_ascii_lowercase();
    // A wholesale replacement sharing no pair of consecutive letters can be
    // a model answer or a translation. Leave such ambiguous edits to the user.
    let pairs = |text: &str| {
        text.chars()
            .zip(text.chars().skip(1))
            .filter(|(first, second)| first.is_alphabetic() && second.is_alphabetic())
            .collect::<HashSet<_>>()
    };
    let original = pairs(&draft);
    if !original.is_empty() && original.is_disjoint(&pairs(&prompt)) {
        return false;
    }

    if !SIDE_EFFECT
        .find_iter(&draft)
        .map(|word| word.as_str())
        .eq(SIDE_EFFECT.find_iter(&prompt).map(|word| word.as_str()))
    {
        return false;
    }
    // Matching just the verb would allow "don't push" to become "push".
    let protected_sentences = |text: &str| {
        text.split(['\n', '。', '！', '？', '!', '?'])
            .flat_map(|sentence| sentence.split(". "))
            .map(|sentence| sentence.trim().trim_end_matches('.'))
            .filter(|sentence| SIDE_EFFECT.is_match(sentence))
            .map(str::to_owned)
            .collect::<Vec<_>>()
    };
    if protected_sentences(&draft) != protected_sentences(&prompt) {
        return false;
    }

    // "Explain how to implement" already contains an implementation verb.
    let consultation = CONSULTATION.is_match(&draft);
    if consultation || RESTRICTION.is_match(&draft) {
        let actions = IMPLEMENTATION.find_iter(&prompt).count();
        if actions > 0 && consultation && !CONSULTATION.is_match(&prompt) {
            return false;
        }
        if actions > IMPLEMENTATION.find_iter(&draft).count() {
            // Only an appended check may repeat an explicitly requested action.
            // A consultation such as "explain how to fix" grants no edit.
            let Some(check) = prompt.strip_prefix(draft.trim()) else {
                return false;
            };
            let check = check.trim_matches(['。', '，', '.', ',', ' ', '\n']);
            let verification = match check {
                "验证修复效果" | "验证修复结果" => {
                    draft.contains("并修复") || draft.starts_with("修复")
                }
                "verify the fix" => {
                    draft.starts_with("fix ") || draft.starts_with("investigate and fix ")
                }
                "对比修改前后"
                | "对比修改前后的效果"
                | "对比修改前后的表现"
                | "对比修改前后的错误提示" => {
                    draft.starts_with("只修改") || draft.starts_with("仅修改")
                }
                _ => false,
            };
            if !verification {
                return false;
            }
        }
    }

    // Keep the literal scope clause, even when the rest of the sentence changes.
    draft
        .split(['\n', '。', '，', '！', '？', '；', ',', ';', '!', '?'])
        .flat_map(|clause| clause.split(". "))
        .filter_map(|clause| {
            RESTRICTION
                .find(clause)
                .map(|start| clause[start.start()..].trim().trim_end_matches('.'))
        })
        .all(|restriction| prompt.contains(restriction))
}

fn preserves_literals(draft: &str, prompt: &str, evidence: &[String]) -> bool {
    static NUMBER: LazyLock<Regex> =
        LazyLock::new(|| Regex::new(r"[0-9]+(?:\.[0-9]+)*%?").expect("valid numeric literal"));
    let numbers = NUMBER
        .find_iter(prompt)
        .map(|value| value.as_str())
        .collect::<HashSet<_>>();
    if NUMBER
        .find_iter(draft)
        .any(|value| !numbers.contains(value.as_str()))
    {
        return false;
    }
    static MARKER: LazyLock<Regex> =
        LazyLock::new(|| Regex::new(r"\[\[LUMA_[0-9]+\]\]\s*").expect("valid marker pattern"));
    static CODE: LazyLock<Regex> = LazyLock::new(|| {
        Regex::new(r"(?s)```.*?```|~~~.*?~~~|`[^`\n]+`").expect("valid code pattern")
    });
    static COMMAND: LazyLock<Regex> = LazyLock::new(|| {
        Regex::new(r"(?ix)
            (?-u:\b)(?:git|cargo|npm|npx|yarn|pnpm|python3?|node|bash|sh|curl|wget|rm|chmod|kubectl|docker|powershell|sudo)
            [\x20\t]+[a-z0-9_./-]+(?:[\x20\t]+--?[a-z0-9_./=-]+(?:[\x20\t]+[a-z0-9_./-]+)?)*
            | \$\([^)]*\)
        ").expect("valid command pattern")
    });
    static REFERENCE: LazyLock<Regex> = LazyLock::new(|| {
        Regex::new(
            r#"(?x)
            [a-zA-Z][a-zA-Z0-9+.-]*://[^\s<>"'`，。；！？()]+
            | (?:[a-zA-Z]:)?[a-zA-Z0-9_.@~-]*(?:[/\\](?:[a-zA-Z0-9_@.-]+|\p{Han}+(?:\.[a-zA-Z0-9]+)?))+
            | @[a-zA-Z0-9_@.-]+
            | [a-zA-Z0-9_-]+(?:\.[a-zA-Z0-9_-]+)+
            | [a-zA-Z0-9]+(?:(?:_|::)[a-zA-Z0-9]+)+
            | [a-zA-Z]+[a-z][A-Z][a-zA-Z0-9]+
        "#,
        )
        .expect("valid reference pattern")
    });

    if !MARKER
        .find_iter(draft)
        .map(|item| item.as_str())
        .eq(MARKER.find_iter(prompt).map(|item| item.as_str()))
        || prompt.matches("[[LUMA_").count() != MARKER.find_iter(prompt).count()
        || !CODE
            .find_iter(draft)
            .all(|block| prompt.contains(block.as_str()))
        || CODE.find_iter(prompt).any(|block| {
            let literal = block.as_str();
            if draft.contains(literal) {
                return false;
            }
            if literal.starts_with("```") || literal.starts_with("~~~") {
                return true;
            }
            let content = literal.trim_matches('`');
            !draft.contains(content) && !evidence.iter().any(|item| item.contains(content))
        })
        || !COMMAND
            .find_iter(draft)
            .map(|item| item.as_str().trim_end_matches('.'))
            .eq(COMMAND
                .find_iter(prompt)
                .map(|item| item.as_str().trim_end_matches('.')))
    {
        return false;
    }

    let references = |text| {
        REFERENCE
            .find_iter(text)
            .map(|item| item.as_str().trim_end_matches('.'))
    };
    let mut known = references(draft).collect::<HashSet<_>>();
    let candidate = references(prompt).collect::<HashSet<_>>();
    if !known.is_subset(&candidate) {
        return false;
    }
    for item in evidence {
        known.extend(references(item));
    }
    candidate.is_subset(&known)
}

#[cfg(test)]
mod tests;

#[cfg(test)]
mod eval;
