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
pub struct BinaryBlock {
    pub is_delta: bool,
    pub payload: Vec<u8>,
}

#[derive(Debug, Clone)]
pub struct BinaryPatch {
    pub forward: BinaryBlock,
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
    pub binary: Option<BinaryPatch>,
}

#[derive(Debug, Clone)]
pub struct PatchSet {
    pub files: Vec<FilePatch>,
    /// Optional description text before the first diff section (quahog/quilt
    /// style patch preamble).
    pub description: String,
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
                    b'a' => out.push(0x07),
                    b'b' => out.push(0x08),
                    b'n' => out.push(b'\n'),
                    b't' => out.push(b'\t'),
                    b'r' => out.push(b'\r'),
                    b'f' => out.push(0x0c),
                    b'v' => out.push(0x0b),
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

fn split_quoted_token(raw: &str) -> Result<(&str, &str)> {
    if !raw.starts_with('"') {
        return Err(format!("expected quoted path token, got {raw:?}"));
    }
    let bytes = raw.as_bytes();
    let mut end = 1usize;
    let mut escaped = false;
    while end < bytes.len() {
        let b = bytes[end];
        if escaped {
            escaped = false;
        } else if b == b'\\' {
            escaped = true;
        } else if b == b'"' {
            end += 1;
            return Ok((&raw[..end], &raw[end..]));
        }
        end += 1;
    }
    Err(format!("unterminated quoted path in patch: {raw:?}"))
}

/// Parses a path from a `---`/`+++` line. `-p1` is applied.
fn parse_diff_path(raw: &str) -> Result<Option<String>> {
    let token = if raw.starts_with('"') {
        let (tok, _rest) = split_quoted_token(raw)?;
        tok
    } else {
        raw.split('\t').next().unwrap_or(raw)
    };
    let decoded = parse_unquoted(token)?;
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
    let decoded = parse_unquoted(raw)?;
    validate_repo_relative(&decoded)?;
    Ok(decoded)
}

fn strip_git_prefix(token: &str, prefix: &str) -> Result<String> {
    let decoded = parse_unquoted(token)?;
    let stripped = decoded
        .strip_prefix(prefix)
        .ok_or_else(|| format!("expected {prefix:?} prefix in diff --git header: {decoded:?}"))?;
    let stripped = stripped.to_string();
    validate_repo_relative(&stripped)?;
    Ok(stripped)
}

fn parse_header_paths(rest: &str) -> Result<(String, String)> {
    // `diff --git a/<old> b/<new>`. Paths containing whitespace or special
    // characters may be C-quoted by git.
    if rest.starts_with('"') {
        let (t1, after) = split_quoted_token(rest)?;
        let after = after
            .strip_prefix(' ')
            .ok_or_else(|| format!("cannot parse diff --git header: {rest:?}"))?;
        let (t2, _) = if after.starts_with('"') {
            split_quoted_token(after)?
        } else {
            (after, "")
        };
        return Ok((strip_git_prefix(t1, "a/")?, strip_git_prefix(t2, "b/")?));
    }
    let rest = rest.trim_end();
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
    let (a, b) = if let Some((a, b)) = candidates.iter().find(|(a, b)| a == b) {
        (a.clone(), b.clone())
    } else if let Some((a, b)) = candidates.first() {
        (a.clone(), b.clone())
    } else {
        return Err(format!("cannot parse diff --git header: {rest:?}"));
    };
    validate_repo_relative(&a)?;
    validate_repo_relative(&b)?;
    Ok((a, b))
}

fn quote_git_path(path: &str) -> String {
    let needs_quote = path.bytes().any(|b| {
        b < 0x20 || b == 0x7f || b == b'"' || b == b'\\' || b == b' ' || b >= 0x80
    });
    if !needs_quote {
        return path.to_string();
    }
    let mut out = String::from("\"");
    for b in path.bytes() {
        match b {
            b'\n' => out.push_str("\\n"),
            b'\r' => out.push_str("\\r"),
            b'\t' => out.push_str("\\t"),
            b'"' => out.push_str("\\\""),
            b'\\' => out.push_str("\\\\"),
            0x20..=0x7e => out.push(b as char),
            _ => out.push_str(&format!("\\{:03o}", b)),
        }
    }
    out.push('"');
    out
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

    fn parse_binary_patch(&mut self) -> Result<BinaryPatch> {
        let mut blocks = Vec::new();
        loop {
            while self.idx < self.lines.len() && strip_eol(self.lines[self.idx]).is_empty() {
                self.idx += 1;
            }
            if self.idx >= self.lines.len() {
                break;
            }
            let line = self.line_str(self.idx)?.to_string();
            let (is_delta, size_str) = if let Some(rest) = line.strip_prefix("literal ") {
                (false, rest)
            } else if let Some(rest) = line.strip_prefix("delta ") {
                (true, rest)
            } else {
                break;
            };
            let size: usize = size_str
                .trim()
                .parse()
                .map_err(|_| format!("invalid binary patch size: {line:?}"))?;
            self.idx += 1;
            let mut compressed = Vec::new();
            while self.idx < self.lines.len() {
                let l = strip_eol(self.lines[self.idx]);
                if l.is_empty() {
                    self.idx += 1;
                    break;
                }
                if l.starts_with(b"diff --git ")
                    || l.starts_with(b"literal ")
                    || l.starts_with(b"delta ")
                {
                    break;
                }
                compressed.extend_from_slice(&decode_binary_line(l)?);
                self.idx += 1;
            }
            let payload = inflate_exact(&compressed, size)?;
            blocks.push(BinaryBlock { is_delta, payload });
        }
        let mut iter = blocks.into_iter();
        let forward = iter
            .next()
            .ok_or_else(|| "GIT binary patch without literal/delta block".to_string())?;
        Ok(BinaryPatch { forward })
    }
}

const BASE85: &[u8; 85] =
    b"0123456789ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz!#$%&()*+-;<=>?@^_`{|}~";

fn base85_decode_char(c: u8) -> Result<u32> {
    BASE85
        .iter()
        .position(|&b| b == c)
        .map(|p| p as u32)
        .ok_or_else(|| format!("invalid base85 character: {:?}", c as char))
}

fn decode_binary_line(line: &[u8]) -> Result<Vec<u8>> {
    if line.is_empty() {
        return Err("empty binary patch data line".to_string());
    }
    let n = match line[0] {
        b'A'..=b'Z' => (line[0] - b'A' + 1) as usize,
        b'a'..=b'z' => (line[0] - b'a' + 27) as usize,
        _ => return Err(format!("invalid binary patch line length: {:?}", line[0] as char)),
    };
    let groups = n.div_ceil(4);
    if line.len() != 1 + groups * 5 {
        return Err(format!(
            "invalid binary patch line length: expected {} bytes, got {}",
            1 + groups * 5,
            line.len()
        ));
    }
    let mut out = Vec::with_capacity(n);
    let mut idx = 1;
    for g in 0..groups {
        let mut acc: u64 = 0;
        for j in 0..5 {
            let d = base85_decode_char(line[idx + j])? as u64;
            acc = acc * 85 + d;
        }
        idx += 5;
        if acc > u32::MAX as u64 {
            return Err("invalid base85 value in binary patch".to_string());
        }
        let bytes = (acc as u32).to_be_bytes();
        let take = (n - g * 4).min(4);
        out.extend_from_slice(&bytes[..take]);
    }
    Ok(out)
}

fn encode_binary_line(chunk: &[u8]) -> String {
    let n = chunk.len();
    let len_char = if n <= 26 {
        (b'A' + n as u8 - 1) as char
    } else {
        (b'a' + n as u8 - 27) as char
    };
    let mut s = String::new();
    s.push(len_char);
    for group in chunk.chunks(4) {
        let mut acc: u32 = 0;
        for i in 0..4 {
            acc <<= 8;
            if i < group.len() {
                acc |= group[i] as u32;
            }
        }
        let mut digits = [0u8; 5];
        let mut v = acc;
        for i in (0..5).rev() {
            digits[i] = (v % 85) as u8;
            v /= 85;
        }
        for d in digits {
            s.push(BASE85[d as usize] as char);
        }
    }
    s
}

fn deflate_bytes(data: &[u8]) -> Result<Vec<u8>> {
    let mut out = vec![0u8; zlib_rs::compress_bound(data.len()).max(16)];
    let (compressed, rc) =
        zlib_rs::compress_slice(&mut out, data, zlib_rs::DeflateConfig::default());
    if rc != zlib_rs::ReturnCode::Ok {
        return Err(format!("zlib compression failed: {rc:?}"));
    }
    Ok(compressed.to_vec())
}

fn inflate_exact(compressed: &[u8], size: usize) -> Result<Vec<u8>> {
    if size == 0 {
        return Ok(Vec::new());
    }
    let mut out = vec![0u8; size];
    let (decoded, rc) =
        zlib_rs::decompress_slice(&mut out, compressed, zlib_rs::InflateConfig::default());
    if rc != zlib_rs::ReturnCode::Ok && rc != zlib_rs::ReturnCode::StreamEnd {
        return Err(format!("zlib decompression failed: {rc:?}"));
    }
    if decoded.len() != size {
        return Err(format!(
            "binary patch payload size mismatch: expected {size}, got {}",
            decoded.len()
        ));
    }
    Ok(decoded.to_vec())
}

fn encode_binary_blocks(forward: &[u8], reverse: &[u8]) -> Result<Vec<u8>> {
    let mut out = b"GIT binary patch\n".to_vec();
    for data in [forward, reverse] {
        let compressed = deflate_bytes(data)?;
        out.extend_from_slice(format!("literal {}\n", data.len()).as_bytes());
        for chunk in compressed.chunks(52) {
            out.extend_from_slice(encode_binary_line(chunk).as_bytes());
            out.push(b'\n');
        }
        out.push(b'\n');
    }
    Ok(out)
}

fn read_delta_size(data: &[u8], pos: &mut usize) -> Result<usize> {
    let mut size: u64 = 0;
    let mut shift: u32 = 0;
    loop {
        if *pos >= data.len() {
            return Err("truncated delta header".to_string());
        }
        let b = data[*pos];
        *pos += 1;
        let part = ((b & 0x7f) as u64)
            .checked_shl(shift)
            .ok_or_else(|| "delta size overflow".to_string())?;
        size = size
            .checked_add(part)
            .ok_or_else(|| "delta size overflow".to_string())?;
        if b & 0x80 == 0 {
            break;
        }
        shift += 7;
        if shift >= 64 {
            return Err("invalid delta header".to_string());
        }
    }
    usize::try_from(size).map_err(|_| "delta size too large".to_string())
}

fn apply_git_delta(base: &[u8], delta: &[u8]) -> Result<Vec<u8>> {
    let mut pos = 0usize;
    let expected_old = read_delta_size(delta, &mut pos)?;
    if expected_old != base.len() {
        return Err(format!(
            "binary delta base size mismatch: expected {expected_old}, got {}",
            base.len()
        ));
    }
    let expected_new = read_delta_size(delta, &mut pos)?;
    let mut out = Vec::with_capacity(expected_new.min(1024 * 1024));
    while pos < delta.len() {
        let cmd = delta[pos];
        pos += 1;
        if cmd & 0x80 != 0 {
            let mut off: usize = 0;
            let mut size: usize = 0;
            for i in 0..4 {
                if cmd & (1 << i) != 0 {
                    if pos >= delta.len() {
                        return Err("truncated delta copy offset".to_string());
                    }
                    off |= (delta[pos] as usize) << (8 * i);
                    pos += 1;
                }
            }
            for i in 0..3 {
                if cmd & (1 << (4 + i)) != 0 {
                    if pos >= delta.len() {
                        return Err("truncated delta copy size".to_string());
                    }
                    size |= (delta[pos] as usize) << (8 * i);
                    pos += 1;
                }
            }
            if size == 0 {
                size = 0x10000;
            }
            let end = off
                .checked_add(size)
                .ok_or_else(|| "delta copy range overflow".to_string())?;
            if end > base.len() {
                return Err("delta copy range out of bounds".to_string());
            }
            out.extend_from_slice(&base[off..end]);
        } else if cmd != 0 {
            let n = cmd as usize;
            if pos + n > delta.len() {
                return Err("truncated delta literal".to_string());
            }
            out.extend_from_slice(&delta[pos..pos + n]);
            pos += n;
        } else {
            return Err("invalid delta opcode 0".to_string());
        }
    }
    if out.len() != expected_new {
        return Err(format!(
            "delta result size mismatch: expected {expected_new}, got {}",
            out.len()
        ));
    }
    Ok(out)
}

pub fn parse_patch(data: &[u8]) -> Result<PatchSet> {
    let all_lines = split_lines(data);
    let mut section_start = None;
    for i in 0..all_lines.len() {
        let l = strip_eol(all_lines[i]);
        if l.starts_with(b"diff --git ")
            || (l.starts_with(b"--- ")
                && i + 1 < all_lines.len()
                && strip_eol(all_lines[i + 1]).starts_with(b"+++ "))
        {
            section_start = Some(i);
            break;
        }
    }
    let preamble_bytes: Vec<u8> = match section_start {
        Some(i) => all_lines[..i].concat(),
        None => data.to_vec(),
    };
    let description = String::from_utf8(preamble_bytes)
        .map_err(|_| "patch description preamble is not UTF-8".to_string())?
        .trim_end()
        .to_string();
    let mut parser = Parser {
        lines: all_lines,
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
                binary: None,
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
                } else if pline == "GIT binary patch" {
                    parser.idx += 1;
                    fp.binary = Some(parser.parse_binary_patch()?);
                    break;
                } else if pline.starts_with("Binary files ") {
                    return Err(
                        "binary diff has no patch data (use a binary diff such as git diff --binary)"
                            .to_string(),
                    );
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
                } else if pline.starts_with("require to delete ")
                    || pline.starts_with("require to create ")
                {
                    return Err("unsupported binary patch format".to_string());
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
                binary: None,
            });
        } else if line.starts_with("@@ ") {
            return Err("hunk without a file header in patch".to_string());
        } else if line == "GIT binary patch" {
            return Err("binary patch has no diff --git file header".to_string());
        } else {
            // Preamble/description or blank line.
            parser.idx += 1;
        }
    }
    // A patch with no file sections represents an empty diff; its preamble
    // (if any) is preserved as the commit description body.
    Ok(PatchSet { files, description })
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
        symlink: bool,
    },
    Delete {
        path: PathBuf,
    },
    SetMode {
        path: PathBuf,
        exec: bool,
    },
}

