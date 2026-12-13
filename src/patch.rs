//! Minimal strict unified-diff parser, applier, and formatter.
//!
//! Only textual patches are supported. Patches must contain complete context
//! (no fuzz): a hunk applies only when its exact old lines are found. This
//! matches the quahog-compatible "conflict = error" behavior.

use std::fs;
use std::path::{Component, Path, PathBuf};

use bstr::BStr;
use jj_lib::diff_presentation::unified::unified_diff_hunks;
use jj_lib::diff_presentation::unified::DiffLineType;
use jj_lib::diff_presentation::LineCompareMode;
use jj_lib::merge::Diff;

pub type Result<T> = std::result::Result<T, String>;

#[derive(Debug, Clone)]
pub struct Hunk {
    pub old_start: usize,
    pub lines: Vec<(char, Vec<u8>)>,
}

#[derive(Debug, Clone)]
pub struct FilePatch {
    pub old_path: Option<String>,
    pub new_path: Option<String>,
    pub old_mode: Option<u32>,
    pub new_mode: Option<u32>,
    pub rename_from: Option<String>,
    pub rename_to: Option<String>,
    pub copy_from: Option<String>,
    pub copy_to: Option<String>,
    pub hunks: Vec<Hunk>,
}

#[derive(Debug, Clone)]
pub struct PatchSet {
    pub files: Vec<FilePatch>,
}

fn split_lines(data: &[u8]) -> Vec<&[u8]> {
    data.split_inclusive(|&b| b == b'\n').collect()
}

fn strip_eol(mut line: &[u8]) -> &[u8] {
    if let Some(rest) = line.strip_suffix(b"\n") {
        line = rest;
    }
    if let Some(rest) = line.strip_suffix(b"\r") {
        line = rest;
    }
    line
}

fn parse_unquoted(raw: &str) -> Result<String> {
    let raw = raw.trim();
    if raw.is_empty() {
        return Err("empty path in patch".to_string());
    }
    if !raw.starts_with('"') {
        return Ok(raw.to_string());
    }
    if !raw.ends_with('"') || raw.len() < 2 {
        return Err(format!("invalid quoted path in patch: {raw:?}"));
    }
    let bytes = raw.as_bytes();
    let mut out = Vec::new();
    let mut i = 1;
    while i + 1 < bytes.len() {
        match bytes[i] {
            b'\\' => {
                i += 1;
                if i + 1 >= bytes.len() {
                    return Err(format!("invalid escape in quoted path: {raw:?}"));
                }
                match bytes[i] {
                    b'n' => out.push(b'\n'),
                    b't' => out.push(b'\t'),
                    b'r' => out.push(b'\r'),
                    b'"' => out.push(b'"'),
                    b'\\' => out.push(b'\\'),
                    b'0'..=b'7' => {
                        let mut val = 0u8;
                        let mut n = 0;
                        while n < 3 && i + 1 < bytes.len() && (b'0'..=b'7').contains(&bytes[i]) {
                            val = val.wrapping_mul(8).wrapping_add(bytes[i] - b'0');
                            i += 1;
                            n += 1;
                        }
                        i -= 1;
                        out.push(val);
                    }
                    other => out.push(other),
                }
            }
            b => out.push(b),
        }
        i += 1;
    }
    String::from_utf8(out).map_err(|_| format!("quoted path is not UTF-8: {raw:?}"))
}

fn validate_repo_relative(path: &str) -> Result<()> {
    if path.is_empty() {
        return Err("empty path in patch".to_string());
    }
    let p = Path::new(path);
    if p.is_absolute() {
        return Err(format!("patch path is absolute: {path:?}"));
    }
    let mut has_normal = false;
    for comp in p.components() {
        match comp {
            Component::Normal(part) => {
                if part == ".." {
                    return Err(format!("invalid path component in {path:?}"));
                }
                has_normal = true;
            }
            Component::CurDir => {}
            _ => return Err(format!("invalid path component in {path:?}")),
        }
    }
    if !has_normal {
        return Err(format!("path is empty after normalization: {path:?}"));
    }
    let first = path.split('/').next().unwrap_or("");
    if first == ".jj" || first == ".git" {
        return Err(format!("refusing to patch repository metadata path: {path:?}"));
    }
    Ok(())
}

