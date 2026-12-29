use crate::{java_project::parse_java_uri, java_runtime::JDTLS};
use anyhow::{Context as _, Result, bail, ensure};
use i18n::t;
use lsp::{CodeActionParams, CodeActionProviderCapability, LanguageServer, LanguageServerId};
use serde_json::{Value, json};
use std::{collections::BTreeSet, sync::Arc, time::Duration};

// Keep WorkspaceEdit on the wire until Plan checks the unnormalized URIs,
// annotations, resource operations and document versions as a single unit.
macro_rules! query {
    ($name:ident, $method:expr) => {
        enum $name {}
        impl lsp::request::Request for $name {
            type Params = Value;
            type Result = Value;
            const METHOD: &'static str = $method;
        }
    };
}

query!(CodeActions, lsp::request::CodeActionRequest::METHOD);
query!(
    ResolveAction,
    lsp::request::CodeActionResolveRequest::METHOD
);
query!(SignatureInfo, "java/getChangeSignatureInfo");
query!(RefactorEdit, "java/getRefactorEdit");
query!(CheckConstructors, "java/checkConstructorsStatus");
query!(GenerateConstructors, "java/generateConstructors");
query!(ListMethods, "java/listOverridableMethods");
query!(AddMethods, "java/addOverridableMethods");
query!(ListAccessors, "java/resolveUnimplementedAccessors");
query!(GenerateAccessors, "java/generateAccessors");
query!(CheckEquality, "java/checkHashCodeEqualsStatus");
query!(GenerateEquality, "java/generateHashCodeEquals");
query!(CheckToString, "java/checkToStringStatus");
query!(GenerateToString, "java/generateToString");
query!(CheckDelegates, "java/checkDelegateMethodsStatus");
query!(GenerateDelegates, "java/generateDelegateMethods");
query!(CheckInterface, "java/checkExtractInterfaceStatus");
query!(MoveDestinations, "java/getMoveDestinations");
query!(Move, "java/move");

const MAX_CHOICES: usize = 4096;
const MAX_FIELD: usize = 8192;

fn incomplete() -> &'static str {
    t("JDT LS returned an incomplete refactoring")
}

fn unsupported() -> &'static str {
    t("Unsupported Java refactoring command")
}

fn invalid() -> &'static str {
    t("Check the Java refactoring inputs")
}

struct Origin {
    server_id: LanguageServerId,
    params: CodeActionParams,
}

impl Origin {
    fn check(&self, server: &LanguageServer, params: &CodeActionParams) -> Result<()> {
        ensure!(
            self.server_id == server.server_id() && &self.params == params,
            t("The Java file or its diagnostics changed. Refresh the preview")
        );
        Ok(())
    }
}

#[derive(Clone)]
pub struct Candidate {
    pub title: String,
    pub kind: String,
    raw: Value,
    origin: Arc<Origin>,
}

impl Candidate {
    pub(super) fn enabled(&self) -> bool {
        self.raw["disabled"].is_null()
    }
}

#[derive(Clone)]
pub struct Field {
    pub label: String,
    pub value: String,
}

#[derive(Clone)]
pub struct Form {
    pub fields: Vec<Field>,
    pub choices: Vec<String>,
    pub multiple: bool,
    origin: Arc<Origin>,
    operation: Operation,
    items: Vec<Value>,
}

#[derive(Clone)]
enum Operation {
    Signature(Value),
    Constructors { count: usize },
    Methods,
    Accessors,
    Equality { regenerate: bool },
    ToString { regenerate: bool },
    Delegates,
    Interface { destination: Value },
    MoveFile,
    MoveMethod,
    MoveStaticMember,
}

pub enum Resolution {
    Edit(Value),
    Form(Form),
}

pub fn handles(kind: &str, title: &str) -> bool {
    match kind.split('.').next() {
        Some("source" | "refactor") => true,
        // Other JDT quick fixes include settings updates which can run inside
        // codeAction/resolve, before the client sees an edit to preview.
        Some("quickfix" | "quickassist") => {
            title == "Add unimplemented methods"
                || [
                    "Implement method in '",
                    "Change method return type to '",
                    "Change return type of '",
                    "Change return type to '",
                    "Change type of '",
                    "Change type to '",
                ]
                .iter()
                .any(|prefix| title.starts_with(prefix))
                || (kind == "quickassist"
                    && (title.starts_with("Generate Getter")
                        || title.starts_with("Generate Setter")))
        }
        _ => false,
    }
}

fn text(value: &Value) -> Result<&str> {
    value
        .as_str()
        .filter(|value| {
            !value.trim().is_empty()
                && value.len() <= MAX_FIELD
                && !value.chars().any(char::is_control)
        })
        .context(incomplete())
}

fn array(value: &Value) -> Result<&[Value]> {
    value
        .as_array()
        .filter(|items| items.len() <= MAX_CHOICES)
        .map(Vec::as_slice)
        .context(incomplete())
}

async fn request<R: lsp::request::Request<Params = Value, Result = Value>>(
    server: &LanguageServer,
    params: Value,
    timeout: Duration,
) -> Result<Value> {
    let result = server
        .request::<R>(params, timeout)
        .await
        .into_response()
        .context(t("Could not resolve the Java code action"))?;
    ensure!(
        result["errorMessage"].is_null() && result["confirmationToken"].is_null(),
        incomplete()
    );
    Ok(result)
}

pub(super) async fn list(
    server: &LanguageServer,
    params: &CodeActionParams,
    timeout: Duration,
) -> Result<Vec<Candidate>> {
    let uri = &params.text_document.uri;
    ensure!(
        server.name() == JDTLS
            && matches!(
                server.capabilities().code_action_provider,
                Some(
                    CodeActionProviderCapability::Simple(true)
                        | CodeActionProviderCapability::Options(_)
                )
            )
            && uri.scheme() == "file"
            && parse_java_uri(uri.as_str()).as_ref() == Some(uri)
            && params.range.start <= params.range.end,
        t("JDT LS is not ready for this Java file")
    );
    let response = request::<CodeActions>(server, json!(params), timeout)
        .await
        .context(t("Could not load Java code actions from JDT LS"))?;
    if response.is_null() {
        return Ok(Vec::new());
    }
    let origin = Arc::new(Origin {
        server_id: server.server_id(),
        params: params.clone(),
    });
    let mut candidates = Vec::new();
    for action in array(&response)? {
        let title = text(&action["title"])?;
        let kind = action["kind"].as_str().unwrap_or_default();
        if handles(kind, title)
            || (kind.is_empty() && action["command"] == "java.apply.workspaceEdit")
        {
            candidates.push(Candidate {
                title: title.into(),
                kind: kind.into(),
                raw: action.clone(),
                origin: origin.clone(),
            });
        }
    }
    Ok(candidates)
}

