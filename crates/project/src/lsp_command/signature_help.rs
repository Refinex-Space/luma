use std::{ops::Range, sync::Arc};

use gpui::{App, AppContext, Entity, FontWeight, HighlightStyle, SharedString};
use language::{Buffer, BufferSnapshot, LanguageRegistry, ToOffset};
use lsp::LanguageServerId;
use markdown::Markdown;
use rpc::proto::{self, documentation};

#[derive(Debug)]
pub struct SignatureHelp {
    pub active_signature: usize,
    pub signatures: Vec<SignatureHelpData>,
    pub(super) original_data: lsp::SignatureHelp,
    server_id: Option<LanguageServerId>,
}

#[derive(Debug, Clone)]
pub struct SignatureHelpData {
    pub label: SharedString,
    pub documentation: Option<Entity<Markdown>>,
    pub highlights: Vec<(Range<usize>, HighlightStyle)>,
    pub active_parameter: Option<usize>,
    pub parameters: Vec<ParameterInfo>,
}

#[derive(Debug, Clone)]
pub struct ParameterInfo {
    pub documentation: Option<Entity<Markdown>>,
}

impl SignatureHelp {
    pub fn new(
        help: lsp::SignatureHelp,
        language_registry: Option<Arc<LanguageRegistry>>,
        lang_server_id: Option<LanguageServerId>,
        cx: &mut App,
    ) -> Option<Self> {
        if help.signatures.is_empty() {
            return None;
        }
        let active_signature = help
            .active_signature
            .map(|index| index as usize)
            .filter(|&index| index < help.signatures.len())
            .unwrap_or(0);
        let mut signatures = Vec::with_capacity(help.signatures.len());
        for signature in &help.signatures {
            let label = SharedString::from(signature.label.clone());
            let parameters = signature.parameters.as_deref().unwrap_or_default();
            let parameter_infos = parameters
                .iter()
                .map(|parameter| ParameterInfo {
                    documentation: parameter
                        .documentation
                        .as_ref()
                        .map(|doc| documentation_to_markdown(doc, language_registry.clone(), cx)),
                })
                .collect();
            let documentation = signature
                .documentation
                .as_ref()
                .map(|doc| documentation_to_markdown(doc, language_registry.clone(), cx));

            let mut data = SignatureHelpData {
                label,
                documentation,
                highlights: Vec::new(),
                active_parameter: None,
                parameters: parameter_infos,
            };
            data.set_active_parameter(
                parameters,
                signature
                    .active_parameter
                    .or(help.active_parameter)
                    .unwrap_or(0) as usize,
                lang_server_id,
            );
            signatures.push(data);
        }
        Some(Self {
            signatures,
            active_signature,
            original_data: help,
            server_id: lang_server_id,
        })
    }

    pub fn refine_jdt_call(
        &mut self,
        jdt: LanguageServerId,
        buffer: &Buffer,
        position: text::Anchor,
    ) {
        if self.server_id != Some(jdt)
            || *buffer.parse_status().borrow() != language::ParseStatus::Idle
        {
            return;
        }
        let snapshot = buffer.snapshot();
        let Some((index, parameter)) = jdt_fixed_overload(
            &self.original_data,
            &snapshot,
            position.to_offset(&snapshot),
        ) else {
            return;
        };
        self.active_signature = index;
        for (data, signature) in self
            .signatures
            .iter_mut()
            .zip(&self.original_data.signatures)
        {
            if let Some(parameters) = &signature.parameters {
                data.set_active_parameter(parameters, parameter, self.server_id);
            }
        }
    }
}

impl SignatureHelpData {
    fn set_active_parameter(
        &mut self,
        parameters: &[lsp::ParameterInformation],
        index: usize,
        server_id: Option<LanguageServerId>,
    ) {
        self.highlights.clear();
        self.active_parameter =
            (!parameters.is_empty()).then_some(if index < parameters.len() { index } else { 0 });
        if let Some(active) = self.active_parameter
            && let Some(range) = active_parameter_range(&self.label, parameters, active, server_id)
        {
            self.highlights.push((
                range,
                HighlightStyle {
                    font_weight: Some(FontWeight::EXTRA_BOLD),
                    ..HighlightStyle::default()
                },
            ));
        }
    }
}