/// Parses a path from a `---`/`+++` line. `-p1` is applied.
fn parse_diff_path(raw: &str) -> Result<Option<String>> {
    let raw = raw.split('\t').next().unwrap_or("").trim();
    let decoded = parse_unquoted(raw)?;
    if decoded == "/dev/null" {
        return Ok(None);
    }
    let stripped = match decoded.find('/') {
        Some(idx) => &decoded[idx + 1..],
        None => {
            return Err(format!(
                "patch path {decoded:?} has no leading path component to strip (-p1 required)"
            ))
        }
    };
    let stripped = stripped.to_string();
    validate_repo_relative(&stripped)?;
    Ok(Some(stripped))
}

fn parse_rename_path(raw: &str) -> Result<String> {
    let decoded = parse_unquoted(raw.split('\t').next().unwrap_or(raw).trim())?;
    validate_repo_relative(&decoded)?;
    Ok(decoded)
}

fn parse_header_paths(rest: &str) -> Result<(String, String)> {
    // `diff --git a/<old> b/<new>`. Spaces in names are ambiguous in this
    // header; we try to find a split where both sides have matching `a/` and
    // `b/` prefixes and prefer identical suffixes (the common non-rename case).
    let rest = rest.trim();
    let mut candidates = Vec::new();
    for (idx, _) in rest.match_indices(" b/") {
        let left = &rest[..idx];
        let right = &rest[idx + 1..];
        if let Some(a) = left.strip_prefix("a/") {
            if let Some(b) = right.strip_prefix("b/") {
                candidates.push((a.to_string(), b.to_string()));
            }
        }
    }
    if let Some((a, b)) = candidates.iter().find(|(a, b)| a == b) {
        return Ok((a.clone(), b.clone()));
    }
    if let Some((a, b)) = candidates.first() {
        return Ok((a.clone(), b.clone()));
    }
    Err(format!("cannot parse diff --git header: {rest:?}"))
}

fn parse_hunk_header(line: &str) -> Result<(usize, usize, usize, usize)> {
    let rest = line
        .strip_prefix("@@ -")
        .ok_or_else(|| format!("invalid hunk header: {line:?}"))?;
    let (old_part, rest) = rest
        .split_once(" +")
        .ok_or_else(|| format!("invalid hunk header: {line:?}"))?;
    let new_part = rest
        .split_once(" @@")
        .map(|(p, _)| p)
        .ok_or_else(|| format!("invalid hunk header: {line:?}"))?;
    fn parse_range(part: &str) -> Result<(usize, usize)> {
        match part.split_once(',') {
            Some((s, c)) => Ok((
                s.parse()
                    .map_err(|_| format!("invalid hunk range: {part:?}"))?,
                c.parse()
                    .map_err(|_| format!("invalid hunk range: {part:?}"))?,
            )),
            None => Ok((
                part.parse()
                    .map_err(|_| format!("invalid hunk range: {part:?}"))?,
                1,
            )),
        }
    }
    let (old_start, old_count) = parse_range(old_part)?;
    let (new_start, new_count) = parse_range(new_part)?;
    Ok((old_start, old_count, new_start, new_count))
}

struct Parser<'a> {
    lines: Vec<&'a [u8]>,
    idx: usize,
}