fn check_action(action: &Value, candidate: &Candidate) -> Result<()> {
    if !action["disabled"].is_null() {
        let reason = text(&action["disabled"]["reason"]).unwrap_or_else(|_| unsupported());
        bail!("{reason}");
    }
    ensure!(
        action["title"] == candidate.title
            && action["kind"].as_str().unwrap_or_default() == candidate.kind,
        incomplete()
    );
    Ok(())
}

fn workspace_edit(edit: Value) -> Result<Value> {
    ensure!(
        edit["changes"]
            .as_object()
            .is_some_and(|changes| !changes.is_empty())
            || edit["documentChanges"]
                .as_array()
                .is_some_and(|changes| !changes.is_empty()),
        incomplete()
    );
    Ok(edit)
}

fn refactor_edit(mut response: Value) -> Result<Value> {
    let envelope = response.as_object_mut().context(incomplete())?;
    ensure!(
        envelope.iter().all(|(field, value)| match field.as_str() {
            "edit" => true,
            "command" | "errorMessage" | "confirmationToken" => value.is_null(),
            _ => false,
        }),
        incomplete()
    );
    workspace_edit(envelope.remove("edit").context(incomplete())?)
}

pub(super) async fn resolve(
    server: &LanguageServer,
    params: &CodeActionParams,
    candidate: &Candidate,
    timeout: Duration,
) -> Result<Resolution> {
    candidate.origin.check(server, params)?;
    let mut action = candidate.raw.clone();
    check_action(&action, candidate)?;
    if action["edit"].is_null() && action["command"].is_null() {
        ensure!(
            !action["data"].is_null()
                && matches!(server.capabilities().code_action_provider,
                    Some(CodeActionProviderCapability::Options(options)) if options.resolve_provider == Some(true)),
            incomplete()
        );
        action = request::<ResolveAction>(server, action, timeout).await?;
        check_action(&action, candidate)?;
    }
    if !action["edit"].is_null() {
        ensure!(action["command"].is_null(), unsupported());
        return workspace_edit(action["edit"].take()).map(Resolution::Edit);
    }
    ensure!(!action["command"].is_null(), incomplete());
    let command = if action["command"].is_string() {
        &action
    } else {
        &action["command"]
    };
    let args = array(&command["arguments"])?;
    if command["command"] == "java.apply.workspaceEdit" {
        let [edit] = args else { bail!(unsupported()) };
        return workspace_edit(edit.clone()).map(Resolution::Edit);
    }
    let form = prepare_form(server, candidate, command, args, timeout).await?;
    Ok(Resolution::Form(form))
}

fn same_file(raw: &Value, file: &lsp::Uri) -> bool {
    raw.as_str().and_then(parse_java_uri).as_ref() == Some(file)
}

fn package_file(package: &Value, file_name: &str) -> Result<lsp::Uri> {
    let uri = text(&package["uri"])?;
    let package = uri.strip_suffix('/').unwrap_or(uri);
    let raw = format!("{package}/{file_name}");
    let target = parse_java_uri(&raw).context(incomplete())?;
    let path = target.to_file_path().ok().context(incomplete())?;
    ensure!(
        raw.len() <= 16 * 1024
            && target.scheme() == "file"
            && lsp::Uri::from_file_path(path).ok().as_ref() == Some(&target),
        incomplete()
    );
    Ok(target)
}

fn file_name(uri: &lsp::Uri) -> Result<&str> {
    uri.path_segments()
        .and_then(|mut parts| parts.next_back())
        .context(incomplete())
}

fn method_display(method: &Value) -> Result<String> {
    let name = text(&method["name"])?;
    let types = array(&method["parameters"])?
        .iter()
        .map(text)
        .collect::<Result<Vec<_>>>()?;
    Ok(format!("{name}({})", types.join(", ")))
}

fn move_params(params: &CodeActionParams, file: bool) -> Value {
    if file {
        json!({
            "moveKind": "moveResource", "sourceUris": [params.text_document.uri],
            "params": params, "updateReferences": true
        })
    } else {
        json!({"moveKind": "moveInstanceMethod", "params": params, "updateReferences": true})
    }
}

fn selectable_member(member: &Value, field: bool) -> Result<String> {
    text(&member["bindingKey"])?;
    ensure!(member["isField"].as_bool() == Some(field), incomplete());
    let name = if field {
        text(&member["name"])?.to_owned()
    } else {
        method_display(member)?
    };
    Ok(format!("{} {name}", text(&member["type"])?))
}

fn delegate_form(origin: Arc<Origin>, info: &Value) -> Result<Form> {
    let mut form = Form::new(origin, Operation::Delegates);
    for group in array(&info["delegateFields"])? {
        let field = &group["field"];
        let label = selectable_member(field, true)?;
        for method in array(&group["delegateMethods"])? {
            ensure!(form.items.len() < MAX_CHOICES, incomplete());
            text(&method["bindingKey"])?;
            form.add(
                format!("{label} · {}", method_display(method)?),
                &json!({"field":field, "delegateMethod":method}),
            );
        }
    }
    Ok(form)
}

