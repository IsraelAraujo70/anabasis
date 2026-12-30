//! Writing a file that is whole or not there.

use std::fs::File;
use std::io::Write as _;
use std::path::Path;
use std::sync::atomic::{AtomicUsize, Ordering};

use anyhow::{Context, Result, bail};

/// Writes `content` to a temporary file and renames it over `path`, and never through a symlink.
pub fn write_atomic(path: &Path, content: impl AsRef<[u8]>) -> Result<()> {
    if let Ok(meta) = std::fs::symlink_metadata(path)
        && meta.file_type().is_symlink()
    {
        bail!("refusing to write through the symlink '{}'", path.display());
    }
    // Two runs may write the same file, and each has to rename its own.
    static WRITTEN: AtomicUsize = AtomicUsize::new(0);
    let mut tmp_name = path.file_name().unwrap_or_default().to_os_string();
    let n = WRITTEN.fetch_add(1, Ordering::Relaxed);
    tmp_name.push(format!(".{}-{n}.tmp", std::process::id()));
    let tmp = path.with_file_name(tmp_name);
    let mut file = File::create(&tmp)
        .with_context(|| format!("failed to create temp file '{}'", tmp.display()))?;
    file.write_all(content.as_ref())
        .with_context(|| format!("failed to write '{}'", tmp.display()))?;
    file.sync_all()
        .with_context(|| format!("failed to sync '{}'", tmp.display()))?;
    drop(file);
    std::fs::rename(&tmp, path).with_context(|| format!("failed to replace '{}'", path.display()))
}