impl<'a> Parser<'a> {
    fn line_str(&self, i: usize) -> Result<&'a str> {
        std::str::from_utf8(strip_eol(self.lines[i]))
            .map_err(|_| "patch header is not valid UTF-8".to_string())
    }

    fn parse_hunks(&mut self) -> Result<Vec<Hunk>> {
        let mut hunks = Vec::new();
        loop {
            if self.idx >= self.lines.len() {
                break;
            }
            let header = self.line_str(self.idx)?;
            if !header.starts_with("@@ ") {
                break;
            }
            let (old_start, old_count, _new_start, new_count) = parse_hunk_header(header)?;
            self.idx += 1;
            let mut hunk = Hunk {
                old_start,
                lines: Vec::new(),
            };
            let mut old_seen = 0usize;
            let mut new_seen = 0usize;
            while old_seen < old_count || new_seen < new_count {
                if self.idx >= self.lines.len() {
                    return Err("unexpected end of patch inside hunk".to_string());
                }
                let raw = self.lines[self.idx];
                let line = strip_eol(raw);
                if let Some(rest) = line.strip_prefix(b"\\") {
                    // "\ No newline at end of file"
                    if !rest.starts_with(b" ") && !rest.is_empty() {
                        return Err(format!(
                            "unexpected hunk line: {}",
                            String::from_utf8_lossy(line)
                        ));
                    }
                    if let Some((_, content)) = hunk.lines.last_mut() {
                        if content.ends_with(b"\n") {
                            content.pop();
                        }
                    } else {
                        return Err("newline marker before hunk line".to_string());
                    }
                    self.idx += 1;
                    continue;
                }
                // Keep a trailing CR in hunk content; only the LF is removed
                // for prefix detection.
                let content_line = raw.strip_suffix(b"\n").unwrap_or(raw);
                let (kind, mut content) = if content_line.is_empty() {
                    (' ', Vec::new())
                } else {
                    match content_line[0] {
                        b' ' => (' ', content_line[1..].to_vec()),
                        b'-' => ('-', content_line[1..].to_vec()),
                        b'+' => ('+', content_line[1..].to_vec()),
                        other => {
                            return Err(format!(
                                "unexpected hunk line starting with {:?}",
                                other as char
                            ))
                        }
                    }
                };
                // Restore the line terminator. A bare empty line in a patch
                // is treated as an empty context line.
                if raw.ends_with(b"\n") {
                    content.push(b'\n');
                }
                match kind {
                    ' ' => {
                        old_seen += 1;
                        new_seen += 1;
                    }
                    '-' => old_seen += 1,
                    '+' => new_seen += 1,
                    _ => unreachable!(),
                }
                hunk.lines.push((kind, content));
                self.idx += 1;
            }
            // Optional "\ No newline at end of file" after the last line.
            while self.idx < self.lines.len() {
                let line = strip_eol(self.lines[self.idx]);
                if line.starts_with(b"\\") {
                    if let Some((_, content)) = hunk.lines.last_mut() {
                        if content.ends_with(b"\n") {
                            content.pop();
                        }
                    }
                    self.idx += 1;
                } else {
                    break;
                }
            }
            hunks.push(hunk);
        }
        Ok(hunks)
    }
}

