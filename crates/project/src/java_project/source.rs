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
