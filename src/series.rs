use std::path::{Component, Path, PathBuf};

use crate::util::validate_relative_str;
use crate::Result;

#[derive(Debug, Clone)]
pub(crate) enum EntryKind {
    Vendor {
        dir: String,
        repo: String,
        rev: Option<String>,
    },
    Exec {
        cmd: String,
    },
    Patch {
        path: String,
    },
}

#[derive(Debug, Clone)]
pub(crate) struct Entry {
    pub(crate) line: String,
    pub(crate) kind: EntryKind,
}

pub(crate) fn discover_series(root: &Path, opt: Option<&str>) -> Result<PathBuf> {
    if let Some(p) = opt {
        let p = Path::new(p);
        let abs = if p.is_absolute() {
            p.to_path_buf()
        } else {
            root.join(p)
        };
        if !abs.is_file() {
            return Err(format!("series file not found: {}", abs.display()));
        }
        return Ok(abs);
    }
    let series = root.join("patches").join("series");
    if series.is_file() {
        return Ok(series);
    }
    Err(format!(
        "series file not found: {} (pass --series to override)",
        series.display()
    ))
}

pub(crate) fn series_path_for_pop(root: &Path, opt: Option<&str>) -> Result<PathBuf> {
    if let Some(p) = opt {
        let p = Path::new(p);
        return Ok(if p.is_absolute() {
            p.to_path_buf()
        } else {
            root.join(p)
        });
    }
    Ok(root.join("patches").join("series"))
}

pub(crate) fn parse_series(text: &str) -> Result<Vec<Entry>> {
    let mut entries = Vec::new();
    for (idx, raw_line) in text.lines().enumerate() {
        let line = raw_line.trim_end_matches('\r').trim();
        if line.is_empty() || line.starts_with('#') {
            continue;
        }
        let entry = parse_directive(line).map_err(|e| format!("series line {}: {e}", idx + 1))?;
        entries.push(entry);
    }
    Ok(entries)
}

/// Normalizes a `[PATCH]` name the same way quahog does: reject unsafe paths,
/// collapse `.` components, replace spaces with dashes, and add a `.patch`
/// suffix unless it already ends in `.patch` or `.diff`.
pub(crate) fn normalize_patch_path(raw: &str) -> Result<String> {
    let raw = raw.trim();
    if raw.is_empty() {
        return Err("[PATCH] path is empty".to_string());
    }
    validate_relative_str(raw)?;
    let mut comps: Vec<String> = Vec::new();
    for comp in Path::new(raw).components() {
        match comp {
            Component::Normal(s) => {
                let s = s
                    .to_str()
                    .ok_or_else(|| format!("[PATCH] path is not valid UTF-8: {raw:?}"))?;
                comps.push(s.replace(' ', "-"));
            }
            Component::CurDir => {}
            _ => return Err(format!("invalid path in [PATCH]: {raw:?}")),
        }
    }
    if comps.is_empty() {
        return Err("[PATCH] path is empty".to_string());
    }
    let mut path = comps.join("/");
    if !path.ends_with(".patch") && !path.ends_with(".diff") {
        path.push_str(".patch");
    }
    Ok(path)
}

pub(crate) fn parse_directive(line: &str) -> Result<Entry> {
    let line = line.trim();
    if let Some(rest) = line.strip_prefix("[VENDOR] ") {
        let parts: Vec<&str> = rest.split_whitespace().collect();
        if parts.len() != 2 {
            return Err("expected [VENDOR] <dir> <repo[@rev]>".to_string());
        }
        validate_relative_str(parts[0])?;
        let (repo, rev) = split_repo_rev(parts[1]);
        if repo.is_empty() {
            return Err("VENDOR repo is empty".to_string());
        }
        Ok(Entry {
            line: line.to_string(),
            kind: EntryKind::Vendor {
                dir: parts[0].to_string(),
                repo,
                rev,
            },
        })
    } else if let Some(rest) = line.strip_prefix("[EXEC] ") {
        let cmd = rest.to_string();
        if cmd.trim().is_empty() {
            return Err("[EXEC] command is empty".to_string());
        }
        Ok(Entry {
            line: line.to_string(),
            kind: EntryKind::Exec { cmd },
        })
    } else if let Some(rest) = line.strip_prefix("[PATCH] ") {
        let path = normalize_patch_path(rest)?;
        Ok(Entry {
            line: line.to_string(),
            kind: EntryKind::Patch { path },
        })
    } else {
        Err(format!(
            "invalid directive (expected [VENDOR], [EXEC], or [PATCH]): {line}"
        ))
    }
}

pub(crate) fn split_repo_rev(spec: &str) -> (String, Option<String>) {
    if let Some(idx) = spec.rfind('@') {
        if idx > 0 && idx + 1 < spec.len() {
            let after = &spec[idx + 1..];
            if !after.contains('/') && !after.contains(':') {
                return (spec[..idx].to_string(), Some(after.to_string()));
            }
        }
    }
    (spec.to_string(), None)
}

