use language::point_from_lsp;
use lsp::Position;
use std::{io::Read as _, path::Path, sync::Arc};
use text::{Bias, Rope};
use util::paths::SanitizedPath;

pub(crate) async fn read_document(path: &Path, fs: &Arc<dyn fs::Fs>) -> anyhow::Result<Rope> {
    const LIMIT: u64 = 4 * 1024 * 1024;
    anyhow::ensure!(SanitizedPath::new(&fs.canonicalize(path).await?).as_path() == path);
    let mut text = String::new();
    if fs.is_fake() {
        fs.open_sync(path)
            .await?
            .take(LIMIT + 1)
            .read_to_string(&mut text)?;
    } else {
        anyhow::ensure!(path.symlink_metadata()?.is_file());
        let mut file = std::fs::File::open(path)?;
        let metadata = file.metadata()?;
        let actual = fs::FileHandle::current_path(&file, fs)?;
        anyhow::ensure!(
            metadata.is_file()
                && metadata.len() <= LIMIT
                && SanitizedPath::new(&actual).as_path() == path
        );
        (&mut file).take(LIMIT + 1).read_to_string(&mut text)?;
        anyhow::ensure!(
            metadata.len() == text.len() as u64
                && metadata.modified()? == file.metadata()?.modified()?
        );
    }
    anyhow::ensure!(text.len() as u64 <= LIMIT);
    let text = text
        .strip_prefix('\u{feff}')
        .unwrap_or(&text)
        .replace("\r\n", "\n")
        .replace('\r', "\n");
    Ok(Rope::from(text.as_str()))
}

pub(crate) fn checked_offset(text: &Rope, position: Position) -> Option<usize> {
    let point = point_from_lsp(position);
    (text.clip_point_utf16(point, Bias::Left) == point.0)
        .then(|| text.point_utf16_to_offset(point.0))
}

pub(super) fn snippet(text: &Rope, range: lsp::Range) -> Option<super::JavaUsageSnippet> {
    if range.start.line != range.end.line || range.start >= range.end {
        return None;
    }
    let start = checked_offset(text, range.start)?;
    let end = checked_offset(text, range.end)?;
    if end.checked_sub(start)? > 256 {
        return None;
    }
    let point = text.offset_to_point(start);
    let line_start = start.checked_sub(point.column as usize)?;
    let line_end = line_start + text.line_len(point.row) as usize;
    let from = text.clip_offset(line_start.max(start.saturating_sub(96)), Bias::Right);
    let to = text.clip_offset(line_end.min(end.saturating_add(160)), Bias::Left);
    let mut line = text.slice(from..to).to_string();
    let indent = (line.len() - line.trim_start().len()).min(start - from);
    line.drain(..indent);
    let base = from + indent;
    Some((line, start - base..end - base))
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn java_usage_snippets_preserve_utf16_boundaries() {
        let line = format!("{}服务.charge(1, 20);", "😀".repeat(90));
        let text = Rope::from(format!("class Store {{\n   {line}\n}}").as_str());
        let range = |start, end| lsp::Range::new(Position::new(1, start), Position::new(1, end));
        let (excerpt, highlight) = snippet(&text, range(186, 192)).expect("method");
        assert_eq!(excerpt.get(highlight), Some("charge"));
        assert!(excerpt.len() < line.len());
        assert!(snippet(&text, range(4, 5)).is_none());
        assert!(snippet(&text, range(186, 9999)).is_none());
    }
}
