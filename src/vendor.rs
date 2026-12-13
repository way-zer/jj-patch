//! Cached VENDOR import using gix (no external `git`/`tar` programs).

use std::env;
use std::fs;
use std::path::{Component, Path, PathBuf};
use std::sync::atomic::AtomicBool;
use std::time::{SystemTime, UNIX_EPOCH};

pub type Result<T> = std::result::Result<T, String>;

struct TempDir(PathBuf);

impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

fn unique_temp_dir(prefix: &str) -> PathBuf {
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_nanos())
        .unwrap_or(0);
    env::temp_dir().join(format!("jjpatch-{prefix}-{}-{nanos}", std::process::id()))
}

fn stable_hash(bytes: &[u8]) -> String {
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

fn normalize_repo(root: &Path, repo: &str) -> String {
    if repo.contains("://") || repo.starts_with("git@") {
        return repo.to_string();
    }
    let p = Path::new(repo);
    let candidate = if p.is_absolute() {
        p.to_path_buf()
    } else {
        root.join(p)
    };
    normalize_local_path(&candidate)
        .to_string_lossy()
        .to_string()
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
        if let Component::Normal(s) = comp {
            out.push(s);
        }
    }
    if out == base {
        return Err(format!("path {rel:?} does not name a file or directory"));
    }
    Ok(out)
}


fn copy_dir_recursive(src: &Path, dst: &Path) -> Result<()> {
    fs::create_dir_all(dst).map_err(|e| format!("create {}: {e}", dst.display()))?;
    for entry in fs::read_dir(src).map_err(|e| format!("read dir {}: {e}", src.display()))? {
        let entry = entry.map_err(|e| format!("read dir {}: {e}", src.display()))?;
        let name = entry.file_name();
        let from = entry.path();
        let to = dst.join(&name);
        let file_type = entry
            .file_type()
            .map_err(|e| format!("stat {}: {e}", from.display()))?;
        if file_type.is_dir() {
            copy_dir_recursive(&from, &to)?;
        } else if file_type.is_file() {
            fs::copy(&from, &to)
                .map_err(|e| format!("copy {} -> {}: {e}", from.display(), to.display()))?;
        } else if file_type.is_symlink() {
            #[cfg(unix)]
            {
                let target = fs::read_link(&from)
                    .map_err(|e| format!("read link {}: {e}", from.display()))?;
                std::os::unix::fs::symlink(target, &to)
                    .map_err(|e| format!("create symlink {}: {e}", to.display()))?;
            }
        }
    }
    Ok(())
}

fn local_git_dir(source: &Path) -> Result<PathBuf> {
    let dot_git = source.join(".git");
    if dot_git.is_dir() {
        return Ok(dot_git);
    }
    if dot_git.is_file() {
        let content = fs::read_to_string(&dot_git)
            .map_err(|e| format!("read {}: {e}", dot_git.display()))?;
        if let Some(rest) = content.trim().strip_prefix("gitdir:") {
            let p = PathBuf::from(rest.trim());
            return Ok(if p.is_absolute() { p } else { source.join(p) });
        }
    }
    if source.join("HEAD").is_file() && source.join("objects").is_dir() {
        return Ok(source.to_path_buf());
    }
    Err(format!(
        "local repository not found (no .git directory or bare repo): {}",
        source.display()
    ))
}

/// Creates a bare cache copy from either a local repository (by copying its
/// git directory, avoiding `git-upload-pack`) or a remote URL (via gix's
/// network transport).
fn clone_or_copy_source(repo_norm: &str, is_local: bool, staging: &Path) -> Result<gix::Repository> {
    if is_local {
        let src = Path::new(repo_norm);
        let git_dir = local_git_dir(src)?;
        copy_dir_recursive(&git_dir, staging)?;
        // Make sure the copied git directory is treated as a normal
        // repository even if the source was a linked worktree.
        gix::open(staging).map_err(|e| format!("open local repository {}: {e}", repo_norm))
    } else {
        clone_bare(repo_norm, staging)
    }
}

fn clone_bare(repo: &str, staging: &Path) -> Result<gix::Repository> {
    let mut prepare = gix::prepare_clone_bare(repo, staging)
        .map_err(|e| format!("git clone {}: {e}", repo))?;
    let interrupt = AtomicBool::new(false);
    let (repo, _outcome) = prepare
        .fetch_only(gix::progress::Discard, &interrupt)
        .map_err(|e| format!("git clone {}: {e}", repo))?;
    Ok(repo)
}

fn resolve_commit(repo: &gix::Repository, rev: &str) -> Result<(String, gix::ObjectId)> {
    let id = repo
        .rev_parse_single(rev)
        .map_err(|e| format!("resolve revision {rev:?}: {e}"))?;
    let commit = id
        .object()
        .map_err(|e| format!("read revision {rev:?}: {e}"))?
        .peel_to_commit()
        .map_err(|e| format!("revision {rev:?} is not a commit: {e}"))?;
    let hex = commit.id().detach().to_string();
    Ok((hex, commit.id().detach()))
}

