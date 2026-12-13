use std::env;
use std::fs;
use std::path::{Component, Path, PathBuf};
use std::process::Command;
use std::time::{SystemTime, UNIX_EPOCH};

const BASIC_TEMPLATE: &str = r#"commit_id ++ " " ++ change_id ++ " " ++ empty ++ " " ++ parents.map(|c| c.commit_id()).join(" ") ++ "\n""#;

type Result<T> = std::result::Result<T, String>;

#[derive(Debug, Clone)]
struct CommitInfo {
    commit_id: String,
    change_id: String,
    empty: bool,
    parents: Vec<String>,
}

#[derive(Debug, Clone)]
enum EntryKind {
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
struct Entry {
    line: String,
    kind: EntryKind,
}

struct Ctx {
    root: PathBuf,
}

impl Ctx {
    fn jj_bytes(&self, args: &[&str], ignore_working_copy: bool) -> Result<Vec<u8>> {
        let mut cmd = Command::new("jj");
        if ignore_working_copy {
            cmd.arg("--ignore-working-copy");
        }
        cmd.args(args).current_dir(&self.root);
        let output = cmd
            .output()
            .map_err(|e| format!("failed to run jj: {e}"))?;
        if !output.status.success() {
            return Err(format!(
                "jj {} failed:\n{}",
                args.join(" "),
                String::from_utf8_lossy(&output.stderr).trim()
            ));
        }
        Ok(output.stdout)
    }

    fn jj_string(&self, args: &[&str], ignore_working_copy: bool) -> Result<String> {
        let bytes = self.jj_bytes(args, ignore_working_copy)?;
        Ok(String::from_utf8_lossy(&bytes).to_string())
    }

    fn get_basic(&self, rev: &str, ignore_working_copy: bool) -> Result<CommitInfo> {
        let raw = self.jj_string(
            &[
                "log",
                "--no-graph",
                "-r",
                rev,
                "-T",
                BASIC_TEMPLATE,
            ],
            ignore_working_copy,
        )?;
        let first_line = raw
            .lines()
            .find(|l| !l.trim().is_empty())
            .ok_or_else(|| format!("could not resolve revision '{rev}'"))?;
        let parts: Vec<&str> = first_line.split_whitespace().collect();
        if parts.len() < 3 {
            return Err(format!("unexpected jj log output: {first_line:?}"));
        }
        let commit_id = parts[0].to_string();
        let change_id = parts[1].to_string();
        let empty = match parts[2] {
            "true" => true,
            "false" => false,
            other => return Err(format!("unexpected empty value from jj: {other}")),
        };
        let parents = parts[3..].iter().map(|s| s.to_string()).collect();
        Ok(CommitInfo {
            commit_id,
            change_id,
            empty,
            parents,
        })
    }

    fn get_desc(&self, rev: &str, ignore_working_copy: bool) -> Result<String> {
        let raw = self.jj_string(
            &[
                "log",
                "--no-graph",
                "-r",
                rev,
                "-T",
                "description.first_line()",
            ],
            ignore_working_copy,
        )?;
        Ok(raw.trim_end_matches(['\n', '\r']).to_string())
    }

