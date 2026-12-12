use crate::parser::MarkdownEvent;
use collections::HashMap;
use gpui::{Hsla, SharedString, Styled, Svg, rems, svg};
use std::{ops::Range, sync::Arc};

pub(crate) type FormulaCache = HashMap<(SharedString, bool), Option<Arc<Formula>>>;

#[derive(Debug)]
pub(crate) struct Formula {
    svg: String,
    width_em: f32,
    height_em: f32,
}

impl Formula {
    pub(crate) fn element(&self, color: Hsla) -> Svg {
        svg()
            .data(self.svg.as_bytes())
            .text_color(color)
            .w(rems(self.width_em))
            .h(rems(self.height_em))
            .max_w_full()
    }

    fn typeset(tex: &str, display: bool) -> Option<Self> {
        // Leave exceptionally large expressions editable as text and bound recursive TeX layout.
        if tex.len() > 4096 || tex.matches(['{', '^', '_', '\\']).count() > 128 {
            return None;
        }
        let options = mathra::Options {
            display,
            strict: true,
            ..Default::default()
        };
        let output = mathra::convert(tex, &options).ok()?;
        let root = output.svg.split_once('>')?.0;
        let dimension = |attribute| {
            let (_, value) = root.split_once(attribute)?;
            value
                .split_once("em\"")?
                .0
                .parse::<f32>()
                .ok()
                .filter(|size| size.is_finite() && *size > 0.)
        };
        Some(Self {
            width_em: dimension(" width=\"")?,
            height_em: dimension(" height=\"")?,
            svg: output.svg,
        })
    }
}

pub(crate) fn render_formulas(
    events: &[(Range<usize>, MarkdownEvent)],
    previous: &FormulaCache,
) -> FormulaCache {
    let mut formulas = FormulaCache::default();
    for (_, event) in events {
        if let MarkdownEvent::Math { tex, display } = event {
            formulas.entry((tex.clone(), *display)).or_insert_with(|| {
                previous
                    .get(&(tex.clone(), *display))
                    .cloned()
                    .unwrap_or_else(|| Formula::typeset(tex, *display).map(Arc::new))
            });
        }
    }
    formulas
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::parser::parse_document;

    #[test]
    fn formulas_respect_markdown_boundaries_and_keep_source_ranges() {
        let source = r"行内 $x^2$ 和 `$literal$`

$$\frac{a}{b}$$";
        let parsed = parse_document(source, false, false, false, true);
        let formulas = render_formulas(&parsed.events, &Default::default());
        assert_eq!(formulas.len(), 2);
        assert!(formulas.values().all(Option::is_some));
        let spans = parsed
            .events
            .iter()
            .filter_map(|(span, event)| {
                matches!(event, MarkdownEvent::Math { .. }).then(|| &source[span.clone()])
            })
            .collect::<Vec<_>>();
        assert_eq!(spans, [r"$x^2$", r"$$\frac{a}{b}$$"]);
        assert!(
            render_formulas(
                &parse_document(source, false, false, false, false).events,
                &Default::default()
            )
            .is_empty()
        );
    }
}