fn extract_tree(tree: &gix::Tree, dest: &Path) -> Result<()> {
    for entry in tree.iter() {
        let entry = entry.map_err(|e| format!("iterate tree: {e}"))?;
        let raw_name = entry.filename();
        let name = std::str::from_utf8(raw_name.as_ref())
            .map_err(|_| "vendor tree contains non-UTF-8 path".to_string())?;
        if name.is_empty() || name == "." || name == ".." || name.contains('/') || name.contains('\\') {
            return Err(format!("invalid path component in vendor tree: {name:?}"));
        }
        let path = dest.join(name);
        match entry.kind() {
            gix::objs::tree::EntryKind::Tree => {
                fs::create_dir_all(&path)
                    .map_err(|e| format!("create dir {}: {e}", path.display()))?;
                let obj = entry
                    .object()
                    .map_err(|e| format!("read tree {}: {e}", path.display()))?;
                let subtree = obj.into_tree();
                extract_tree(&subtree, &path)?;
            }
            gix::objs::tree::EntryKind::Blob => {
                let obj = entry
                    .object()
                    .map_err(|e| format!("read blob {}: {e}", path.display()))?;
                let blob = obj.into_blob();
                fs::write(&path, &blob.data)
                    .map_err(|e| format!("write {}: {e}", path.display()))?;
                set_executable(&path, false)?;
            }
            gix::objs::tree::EntryKind::BlobExecutable => {
                let obj = entry
                    .object()
                    .map_err(|e| format!("read blob {}: {e}", path.display()))?;
                let blob = obj.into_blob();
                fs::write(&path, &blob.data)
                    .map_err(|e| format!("write {}: {e}", path.display()))?;
                set_executable(&path, true)?;
            }
            gix::objs::tree::EntryKind::Link => {
                let obj = entry
                    .object()
                    .map_err(|e| format!("read symlink {}: {e}", path.display()))?;
                let blob = obj.into_blob();
                let target = std::str::from_utf8(&blob.data)
                    .map_err(|_| format!("symlink target is not UTF-8: {}", path.display()))?;
                create_symlink(target, &path)?;
            }
            gix::objs::tree::EntryKind::Commit => {
                // Git submodule: create an empty directory, matching `git
                // archive` behavior closely enough.
                fs::create_dir_all(&path)
                    .map_err(|e| format!("create submodule dir {}: {e}", path.display()))?;
            }
        }
    }
    Ok(())
}

fn set_executable(path: &Path, exec: bool) -> Result<()> {
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let mode = if exec { 0o755 } else { 0o644 };
        fs::set_permissions(path, fs::Permissions::from_mode(mode))
            .map_err(|e| format!("chmod {}: {e}", path.display()))?;
    }
    #[cfg(not(unix))]
    {
        let _ = (path, exec);
    }
    Ok(())
}

fn create_symlink(target: &str, path: &Path) -> Result<()> {
    #[cfg(unix)]
    {
        std::os::unix::fs::symlink(target, path)
            .map_err(|e| format!("create symlink {}: {e}", path.display()))?;
        Ok(())
    }
    #[cfg(windows)]
    {
        // Symlinks on Windows require privileges; fall back to a text file.
        fs::write(path, target).map_err(|e| format!("write {}: {e}", path.display()))
    }
}

fn remove_path(path: &Path) -> Result<()> {
    if path.is_dir() && !path.is_symlink() {
        fs::remove_dir_all(path).map_err(|e| format!("remove dir {}: {e}", path.display()))
    } else if path.exists() || path.is_symlink() {
        fs::remove_file(path).map_err(|e| format!("remove {}: {e}", path.display()))
    } else {
        Ok(())
    }
}