async fn prepare_form(
    server: &LanguageServer,
    candidate: &Candidate,
    command: &Value,
    args: &[Value],
    timeout: Duration,
) -> Result<Form> {
    let params = &candidate.origin.params;
    let source = &params.text_document.uri;
    let (operation, context, extra) = match (text(&command["command"])?, args) {
        ("java.action.applyRefactoringCommand", [operation, context, extra @ ..])
            if candidate.kind.starts_with("refactor.") =>
        {
            (text(operation)?, context, extra)
        }
        ("java.action.generateConstructorsPrompt", [context]) => ("constructors", context, &[][..]),
        ("java.action.overrideMethodsPrompt", [context]) => ("overrides", context, &[][..]),
        ("java.action.generateAccessorsPrompt", [context]) => ("accessors", context, &[][..]),
        ("java.action.hashCodeEqualsPrompt", [context]) => ("equality", context, &[][..]),
        ("java.action.generateToStringPrompt", [context]) => ("toString", context, &[][..]),
        ("java.action.generateDelegateMethodsPrompt", [context]) => ("delegates", context, &[][..]),
        _ => bail!(unsupported()),
    };
    // Rebuild requests using the original context. No URI, selection or
    // diagnostics from a server-supplied command can replace the user's.
    ensure!(
        same_file(&context["textDocument"]["uri"], source)
            && context["range"] == json!(params.range),
        incomplete()
    );
    let origin = candidate.origin.clone();
    let form = match (operation, candidate.kind.as_str(), extra) {
        ("changeSignature", "refactor.change.signature", []) => {
            let info = request::<SignatureInfo>(server, json!(params), timeout).await?;
            return signature_form(origin, info);
        }
        ("constructors", "source.generate.constructors" | "quickassist", []) => {
            let info = request::<CheckConstructors>(server, json!(params), timeout).await?;
            let constructors = array(&info["constructors"])?;
            ensure!(!constructors.is_empty(), incomplete());
            let mut form = Form::new(
                origin,
                Operation::Constructors {
                    count: constructors.len(),
                },
            );
            for constructor in constructors {
                text(&constructor["bindingKey"])?;
                ensure!(constructor["isField"] != true, incomplete());
                form.add(
                    format!("{} · {}", t("Constructor"), method_display(constructor)?),
                    constructor,
                );
            }
            for field in array(&info["fields"])? {
                text(&field["bindingKey"])?;
                ensure!(field["isField"] == true, incomplete());
                form.add(
                    format!(
                        "{} · {} {}",
                        t("Field"),
                        text(&field["type"])?,
                        text(&field["name"])?
                    ),
                    field,
                );
            }
            form
        }
        ("overrides", "source.overrideMethods" | "quickassist", []) => {
            let info = request::<ListMethods>(server, json!(params), timeout).await?;
            let mut form = Form::new(origin, Operation::Methods);
            for method in array(&info["methods"])? {
                text(&method["bindingKey"])?;
                form.add(
                    format!(
                        "{} · {}",
                        text(&method["declaringClass"])?,
                        method_display(method)?
                    ),
                    method,
                );
            }
            form
        }
        ("accessors", "source.generate.accessors", []) => {
            let mut query = json!(params);
            query["kind"] = match &context["kind"] {
                kind if kind == 0 || kind == "GETTER" => json!("GETTER"),
                kind if kind == 1 || kind == "SETTER" => json!("SETTER"),
                kind if kind == 2 || kind == "BOTH" => json!("BOTH"),
                _ => bail!(unsupported()),
            };
            let info = request::<ListAccessors>(server, query.clone(), timeout).await?;
            let mut form = Form::new(origin, Operation::Accessors);
            for field in array(&info)? {
                let accessors = match (
                    field["generateGetter"].as_bool(),
                    field["generateSetter"].as_bool(),
                ) {
                    (Some(true), Some(true)) if query["kind"] == "BOTH" => "get / set",
                    (Some(true), Some(false)) if query["kind"] != "SETTER" => "get",
                    (Some(false), Some(true)) if query["kind"] != "GETTER" => "set",
                    _ => bail!(incomplete()),
                };
                form.add(
                    format!(
                        "{} {} · {accessors}",
                        text(&field["typeName"])?,
                        text(&field["fieldName"])?
                    ),
                    field,
                );
            }
            form
        }
        ("equality", "source.generate.hashCodeEquals", []) => {
            let info = request::<CheckEquality>(server, json!(params), timeout).await?;
            let existing = array(&info["existingMethods"])?;
            for name in existing {
                text(name)?;
            }
            let mut form = Form::new(
                origin,
                Operation::Equality {
                    regenerate: !existing.is_empty(),
                },
            );
            for field in array(&info["fields"])? {
                form.add(selectable_member(field, true)?, field);
            }
            form
        }
        ("toString", "source.generate.toString", []) => {
            let info = request::<CheckToString>(server, json!(params), timeout).await?;
            let regenerate = info["exists"].as_bool().context(incomplete())?;
            let mut form = Form::new(origin, Operation::ToString { regenerate });
            for member in array(&info["fields"])? {
                let field = member["isField"].as_bool().context(incomplete())?;
                form.add(selectable_member(member, field)?, member);
            }
            form
        }
        ("delegates", "source.generate.delegateMethods", []) => {
            let info = request::<CheckDelegates>(server, json!(params), timeout).await?;
            delegate_form(origin, &info)?
        }
        ("extractInterface", "refactor.extract.interface", []) => {
            let info = request::<CheckInterface>(server, json!(params), timeout).await?;
            let mut parents = array(&info["destinationResponse"]["destinations"])?
                .iter()
                .filter(|package| package["isParentOfSelectedFile"] == true);
            let destination = parents.next().context(incomplete())?;
            ensure!(
                parents.next().is_none()
                    && &package_file(destination, file_name(source)?)? == source,
                incomplete()
            );
            let mut form = Form::new(
                origin,
                Operation::Interface {
                    destination: destination.clone(),
                },
            );
            form.field(
                t("Interface name"),
                format!("I{}", text(&info["subTypeName"])?),
            );
            for member in array(&info["members"])? {
                let name = if member["parameters"].is_null() {
                    text(&member["name"])?.to_owned()
                } else {
                    method_display(member)?
                };
                text(&member["handleIdentifier"])?;
                form.add(
                    format!("{} {name}", text(&member["typeName"])?),
                    &member["handleIdentifier"],
                );
            }
            form
        }
        ("moveFile" | "moveInstanceMethod", "refactor.move", [info]) => {
            let file = operation == "moveFile";
            if file {
                ensure!(same_file(&info["uri"], source), incomplete());
            }
            let targets =
                request::<MoveDestinations>(server, move_params(params, file), timeout).await?;
            let mut form = Form::new(
                origin,
                if file {
                    Operation::MoveFile
                } else {
                    Operation::MoveMethod
                },
            );
            form.multiple = false;
            for target in array(&targets["destinations"])? {
                if file {
                    if &package_file(target, file_name(source)?)? == source {
                        continue;
                    }
                    form.add(
                        format!(
                            "{} · {}",
                            text(&target["displayName"])?,
                            text(&target["path"])?
                        ),
                        target,
                    );
                } else {
                    text(&target["bindingKey"])?;
                    form.add(
                        format!("{} {}", text(&target["type"])?, text(&target["name"])?),
                        target,
                    );
                }
            }
            form
        }
        ("moveStaticMember", "refactor.move", [info]) if info.is_object() => {
            let mut form = Form::new(origin, Operation::MoveStaticMember);
            form.field(t("Target class (fully qualified)"), String::new());
            return Ok(form);
        }
        _ => bail!(unsupported()),
    };
    ensure!(
        !form.items.is_empty(),
        t("No eligible Java members or destinations")
    );
    ensure!(
        form.items.len() <= MAX_CHOICES
            && form.choices.iter().collect::<BTreeSet<_>>().len() == form.items.len(),
        incomplete()
    );
    Ok(form)
}

impl Form {
    fn new(origin: Arc<Origin>, operation: Operation) -> Self {
        Self {
            fields: Vec::new(),
            choices: Vec::new(),
            items: Vec::new(),
            multiple: true,
            origin,
            operation,
        }
    }