pub fn parse_patch(data: &[u8]) -> Result<PatchSet> {
    let mut parser = Parser {
        lines: split_lines(data),
        idx: 0,
    };
    let mut files: Vec<FilePatch> = Vec::new();
    while parser.idx < parser.lines.len() {
        let line = parser.line_str(parser.idx)?;
        if let Some(rest) = line.strip_prefix("diff --git ") {
            let (a_path, b_path) = parse_header_paths(rest)?;
            validate_repo_relative(&a_path)?;
            validate_repo_relative(&b_path)?;
            parser.idx += 1;
            let mut fp = FilePatch {
                old_path: Some(a_path),
                new_path: Some(b_path),
                old_mode: None,
                new_mode: None,
                rename_from: None,
                rename_to: None,
                copy_from: None,
                copy_to: None,
                hunks: Vec::new(),
            };
            let mut saw_markers = false;
            while parser.idx < parser.lines.len() {
                let pline = parser.line_str(parser.idx)?;
                if pline.starts_with("diff --git ") {
                    break;
                }
                if saw_markers && pline.starts_with("--- ") {
                    break;
                }
                if pline.starts_with("@@ ") {
                    fp.hunks.extend(parser.parse_hunks()?);
                    saw_markers = true;
                    continue;
                }
                if let Some(rest) = pline.strip_prefix("--- ") {
                    fp.old_path = parse_diff_path(rest)?;
                    if parser.idx + 1 >= parser.lines.len() {
                        return Err("missing +++ line in patch".to_string());
                    }
                    let next = parser.line_str(parser.idx + 1)?;
                    let rest = next
                        .strip_prefix("+++ ")
                        .ok_or_else(|| "expected +++ line after ---".to_string())?;
                    fp.new_path = parse_diff_path(rest)?;
                    parser.idx += 2;
                    saw_markers = true;
                    fp.hunks.extend(parser.parse_hunks()?);
                    continue;
                }
                if let Some(rest) = pline.strip_prefix("new file mode ") {
                    fp.old_path = None;
                    fp.new_mode = Some(parse_mode(rest)?);
                } else if let Some(rest) = pline.strip_prefix("deleted file mode ") {
                    fp.new_path = None;
                    fp.old_mode = Some(parse_mode(rest)?);
                } else if let Some(rest) = pline.strip_prefix("old mode ") {
                    fp.old_mode = Some(parse_mode(rest)?);
                } else if let Some(rest) = pline.strip_prefix("new mode ") {
                    fp.new_mode = Some(parse_mode(rest)?);
                } else if let Some(rest) = pline.strip_prefix("rename from ") {
                    let p = parse_rename_path(rest)?;
                    fp.rename_from = Some(p.clone());
                    fp.old_path = Some(p);
                } else if let Some(rest) = pline.strip_prefix("rename to ") {
                    let p = parse_rename_path(rest)?;
                    fp.rename_to = Some(p.clone());
                    fp.new_path = Some(p);
                } else if let Some(rest) = pline.strip_prefix("copy from ") {
                    let p = parse_rename_path(rest)?;
                    fp.copy_from = Some(p);
                } else if let Some(rest) = pline.strip_prefix("copy to ") {
                    let p = parse_rename_path(rest)?;
                    fp.copy_to = Some(p.clone());
                    fp.new_path = Some(p);
                } else if pline.starts_with("GIT binary patch")
                    || pline.starts_with("Binary files ")
                {
                    return Err("binary patches are not supported".to_string());
                } else if let Some(rest) = pline.strip_prefix("index ") {
                    // `index <old>..<new> [mode]`
                    if let Some(mode_str) = rest.split_whitespace().nth(1) {
                        if let Ok(mode) = parse_mode(mode_str) {
                            if fp.old_mode.is_none() {
                                fp.old_mode = Some(mode);
                            }
                            if fp.new_mode.is_none() {
                                fp.new_mode = Some(mode);
                            }
                        }
                    }
                } else if pline.starts_with("similarity index ")
                    || pline.starts_with("dissimilarity index ")
                {
                    // metadata only
                } else if pline.starts_with("\\") {
                    // newline marker (handled with hunks)
                } else if pline.starts_with("literal ")
                    || pline.starts_with("delta ")
                    || pline.starts_with("require to delete ")
                    || pline.starts_with("require to create ")
                {
                    return Err("binary patches are not supported".to_string());
                } else if pline.trim().is_empty() {
                    // ignore trailing blank separator lines
                } else {
                    // Unknown header line; stop reading headers and let the
                    // outer loop try to parse the next section.
                    break;
                }
                parser.idx += 1;
            }
            if !saw_markers && fp.hunks.is_empty() && fp.new_mode.is_none() && fp.old_mode.is_none() && fp.rename_from.is_none() && fp.copy_from.is_none() {
                // It might be a mode-only/rename-only entry with metadata only;
                // accept it if we saw any metadata line above. Otherwise ignore.
            }
            files.push(fp);
        } else if line.starts_with("--- ") {
            if parser.idx + 1 >= parser.lines.len() {
                return Err("missing +++ line in patch".to_string());
            }
            let next = parser.line_str(parser.idx + 1)?;
            if !next.starts_with("+++ ") {
                parser.idx += 1;
                continue;
            }
            let old_path = parse_diff_path(line.strip_prefix("--- ").unwrap())?;
            let new_path = parse_diff_path(next.strip_prefix("+++ ").unwrap())?;
            parser.idx += 2;
            let hunks = parser.parse_hunks()?;
            let old_mode = None;
            let new_mode = None;
            files.push(FilePatch {
                old_path,
                new_path,
                old_mode,
                new_mode,
                rename_from: None,
                rename_to: None,
                copy_from: None,
                copy_to: None,
                hunks,
            });
        } else if line.starts_with("@@ ") {
            return Err("hunk without a file header in patch".to_string());
        } else {
            // Preamble/description or blank line.
            parser.idx += 1;
        }
    }
    if files.is_empty() {
        return Err("patch contains no file changes".to_string());
    }
    Ok(PatchSet { files })
}

fn parse_mode(s: &str) -> Result<u32> {
    u32::from_str_radix(s.trim(), 8).map_err(|_| format!("invalid file mode: {s:?}"))
}

fn is_exec_mode(mode: u32) -> bool {
    mode & 0o111 != 0
}

fn safe_repo_path(root: &Path, rel: &str) -> Result<PathBuf> {
    validate_repo_relative(rel)?;
    let mut out = root.to_path_buf();
    for comp in Path::new(rel).components() {
        if let Component::Normal(p) = comp {
            out.push(p);
        }
    }
    Ok(out)
}