fn read_symlink_target(path: &Path) -> Result<Vec<u8>> {
    let target = fs::read_link(path).map_err(|e| format!("read symlink {}: {e}", path.display()))?;
    #[cfg(unix)]
    {
        use std::os::unix::ffi::OsStrExt;
        Ok(target.as_os_str().as_bytes().to_vec())
    }
    #[cfg(not(unix))]
    {
        Ok(target.to_string_lossy().into_owned().into_bytes())
    }
}

fn write_symlink(path: &Path, target: &[u8]) -> Result<()> {
    #[cfg(unix)]
    {
        use std::ffi::OsStr;
        use std::os::unix::ffi::OsStrExt;
        let target = OsStr::from_bytes(target);
        std::os::unix::fs::symlink(target, path)
            .map_err(|e| format!("create symlink {}: {e}", path.display()))
    }
    #[cfg(not(unix))]
    {
        let _ = (path, target);
        Err(format!(
            "symlink patches are not supported on this platform: {}",
            path.display()
        ))
    }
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
            let kind = mode & 0o170000;
            if kind != 0o100000 && kind != 0o120000 {
                return Err(format!(
                    "unsupported file mode {mode:o} in patch (only regular files and symlinks are supported)"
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
        let exists_lstat = |p: &Path| fs::symlink_metadata(p).is_ok();
        if source_rel.is_none() {
            if let Some(rel) = target_rel {
                let path = safe_repo_path(root, rel)?;
                if exists_lstat(&path) {
                    return Err(format!("patch creates already-existing file: {rel}"));
                }
            }
        }
        let (mut content, source_is_symlink, old_exec) = if let Some(rel) = source_rel {
            let path = safe_repo_path(root, rel)?;
            let meta = fs::symlink_metadata(&path)
                .map_err(|_| format!("patch source file not found: {rel}"))?;
            if meta.is_dir() {
                return Err(format!("patch source is a directory: {rel}"));
            }
            if meta.file_type().is_symlink() {
                (
                    read_symlink_target(&path)?,
                    true,
                    Some(false),
                )
            } else {
                (
                    fs::read(&path).map_err(|e| format!("read {}: {e}", path.display()))?,
                    false,
                    Some(existing_executable(&meta)),
                )
            }
        } else {
            (Vec::new(), false, None)
        };
        if let Some(binary) = &fp.binary {
            if !fp.hunks.is_empty() {
                return Err("patch mixes binary and text hunks".to_string());
            }
            content = if binary.forward.is_delta {
                apply_git_delta(&content, &binary.forward.payload)?
            } else {
                binary.forward.payload.clone()
            };
        } else {
            content = apply_hunks(new_rel.or(old_rel).unwrap_or(""), &content, &fp.hunks)?;
        }

        let new_is_symlink = match fp.new_mode {
            Some(m) => m & 0o170000 == 0o120000,
            None => source_is_symlink,
        };
        let new_exec = match fp.new_mode {
            Some(m) => Some(is_exec_mode(m) && m & 0o170000 != 0o120000),
            None => match fp.old_mode {
                Some(m) => Some(is_exec_mode(m) && m & 0o170000 != 0o120000),
                None => old_exec,
            },
        };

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
                if exists_lstat(&new_path) {
                    return Err(format!(
                        "rename/copy target already exists: {}",
                        new_path.display()
                    ));
                }
                if fp.new_mode.is_none() {
                    // Preserve source mode; no explicit chmod needed.
                }
                if is_rename {
                    ops.push(FsOp::Delete { path: from_path });
                }
            }
        }

        // Mode-only change with same source and target: avoid rewriting content.
        if fp.hunks.is_empty()
            && source_rel == target_rel
            && !source_is_symlink
            && !new_is_symlink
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
            || fp.binary.is_some()
            || fp.new_mode.is_some()
            || fp.old_mode.is_some()
            || source_rel.is_none()
            || source_is_symlink != new_is_symlink;
        if need_write {
            let explicit_mode = fp
                .new_mode
                .map(|m| is_exec_mode(m) && m & 0o170000 != 0o120000);
            ops.push(FsOp::Write {
                path: new_path,
                content,
                exec: if new_is_symlink { None } else { explicit_mode.or(old_exec) },
                symlink: new_is_symlink,
            });
        }
    }

    let mut deletes = Vec::new();
    let mut writes = Vec::new();
    for op in ops {
        match op {
            FsOp::Delete { .. } => deletes.push(op),
            other => writes.push(other),
        }
    }
    // Apply removals first so file<->directory and case-only type changes can
    // be represented on the filesystem.
    for op in deletes {
        if let FsOp::Delete { path } = op {
            let is_file = fs::symlink_metadata(&path)
                .map(|m| m.file_type().is_file() || m.file_type().is_symlink())
                .unwrap_or(false);
            if is_file {
                fs::remove_file(&path)
                    .map_err(|e| format!("remove {}: {e}", path.display()))?;
                // Prune now-empty parent directories (e.g. dir/ -> file).
                let mut parent = path.parent().map(Path::to_path_buf);
                while let Some(dir) = parent {
                    if dir == root || !dir.starts_with(root) {
                        break;
                    }
                    if fs::remove_dir(&dir).is_err() {
                        break;
                    }
                    parent = dir.parent().map(Path::to_path_buf);
                }
            } else if fs::symlink_metadata(&path).is_ok() {
                return Err(format!("cannot delete non-file: {}", path.display()));
            }
        }
    }
    for op in writes {
        match op {
            FsOp::Write {
                path,
                content,
                exec,
                symlink,
            } => {
                if let Ok(meta) = fs::symlink_metadata(&path) {
                    if meta.is_dir() && !meta.file_type().is_symlink() {
                        // The directory may have become empty after deletions.
                        fs::remove_dir(&path).map_err(|_| {
                            format!("cannot write file over directory: {}", path.display())
                        })?;
                    } else if symlink || meta.file_type().is_symlink() {
                        fs::remove_file(&path)
                            .map_err(|e| format!("remove old path {}: {e}", path.display()))?;
                    }
                }
                if let Some(parent) = path.parent() {
                    fs::create_dir_all(parent)
                        .map_err(|e| format!("create {}: {e}", parent.display()))?;
                }
                if symlink {
                    write_symlink(&path, &content)?;
                } else {
                    fs::write(&path, content)
                        .map_err(|e| format!("write {}: {e}", path.display()))?;
                    if let Some(exec) = exec {
                        set_executable(&path, exec)?;
                    }
                }
            }
            FsOp::SetMode { path, exec } => set_executable(&path, exec)?,
            FsOp::Delete { .. } => unreachable!(),
        }
    }
    Ok(())
}