fn jdt_fixed_overload(
    help: &lsp::SignatureHelp,
    snapshot: &BufferSnapshot,
    position: usize,
) -> Option<(usize, usize)> {
    let suggested = help.active_signature? as usize;
    let reported = help.active_parameter? as usize;
    let mut list = snapshot.syntax_ancestor(position..position)?;
    while list.kind() != "argument_list"
        || list.start_byte() >= position
        || list.end_byte() <= position
    {
        list = list.parent()?;
    }
    let call = list.parent()?;
    if call.kind() != "method_invocation"
        || call.has_error()
        || call.child_by_field_name("arguments")? != list
    {
        return None;
    }

    // JDT can count a comma inside a comment, or a comment alone as an
    // argument. Only direct children of this argument list delimit slots.
    let mut cursor = list.walk();
    let mut count = 0;
    let mut active = 0;
    for child in list.children(&mut cursor).filter(|child| !child.is_extra()) {
        if child.is_named() {
            count += 1;
        } else if child.kind() == "," && child.end_byte() <= position {
            active += 1;
        }
    }
    let current = help.signatures.get(suggested)?.parameters.as_ref()?;
    if count == 0 && current.is_empty() || count != 0 && active == reported {
        return None;
    }
    let name = snapshot
        .text_for_range(call.child_by_field_name("name")?.byte_range())
        .collect::<String>();
    let mut fixed = None;
    let mut spread = None;
    for (index, signature) in help.signatures.iter().enumerate() {
        if signature.active_parameter.is_some() || signature.label.split_once('(')?.0 != name {
            return None;
        }
        let parameters = signature.parameters.as_ref()?;
        let variadic = match parameters.last().map(|parameter| &parameter.label) {
            Some(lsp::ParameterLabel::Simple(last)) => {
                last.rsplit_once(char::is_whitespace)?.0.strip_suffix("...")
            }
            Some(lsp::ParameterLabel::LabelOffsets(_)) => return None,
            None => None,
        };
        if let Some(element) = variadic {
            // An array might bind without expansion. Also keep an applicable
            // variadic choice unless the call is empty and has a zero-arg method.
            if count == parameters.len() || count != 0 && index == suggested {
                return None;
            }
            if count > 0 && count >= parameters.len().saturating_sub(1) {
                if parameters.len() != 1 || spread.is_some() {
                    return None;
                }
                spread = Some(element);
            }
        } else if parameters.len() == count {
            if fixed.is_some() {
                return None;
            }
            fixed = Some((index, parameters));
        }
    }
    let (index, parameters) = fixed?;
    if let Some(element) = spread {
        // A fixed (E, E) overload takes precedence over expanding E... .
        // Unrelated formal types need resolution that only the server can do.
        for parameter in parameters {
            let lsp::ParameterLabel::Simple(text) = &parameter.label else {
                return None;
            };
            if text.rsplit_once(char::is_whitespace)?.0 != element {
                return None;
            }
        }
    }
    Some((index, active))
}

fn active_parameter_range(
    label: &str,
    parameters: &[lsp::ParameterInformation],
    active: usize,
    lang_server_id: Option<LanguageServerId>,
) -> Option<Range<usize>> {
    let parameters = parameters.get(..=active)?;
    let explicit_range = |offsets| {
        let range = utf16_label_range(label, offsets);
        if range.is_none() {
            log::warn!(
                "language server {lang_server_id:?} produced invalid parameter label range: {offsets:?}"
            );
        }
        range
    };
    if let lsp::ParameterLabel::LabelOffsets(offsets) = parameters.last()?.label {
        return explicit_range(offsets);
    }

    // String labels need not be unique. Resume after the preceding argument,
    // including when the server mixes strings with explicit label offsets.
    let mut cursor = 0;
    for (index, parameter) in parameters.iter().enumerate() {
        let range = match &parameter.label {
            &lsp::ParameterLabel::LabelOffsets(offsets) => explicit_range(offsets),
            lsp::ParameterLabel::Simple(text) if !text.is_empty() => {
                let suffix = label.get(cursor..)?;
                let after_name = if cursor == 0 {
                    suffix.find('(').map(|index| index + 1)
                } else {
                    None
                };
                after_name
                    .and_then(|start| suffix.get(start..)?.find(text).map(|index| start + index))
                    .or_else(|| suffix.find(text))
                    .map(|index| cursor + index..cursor + index + text.len())
            }
            _ => None,
        };
        if index == active {
            return range;
        }
        if let Some(range) = range {
            cursor = range.end;
        }
    }
    None
}

fn utf16_label_range(label: &str, [start, end]: [u32; 2]) -> Option<Range<usize>> {
    if start >= end {
        return None;
    }
    // Include the boundary after the last scalar, never inside a surrogate pair.
    let mut boundaries =
        std::iter::once((0, 0)).chain(label.char_indices().scan(0, |units, (byte, character)| {
            *units += character.len_utf16();
            Some((*units, byte + character.len_utf8()))
        }));
    let (_, start) = boundaries.find(|(units, _)| *units == start as usize)?;
    let (_, end) = boundaries.find(|(units, _)| *units == end as usize)?;
    Some(start..end)
}