    fn field(&mut self, label: &str, value: String) {
        self.fields.push(Field {
            label: label.to_owned(),
            value,
        });
    }

    fn add(&mut self, label: String, item: &Value) {
        self.choices.push(label);
        self.items.push(item.clone());
    }

    pub fn replaces_existing_methods(&self) -> bool {
        matches!(
            self.operation,
            Operation::Equality { regenerate: true } | Operation::ToString { regenerate: true }
        )
    }

    pub fn initial_selection(&self) -> Vec<usize> {
        self.items
            .iter()
            .enumerate()
            .filter_map(|(index, item)| {
                let selected = match self.operation {
                    Operation::Constructors { count } => {
                        (index == 0 && count == 1) || item["isSelected"] == true
                    }
                    Operation::Methods => item["unimplemented"] == true,
                    Operation::Equality { .. } | Operation::ToString { .. } => {
                        item["isSelected"] == true
                    }
                    _ => false,
                };
                selected.then_some(index)
            })
            .collect()
    }

    fn selection(&self, mut selected: Vec<usize>) -> Result<Vec<&Value>> {
        selected.sort_unstable();
        ensure!(
            self.items.len() == self.choices.len()
                && selected.is_empty() == self.items.is_empty()
                && (self.multiple || selected.len() <= 1)
                && selected.windows(2).all(|pair| pair.first() != pair.last()),
            invalid()
        );
        selected
            .into_iter()
            .map(|index| self.items.get(index).context(invalid()))
            .collect()
    }
}

fn identifier(name: &str) -> bool {
    let mut chars = name.chars();
    name.len() <= 512
        && chars.next().is_some_and(|first| first.is_alphabetic() || matches!(first, '$' | '_'))
        && chars.all(|ch| ch.is_alphanumeric() || matches!(ch, '$' | '_'))
        && !"abstract assert boolean break byte case catch char class const continue default do double \
             else enum extends final finally float for goto if implements import instanceof int interface \
             long native new package private protected public return short static strictfp super switch \
             synchronized this throw throws transient try void volatile while true false null _"
            .split_ascii_whitespace()
            .any(|keyword| keyword == name)
}

fn visibility(value: &str) -> bool {
    matches!(value, "" | "public" | "protected" | "private")
}

fn signature_form(origin: Arc<Origin>, info: Value) -> Result<Form> {
    let method = text(&info["methodName"])?;
    let modifier = info["modifier"].as_str().context(incomplete())?;
    let handle = text(&info["methodIdentifier"])?;
    let source = origin
        .params
        .text_document
        .uri
        .to_file_path()
        .ok()
        .context(incomplete())?;
    let file = source
        .file_name()
        .and_then(|name| name.to_str())
        .context(incomplete())?;
    ensure!(
        identifier(method)
            && visibility(modifier)
            && handle
                .split_once(&format!("{{{file}["))
                .and_then(|(_, part)| part.split('~').nth(1))
                == Some(method),
        incomplete()
    );
    let mut parameters = Vec::new();
    for (index, param) in array(&info["parameters"])?.iter().enumerate() {
        let name = text(&param["name"])?;
        let ty = text(&param["type"])?;
        ensure!(
            identifier(name)
                && param["originalIndex"] == index
                && param["defaultValue"].is_string(),
            incomplete()
        );
        parameters.push(format!("#{} {ty} {name}", index + 1));
    }
    for exception in array(&info["exceptions"])? {
        text(&exception["type"])?;
        text(&exception["typeHandleIdentifier"])?;
    }
    let parameters = parameters.join(", ");
    ensure!(parameters.len() <= MAX_FIELD, incomplete());
    let fields = vec![
        Field {
            label: t("Name").into(),
            value: method.into(),
        },
        Field {
            label: t("Visibility").into(),
            value: modifier.into(),
        },
        Field {
            label: t("Return type").into(),
            value: text(&info["returnType"])?.into(),
        },
        Field {
            label: t("Parameters in order · #1 Type name, Type newName = value").into(),
            value: parameters,
        },
    ];
    let mut form = Form::new(origin, Operation::Signature(info));
    form.fields = fields;
    Ok(form)
}

// A comma inside a generic type, string or argument list is not a parameter
// separator. Leave Java name binding and type compatibility to JDT.
fn parameter_rows(value: &str) -> Result<Vec<&str>> {
    if value.is_empty() {
        return Ok(Vec::new());
    }
    let mut rows = Vec::new();
    let mut closing = Vec::new();
    let mut quote = None;
    let mut escaped = false;
    let mut start = 0;
    for (offset, ch) in value.char_indices() {
        if let Some(end) = quote {
            if escaped {
                escaped = false;
            } else if ch == '\\' {
                escaped = true;
            } else if ch == end {
                quote = None;
            }
            continue;
        }
        match ch {
            '\'' | '"' => quote = Some(ch),
            '<' => closing.push('>'),
            '[' => closing.push(']'),
            '(' => closing.push(')'),
            '>' | ']' | ')' => ensure!(closing.pop() == Some(ch), invalid()),
            ';' | '{' | '}' | '\\' | '/' => bail!(invalid()),
            ',' if closing.is_empty() => {
                rows.push(value.get(start..offset).context(invalid())?.trim());
                start = offset + 1;
            }
            _ => {}
        }
    }
    ensure!(closing.is_empty() && quote.is_none(), invalid());
    rows.push(value.get(start..).context(invalid())?.trim());
    ensure!(rows.len() <= 255, invalid());
    Ok(rows)
}

fn java_type(value: &str) -> bool {
    !value.is_empty()
        && value
            .chars()
            .all(|ch| ch.is_alphanumeric() || "_$.,<>?[] ".contains(ch))
}

fn parameters(original: &[Value], value: &str) -> Result<Vec<Value>> {
    let mut indices = BTreeSet::new();
    let mut names = BTreeSet::new();
    let rows = parameter_rows(value)?;
    let mut result = Vec::new();
    for (index, row) in rows.iter().enumerate() {
        // User-facing ordinals start at one. JDT uses zero-based indices to
        // preserve argument identity across reordering, renames and removal.
        let (declaration, mut parameter) = if let Some(existing) = row.strip_prefix('#') {
            let (number, declaration) = existing.split_once(' ').context(invalid())?;
            let ordinal = number
                .parse::<usize>()
                .ok()
                .and_then(|n| n.checked_sub(1))
                .context(invalid())?;
            ensure!(indices.insert(ordinal), invalid());
            (
                declaration,
                original.get(ordinal).context(invalid())?.clone(),
            )
        } else {
            let (declaration, default) = row.split_once('=').context(invalid())?;
            let default = default.trim();
            ensure!(!default.is_empty(), invalid());
            (
                declaration,
                json!({"originalIndex": -1, "defaultValue": default}),
            )
        };
        let (ty, name) = declaration.trim().rsplit_once(' ').context(invalid())?;
        let ty = ty.trim();
        ensure!(
            identifier(name)
                && names.insert(name)
                && java_type(ty)
                && ty != "void"
                && (!ty.ends_with("...") || index + 1 == rows.len()),
            invalid()
        );
        parameter["type"] = json!(ty);
        parameter["name"] = json!(name);
        result.push(parameter);
    }
    Ok(result)
}