fn apply_hunks(path: &str, content: &[u8], hunks: &[Hunk]) -> Result<Vec<u8>> {
    let mut lines: Vec<Vec<u8>> = content
        .split_inclusive(|&b| b == b'\n')
        .map(|l| l.to_vec())
        .collect();
    let mut delta: isize = 0;
    for hunk in hunks {
        let mut old_block: Vec<Vec<u8>> = Vec::new();
        let mut new_block: Vec<Vec<u8>> = Vec::new();
        for (kind, line) in &hunk.lines {
            match kind {
                ' ' => {
                    old_block.push(line.clone());
                    new_block.push(line.clone());
                }
                '-' => old_block.push(line.clone()),
                '+' => new_block.push(line.clone()),
                other => return Err(format!("internal error: hunk kind {other:?}")),
            }
        }
        let expected: isize = if old_block.is_empty() {
            hunk.old_start as isize + delta
        } else {
            (hunk.old_start as isize - 1) + delta
        };
        if expected < 0 {
            return Err(format!("hunk line number underflow for {path}"));
        }
        let expected = expected as usize;
        let find_from = |start: usize| -> Option<usize> {
            if old_block.is_empty() {
                if start <= lines.len() {
                    return Some(start);
                }
                return None;
            }
            if start + old_block.len() > lines.len() {
                return None;
            }
            lines[start..start + old_block.len()]
                .iter()
                .zip(old_block.iter())
                .all(|(a, b)| a == b)
                .then_some(start)
        };
        let found = if let Some(pos) = find_from(expected) {
            Some(pos)
        } else {
            // Allow line offsets, like git apply (no fuzz).
            let max = lines.len();
            let mut best: Option<(usize, usize)> = None;
            for pos in 0..=max {
                if find_from(pos).is_some() {
                    let dist = pos.abs_diff(expected);
                    if best.map_or(true, |(_, d)| dist < d) {
                        best = Some((pos, dist));
                    }
                }
            }
            best.map(|(pos, _)| pos)
        };
        let pos = found.ok_or_else(|| {
            format!(
                "patch does not apply cleanly: {path}: hunk at old line {} does not match",
                hunk.old_start
            )
        })?;
        let old_len = old_block.len();
        lines.splice(pos..pos + old_len, new_block.iter().cloned());
        delta += new_block.len() as isize - old_len as isize;
    }
    let mut out = Vec::new();
    for line in lines {
        out.extend_from_slice(&line);
    }
    Ok(out)
}

enum FsOp {
    Write {
        path: PathBuf,
        content: Vec<u8>,
        exec: Option<bool>,
    },
    Delete {
        path: PathBuf,
    },
    SetMode {
        path: PathBuf,
        exec: bool,
    },
}

fn existing_executable(meta: &fs::Metadata) -> bool {
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        meta.permissions().mode() & 0o111 != 0
    }
    #[cfg(not(unix))]
    {
        let _ = meta;
        false
    }
}

fn set_executable(path: &Path, exec: bool) -> Result<()> {
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let meta = fs::metadata(path).map_err(|e| format!("stat {}: {e}", path.display()))?;
        let mut mode = meta.permissions().mode();
        if exec {
            mode |= 0o111;
        } else {
            mode &= !0o111;
        }
        fs::set_permissions(path, fs::Permissions::from_mode(mode))
            .map_err(|e| format!("chmod {}: {e}", path.display()))?;
    }
    #[cfg(not(unix))]
    {
        let _ = (path, exec);
    }
    Ok(())
}

