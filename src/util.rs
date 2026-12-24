use std::path::{Component, Path, PathBuf};

use crate::Result;

pub(crate) fn validate_relative_str(rel: &str) -> Result<()> {
    let p = Path::new(rel);
    if rel.trim().is_empty() || p.is_absolute() {
        return Err(format!("expected a relative path, got {rel:?}"));
    }
    let mut has_normal = false;
    for comp in p.components() {
        match comp {
            Component::Normal(_) => has_normal = true,
            Component::CurDir => {}
            Component::ParentDir | Component::RootDir | Component::Prefix(_) => {
                return Err(format!("invalid path component in {rel:?}"));
            }
        }
    }
    if !has_normal {
        return Err(format!("path is empty after normalization: {rel:?}"));
    }
    Ok(())
}

pub(crate) fn safe_join(base: &Path, rel: &str) -> Result<PathBuf> {
    validate_relative_str(rel)?;
    let mut out = base.to_path_buf();
    for comp in Path::new(rel).components() {
        match comp {
            Component::Normal(s) => out.push(s),
            Component::CurDir => {}
            _ => unreachable!(),
        }
    }
    if out == base {
        return Err(format!("path {rel:?} does not name a file or directory"));
    }
    Ok(out)
}