fn signature_arguments(info: &Value, values: &[&str]) -> Result<Value> {
    let &[name, modifier, return_type, rows] = values else {
        bail!(invalid())
    };
    ensure!(
        identifier(name)
            && visibility(modifier)
            && java_type(return_type)
            && parameter_rows(return_type)?.len() == 1,
        invalid()
    );
    let handle = text(&info["methodIdentifier"])?;
    let original = text(&info["methodName"])?;
    if handle.contains(&format!("[{original}~{original}")) && info["returnType"] == "void" {
        ensure!(name == original && return_type == "void", invalid());
    }
    let parameters = parameters(array(&info["parameters"])?, rows)?;
    ensure!(
        name != original
            || info["modifier"] != modifier
            || info["returnType"] != return_type
            || info["parameters"].as_array() != Some(&parameters),
        invalid()
    );
    // JDT's last flag only adds a blank confirmation annotation. Luma always
    // previews the complete WorkspaceEdit and asks before committing it.
    Ok(json!([
        handle,
        false,
        name,
        modifier,
        return_type,
        parameters,
        info["exceptions"],
        false
    ]))
}

fn submission(form: &Form, values: &[String], selected: Vec<usize>) -> Result<Value> {
    let params = &form.origin.params;
    ensure!(
        values.len() == form.fields.len()
            && values
                .iter()
                .all(|value| value.len() <= MAX_FIELD && !value.chars().any(char::is_control)),
        invalid()
    );
    let values = values.iter().map(|value| value.trim()).collect::<Vec<_>>();
    let items = form.selection(selected)?;
    match &form.operation {
        Operation::Signature(info) => {
            let arguments = signature_arguments(info, &values)?;
            Ok(
                json!({"command": "changeSignature", "context": params, "commandArguments": arguments}),
            )
        }
        Operation::Interface { destination } => {
            let &[name] = values.as_slice() else {
                bail!(invalid())
            };
            ensure!(identifier(name), invalid());
            Ok(json!({
                "command": "extractInterface", "context": params,
                "commandArguments": [items, name, destination]
            }))
        }
        Operation::Constructors { .. } => {
            let (fields, constructors): (Vec<_>, Vec<_>) =
                items.into_iter().partition(|item| item["isField"] == true);
            ensure!(
                !constructors.is_empty(),
                t("Select at least one constructor")
            );
            Ok(json!({"context": params, "constructors": constructors, "fields": fields}))
        }
        Operation::Methods => Ok(json!({"context": params, "overridableMethods": items})),
        Operation::Accessors => Ok(json!({"context": params, "accessors": items})),
        Operation::Equality { regenerate } => {
            Ok(json!({"context":params,"fields":items,"regenerate":regenerate}))
        }
        Operation::ToString { .. } => Ok(json!({"context":params,"fields":items})),
        Operation::Delegates => {
            // Two different fields can offer the same method. A Java class
            // cannot implement both delegations with the same signature.
            let mut signatures = BTreeSet::new();
            for item in &items {
                ensure!(
                    signatures.insert(method_display(&item["delegateMethod"])?),
                    t("Choose only one delegate for each method signature.")
                );
            }
            Ok(json!({"context":params,"delegateEntries":items}))
        }
        Operation::MoveFile | Operation::MoveMethod => {
            let &[destination] = items.as_slice() else {
                bail!(invalid())
            };
            let mut request = move_params(params, matches!(form.operation, Operation::MoveFile));
            request["destination"] = destination.clone();
            Ok(request)
        }
        Operation::MoveStaticMember => {
            let &[name] = values.as_slice() else {
                bail!(invalid())
            };
            ensure!(name.split('.').all(identifier), invalid());
            Ok(json!({
                "moveKind": "moveStaticMember", "params": params,
                "destination": name, "updateReferences": true
            }))
        }
    }
}

fn check_resource(form: &Form, input: &Value, edit: &Value) -> Result<()> {
    let source = &form.origin.params.text_document.uri;
    let has_text_edit = |uri: &lsp::Uri| {
        edit["changes"].as_object().is_some_and(|changes| {
            changes
                .keys()
                .any(|raw| parse_java_uri(raw).as_ref() == Some(uri))
        }) || edit["documentChanges"].as_array().is_some_and(|changes| {
            changes
                .iter()
                .any(|change| same_file(&change["textDocument"]["uri"], uri))
        })
    };
    // Moving a class to the same package in another module can be a pure
    // rename. Every other prompt must actually change the selected source.
    ensure!(
        matches!(form.operation, Operation::MoveFile) || has_text_edit(source),
        incomplete()
    );
    match &form.operation {
        Operation::MoveFile => {
            let target = package_file(&input["destination"], file_name(source)?)?;
            ensure!(
                array(&edit["documentChanges"])?.iter().any(|change| {
                    change["kind"] == "rename"
                        && same_file(&change["oldUri"], source)
                        && same_file(&change["newUri"], &target)
                }),
                incomplete()
            );
        }
        Operation::Interface { destination } => {
            let name = text(&input["commandArguments"][1])?;
            let target = package_file(destination, &format!("{name}.java"))?;
            let changes = array(&edit["documentChanges"])?;
            ensure!(
                changes.iter().any(|change| {
                    change["kind"] == "create" && same_file(&change["uri"], &target)
                }) && has_text_edit(&target),
                incomplete()
            );
        }
        _ => {}
    }
    Ok(())
}