/// Applies the parsed patch to the working tree. All hunks and source files
/// are validated and computed before any filesystem writes happen, so a
/// conflict does not leave partial modifications behind.
pub fn apply_patch(root: &Path, patch: &PatchSet) -> Result<()> {
    let mut ops: Vec<FsOp> = Vec::new();
    for fp in &patch.files {
        for mode in [fp.old_mode, fp.new_mode].into_iter().flatten() {
            if mode & 0o170000 != 0o100000 {
                return Err(format!(
                    "unsupported non-regular file mode {mode:o} in patch"
                ));
            }
        }
        let old_rel = fp.old_path.as_deref();
        let new_rel = fp.new_path.as_deref();
        let is_copy = fp.copy_from.is_some();
        let is_rename = fp.rename_from.is_some() && !is_copy;
        let source_rel = if is_copy {
            fp.copy_from.as_deref()
        } else {
            old_rel
        };
        let target_rel = new_rel;
        if is_rename || is_copy {
            if old_rel != source_rel {
                return Err("inconsistent rename/copy header in patch".to_string());
            }
        }
        let mut content = if let Some(rel) = source_rel {
            let path = safe_repo_path(root, rel)?;
            if !path.is_file() {
                return Err(format!("patch source file not found: {rel}"));
            }
            fs::read(&path).map_err(|e| format!("read {}: {e}", path.display()))?
        } else {
            if let Some(rel) = target_rel {
                let path = safe_repo_path(root, rel)?;
                if path.exists() {
                    return Err(format!("patch creates already-existing file: {rel}"));
                }
            }
            Vec::new()
        };
        content = apply_hunks(new_rel.or(old_rel).unwrap_or(""), &content, &fp.hunks)?;

        let old_exec = source_rel
            .and_then(|rel| safe_repo_path(root, rel).ok())
            .and_then(|p| fs::metadata(p).ok())
            .map(|m| existing_executable(&m));
        let new_exec = fp
            .new_mode
            .or(fp.old_mode)
            .map(is_exec_mode)
            .or(old_exec);

        if target_rel.is_none() {
            // Deletion.
            let rel = old_rel.ok_or_else(|| "patch deletes an unnamed file".to_string())?;
            ops.push(FsOp::Delete {
                path: safe_repo_path(root, rel)?,
            });
            continue;
        }
        let new_path = safe_repo_path(root, target_rel.unwrap())?;
        if is_rename || is_copy {
            let from_rel = source_rel.ok_or_else(|| "rename/copy without source".to_string())?;
            let from_path = safe_repo_path(root, from_rel)?;
            if from_path != new_path {
                if new_path.exists() && !is_copy {
                    return Err(format!("rename target already exists: {}", new_path.display()));
                }
                if fp.new_mode.is_none() {
                    // Preserve source mode; no explicit chmod needed.
                }
                if is_rename {
                    ops.push(FsOp::Delete { path: from_path });
                }
            }
        } else if source_rel.is_none() && new_path.exists() {
            return Err(format!("patch creates already-existing file: {}", new_path.display()));
        }

        // Mode-only change with same source and target: avoid rewriting content.
        if fp.hunks.is_empty()
            && source_rel == target_rel
            && fp.old_mode.is_some()
            && fp.new_mode.is_some()
            && old_exec != new_exec
        {
            if old_exec != new_exec {
                ops.push(FsOp::SetMode {
                    path: new_path,
                    exec: new_exec.unwrap_or(false),
                });
            }
            continue;
        }
        let need_write = source_rel != target_rel
            || !fp.hunks.is_empty()
            || fp.new_mode.is_some()
            || fp.old_mode.is_some()
            || source_rel.is_none();
        if need_write {
            let explicit_mode = fp.new_mode.map(is_exec_mode);
            ops.push(FsOp::Write {
                path: new_path,
                content,
                exec: explicit_mode.or_else(|| {
                    if fp.hunks.is_empty() && fp.copy_from.is_some() {
                        None
                    } else {
                        old_exec
                    }
                }),
            });
        }
    }

    for op in ops {
        match op {
            FsOp::Write {
                path,
                content,
                exec,
            } => {
                if let Some(parent) = path.parent() {
                    fs::create_dir_all(parent)
                        .map_err(|e| format!("create {}: {e}", parent.display()))?;
                }
                if path.is_dir() {
                    return Err(format!("cannot write file over directory: {}", path.display()));
                }
                fs::write(&path, content)
                    .map_err(|e| format!("write {}: {e}", path.display()))?;
                if let Some(exec) = exec {
                    set_executable(&path, exec)?;
                }
            }
            FsOp::Delete { path } => {
                if path.is_file() || path.is_symlink() {
                    fs::remove_file(&path)
                        .map_err(|e| format!("remove {}: {e}", path.display()))?;
                } else if path.exists() {
                    return Err(format!("cannot delete non-file: {}", path.display()));
                }
            }
            FsOp::SetMode { path, exec } => set_executable(&path, exec)?,
        }
    }
    Ok(())
}