fn documentation_to_markdown(
    documentation: &lsp::Documentation,
    language_registry: Option<Arc<LanguageRegistry>>,
    cx: &mut App,
) -> Entity<Markdown> {
    match documentation {
        lsp::Documentation::String(string) => {
            cx.new(|cx| Markdown::new_text(SharedString::from(string), cx))
        }
        lsp::Documentation::MarkupContent(markup) => match markup.kind {
            lsp::MarkupKind::PlainText => {
                cx.new(|cx| Markdown::new_text(SharedString::from(&markup.value), cx))
            }
            lsp::MarkupKind::Markdown => cx.new(|cx| {
                Markdown::new(
                    SharedString::from(&markup.value),
                    language_registry,
                    None,
                    cx,
                )
            }),
        },
    }
}

pub fn lsp_to_proto_signature(lsp_help: lsp::SignatureHelp) -> proto::SignatureHelp {
    proto::SignatureHelp {
        signatures: lsp_help
            .signatures
            .into_iter()
            .map(|signature| proto::SignatureInformation {
                label: signature.label,
                documentation: signature.documentation.map(lsp_to_proto_documentation),
                parameters: signature
                    .parameters
                    .unwrap_or_default()
                    .into_iter()
                    .map(|parameter_info| proto::ParameterInformation {
                        label: Some(match parameter_info.label {
                            lsp::ParameterLabel::Simple(label) => {
                                proto::parameter_information::Label::Simple(label)
                            }
                            lsp::ParameterLabel::LabelOffsets(offsets) => {
                                proto::parameter_information::Label::LabelOffsets(
                                    proto::LabelOffsets {
                                        start: offsets[0],
                                        end: offsets[1],
                                    },
                                )
                            }
                        }),
                        documentation: parameter_info.documentation.map(lsp_to_proto_documentation),
                    })
                    .collect(),
                active_parameter: signature.active_parameter,
            })
            .collect(),
        active_signature: lsp_help.active_signature,
        active_parameter: lsp_help.active_parameter,
    }
}

fn lsp_to_proto_documentation(documentation: lsp::Documentation) -> proto::Documentation {
    proto::Documentation {
        content: Some(match documentation {
            lsp::Documentation::String(string) => proto::documentation::Content::Value(string),
            lsp::Documentation::MarkupContent(content) => {
                proto::documentation::Content::MarkupContent(proto::MarkupContent {
                    is_markdown: matches!(content.kind, lsp::MarkupKind::Markdown),
                    value: content.value,
                })
            }
        }),
    }
}

pub fn proto_to_lsp_signature(proto_help: proto::SignatureHelp) -> lsp::SignatureHelp {
    lsp::SignatureHelp {
        signatures: proto_help
            .signatures
            .into_iter()
            .map(|signature| lsp::SignatureInformation {
                label: signature.label,
                documentation: signature.documentation.and_then(proto_to_lsp_documentation),
                parameters: Some(
                    signature
                        .parameters
                        .into_iter()
                        .map(|parameter_info| {
                            lsp::ParameterInformation {
                                label: match parameter_info.label {
                                    // Preserve indices even if a peer omitted a label.
                                    None => lsp::ParameterLabel::Simple(String::new()),
                                    Some(proto::parameter_information::Label::Simple(string)) => {
                                        lsp::ParameterLabel::Simple(string)
                                    }
                                    Some(proto::parameter_information::Label::LabelOffsets(
                                        offsets,
                                    )) => lsp::ParameterLabel::LabelOffsets([
                                        offsets.start,
                                        offsets.end,
                                    ]),
                                },
                                documentation: parameter_info
                                    .documentation
                                    .and_then(proto_to_lsp_documentation),
                            }
                        })
                        .collect(),
                ),
                active_parameter: signature.active_parameter,
            })
            .collect(),
        active_signature: proto_help.active_signature,
        active_parameter: proto_help.active_parameter,
    }
}