pub(super) async fn submit(
    server: &LanguageServer,
    params: &CodeActionParams,
    form: &Form,
    values: Vec<String>,
    selected: Vec<usize>,
    timeout: Duration,
) -> Result<Value> {
    form.origin.check(server, params)?;
    let input = submission(form, &values, selected)?;
    let edit = match form.operation {
        Operation::Signature(_) | Operation::Interface { .. } => {
            refactor_edit(request::<RefactorEdit>(server, input.clone(), timeout).await?)?
        }
        Operation::MoveFile | Operation::MoveMethod | Operation::MoveStaticMember => {
            refactor_edit(request::<Move>(server, input.clone(), timeout).await?)?
        }
        Operation::Constructors { .. } => {
            workspace_edit(request::<GenerateConstructors>(server, input.clone(), timeout).await?)?
        }
        Operation::Methods => {
            workspace_edit(request::<AddMethods>(server, input.clone(), timeout).await?)?
        }
        Operation::Accessors => {
            workspace_edit(request::<GenerateAccessors>(server, input.clone(), timeout).await?)?
        }
        Operation::Equality { .. } => {
            workspace_edit(request::<GenerateEquality>(server, input.clone(), timeout).await?)?
        }
        Operation::ToString { .. } => {
            workspace_edit(request::<GenerateToString>(server, input.clone(), timeout).await?)?
        }
        Operation::Delegates => {
            workspace_edit(request::<GenerateDelegates>(server, input.clone(), timeout).await?)?
        }
    };
    check_resource(form, &input, &edit)?;
    Ok(edit)
}

#[cfg(test)]
mod tests {
    use super::*;
    use gpui::TestAppContext;
    use lsp::{FakeLanguageServer, LanguageServerBinary, Uri};

    const TIMEOUT: Duration = Duration::from_secs(10);

    fn origin() -> Arc<Origin> {
        Arc::new(Origin {
            server_id: LanguageServerId(73),
            params: CodeActionParams {
                text_document: lsp::TextDocumentIdentifier {
                    uri: Uri::from_file_path(util::path!("/project/src/Account.java"))
                        .expect("file"),
                },
                range: lsp::Range::default(),
                context: Default::default(),
                work_done_progress_params: Default::default(),
                partial_result_params: Default::default(),
            },
        })
    }

    fn jdt(cx: &mut TestAppContext) -> (LanguageServer, FakeLanguageServer) {
        let (client, server) = FakeLanguageServer::new(
            origin().server_id,
            LanguageServerBinary {
                path: "jdtls".into(),
                arguments: vec![],
                env: None,
            },
            "jdtls".to_owned(),
            Default::default(),
            &mut cx.to_async(),
        );
        client.update_capabilities(|caps| {
            caps.code_action_provider = Some(CodeActionProviderCapability::Options(
                lsp::CodeActionOptions {
                    resolve_provider: Some(true),
                    ..Default::default()
                },
            ));
        });
        (client, server)
    }

    #[gpui::test]
    async fn resolves_opaque_jdt_actions_without_normalizing_edit_uris(cx: &mut TestAppContext) {
        let (client, server) = jdt(cx);
        let params = &origin().params;
        let raw =
            json!({"changes":{"file:///project/src/%2E%2E/Other.java":[{"newText":"untouched"}]}});
        server.set_request_handler::<CodeActions, _, _>({
            let raw = raw.clone();
            move |_, _| {
                let raw = raw.clone();
                async move {
                    Ok(json!([
                        {"kind":"quickfix","title":"Ignore compiler problem(s)","data":{"rid":"2","pid":"0"}},
                        {"kind":"refactor.inline","title":"Inline Method","data":{"rid":"2","pid":"1","opaque":42}},
                        {"kind":"source.organizeImports","title":"Organize imports","edit":raw},
                        {"title":"Apply","command":"java.apply.workspaceEdit","arguments":[raw]},
                        {"kind":"refactor.extract","title":"Mixed","edit":raw,"command":{"command":"other"}},
                        {"kind":"refactor","title":"Unknown","command":{"command":"other","arguments":[raw]}},
                        {"kind":"refactor","title":"Incomplete","data":{"rid":"2","pid":"2"}},
                        {"kind":"refactor","title":"Different","data":{"rid":"2","pid":"3"}},
                        {"kind":"refactor","title":"Disabled","disabled":{"reason":"conflict"},"edit":raw}
                    ]))
                }
            }
        });
        server.set_request_handler::<ResolveAction, _, _>({
            let raw = raw.clone();
            move |mut action, _| {
                match action["data"]["pid"].as_str() {
                    Some("1") => {
                        assert_eq!(action["data"]["opaque"], 42);
                        action["edit"] = raw.clone();
                    }
                    Some("2") => {}
                    Some("3") => {
                        action["edit"] = raw.clone();
                        action["title"] = json!("Replacement");
                    }
                    _ => panic!("unexpected Java resolution"),
                }
                async move { Ok(action) }
            }
        });
        let candidates = list(&client, params, TIMEOUT).await.expect("list");
        assert_eq!(candidates.len(), 8);
        for candidate in candidates {
            let result = resolve(&client, params, &candidate, TIMEOUT).await;
            if matches!(
                candidate.title.as_str(),
                "Inline Method" | "Organize imports" | "Apply"
            ) {
                let Resolution::Edit(edit) = result.expect("edit") else {
                    panic!("unexpected prompt")
                };
                assert_eq!(edit, raw);
            } else {
                assert!(result.is_err(), "{}", candidate.title);
            }
        }
    }

    #[test]
    fn generate_delegates_rejects_duplicate_signatures_and_incomplete_bindings() {
        let entry = |name: &str| {
            json!({
                "field":{"name":name,"type":"String","bindingKey":name,"isField":true},
                "delegateMethods":[{"bindingKey":"String.isEmpty","name":"isEmpty","parameters":[]}]
            })
        };
        let mut info = json!({"delegateFields":[entry("from"),entry("to")]});
        let form = delegate_form(origin(), &info).expect("delegates");
        assert!(submission(&form, &[], vec![0, 1]).is_err());
        let payload = submission(&form, &[], vec![1]).expect("one candidate");
        assert_eq!(payload["delegateEntries"][0]["field"]["name"], "to");
        info["delegateFields"][1]["delegateMethods"][0]["bindingKey"] = Value::Null;
        assert!(delegate_form(origin(), &info).is_err());
        let mut equality = Form::new(origin(), Operation::Equality { regenerate: true });
        equality.add("field".into(), &json!({"isSelected":true}));
        assert!(equality.replaces_existing_methods());
        assert_eq!(
            submission(&equality, &[], equality.initial_selection()).expect("equality")["regenerate"],
            true
        );
    }