    fn resolve_rev(&self, rev: &str) -> Result<String> {
        let raw = self.jj_string(
            &["log", "--no-graph", "-r", rev, "-T", "commit_id"],
            false,
        )?;
        let lines: Vec<&str> = raw
            .lines()
            .map(str::trim)
            .filter(|l| !l.is_empty())
            .collect();
        if lines.len() != 1 {
            return Err(format!(
                "revision '{rev}' resolved to {} commits (expected exactly 1)",
                lines.len()
            ));
        }
        Ok(lines[0].to_string())
    }
}

fn main() {
    if let Err(err) = run() {
        eprintln!("jjpatch: {err}");
        std::process::exit(1);
    }
}

fn usage() -> String {
    "usage:\n  jjpatch apply [--series <path>] [--base <rev>]\n  jjpatch pop [--series <path>]\n  jjpatch status [--series <path>]\n  jjpatch eval '<directive>'\n  jjpatch vendor <dir> <repo[@<rev>]>\n  jjpatch exec <shell command...>".to_string()
}

fn run() -> Result<()> {
    let args: Vec<String> = env::args().skip(1).collect();
    if args.is_empty() || args[0] == "-h" || args[0] == "--help" {
        println!("{}", usage());
        return Ok(());
    }
    if args[0] == "-V" || args[0] == "--version" {
        println!("jjpatch {}", env!("CARGO_PKG_VERSION"));
        return Ok(());
    }
    let command = args[0].as_str();
    if command == "eval" || command == "vendor" || command == "exec" {
        if args.iter().skip(1).any(|a| a == "-h" || a == "--help") {
            println!("{}", usage());
            return Ok(());
        }
        let root_raw = Command::new("jj")
            .arg("root")
            .output()
            .map_err(|e| format!("failed to run jj: {e}"))?;
        if !root_raw.status.success() {
            return Err(format!(
                "not inside a jj repository: {}",
                String::from_utf8_lossy(&root_raw.stderr).trim()
            ));
        }
        let root = PathBuf::from(String::from_utf8_lossy(&root_raw.stdout).trim());
        let ctx = Ctx { root };
        if command == "eval" {
            if args.len() < 2 {
                return Err(format!("usage: jjpatch eval '<directive>'\n{}", usage()));
            }
            let directive = args[1..].join(" ");
            return cmd_eval(&ctx, &directive);
        }
        if command == "vendor" {
            if args.len() != 3 {
                return Err(format!(
                    "usage: jjpatch vendor <dir> <repo[@<rev>]>\n{}",
                    usage()
                ));
            }
            let directive = format!("[VENDOR] {} {}", args[1], args[2]);
            return cmd_eval(&ctx, &directive);
        } else {
            if args.len() < 2 {
                return Err(format!(
                    "usage: jjpatch exec <shell command...>\n{}",
                    usage()
                ));
            }
            let shell_cmd = args[1..].join(" ");
            let directive = format!("[EXEC] {shell_cmd}");
            return cmd_eval(&ctx, &directive);
        }
    }
    let mut series_opt: Option<String> = None;
    let mut base_opt: Option<String> = None;
    let mut i = 1;
    while i < args.len() {
        match args[i].as_str() {
            "--series" => {
                i += 1;
                series_opt = Some(
                    args.get(i)
                        .ok_or_else(|| "--series requires a path".to_string())?
                        .clone(),
                );
            }
            "--base" if command == "apply" => {
                i += 1;
                base_opt = Some(
                    args.get(i)
                        .ok_or_else(|| "--base requires a revision".to_string())?
                        .clone(),
                );
            }
            "-h" | "--help" => {
                println!("{}", usage());
                return Ok(());
            }
            other => return Err(format!("unknown argument: {other}\n{}", usage())),
        }
        i += 1;
    }

    let root_raw = Command::new("jj")
        .arg("root")
        .output()
        .map_err(|e| format!("failed to run jj: {e}"))?;
    if !root_raw.status.success() {
        return Err(format!(
            "not inside a jj repository: {}",
            String::from_utf8_lossy(&root_raw.stderr).trim()
        ));
    }
    let root = PathBuf::from(String::from_utf8_lossy(&root_raw.stdout).trim());
    let ctx = Ctx { root };

    match command {
        "apply" => cmd_apply(&ctx, series_opt.as_deref(), base_opt.as_deref()),
        "pop" => cmd_pop(&ctx, series_opt.as_deref()),
        "status" => cmd_status(&ctx, series_opt.as_deref()),
        other => Err(format!("unknown command: {other}\n{}", usage())),
    }
}

fn cmd_eval(ctx: &Ctx, directive: &str) -> Result<()> {
    let entry = parse_directive(directive)?;
    eval_entry(ctx, &entry)
}

// Evaluate one series directive into its own jj commit on top of the current
// working copy. If @ is an ordinary empty working-copy commit, reuse it;
// otherwise create a new empty child commit first.
fn eval_entry(ctx: &Ctx, entry: &Entry) -> Result<()> {
    let at = ctx.get_basic("@", false)?;
    let at_desc = ctx.get_desc("@", true)?;
    let base_op = ctx
        .jj_string(
            &["op", "log", "--no-graph", "--limit", "1", "-T", "id"],
            true,
        )?
        .trim()
        .to_string();
    let result = (|| -> Result<()> {
        let reuse_current = at.empty && at.parents.len() == 1 && !is_marker(&at_desc);
        if !reuse_current {
            let parent = at.commit_id.clone();
            ctx.jj_string(&["new", "--insert-after", &parent], false)?;
        }
        apply_entry(ctx, &ctx.root, entry)?;
        ctx.jj_string(&["describe", "-m", &entry.line], false)?;
        Ok(())
    })();
    match result {
        Ok(()) => {
            let info = ctx.get_basic("@", true)?;
            println!("created {} (change {})", entry.line, info.change_id);
            Ok(())
        }
        Err(err) => match ctx.jj_string(&["op", "restore", &base_op], false) {
            Ok(_) => Err(format!("{err}\nrolled back to operation {base_op}")),
            Err(rb) => Err(format!("{err}\nrollback to operation {base_op} failed: {rb}")),
        },
    }
}

fn discover_series(ctx: &Ctx, opt: Option<&str>) -> Result<PathBuf> {
    if let Some(p) = opt {
        let p = Path::new(p);
        let abs = if p.is_absolute() {
            p.to_path_buf()
        } else {
            ctx.root.join(p)
        };
        if !abs.is_file() {
            return Err(format!("series file not found: {}", abs.display()));
        }
        return Ok(abs);
    }
    let root_series = ctx.root.join("series");
    if root_series.is_file() {
        return Ok(root_series);
    }
    let patches = ctx.root.join("patches");
    let mut candidates = Vec::new();
    if patches.is_dir() {
        for entry in fs::read_dir(&patches).map_err(|e| format!("read {}: {e}", patches.display()))? {
            let entry = entry.map_err(|e| format!("read {}: {e}", patches.display()))?;
            let path = entry.path();
            if path.is_dir() {
                let series = path.join("series");
                if series.is_file() {
                    candidates.push(series);
                }
            }
        }
    }
    candidates.sort();
    match candidates.len() {
        0 => Err(format!(
            "no series file found (looked for {}/series and {}/patches/*/series)",
            ctx.root.display(),
            ctx.root.display()
        )),
        1 => Ok(candidates.remove(0)),
        _ => Err(format!(
            "multiple series files found; pass --series: {}",
            candidates
                .iter()
                .map(|p| p.display().to_string())
                .collect::<Vec<_>>()
                .join(", ")
        )),
    }
}

fn parse_series(text: &str) -> Result<Vec<Entry>> {
    let mut entries = Vec::new();
    for (idx, raw_line) in text.lines().enumerate() {
        let line = raw_line.trim_end_matches('\r').trim();
        if line.is_empty() || line.starts_with('#') {
            continue;
        }
        let entry = parse_directive(line)
            .map_err(|e| format!("series line {}: {e}", idx + 1))?;
        entries.push(entry);
    }
    Ok(entries)
}

fn parse_directive(line: &str) -> Result<Entry> {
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
        let path = rest.trim();
        if path.is_empty() {
            return Err("[PATCH] path is empty".to_string());
        }
        validate_relative_str(path)?;
        Ok(Entry {
            line: line.to_string(),
            kind: EntryKind::Patch {
                path: path.to_string(),
            },
        })
    } else {
        Err(format!(
            "invalid directive (expected [VENDOR], [EXEC], or [PATCH]): {line}"
        ))
    }
}