pub fn vendor_into(root: &Path, dir: &str, repo: &str, rev: Option<&str>) -> Result<String> {
    let target = safe_join(root, dir)?;
    if target == root {
        return Err("VENDOR target cannot be the repository root".to_string());
    }
    let is_local = !repo.contains("://") && !repo.starts_with("git@");
    let repo_norm = normalize_repo(root, repo);
    if repo_norm.is_empty() {
        return Err("VENDOR repo is empty".to_string());
    }
    let cache_base = cache_root().join("vendor");
    let key = stable_hash(repo_norm.as_bytes());
    let cache_dir = cache_base.join(&key);
    fs::create_dir_all(&cache_base)
        .map_err(|e| format!("create vendor cache {}: {e}", cache_base.display()))?;
    let _lock = CacheLock::acquire(cache_base.join(format!("{key}.lock")))?;
    let bare = cache_dir.join("repo.git");

    let mut repo_handle: Option<gix::Repository> = None;
    if bare.join("HEAD").is_file() {
        if let Ok(existing_url) = fs::read_to_string(cache_dir.join("url")) {
            if existing_url.trim() != repo_norm {
                return Err(format!(
                    "vendor cache collision for {repo_norm} (cache has {})",
                    existing_url.trim()
                ));
            }
        }
        if let Ok(repo) = gix::open(&bare) {
            repo_handle = Some(repo);
        }
    }

    if repo_handle.is_none() {
        let temp = TempDir(unique_temp_dir("vendor-clone"));
        fs::create_dir_all(&temp.0).map_err(|e| format!("create temp dir: {e}"))?;
        let staging = temp.0.join("repo.git");
        let _repo = clone_or_copy_source(&repo_norm, is_local, &staging)?;
        drop(_repo);
        if cache_dir.exists() {
            fs::remove_dir_all(&cache_dir)
                .map_err(|e| format!("reset vendor cache {}: {e}", cache_dir.display()))?;
        }
        fs::create_dir_all(&cache_dir)
            .map_err(|e| format!("create vendor cache dir {}: {e}", cache_dir.display()))?;
        fs::rename(&staging, &bare)
            .map_err(|e| format!("install vendor cache {}: {e}", bare.display()))?;
        fs::write(cache_dir.join("url"), &repo_norm)
            .map_err(|e| format!("write vendor cache url: {e}"))?;
        repo_handle = Some(gix::open(&bare).map_err(|e| format!("open vendor cache: {e}"))?);
    }

    let rev_arg = rev.unwrap_or("HEAD");
    let mut resolved = repo_handle
        .as_ref()
        .ok_or_else(|| "internal error: vendor cache is not open".to_string())
        .and_then(|repo| resolve_commit(repo, rev_arg));

    if resolved.is_err() {
        // The requested revision isn't in the cache. Fetch by cloning a fresh
        // bare mirror into a temporary directory, then swap it in atomically
        // enough (old cache stays intact if the clone fails).
        let temp = TempDir(unique_temp_dir("vendor-fetch"));
        fs::create_dir_all(&temp.0).map_err(|e| format!("create temp dir: {e}"))?;
        let staging = temp.0.join("repo.git");
        let new_repo = clone_or_copy_source(&repo_norm, is_local, &staging)?;
        let new_resolved = resolve_commit(&new_repo, rev_arg)?;
        drop(new_repo);
        drop(repo_handle.take());
        if cache_dir.exists() {
            fs::remove_dir_all(&cache_dir)
                .map_err(|e| format!("reset vendor cache {}: {e}", cache_dir.display()))?;
        }
        fs::create_dir_all(&cache_dir)
            .map_err(|e| format!("create vendor cache dir {}: {e}", cache_dir.display()))?;
        fs::rename(&staging, &bare)
            .map_err(|e| format!("install vendor cache {}: {e}", bare.display()))?;
        fs::write(cache_dir.join("url"), &repo_norm)
            .map_err(|e| format!("write vendor cache url: {e}"))?;
        repo_handle = Some(gix::open(&bare).map_err(|e| format!("open vendor cache: {e}"))?);
        resolved = Ok(new_resolved);
    }
    let (resolved_hex, commit_oid) = resolved?;
    let repo = repo_handle
        .as_ref()
        .ok_or_else(|| "internal error: vendor cache is not open".to_string())?;
    let commit = repo
        .find_object(commit_oid)
        .map_err(|e| format!("read commit {resolved_hex}: {e}"))?
        .peel_to_commit()
        .map_err(|e| format!("read commit {resolved_hex}: {e}"))?;
    let tree = commit
        .tree()
        .map_err(|e| format!("read tree {resolved_hex}: {e}"))?;

    let parent = target
        .parent()
        .ok_or_else(|| format!("target {} has no parent directory", target.display()))?;
    fs::create_dir_all(parent).map_err(|e| format!("create {}: {e}", parent.display()))?;
    let staging = parent.join(format!(
        ".jjpatch-vendor-{}-{}",
        std::process::id(),
        SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|d| d.as_nanos())
            .unwrap_or(0)
    ));
    let _staging_guard = TempDir(staging.clone());
    fs::create_dir_all(&staging).map_err(|e| format!("create staging dir: {e}"))?;
    extract_tree(&tree, &staging)?;
    remove_path(&target)?;
    fs::rename(&staging, &target)
        .map_err(|e| format!("install vendor dir {}: {e}", target.display()))?;
    // Disarm cleanup: staging was renamed away.
    std::mem::forget(_staging_guard);
    println!("vendor {dir} <- {repo_norm}@{resolved_hex}");
    Ok(resolved_hex)
}