    #[gpui::test]
    async fn generate_members_keeps_the_original_context_and_only_selected_bindings(
        cx: &mut TestAppContext,
    ) {
        for (kind, prompt, check, generate) in [
            (
                "source.generate.hashCodeEquals",
                "java.action.hashCodeEqualsPrompt",
                "java/checkHashCodeEqualsStatus",
                "java/generateHashCodeEquals",
            ),
            (
                "source.generate.toString",
                "java.action.generateToStringPrompt",
                "java/checkToStringStatus",
                "java/generateToString",
            ),
            (
                "source.generate.delegateMethods",
                "java.action.generateDelegateMethodsPrompt",
                "java/checkDelegateMethodsStatus",
                "java/generateDelegateMethods",
            ),
        ] {
            let (client, server) = jdt(cx);
            let origin = origin();
            let params = &origin.params;
            let mut candidate = Candidate {
                title: "Generate".into(),
                kind: kind.into(),
                origin: origin.clone(),
                raw: json!({"title":"Generate","kind":kind,"command":{"command":prompt,"arguments":[params]}}),
            };
            let field = json!({"bindingKey":"LAccount;.name)Ljava/lang/String;","name":"name","isField":true,"type":"String","isSelected":true});
            let other = json!({"bindingKey":"LAccount;.value)I","name":"value","isField":true,"type":"int","isSelected":false});
            let method = json!({"bindingKey":"Ljava/lang/String;.isEmpty()Z","name":"isEmpty","parameters":[]});
            let status = match check {
                "java/checkHashCodeEqualsStatus" => {
                    json!({"type":"Account","fields":[field,other],"existingMethods":[]})
                }
                "java/checkToStringStatus" => {
                    json!({"type":"Account","fields":[field,other],"exists":false})
                }
                _ => json!({"delegateFields":[{"field":field,"delegateMethods":[method]}]}),
            };
            macro_rules! handler {
                ($ty:ident,$wire:literal,$expected:expr,$reply:expr) => {{
                    query!($ty, $wire);
                    let expected = $expected;
                    let reply = $reply;
                    server.set_request_handler::<$ty, _, _>(move |value, _| {
                        assert_eq!(value, expected);
                        let reply = reply.clone();
                        async move { Ok(reply) }
                    });
                }};
            }
            match check {
                "java/checkHashCodeEqualsStatus" => handler!(
                    CheckHash,
                    "java/checkHashCodeEqualsStatus",
                    json!(params),
                    status
                ),
                "java/checkToStringStatus" => {
                    handler!(CheckText, "java/checkToStringStatus", json!(params), status)
                }
                _ => handler!(
                    CheckMethods,
                    "java/checkDelegateMethodsStatus",
                    json!(params),
                    status
                ),
            }
            let edit = json!({"changes":{(params.text_document.uri.as_str()):[{"range":params.range,"newText":"generated"}]}});
            match generate {
                "java/generateHashCodeEquals" => handler!(
                    Hash,
                    "java/generateHashCodeEquals",
                    json!({"context":params,"fields":[field],"regenerate":false}),
                    edit.clone()
                ),
                "java/generateToString" => handler!(
                    Text,
                    "java/generateToString",
                    json!({"context":params,"fields":[field]}),
                    edit.clone()
                ),
                _ => handler!(
                    Methods,
                    "java/generateDelegateMethods",
                    json!({"context":params,"delegateEntries":[{"field":field,"delegateMethod":method}]}),
                    edit.clone()
                ),
            }
            let Resolution::Form(form) = resolve(&client, params, &candidate, TIMEOUT)
                .await
                .expect(kind)
            else {
                panic!("expected member selection")
            };
            assert_eq!(
                form.choices.len(),
                if generate == "java/generateDelegateMethods" {
                    1
                } else {
                    2
                }
            );
            assert!(
                form.choices
                    .first()
                    .is_some_and(|label| label.contains("name"))
            );
            assert!(submission(&form, &[], vec![]).is_err());
            assert!(submission(&form, &[], vec![0, 0]).is_err());
            assert_eq!(
                submit(&client, params, &form, Vec::new(), vec![0], TIMEOUT)
                    .await
                    .expect("confirm"),
                edit
            );
            candidate.raw["command"]["arguments"][0]["range"]["end"]["character"] = json!(99);
            assert!(resolve(&client, params, &candidate, TIMEOUT).await.is_err());
        }
    }

    #[gpui::test]
    async fn binds_generators_to_the_original_document_and_selection(cx: &mut TestAppContext) {
        let (client, server) = jdt(cx);
        let origin = origin();
        let params = &origin.params;
        let mut context = json!(params);
        context["kind"] = json!(2);
        let mut candidate = Candidate {
            title: "Generate Getters and Setters...".into(),
            kind: "source.generate.accessors".into(),
            raw: json!({
                "title":"Generate Getters and Setters...", "kind":"source.generate.accessors",
                "command":{"command":"java.action.generateAccessorsPrompt","arguments":[context]}
            }),
            origin: origin.clone(),
        };
        server.set_request_handler::<ListAccessors, _, _>(|query, _| async move {
            assert_eq!(query["kind"], "BOTH");
            Ok(json!([
                {"fieldName":"id","typeName":"long","generateGetter":true,"generateSetter":false},
                {"fieldName":"active","typeName":"boolean","generateGetter":true,"generateSetter":true}
            ]))
        });
        server.set_request_handler::<GenerateAccessors, _, _>(|input, _| async move {
            assert_eq!(input["accessors"].as_array().map(Vec::len), Some(1));
            assert_eq!(input["accessors"][0]["fieldName"], "active");
            Ok(json!({"changes":{(input["context"]["textDocument"]["uri"].as_str().expect("uri")):
                [{"range":input["context"]["range"], "newText":"boolean isActive() { return active; }"}]}}))
        });
        let Resolution::Form(form) = resolve(&client, params, &candidate, TIMEOUT)
            .await
            .expect("accessors")
        else {
            panic!("missing prompt")
        };
        assert!(form.multiple);
        assert_eq!(form.choices.len(), 2);
        for indices in [vec![], vec![0, 0], vec![2]] {
            assert!(submission(&form, &[], indices).is_err());
        }
        let mut stale = params.clone();
        stale.range.end.character = 1;
        assert!(
            submit(&client, &stale, &form, vec![], vec![1], TIMEOUT)
                .await
                .is_err()
        );
        submit(&client, params, &form, vec![], vec![1], TIMEOUT)
            .await
            .expect("preview");
        candidate.raw["command"]["arguments"][0]["textDocument"]["uri"] =
            json!("file:///project/Other.java");
        assert!(resolve(&client, params, &candidate, TIMEOUT).await.is_err());
    }