fn split_repo_rev(spec: &str) -> (String, Option<String>) {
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

fn validate_relative_str(rel: &str) -> Result<()> {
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

fn safe_join(base: &Path, rel: &str) -> Result<PathBuf> {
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

fn is_marker(desc: &str) -> bool {
    let t = desc.trim();
    t.starts_with("[VENDOR] ") || t.starts_with("[EXEC] ") || t.starts_with("[PATCH] ")
}

fn cmd_apply(ctx: &Ctx, series_opt: Option<&str>, base_opt: Option<&str>) -> Result<()> {
    let series_path = discover_series(ctx, series_opt)?;
    let series_text =
        fs::read_to_string(&series_path).map_err(|e| format!("read {}: {e}", series_path.display()))?;
    let entries = parse_series(&series_text)?;
    if entries.is_empty() {
        return Err("series contains no directives".to_string());
    }

    // Snapshot the working copy first so the rollback point includes the
    // user's current state (if any).
    let initial_at = ctx.get_basic("@", false)?;
    let initial_desc = ctx.get_desc("@", true)?;
    if is_marker(&initial_desc) {
        return Err(
            "working copy @ is already a pipeline commit; run `jjpatch pop` first or pass --base"
                .to_string(),
        );
    }
    let base_op = ctx
        .jj_string(
            &["op", "log", "--no-graph", "--limit", "1", "-T", "id"],
            true,
        )?
        .trim()
        .to_string();

    let result = apply_entries(ctx, &series_path, &entries, base_opt, &initial_at);
    match result {
        Ok(()) => Ok(()),
        Err(err) => {
            match ctx.jj_string(&["op", "restore", &base_op], false) {
                Ok(_) => Err(format!("{err}\napply failed; rolled back to operation {base_op}")),
                Err(rollback_err) => Err(format!(
                    "{err}\nrollback to operation {base_op} failed: {rollback_err}"
                )),
            }
        }
    }
}

fn apply_entries(
    ctx: &Ctx,
    series_path: &Path,
    entries: &[Entry],
    base_opt: Option<&str>,
    initial_at: &CommitInfo,
) -> Result<()> {
    let base_commit = if let Some(rev) = base_opt {
        ctx.resolve_rev(rev)?
    } else if initial_at.empty && initial_at.parents.len() == 1 {
        initial_at.parents[0].clone()
    } else {
        initial_at.commit_id.clone()
    };

    // Ensure @ is an empty child of the chosen base.
    let at = ctx.get_basic("@", false)?;
    if !(at.empty && at.parents.len() == 1 && at.parents[0] == base_commit) {
        ctx.jj_string(&["new", &base_commit], false)?;
    }
    let wc = ctx.get_basic("@", false)?;
    if !(wc.empty && wc.parents.len() == 1 && wc.parents[0] == base_commit) {
        return Err(
            "failed to prepare an empty working-copy commit on top of the base".to_string(),
        );
    }

    let series_dir = series_path
        .parent()
        .ok_or_else(|| "series file has no parent directory".to_string())?;
    for (idx, entry) in entries.iter().enumerate() {
        if idx > 0 {
            ctx.jj_string(&["new"], false)?;
        }
        apply_entry(ctx, series_dir, entry)?;
        ctx.jj_string(&["describe", "-m", &entry.line], false)?;
    }

    println!(
        "applied {} series entries on top of {}; working copy is the final pipeline commit",
        entries.len(),
        base_commit
    );
    Ok(())
}

fn apply_entry(ctx: &Ctx, series_dir: &Path, entry: &Entry) -> Result<()> {
    match &entry.kind {
        EntryKind::Vendor { dir, repo, rev } => apply_vendor(ctx, dir, repo, rev.as_deref()),
        EntryKind::Exec { cmd } => {
            let status = Command::new("sh")
                .arg("-c")
                .arg(cmd)
                .current_dir(&ctx.root)
                .status()
                .map_err(|e| format!("failed to run EXEC command {cmd:?}: {e}"))?;
            if !status.success() {
                return Err(format!(
                    "EXEC command failed with {status}: {cmd}"
                ));
            }
            Ok(())
        }
        EntryKind::Patch { path } => {
            let patch_path = safe_join(series_dir, path)?;
            if !patch_path.is_file() {
                return Err(format!("patch file not found: {}", patch_path.display()));
            }
            let patch_arg = patch_path.to_string_lossy().to_string();
            let check = Command::new("git")
                .args(["apply", "--check", &patch_arg])
                .current_dir(&ctx.root)
                .output()
                .map_err(|e| format!("failed to run git apply: {e}"))?;
            if !check.status.success() {
                return Err(format!(
                    "patch does not apply cleanly: {}:\n{}",
                    patch_path.display(),
                    String::from_utf8_lossy(&check.stderr).trim()
                ));
            }
            let apply = Command::new("git")
                .args(["apply", &patch_arg])
                .current_dir(&ctx.root)
                .output()
                .map_err(|e| format!("failed to run git apply: {e}"))?;
            if !apply.status.success() {
                return Err(format!(
                    "failed to apply patch {}:\n{}",
                    patch_path.display(),
                    String::from_utf8_lossy(&apply.stderr).trim()
                ));
            }
            Ok(())
        }
    }
}

struct TempDir(PathBuf);

impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

fn unique_temp_dir() -> PathBuf {
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_nanos())
        .unwrap_or(0);
    env::temp_dir().join(format!("jjpatch-vendor-{}-{nanos}", std::process::id()))
}

fn run_capture(cmd: &mut Command, what: &str) -> Result<String> {
    let output = cmd
        .output()
        .map_err(|e| format!("failed to run {what}: {e}"))?;
    if !output.status.success() {
        return Err(format!(
            "{what} failed:\n{}",
            String::from_utf8_lossy(&output.stderr).trim()
        ));
    }
    Ok(String::from_utf8_lossy(&output.stdout).to_string())
}

fn stable_hash(bytes: &[u8]) -> String {
    // FNV-1a 64-bit; only used to name cache directories.
    let mut hash: u64 = 0xcbf29ce484222325;
    for b in bytes {
        hash ^= *b as u64;
        hash = hash.wrapping_mul(0x100000001b3);
    }
    format!("{hash:016x}")
}

fn cache_root() -> PathBuf {
    if let Ok(v) = env::var("JJPATCH_CACHE") {
        if !v.is_empty() {
            return PathBuf::from(v);
        }
    }
    if let Ok(v) = env::var("XDG_CACHE_HOME") {
        if !v.is_empty() {
            return PathBuf::from(v).join("jjpatch");
        }
    }
    if let Ok(home) = env::var("HOME") {
        if !home.is_empty() {
            return PathBuf::from(home).join(".cache").join("jjpatch");
        }
    }
    env::temp_dir().join("jjpatch-cache")
}

struct CacheLock {
    path: PathBuf,
}

impl CacheLock {
    fn acquire(path: PathBuf) -> Result<Self> {
        if let Some(parent) = path.parent() {
            fs::create_dir_all(parent)
                .map_err(|e| format!("create cache dir {}: {e}", parent.display()))?;
        }
        for _ in 0..600 {
            match fs::OpenOptions::new()
                .write(true)
                .create_new(true)
                .open(&path)
            {
                Ok(mut f) => {
                    use std::io::Write;
                    let _ = write!(f, "{}", std::process::id());
                    return Ok(CacheLock { path });
                }
                Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => {
                    std::thread::sleep(std::time::Duration::from_millis(100));
                }
                Err(e) => {
                    return Err(format!("create cache lock {}: {e}", path.display()));
                }
            }
        }
        Err(format!(
            "timed out waiting for vendor cache lock {}",
            path.display()
        ))
    }
}

impl Drop for CacheLock {
    fn drop(&mut self) {
        let _ = fs::remove_file(&self.path);
    }
}

fn normalize_local_path(path: &Path) -> PathBuf {
    let mut prefix = path.to_path_buf();
    let mut missing = Vec::new();
    while !prefix.exists() {
        match prefix.file_name() {
            Some(name) => {
                missing.push(name.to_os_string());
                if !prefix.pop() {
                    break;
                }
            }
            None => break,
        }
    }
    let mut result = fs::canonicalize(&prefix).unwrap_or(prefix);
    for part in missing.iter().rev() {
        result.push(part);
    }
    result
}

fn normalize_repo(ctx: &Ctx, repo: &str) -> String {
    if repo.contains("://") || repo.starts_with("git@") {
        return repo.to_string();
    }
    let p = Path::new(repo);
    let candidate = if p.is_absolute() {
        p.to_path_buf()
    } else {
        ctx.root.join(p)
    };
    normalize_local_path(&candidate)
        .to_string_lossy()
        .to_string()
}

fn apply_vendor(ctx: &Ctx, dir: &str, repo: &str, rev: Option<&str>) -> Result<()> {
    let target = safe_join(&ctx.root, dir)?;
    if target == ctx.root {
        return Err("VENDOR target cannot be the repository root".to_string());
    }
    let repo_norm = normalize_repo(ctx, repo);
    let cache_base = cache_root().join("vendor");
    let key = stable_hash(repo_norm.as_bytes());
    let cache_dir = cache_base.join(&key);
    fs::create_dir_all(&cache_base)
        .map_err(|e| format!("create vendor cache {}: {e}", cache_base.display()))?;
    let lock = CacheLock::acquire(cache_base.join(format!("{key}.lock")))?;
    let bare = cache_dir.join("repo.git");

    if !bare.join("HEAD").is_file() {
        let temp = TempDir(unique_temp_dir());
        fs::create_dir_all(&temp.0).map_err(|e| format!("create temp dir: {e}"))?;
        let staging = temp.0.join("repo.git");
        let mut clone = Command::new("git");
        clone
            .args(["clone", "--quiet", "--mirror"])
            .arg(&repo_norm)
            .arg(&staging)
            .current_dir(&ctx.root);
        run_capture(&mut clone, "git clone --mirror")?;
        if cache_dir.exists() {
            let _ = fs::remove_dir_all(&cache_dir);
        }
        fs::create_dir_all(&cache_dir)
            .map_err(|e| format!("create vendor cache dir {}: {e}", cache_dir.display()))?;
        fs::rename(&staging, &bare)
            .map_err(|e| format!("install vendor cache {}: {e}", bare.display()))?;
        let _ = fs::write(cache_dir.join("url"), &repo_norm);
    } else if let Ok(existing_url) = fs::read_to_string(cache_dir.join("url")) {
        if existing_url.trim() != repo_norm {
            return Err(format!(
                "vendor cache collision for {repo_norm} (cache has {})",
                existing_url.trim()
            ));
        }
    }

    let rev_arg = match rev {
        Some(r) => r.to_string(),
        None => "HEAD".to_string(),
    };

    let verify_local = Command::new("git")
        .args(["-C"])
        .arg(&bare)
        .args(["rev-parse", "--verify", "--quiet", &format!("{rev_arg}^{{commit}}")])
        .output()
        .map_err(|e| format!("failed to run git rev-parse: {e}"))?;
    if !verify_local.status.success() {
        // Fetch only when the requested revision is missing from the cache.
        let mut fetch = Command::new("git");
        fetch
            .args(["-C"])
            .arg(&bare)
            .args(["fetch", "--quiet", "--prune", "--tags", "origin"]);
        run_capture(&mut fetch, "git fetch vendor cache")?;
    }

    let mut rev_parse = Command::new("git");
    rev_parse
        .args(["-C"])
        .arg(&bare)
        .args(["rev-parse", "--verify", &format!("{rev_arg}^{{commit}}")]);
    let resolved = run_capture(&mut rev_parse, "git rev-parse")?
        .trim()
        .to_string();

    let temp = TempDir(unique_temp_dir());
    fs::create_dir_all(&temp.0).map_err(|e| format!("create temp dir: {e}"))?;
    let tar_path = temp.0.join("tree.tar");
    let mut archive = Command::new("git");
    archive
        .args(["-C"])
        .arg(&bare)
        .args(["archive", "--format=tar", "-o"])
        .arg(&tar_path)
        .arg(&resolved);
    run_capture(&mut archive, "git archive")?;

    if target.exists() {
        if target.is_dir() {
            fs::remove_dir_all(&target)
                .map_err(|e| format!("remove existing vendor dir {}: {e}", target.display()))?;
        } else {
            fs::remove_file(&target)
                .map_err(|e| format!("remove existing vendor file {}: {e}", target.display()))?;
        }
    }
    fs::create_dir_all(&target)
        .map_err(|e| format!("create vendor dir {}: {e}", target.display()))?;

    let mut tar = Command::new("tar");
    tar.arg("-xf").arg(&tar_path).arg("-C").arg(&target);
    run_capture(&mut tar, "tar extract")?;
    drop(lock);

    println!("vendor {dir} <- {repo_norm}@{resolved}");
    Ok(())
}

fn hide_commits(ctx: &Ctx, commit_ids: &[String]) -> Result<()> {
    use jj_lib::default_backend_factories::default_backend_factories;
    use jj_lib::default_backend_factories::default_working_copy_factories;
    use jj_lib::default_backend_factories::default_workspace_loader_factory;
    use jj_lib::settings::UserSettings;

    let config = jj_lib::config::StackedConfig::with_defaults();
    let home = env::var("HOME").ok().map(PathBuf::from);
    let settings = UserSettings::from_config_and_home_dir(config, home)
        .map_err(|e| format!("load jj settings: {e}"))?;
    let loader = default_workspace_loader_factory()
        .create(&ctx.root)
        .map_err(|e| format!("load jj workspace: {e}"))?;
    let workspace = loader
        .load(&settings, &default_backend_factories(), &default_working_copy_factories())
        .map_err(|e| format!("load jj workspace: {e}"))?;
    let repo = futures::executor::block_on(workspace.load_at_head())
        .map_err(|e| format!("load jj repo: {e}"))?;
    let mut tx = repo.start_transaction();
    for id in commit_ids {
        let cid = jj_lib::backend::CommitId::try_from_hex(id)
            .ok_or_else(|| format!("invalid commit id from jj: {id}"))?;
        tx.repo_mut().remove_head(&cid);
    }
    futures::executor::block_on(tx.commit("jjpatch: hide pipeline commits"))
        .map_err(|e| format!("commit hide transaction: {e}"))?;
    Ok(())
}

fn cmd_pop(ctx: &Ctx, series_opt: Option<&str>) -> Result<()> {
    let series_path = discover_series(ctx, series_opt)?;
    let original = fs::read_to_string(&series_path)
        .map_err(|e| format!("read {}: {e}", series_path.display()))?;
    let original_entries = parse_series(&original)?;

    // Snapshot the working copy into @ and find the marker chain ending at @.
    let at_info = ctx.get_basic("@", false)?;
    let at_desc = ctx.get_desc("@", true)?;
    if !is_marker(&at_desc) {
        return Err(
            "working copy @ is not a pipeline commit; nothing to pop".to_string()
        );
    }

    let mut chain_tip_to_base: Vec<(String, String)> = Vec::new();
    let mut cur_commit = at_info.commit_id.clone();
    let mut cur_desc = at_desc;
    let mut cur_info = at_info;
    let base_commit;
    loop {
        if !is_marker(&cur_desc) {
            return Err("internal error: chain walk lost marker".to_string());
        }
        if cur_info.parents.len() != 1 {
            return Err(format!(
                "pipeline commit {} must have exactly one parent",
                cur_info.commit_id
            ));
        }
        chain_tip_to_base.push((cur_commit.clone(), cur_desc.clone()));
        let parent = cur_info.parents[0].clone();
        let parent_desc = ctx.get_desc(&parent, true)?;
        if is_marker(&parent_desc) {
            cur_commit = parent;
            cur_desc = parent_desc;
            cur_info = ctx.get_basic(&cur_commit, true)?;
        } else {
            base_commit = parent;
            break;
        }
    }
    chain_tip_to_base.reverse();
    let chain = chain_tip_to_base;

    if original_entries.len() != chain.len() {
        return Err(format!(
            "series has {} directives but the applied chain has {} commits",
            original_entries.len(),
            chain.len()
        ));
    }

    let mut new_lines = Vec::new();
    let mut parsed_entries = Vec::new();
    for (_, desc) in &chain {
        let line = desc.trim().to_string();
        let entry = parse_directive(&line)?;
        new_lines.push(line);
        parsed_entries.push(entry);
    }

    // Switch the working copy to a fresh empty commit on top of base first.
    ctx.jj_string(&["new", &base_commit], false)?;

    // Collect patch contents and descriptions from the still-existing temp commits.
    let series_dir = series_path
        .parent()
        .ok_or_else(|| "series file has no parent directory".to_string())?;
    let mut patch_writes: Vec<(PathBuf, Vec<u8>)> = Vec::new();
    for ((commit_id, _), entry) in chain.iter().zip(parsed_entries.iter()) {
        if let EntryKind::Patch { path } = &entry.kind {
            let diff = ctx.jj_bytes(
                &["diff", "--git", "-r", commit_id],
                true,
            )?;
            let patch_path = safe_join(series_dir, path)?;
            patch_writes.push((patch_path, diff));
        }
    }

    // Hide the temporary commits from the visible head set without abandoning
    // them or rewriting their descendants. This keeps commit data in the store
    // and avoids disturbing other workspaces that may reference these commits.
    let commit_ids: Vec<String> = chain.iter().map(|(id, _)| id.clone()).collect();
    hide_commits(ctx, &commit_ids)?;

    // Write patch files and rewrite directives in the series file.
    for (path, bytes) in patch_writes {
        if let Some(parent) = path.parent() {
            fs::create_dir_all(parent)
                .map_err(|e| format!("create {}: {e}", parent.display()))?;
        }
        fs::write(&path, bytes).map_err(|e| format!("write {}: {e}", path.display()))?;
    }
    let updated_series = replace_directive_lines(&original, &new_lines)?;
    fs::write(&series_path, updated_series)
        .map_err(|e| format!("write {}: {e}", series_path.display()))?;

    println!(
        "popped {} pipeline commits; working copy is a new empty commit on top of {}",
        chain.len(),
        base_commit
    );
    Ok(())
}

fn replace_directive_lines(original: &str, new_lines: &[String]) -> Result<String> {
    let mut out_lines = Vec::new();
    let mut idx = 0;
    for raw in original.lines() {
        let trimmed = raw.trim_end_matches('\r');
        let t = trimmed.trim();
        if t.is_empty() || t.starts_with('#') {
            out_lines.push(trimmed.to_string());
        } else {
            if idx >= new_lines.len() {
                return Err("more directives in series than applied commits".to_string());
            }
            out_lines.push(new_lines[idx].clone());
            idx += 1;
        }
    }
    if idx != new_lines.len() {
        return Err("fewer directives in series than applied commits".to_string());
    }
    let mut result = out_lines.join("\n");
    if original.ends_with('\n') || !result.is_empty() {
        result.push('\n');
    }
    Ok(result)
}

fn cmd_status(ctx: &Ctx, series_opt: Option<&str>) -> Result<()> {
    let series_path = discover_series(ctx, series_opt)?;
    let text = fs::read_to_string(&series_path)
        .map_err(|e| format!("read {}: {e}", series_path.display()))?;
    let entries = parse_series(&text)?;
    let at = ctx.get_basic("@", false)?;
    let desc = ctx.get_desc("@", true)?;
    println!("repo: {}", ctx.root.display());
    println!("series: {} ({} directives)", series_path.display(), entries.len());
    println!("@ commit: {}", at.commit_id);
    println!("@ change: {}", at.change_id);
    println!("@ empty: {}", at.empty);
    println!("@ description: {}", desc);
    if is_marker(&desc) {
        println!("state: applied (working copy is a pipeline commit)");
    } else {
        println!("state: base/clean");
    }
    Ok(())
}