fn proto_to_lsp_documentation(documentation: proto::Documentation) -> Option<lsp::Documentation> {
    {
        Some(match documentation.content? {
            documentation::Content::Value(string) => lsp::Documentation::String(string),
            documentation::Content::MarkupContent(markup) => {
                lsp::Documentation::MarkupContent(if markup.is_markdown {
                    lsp::MarkupContent {
                        kind: lsp::MarkupKind::Markdown,
                        value: markup.value,
                    }
                } else {
                    lsp::MarkupContent {
                        kind: lsp::MarkupKind::PlainText,
                        value: markup.value,
                    }
                })
            }
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use lsp::ParameterLabel::{self, LabelOffsets, Simple};

    fn signature(label: &str, parameters: Vec<ParameterLabel>) -> lsp::SignatureInformation {
        lsp::SignatureInformation {
            label: label.into(),
            documentation: None,
            parameters: Some(
                parameters
                    .into_iter()
                    .map(|label| lsp::ParameterInformation {
                        label,
                        documentation: None,
                    })
                    .collect(),
            ),
            active_parameter: None,
        }
    }

    fn highlights(
        label: &str,
        parameters: Vec<ParameterLabel>,
        active: u32,
        cx: &mut App,
    ) -> Vec<Range<usize>> {
        let help = lsp::SignatureHelp {
            signatures: vec![signature(label, parameters)],
            active_signature: None,
            active_parameter: Some(active),
        };
        SignatureHelp::new(help, None, None, cx)
            .expect("signature")
            .signatures[0]
            .highlights
            .iter()
            .map(|(range, _)| range.clone())
            .collect()
    }

    #[gpui::test]
    fn repeated_labels_follow_parameter_order(cx: &mut App) {
        assert_eq!(
            highlights("item(item, item)", vec![Simple("item".into()); 2], 1, cx),
            vec![11..15]
        );
        assert_eq!(
            highlights(
                "f(T, T, T)",
                vec![LabelOffsets([2, 3]), Simple("T".into()), Simple("T".into())],
                2,
                cx
            ),
            vec![8..9]
        );
        assert_eq!(
            highlights("T -> T", vec![Simple("T".into()); 2], 1, cx),
            vec![5..6]
        );
    }

    #[gpui::test]
    fn utf16_ranges_include_label_end_and_reject_split_surrogates(cx: &mut App) {
        let label = "𝄞(😀中";
        assert_eq!(
            highlights(label, vec![LabelOffsets([3, 6])], 0, cx),
            vec!["𝄞(".len()..label.len()]
        );
        for offsets in [[3, 4], [4, 6], [5, 3], [3, 3], [3, 7], [3, u32::MAX]] {
            assert!(highlights(label, vec![LabelOffsets(offsets)], 0, cx).is_empty());
        }
        for label in ["", "absent"] {
            assert!(highlights("f(x)", vec![Simple(label.into())], 0, cx).is_empty());
        }
    }

    #[gpui::test]
    fn indices_are_normalized_per_signature_after_rpc(cx: &mut App) {
        let two = signature("f(x, y)", vec![Simple("x".into()), Simple("y".into())]);
        let mut overridden = two.clone();
        overridden.active_parameter = Some(0);
        let mut invalid = two.clone();
        invalid.active_parameter = Some(u32::MAX);
        let help = lsp::SignatureHelp {
            signatures: vec![two, overridden, invalid, signature("f()", vec![])],
            active_signature: Some(4),
            active_parameter: Some(1),
        };
        let help = proto_to_lsp_signature(lsp_to_proto_signature(help));
        let help = SignatureHelp::new(help, None, None, cx).expect("signatures");
        assert_eq!(help.active_signature, 0);
        assert_eq!(help.signatures[0].active_parameter, Some(1));
        assert_eq!(help.signatures[1].active_parameter, Some(0));
        assert_eq!(help.signatures[2].active_parameter, Some(0));
        assert_eq!(help.signatures[3].active_parameter, None);
        assert!(help.signatures[3].highlights.is_empty());
    }

    #[gpui::test]
    fn missing_and_out_of_range_parameters(cx: &mut App) {
        let mut missing = signature("get()", vec![]);
        missing.parameters = None;
        let help = lsp::SignatureHelp {
            signatures: vec![missing, signature("get(id)", vec![Simple("id".into())])],
            active_signature: Some(1),
            active_parameter: Some(1),
        };
        let help = SignatureHelp::new(help, None, None, cx).expect("signatures");
        assert_eq!(help.signatures[0].active_parameter, None);
        assert_eq!(help.signatures[1].active_parameter, Some(0));
        assert_eq!(help.signatures[1].highlights[0].0, 4..6);
    }

    #[gpui::test]
    fn malformed_rpc_label_does_not_shift_following_arguments(cx: &mut App) {
        let help = lsp::SignatureHelp {
            signatures: vec![signature(
                "f(x, y)",
                vec![Simple("x".into()), Simple("y".into())],
            )],
            active_signature: None,
            active_parameter: Some(1),
        };
        let mut message = lsp_to_proto_signature(help);
        message.signatures[0].parameters[0].label = None;
        let help =
            SignatureHelp::new(proto_to_lsp_signature(message), None, None, cx).expect("signature");
        assert_eq!(help.signatures[0].parameters.len(), 2);
        assert_eq!(help.signatures[0].active_parameter, Some(1));
        assert_eq!(help.signatures[0].highlights[0].0, 5..6);
    }
}