    #[test]
    fn preserves_signature_parameter_identity_and_defaults() -> Result<()> {
        let info = json!({
            "methodIdentifier":"=project/src<{Account.java[Account~find~I~QString;",
            "methodName":"find","modifier":"","returnType":"String",
            "parameters":[
                {"type":"int","name":"id","originalIndex":0,"defaultValue":""},
                {"type":"String","name":"key","originalIndex":1,"defaultValue":""}
            ],
            "exceptions":[{"type":"java.io.IOException","typeHandleIdentifier":"=java/IOException"}]
        });
        let form = signature_form(origin(), info.clone())?;
        let mut values = form
            .fields
            .iter()
            .map(|field| field.value.clone())
            .collect::<Vec<_>>();
        assert!(submission(&form, &values, vec![]).is_err());
        let rows = values.last_mut().expect("parameter field");
        assert_eq!(rows, "#1 int id, #2 String key");
        *rows =
            "#2 String key, #1 long index, Map<String, Integer> options = Map.of(\"one,two\", 1)"
                .into();
        let payload = submission(&form, &values, vec![])?;
        let arguments = &payload["commandArguments"];
        assert_eq!(arguments[0], info["methodIdentifier"]);
        assert_eq!(
            arguments[5],
            json!([
                {"type":"String","name":"key","originalIndex":1,"defaultValue":""},
                {"type":"long","name":"index","originalIndex":0,"defaultValue":""},
                {"type":"Map<String, Integer>","name":"options","originalIndex":-1,"defaultValue":"Map.of(\"one,two\", 1)"}
            ])
        );
        assert_eq!(arguments[6], info["exceptions"]);
        for bad in [
            "#0 int n",
            "#3 int n",
            "#1 int n, #1 int i",
            "#1 long n, #2 String n",
            "#2 String name = null",
            "boolean value",
            "boolean true = true",
            "int i = ",
            "int x = (0",
            "int i = 0;",
        ] {
            assert!(
                signature_arguments(&info, &["find", "public", "String", bad]).is_err(),
                "{bad}"
            );
        }
        Ok(())
    }

    #[test]
    fn constructor_signature_accepts_array_handles_but_not_a_different_method() -> Result<()> {
        let mut info = json!({
            "methodIdentifier":"=project/src<{Account.java[Account~Account~[QString;",
            "methodName":"Account","modifier":"public","returnType":"void",
            "parameters":[{"type":"String[]","name":"names","originalIndex":0,"defaultValue":""}],
            "exceptions":[]
        });
        signature_form(origin(), info.clone())?;
        assert!(signature_arguments(&info, &["Other", "public", "void", ""]).is_err());
        assert!(signature_arguments(&info, &["Account", "public", "String", ""]).is_err());
        let arguments = signature_arguments(&info, &["Account", "public", "void", ""])?;
        assert_eq!(arguments[5], json!([]));
        info["methodIdentifier"] = json!("=project/src<{Else.java[Else~Account");
        assert!(signature_form(origin(), info).is_err());
        Ok(())
    }

    #[test]
    fn rejects_unknown_or_incomplete_refactor_envelopes() {
        for response in [
            Value::Null,
            json!([]),
            json!({"edit":{"changes":{}}}),
            json!({"edit":{"documentChanges":[{}]},"secondaryEdit":{}}),
        ] {
            assert!(refactor_edit(response).is_err());
        }
    }

    #[test]
    fn constructor_and_method_choices_keep_jdt_bindings() -> Result<()> {
        let mut form = Form::new(origin(), Operation::Constructors { count: 1 });
        form.add("Object()".into(), &json!({"bindingKey":"LObject;.()V"}));
        form.add(
            "int id".into(),
            &json!({"bindingKey":"LAccount;.id)I","isField":true,"isSelected":true}),
        );
        assert_eq!(form.initial_selection(), vec![0, 1]);
        assert!(submission(&form, &[], vec![1]).is_err());
        let payload = submission(&form, &[], vec![1, 0])?;
        assert_eq!(payload["constructors"][0]["bindingKey"], "LObject;.()V");
        assert_eq!(payload["fields"][0]["bindingKey"], "LAccount;.id)I");
        let mut methods = Form::new(origin(), Operation::Methods);
        methods.add(
            "size()".into(),
            &json!({"bindingKey":"LCollection;.size()I","unimplemented":true}),
        );
        assert_eq!(methods.initial_selection(), vec![0]);
        assert_eq!(
            submission(&methods, &[], vec![0])?["overridableMethods"][0]["bindingKey"],
            "LCollection;.size()I"
        );
        Ok(())
    }

    #[test]
    fn interface_must_include_the_new_file_and_update_the_selected_class() -> Result<()> {
        let origin = origin();
        let destination =
            json!({"uri":Uri::from_file_path(util::path!("/project/src")).expect("package")});
        let mut form = Form::new(origin.clone(), Operation::Interface { destination });
        form.field(t("Interface name"), "IAccount".into());
        form.add(
            "int id()".into(),
            &json!("=project/src<{Account.java[Account~id"),
        );
        assert!(submission(&form, &["../Outside".into()], vec![0]).is_err());
        let input = submission(&form, &["IAccount".into()], vec![0])?;
        let target =
            Uri::from_file_path(util::path!("/project/src/IAccount.java")).expect("interface");
        let create = json!({"kind":"create","uri": target});
        let definition =
            json!({"textDocument":{"uri":target}, "edits":[{"newText":"interface IAccount {}"}]});
        let implementation = json!({"textDocument":origin.params.text_document, "edits":[{"newText":" implements IAccount"}]});
        for partial in [
            json!([create, definition]),
            json!([implementation, create]),
            json!([implementation, definition]),
        ] {
            assert!(check_resource(&form, &input, &json!({"documentChanges":partial})).is_err());
        }
        check_resource(
            &form,
            &input,
            &json!({"documentChanges":[implementation,create,definition]}),
        )?;
        Ok(())
    }

    #[test]
    fn rejects_partial_moves_and_commands_after_an_edit() -> Result<()> {
        let mut form = Form::new(origin(), Operation::MoveFile);
        form.multiple = false;
        let package = Uri::from_file_path(util::path!("/project/destination")).expect("package");
        form.add("destination".into(), &json!({"uri": package}));
        let input = submission(&form, &[], vec![0])?;
        assert_eq!(
            input["sourceUris"],
            json!([form.origin.params.text_document.uri])
        );
        let target = package_file(&input["destination"], "Account.java")?;
        let mut edit = json!({"documentChanges":[{"kind":"rename","oldUri":input["sourceUris"][0],"newUri":target}]});
        check_resource(&form, &input, &edit)?;
        edit["documentChanges"][0]["newUri"] = json!("file:///other/Account.java");
        assert!(check_resource(&form, &input, &edit).is_err());
        for uri in [
            "file://remote/project",
            "file:///copy/%2e%2e/other",
            "file:///copy/%5Cother",
        ] {
            assert!(package_file(&json!({"uri":uri}), "Account.java").is_err());
        }
        for extra in [
            json!({"command":"anything"}),
            json!({"confirmationToken":"pending"}),
            json!({"errorMessage":"move conflict"}),
        ] {
            let mut response = extra;
            response["edit"] = edit.clone();
            assert!(refactor_edit(response).is_err());
        }
        Ok(())
    }
}