/// Formats a standard git-style diff for a single file between two sides.
/// Returns an empty byte vector when nothing differs.
///
/// `before`/`after` are `(content bytes, file mode, blob hash hex)`.
pub fn format_file_diff(
    path: &str,
    before: Option<(&[u8], u32, &str)>,
    after: Option<(&[u8], u32, &str)>,
) -> Result<Vec<u8>> {
    let before_present = before.is_some();
    let after_present = after.is_some();
    if !before_present && !after_present {
        return Ok(Vec::new());
    }
    let old_bytes = before.map(|(b, _, _)| b).unwrap_or(&[]);
    let new_bytes = after.map(|(b, _, _)| b).unwrap_or(&[]);
    let old_mode = before.map(|(_, m, _)| m).unwrap_or(0o100644);
    let new_mode = after.map(|(_, m, _)| m).unwrap_or(0o100644);
    for (present, mode) in [(before_present, old_mode), (after_present, new_mode)] {
        let kind = mode & 0o170000;
        if present && kind != 0o100000 && kind != 0o120000 {
            return Err(format!(
                "non-regular file changes are not supported in patch export: {path}"
            ));
        }
    }
    if old_bytes == new_bytes && old_mode == new_mode && before_present && after_present {
        return Ok(Vec::new());
    }
    let is_binary =
        (before_present && old_bytes.contains(&0)) || (after_present && new_bytes.contains(&0));
    let mode_str = |m: u32| -> &'static str {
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
    let old_hash = before.map(|(_, _, h)| h).unwrap_or("");
    let new_hash = after.map(|(_, _, h)| h).unwrap_or("");
    let zero_hash = {
        let len = if !old_hash.is_empty() {
            old_hash.len()
        } else if !new_hash.is_empty() {
            new_hash.len()
        } else {
            40
        };
        "0".repeat(len)
    };
    let mut out = Vec::new();
    out.extend_from_slice(
        format!(
            "diff --git {} {}\n",
            quote_git_path(&format!("a/{path}")),
            quote_git_path(&format!("b/{path}"))
        )
        .as_bytes(),
    );
    if !before_present {
        out.extend_from_slice(format!("new file mode {}\n", mode_str(new_mode)).as_bytes());
    } else if !after_present {
        out.extend_from_slice(format!("deleted file mode {}\n", mode_str(old_mode)).as_bytes());
    } else if old_mode != new_mode {
        out.extend_from_slice(format!("old mode {}\n", mode_str(old_mode)).as_bytes());
        out.extend_from_slice(format!("new mode {}\n", mode_str(new_mode)).as_bytes());
    }
    if before_present && after_present {
        if old_mode == new_mode {
            out.extend_from_slice(
                format!("index {old_hash}..{new_hash} {}\n", mode_str(new_mode)).as_bytes(),
            );
        } else if old_bytes != new_bytes {
            out.extend_from_slice(format!("index {old_hash}..{new_hash}\n").as_bytes());
        } else {
            return Ok(out);
        }
    } else if before_present {
        out.extend_from_slice(format!("index {old_hash}..{zero_hash}\n").as_bytes());
    } else {
        out.extend_from_slice(format!("index {zero_hash}..{new_hash}\n").as_bytes());
    }
    if is_binary {
        out.extend_from_slice(&encode_binary_blocks(new_bytes, old_bytes)?);
        return Ok(out);
    }
    let ref_path = |prefix: &str| -> String { quote_git_path(&format!("{prefix}/{path}")) };
    let old_ref = if before_present {
        ref_path("a")
    } else {
        "/dev/null".to_string()
    };
    let new_ref = if after_present {
        ref_path("b")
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
    let range = |start: usize, count: usize| -> String {
        if count == 1 {
            format!("{start}")
        } else {
            format!("{start},{count}")
        }
    };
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
        out.extend_from_slice(
            format!(
                "@@ -{} +{} @@\n",
                range(lstart, lcount),
                range(rstart, rcount)
            )
            .as_bytes(),
        );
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