/// Formats a unified diff (git-style) for a single file between two contents.
/// Returns an empty string when the contents and modes are identical.
pub fn format_file_diff(
    path: &str,
    before: Option<(&[u8], u32)>,
    after: Option<(&[u8], u32)>,
) -> Result<Vec<u8>> {
    let before_present = before.is_some();
    let after_present = after.is_some();
    if !before_present && !after_present {
        return Ok(Vec::new());
    }
    let old_bytes = before.map(|(b, _)| b).unwrap_or(&[]);
    let new_bytes = after.map(|(b, _)| b).unwrap_or(&[]);
    let old_mode = before.map(|(_, m)| m).unwrap_or(0o100644);
    let new_mode = after.map(|(_, m)| m).unwrap_or(0o100644);
    for (present, mode) in [(before_present, old_mode), (after_present, new_mode)] {
        if present && mode & 0o170000 != 0o100000 {
            return Err(format!(
                "non-regular file changes are not supported in patch export: {path}"
            ));
        }
    }
    if old_bytes == new_bytes && old_mode == new_mode && before_present && after_present {
        return Ok(Vec::new());
    }
    if old_bytes.contains(&0) || new_bytes.contains(&0) {
        return Err(format!(
            "binary file changes are not supported in patch export: {path}"
        ));
    }
    let mode = |m: u32| -> &'static str {
        match m & 0o170000 {
            0o120000 => "120000",
            0o160000 => "160000",
            _ => {
                if m & 0o111 != 0 {
                    "100755"
                } else {
                    "100644"
                }
            }
        }
    };
    let mut out = Vec::new();
    out.extend_from_slice(format!("diff --git a/{path} b/{path}\n").as_bytes());
    if !before_present {
        out.extend_from_slice(format!("new file mode {}\n", mode(new_mode)).as_bytes());
    } else if !after_present {
        out.extend_from_slice(format!("deleted file mode {}\n", mode(old_mode)).as_bytes());
    } else if old_mode != new_mode {
        out.extend_from_slice(format!("old mode {}\n", mode(old_mode)).as_bytes());
        out.extend_from_slice(format!("new mode {}\n", mode(new_mode)).as_bytes());
        if old_bytes == new_bytes {
            return Ok(out);
        }
    }
    let old_ref = if before_present {
        format!("a/{path}")
    } else {
        "/dev/null".to_string()
    };
    let new_ref = if after_present {
        format!("b/{path}")
    } else {
        "/dev/null".to_string()
    };
    out.extend_from_slice(format!("--- {old_ref}\n+++ {new_ref}\n").as_bytes());
    if old_bytes == new_bytes {
        return Ok(out);
    }
    let hunks = unified_diff_hunks(
        Diff::new(BStr::new(old_bytes), BStr::new(new_bytes)),
        3,
        LineCompareMode::Exact,
    );
    for hunk in hunks {
        let lcount = hunk.left_line_range.end - hunk.left_line_range.start;
        let rcount = hunk.right_line_range.end - hunk.right_line_range.start;
        let lstart = if lcount == 0 {
            hunk.left_line_range.start
        } else {
            hunk.left_line_range.start + 1
        };
        let rstart = if rcount == 0 {
            hunk.right_line_range.start
        } else {
            hunk.right_line_range.start + 1
        };
        out.extend_from_slice(format!("@@ -{lstart},{lcount} +{rstart},{rcount} @@\n").as_bytes());
        for (kind, tokens) in &hunk.lines {
            let prefix = match kind {
                DiffLineType::Context => ' ',
                DiffLineType::Removed => '-',
                DiffLineType::Added => '+',
            };
            let mut line_bytes = Vec::new();
            for (_, tok) in tokens {
                line_bytes.extend_from_slice(tok);
            }
            // Tokens from unzip_diff_hunks_to_lines are split into words, but
            // concatenating them reconstructs the original line.
            if line_bytes.is_empty() {
                line_bytes.push(b'\n');
            }
            out.push(prefix as u8);
            if line_bytes.ends_with(b"\n") {
                out.extend_from_slice(&line_bytes);
            } else {
                out.extend_from_slice(&line_bytes);
                out.extend_from_slice(b"\n\\ No newline at end of file\n");
            }
        }
    }
    Ok(out)
}
