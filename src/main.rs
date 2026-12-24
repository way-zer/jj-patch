mod patch;
mod vendor;

use std::collections::HashMap;
use std::env;
use std::fs;
use std::path::{Component, Path, PathBuf};
use std::process::Command;
use std::process::Stdio;
use std::sync::Arc;

use futures::executor::block_on;
use futures::AsyncReadExt as _;
use futures::StreamExt as _;

use jj_lib::backend::{ChangeId, CommitId, CopyId, TreeValue};
use jj_lib::commit::Commit;
use jj_lib::config::{ConfigResolutionContext, ConfigSource, StackedConfig};
use jj_lib::default_backend_factories::default_backend_factories;
use jj_lib::default_backend_factories::default_working_copy_factories;
use jj_lib::default_backend_factories::default_workspace_loader_factory;
use jj_lib::gitignore::GitIgnoreFile;
use jj_lib::matchers::FilesMatcher;
use jj_lib::matchers::EverythingMatcher;
use jj_lib::matchers::NothingMatcher;
use jj_lib::matchers::PrefixMatcher;
use jj_lib::merge::Merge;
use jj_lib::merged_tree::MergedTree;
use jj_lib::merged_tree_builder::MergedTreeBuilder;
use jj_lib::op_store::OperationId;
use jj_lib::ref_name::WorkspaceNameBuf;
use jj_lib::repo::ReadonlyRepo;
use jj_lib::repo::Repo;
use jj_lib::repo_path::RepoPath;
use jj_lib::repo_path::RepoPathBuf;
use jj_lib::fileset::FilesetAliasesMap;
use jj_lib::id_prefix::IdPrefixContext;
use jj_lib::object_id::ObjectId as _;
use jj_lib::revset::RevsetAliasesMap;
use jj_lib::revset::RevsetDiagnostics;
use jj_lib::revset::RevsetExtensions;
use jj_lib::revset::RevsetParseContext;
use jj_lib::revset::RevsetWorkspaceContext;
use jj_lib::revset::SymbolResolver;
use jj_lib::settings::UserSettings;
use jj_lib::store::Store;
use jj_lib::transaction::Transaction;
use jj_lib::ui_path::RepoPathUiConverter;
use jj_lib::workspace::LockedWorkspace;
use jj_lib::workspace::WorkingCopyFreshness;
use jj_lib::workspace::Workspace;
use jj_lib::working_copy::SnapshotOptions;

const BASIC_HELP: &str = "usage:\n  jjpatch [--series <path>] <command> [options]\n  jjpatch [--series <path>] apply [--base <rev>]\n  jjpatch [--series <path>] pop\n  jjpatch [--series <path>] status\n  jjpatch clean [--workspace <name>] [--all]\n  jjpatch [--series <path>] eval [--replace <rev>] ['<directive>']\n  jjpatch vendor <dir> <repo[@<rev>]>\n  jjpatch vendor-rebase <dir> [<rev>]\n  jjpatch exec <shell command...>\n\n--series defaults to <repo>/patches/series; only pop creates it.";

type Result<T> = std::result::Result<T, String>;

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

#[derive(Debug, Clone)]
enum ForceTrack {
    Files(Vec<RepoPathBuf>),
    Prefix(Vec<RepoPathBuf>),
}

// ---------------------------------------------------------------------------
// Entry points
// ---------------------------------------------------------------------------

fn main() {
    if let Err(err) = block_on(run()) {
        eprintln!("jjpatch: {err}");
        std::process::exit(1);
    }
}

async fn run() -> Result<()> {
    let args: Vec<String> = env::args().skip(1).collect();
    let mut global_series: Option<String> = None;
    let mut i = 0;
    while i < args.len() {
        match args[i].as_str() {
            "--series" => {
                i += 1;
                global_series = Some(
                    args.get(i)
                        .ok_or_else(|| "--series requires a path".to_string())?
                        .clone(),
                );
            }
            "-h" | "--help" => {
                println!("{BASIC_HELP}");
                return Ok(());
            }
            "-V" | "--version" => {
                println!("jjpatch {}", env!("CARGO_PKG_VERSION"));
                return Ok(());
            }
            other if other.starts_with('-') => {
                return Err(format!("unknown global argument: {other}\n{BASIC_HELP}"));
            }
            _ => break,
        }
        i += 1;
    }
    if i >= args.len() {
        println!("{BASIC_HELP}");
        return Ok(());
    }
    let command = args[i].as_str();
    let rest = &args[i + 1..];

    if command == "eval" {
        let mut series_opt = global_series.clone();
        let mut replace: Option<String> = None;
        let mut directive_parts: Vec<String> = Vec::new();
        let mut j = 0;
        while j < rest.len() {
            if !directive_parts.is_empty() {
                directive_parts.push(rest[j].clone());
                j += 1;
                continue;
            }
            match rest[j].as_str() {
                "--series" => {
                    j += 1;
                    series_opt = Some(
                        rest.get(j)
                            .ok_or_else(|| "--series requires a path".to_string())?
                            .clone(),
                    );
                }
                "--replace" => {
                    j += 1;
                    replace = Some(
                        rest.get(j)
                            .ok_or_else(|| "--replace requires a revision".to_string())?
                            .clone(),
                    );
                }
                "-h" | "--help" => {
                    println!("{BASIC_HELP}");
                    return Ok(());
                }
                "--" => {
                    j += 1;
                    while j < rest.len() {
                        directive_parts.push(rest[j].clone());
                        j += 1;
                    }
                    break;
                }
                other => directive_parts.push(other.to_string()),
            }
            j += 1;
        }
        let directive = if directive_parts.is_empty() {
            None
        } else {
            let joined = directive_parts.join(" ");
            if joined.trim().is_empty() {
                None
            } else {
                Some(joined)
            }
        };
        let mut app = App::open().await?;
        return match (replace, directive) {
            (None, None) => {
                eval_replace(&mut app, "@-", None, series_opt.as_deref()).await
            }
            (None, Some(directive)) => {
                let entry = parse_directive(&directive)?;
                eval_entry(&mut app, &entry, series_opt.as_deref()).await
            }
            (Some(rev), directive) => {
                eval_replace(&mut app, &rev, directive.as_deref(), series_opt.as_deref()).await
            }
        };
    }

    if command == "vendor-rebase" {
        if rest.iter().any(|a| a == "-h" || a == "--help") {
            println!("{BASIC_HELP}");
            return Ok(());
        }
        if rest.is_empty() || rest.len() > 2 {
            return Err(format!(
                "usage: jjpatch vendor-rebase <dir> [<rev>]\n{BASIC_HELP}"
            ));
        }
        let mut app = App::open().await?;
        return cmd_vendor_rebase(&mut app, &rest[0], rest.get(1).map(|s| s.as_str())).await;
    }

    if command == "vendor" || command == "exec" {
        if rest.iter().any(|a| a == "-h" || a == "--help") {
            println!("{BASIC_HELP}");
            return Ok(());
        }
        let directive = match command {
            "vendor" => {
                if rest.len() != 2 {
                    return Err(format!(
                        "usage: jjpatch vendor <dir> <repo[@<rev>]>\n{BASIC_HELP}"
                    ));
                }
                format!("[VENDOR] {} {}", rest[0], rest[1])
            }
            "exec" => {
                if rest.is_empty() {
                    return Err(format!(
                        "usage: jjpatch exec <shell command...>\n{BASIC_HELP}"
                    ));
                }
                format!("[EXEC] {}", rest.join(" "))
            }
            _ => unreachable!(),
        };
        let entry = parse_directive(&directive)?;
        let mut app = App::open().await?;
        return eval_entry(&mut app, &entry, None).await;
    }

    let mut series_opt = global_series;
    let mut base_opt: Option<String> = None;
    let mut workspace_opt: Option<String> = None;
    let mut all_workspaces = false;
    let mut j = 0;
    while j < rest.len() {
        match rest[j].as_str() {
            "--series" => {
                j += 1;
                series_opt = Some(
                    rest.get(j)
                        .ok_or_else(|| "--series requires a path".to_string())?
                        .clone(),
                );
            }
            "--base" if command == "apply" => {
                j += 1;
                base_opt = Some(
                    rest.get(j)
                        .ok_or_else(|| "--base requires a revision".to_string())?
                        .clone(),
                );
            }
            "--workspace" if command == "clean" => {
                j += 1;
                workspace_opt = Some(
                    rest.get(j)
                        .ok_or_else(|| "--workspace requires a name".to_string())?
                        .clone(),
                );
            }
            "--all" if command == "clean" => {
                all_workspaces = true;
            }
            "-h" | "--help" => {
                println!("{BASIC_HELP}");
                return Ok(());
            }
            other => return Err(format!("unknown argument: {other}\n{BASIC_HELP}")),
        }
        j += 1;
    }

    let mut app = App::open().await?;
    match command {
        "apply" => cmd_apply(&mut app, series_opt.as_deref(), base_opt.as_deref()).await,
        "pop" => cmd_pop(&mut app, series_opt.as_deref()).await,
        "status" => cmd_status(&mut app, series_opt.as_deref()).await,
        "clean" => cmd_clean(&mut app, workspace_opt.as_deref(), all_workspaces).await,
        other => Err(format!("unknown command: {other}\n{BASIC_HELP}")),
    }
}

// ---------------------------------------------------------------------------
// Config / workspace loading (native jj-lib, no `jj` subprocess)
// ---------------------------------------------------------------------------

fn home_dir() -> Option<PathBuf> {
    env::var_os("HOME")
        .or_else(|| env::var_os("USERPROFILE"))
        .filter(|v| !v.is_empty())
        .map(PathBuf::from)
}

fn platform_config_dir() -> Option<PathBuf> {
    if let Some(v) = env::var_os("XDG_CONFIG_HOME") {
        if !v.is_empty() {
            return Some(PathBuf::from(v));
        }
    }
    #[cfg(windows)]
    if let Some(v) = env::var_os("APPDATA") {
        if !v.is_empty() {
            return Some(PathBuf::from(v));
        }
    }
    home_dir().map(|h| h.join(".config"))
}

fn load_config_file(config: &mut StackedConfig, source: ConfigSource, path: &Path) -> Result<()> {
    if path.is_dir() {
        config
            .load_dir(source, path)
            .map_err(|e| format!("load config dir {}: {e}", path.display()))
    } else if path.is_file() {
        config
            .load_file(source, path)
            .map_err(|e| format!("load config {}: {e}", path.display()))
    } else {
        Ok(())
    }
}

fn load_secure_config(
    config: &mut StackedConfig,
    source: ConfigSource,
    id_file: &Path,
    root_subdir: &Path,
    file_name: &str,
    legacy_file: &Path,
) -> Result<()> {
    if let Ok(id) = fs::read_to_string(id_file) {
        let id = id.trim();
        if !id.is_empty()
            && id.len() <= 64
            && id.chars().all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '_')
        {
            let path = root_subdir.join(id).join(file_name);
            if path.is_file() {
                return load_config_file(config, source, &path);
            }
        }
    }
    if legacy_file.is_file() {
        return load_config_file(config, source, legacy_file);
    }
    Ok(())
}

fn load_settings(root: &Path, repo_dir: &Path) -> Result<UserSettings> {
    let mut config = StackedConfig::with_defaults();
    let jj_config_env = env::var_os("JJ_CONFIG");
    let cfg_dir = platform_config_dir();
    let root_config_dir = cfg_dir
        .as_ref()
        .map(|d| d.join("jj"))
        .or_else(|| home_dir().map(|h| h.join(".config").join("jj")));

    if jj_config_env.is_none() {
        #[cfg(unix)]
        {
            load_config_file(&mut config, ConfigSource::System, Path::new("/etc/jj/config.toml"))?;
            load_config_file(&mut config, ConfigSource::System, Path::new("/etc/jj/conf.d"))?;
        }
    }

    if let Some(paths) = jj_config_env {
        for p in env::split_paths(&paths) {
            if p.as_os_str().is_empty() {
                continue;
            }
            if !p.exists() {
                return Err(format!("JJ_CONFIG path does not exist: {}", p.display()));
            }
            load_config_file(&mut config, ConfigSource::User, &p)?;
        }
    } else {
        if let Some(home) = home_dir() {
            let legacy = home.join(".jjconfig.toml");
            if legacy.is_file() {
                load_config_file(&mut config, ConfigSource::User, &legacy)?;
            }
        }
        if let Some(cfg) = &cfg_dir {
            load_config_file(&mut config, ConfigSource::User, &cfg.join("jj").join("config.toml"))?;
            load_config_file(&mut config, ConfigSource::User, &cfg.join("jj").join("conf.d"))?;
        }
    }

    if let Some(root_cfg) = &root_config_dir {
        load_secure_config(
            &mut config,
            ConfigSource::Repo,
            &repo_dir.join("config-id"),
            &root_cfg.join("repos"),
            "config.toml",
            &repo_dir.join("config.toml"),
        )?;
        load_secure_config(
            &mut config,
            ConfigSource::Workspace,
            &root.join(".jj").join("workspace-config-id"),
            &root_cfg.join("workspaces"),
            "config.toml",
            &root.join(".jj").join("workspace-config.toml"),
        )?;
    }

    let env_map: HashMap<String, String> = env::vars_os()
        .filter_map(|(k, v)| Some((k.into_string().ok()?, v.into_string().ok()?)))
        .collect();
    let commit_backend = fs::read_to_string(repo_dir.join("store").join("type"))
        .ok()
        .map(|s| s.trim().to_string());
    let home = home_dir();
    let context = ConfigResolutionContext {
        home_dir: home.as_deref(),
        repo_path: Some(repo_dir),
        workspace_path: Some(root),
        commit_backend_name: commit_backend.as_deref(),
        command: None,
        hostname: "",
        environment: &env_map,
    };
    let resolved = jj_lib::config::resolve(&config, &context)
        .map_err(|e| format!("resolve jj config: {e}"))?;
    UserSettings::from_config_and_home_dir(resolved, home)
        .map_err(|e| format!("load jj user settings: {e}"))
}

fn discover_workspace_root() -> Result<PathBuf> {
    let cwd = env::current_dir().map_err(|e| format!("determine current directory: {e}"))?;
    let mut dir = cwd.as_path();
    loop {
        if dir.join(".jj").exists() {
            return Ok(dir.to_path_buf());
        }
        match dir.parent() {
            Some(parent) => dir = parent,
            None => break,
        }
    }
    Err("not inside a jj repository".to_string())
}

// ---------------------------------------------------------------------------
// App: repository + working copy operations via jj-lib
// ---------------------------------------------------------------------------

struct App {
    root: PathBuf,
    workspace: Workspace,
    repo: Arc<ReadonlyRepo>,
    user_email: String,
}

impl App {
    async fn open() -> Result<App> {
        let root = discover_workspace_root()?;
        let repo_dir = root.join(".jj").join("repo");
        let settings = load_settings(&root, &repo_dir)?;
        let user_email = settings.user_email().to_string();
        let loader = default_workspace_loader_factory()
            .create(&root)
            .map_err(|e| format!("load jj workspace: {e}"))?;
        let workspace = loader
            .load(
                &settings,
                &default_backend_factories(),
                &default_working_copy_factories(),
            )
            .map_err(|e| format!("load jj workspace: {e}"))?;
        let repo = workspace
            .load_at_head()
            .await
            .map_err(|e| format!("load jj repo: {e}"))?;
        Ok(App {
            root,
            workspace,
            repo,
            user_email,
        })
    }

    fn workspace_name(&self) -> WorkspaceNameBuf {
        self.workspace.workspace_name().to_owned()
    }
}

// ---------------------------------------------------------------------------
// Session: stage one command as a single jj operation
// ---------------------------------------------------------------------------

/// A command session that stages all repository and working-copy changes in a
/// single jj transaction. Pipeline commits are created and rewritten inside the
/// transaction; only the final state is committed as one operation. On failure
/// the transaction is dropped and the working copy is restored to its starting
/// files, so no operation (and no visible intermediate commit) is left behind.
struct Session<'a> {
    root: PathBuf,
    name: WorkspaceNameBuf,
    locked: LockedWorkspace<'a>,
    tx: Transaction,
    orig_op_id: OperationId,
    /// Working-copy commit from the base operation, before the initial
    /// snapshot. Used to update the colocated Git HEAD/index consistently.
    orig_wc: Commit,
    /// Working-copy commit after the initial snapshot (includes the user's
    /// uncommitted edits). This is what a failed command restores.
    initial_wc: Commit,
    /// Current working-copy commit in the staged transaction.
    working: Commit,
}

impl<'a> Session<'a> {
    async fn start(
        workspace: &'a mut Workspace,
        root: PathBuf,
        repo: Arc<ReadonlyRepo>,
        name: WorkspaceNameBuf,
    ) -> Result<Session<'a>> {
        let wc_id = repo
            .view()
            .get_wc_commit_id(&name)
            .cloned()
            .ok_or_else(|| "workspace has no working-copy commit".to_string())?;
        let wc_commit = repo
            .store()
            .get_commit_async(&wc_id)
            .await
            .map_err(|e| format!("read working-copy commit: {e}"))?;
        let mut locked = workspace
            .start_working_copy_mutation()
            .await
            .map_err(|e| format!("lock working copy: {e}"))?;
        match WorkingCopyFreshness::check_stale(locked.locked_wc(), &wc_commit, &repo)
            .await
            .map_err(|e| format!("check working copy freshness: {e}"))?
        {
            WorkingCopyFreshness::Fresh => {}
            WorkingCopyFreshness::Updated(_) => {
                return Err(
                    "working copy operation is newer than repository; run jj first".to_string(),
                );
            }
            WorkingCopyFreshness::WorkingCopyStale => {
                return Err("working copy is stale; run jj first".to_string());
            }
            WorkingCopyFreshness::SiblingOperation => {
                return Err(
                    "working copy operation is a sibling of repository head; run jj first"
                        .to_string(),
                );
            }
        }
        let orig_op_id = repo.op_id().clone();
        let tx = repo.start_transaction();
        let mut session = Session {
            root,
            name,
            locked,
            tx,
            orig_op_id,
            orig_wc: wc_commit.clone(),
            initial_wc: wc_commit.clone(),
            working: wc_commit,
        };
        // Snapshot the user's working-copy edits into the staged commit so they
        // are part of the same operation and survive the pipeline builds.
        session.snapshot_working().await?;
        session.initial_wc = session.working.clone();
        Ok(session)
    }

    /// Snapshots the working copy into a tree without committing an operation.
    async fn snapshot_tree(&mut self, force: Option<&ForceTrack>) -> Result<MergedTree> {
        let base_ignores = GitIgnoreFile::empty();
        let everything = EverythingMatcher;
        let nothing = NothingMatcher;
        let files_matcher = match force {
            Some(ForceTrack::Files(paths)) => Some(FilesMatcher::new(paths.iter())),
            _ => None,
        };
        let prefix_matcher = match force {
            Some(ForceTrack::Prefix(paths)) => Some(PrefixMatcher::new(paths.iter())),
            _ => None,
        };
        let force_matcher: &dyn jj_lib::matchers::Matcher = if let Some(m) = &files_matcher {
            m
        } else if let Some(m) = &prefix_matcher {
            m
        } else {
            &nothing
        };
        let options = SnapshotOptions {
            base_ignores,
            progress: None,
            start_tracking_matcher: &everything,
            force_tracking_matcher: force_matcher,
            max_new_file_size: u64::MAX,
        };
        let (new_tree, _stats) = self
            .locked
            .locked_wc()
            .snapshot(&options)
            .await
            .map_err(|e| format!("snapshot working copy: {e}"))?;
        Ok(new_tree)
    }

    /// Snapshots the working copy and updates the staged working-copy commit
    /// (and its tree) if anything changed.
    async fn snapshot_working(&mut self) -> Result<()> {
        let tree = self.snapshot_tree(None).await?;
        if tree.tree_ids_and_labels() != self.working.tree().tree_ids_and_labels() {
            let working = self.working.clone();
            let new = self.rewrite(&working, Some(tree), None).await?;
            self.tx
                .repo_mut()
                .set_wc_commit(self.name.clone(), new.id().clone())
                .map_err(|e| format!("set working-copy commit: {e}"))?;
            self.working = new;
        }
        Ok(())
    }

    /// Rewrites `commit` in the staged transaction and rebases descendants.
    async fn rewrite(
        &mut self,
        commit: &Commit,
        tree: Option<MergedTree>,
        description: Option<String>,
    ) -> Result<Commit> {
        let mut builder = self.tx.repo_mut().rewrite_commit(commit).await;
        if let Some(tree) = tree {
            builder = builder.set_tree(tree);
        }
        if let Some(description) = description {
            builder = builder.set_description(description);
        }
        let new_commit = builder
            .write()
            .await
            .map_err(|e| format!("rewrite commit: {e}"))?;
        self.tx
            .repo_mut()
            .rebase_descendants()
            .await
            .map_err(|e| format!("rebase descendants: {e}"))?;
        Ok(new_commit)
    }

    /// Sets the workspace's working-copy commit and checks it out.
    async fn set_working(&mut self, new_wc: Commit) -> Result<()> {
        self.tx
            .repo_mut()
            .set_wc_commit(self.name.clone(), new_wc.id().clone())
            .map_err(|e| format!("set working-copy commit: {e}"))?;
        self.locked
            .locked_wc()
            .check_out(&new_wc)
            .await
            .map_err(|e| format!("check out working copy: {e}"))?;
        self.working = new_wc;
        Ok(())
    }

    /// Creates a new commit on `parent` (with the parent's tree) and checks it
    /// out in the working copy, without changing the workspace's `@` pointer.
    /// Used to run a directive step on the filesystem inside the staged tx.
    async fn checkout_new_commit_on(&mut self, parent: &Commit) -> Result<Commit> {
        let new_commit = self
            .tx
            .repo_mut()
            .new_commit(vec![parent.id().clone()], parent.tree())
            .write()
            .await
            .map_err(|e| format!("create commit: {e}"))?;
        self.locked
            .locked_wc()
            .check_out(&new_commit)
            .await
            .map_err(|e| format!("check out working copy: {e}"))?;
        Ok(new_commit)
    }

    /// Rebases the staged working-copy commit onto `new_parent`, preserving its
    /// content/change id, and makes it `@` again.
    async fn rebase_working_onto(&mut self, new_parent: &Commit) -> Result<Commit> {
        let working = self.working.clone();
        let rebased = jj_lib::rewrite::rebase_commit(
            self.tx.repo_mut(),
            working,
            vec![new_parent.id().clone()],
        )
        .await
        .map_err(|e| format!("rebase working-copy commit: {e}"))?;
        self.tx
            .repo_mut()
            .rebase_descendants()
            .await
            .map_err(|e| format!("rebase descendants: {e}"))?;
        self.set_working(rebased.clone()).await?;
        Ok(rebased)
    }

    /// Abandons commits in the staged transaction and rebases their descendants
    /// onto the commits' parents, like `jj abandon`.
    async fn abandon_commits(&mut self, commit_ids: &[CommitId]) -> Result<()> {
        if commit_ids.is_empty() {
            return Ok(());
        }
        let store = self.tx.repo().store().clone();
        let mut seen: Vec<CommitId> = Vec::with_capacity(commit_ids.len());
        for id in commit_ids {
            if seen.contains(id) {
                continue;
            }
            seen.push(id.clone());
            let commit = store
                .get_commit_async(id)
                .await
                .map_err(|e| format!("read commit to abandon: {e}"))?;
            self.tx.repo_mut().record_abandoned_commit(&commit);
        }
        self.tx
            .repo_mut()
            .rebase_descendants()
            .await
            .map_err(|e| format!("rebase descendants: {e}"))?;
        // The working-copy commit may have been rewritten (or recreated when it
        // was itself abandoned), so reload it from the view and check it out.
        let wc_id = self
            .tx
            .repo()
            .view()
            .get_wc_commit_id(&self.name)
            .cloned()
            .ok_or_else(|| "workspace has no working-copy commit after abandon".to_string())?;
        let new_working = store
            .get_commit_async(&wc_id)
            .await
            .map_err(|e| format!("read working-copy commit after abandon: {e}"))?;
        self.locked
            .locked_wc()
            .check_out(&new_working)
            .await
            .map_err(|e| format!("check out working copy after abandon: {e}"))?;
        self.working = new_working;
        Ok(())
    }

    fn has_changes(&self) -> bool {
        self.tx.repo().has_changes()
    }

    fn workspace(&self) -> &str {
        self.name.as_str()
    }

    /// Commits the staged transaction as one jj operation and finishes the
    /// working-copy update.
    async fn finish(mut self, description: &str) -> Result<Arc<ReadonlyRepo>> {
        let root = self.root.clone();
        let old_wc = self.orig_wc.clone();
        let new_wc = self.working.clone();
        // Keep a colocated Git worktree's HEAD/index and exported refs in sync
        // as part of this same jj operation, like jj's own commands do.
        if is_colocated_git(self.tx.repo().store(), &root) {
            if let Err(err) = jj_lib::git::reset_head(
                self.tx.repo_mut(),
                &self.name,
                &root,
                (Some(&old_wc), &new_wc),
            )
            .await
            {
                let msg = format!("reset git HEAD: {err}");
                return match self.abort().await {
                    Ok(()) => Err(format!("{msg}\nnothing was recorded (working copy restored)")),
                    Err(abort_err) => Err(format!("{msg}\nrestore working copy failed: {abort_err}")),
                };
            }
            if let Err(err) = jj_lib::git::export_refs(self.tx.repo_mut()) {
                let msg = format!("export git refs: {err}");
                return match self.abort().await {
                    Ok(()) => Err(format!("{msg}\nnothing was recorded (working copy restored)")),
                    Err(abort_err) => Err(format!("{msg}\nrestore working copy failed: {abort_err}")),
                };
            }
        }
        let Session { locked, tx, .. } = self;
        let new_repo = tx
            .commit(description)
            .await
            .map_err(|e| format!("commit jj operation: {e}"))?;
        let op_id = new_repo.op_id().clone();
        locked
            .finish(op_id)
            .await
            .map_err(|e| format!("finish working-copy update: {e}"))?;
        Ok(new_repo)
    }

    /// Releases the working-copy lock without recording an operation.
    async fn release(self) -> Result<()> {
        let Session {
            locked,
            orig_op_id,
            ..
        } = self;
        locked
            .finish(orig_op_id)
            .await
            .map_err(|e| format!("finish working-copy update: {e}"))
    }

    /// Drops the staged transaction and restores the working copy to the state
    /// it had after the initial snapshot (no operation is recorded).
    async fn abort(mut self) -> Result<()> {
        let mut errors = Vec::new();
        // Absorb partially applied filesystem changes into the working-copy
        // state so the checkout back to the starting tree removes them.
        if let Err(err) = self.snapshot_tree(None).await {
            errors.push(err);
        }
        if let Err(err) = self.locked.locked_wc().check_out(&self.initial_wc).await {
            errors.push(format!("restore working copy: {err}"));
        }
        if let Err(err) = self.locked.finish(self.orig_op_id.clone()).await {
            errors.push(format!("finish working-copy update: {err}"));
        }
        if errors.is_empty() {
            Ok(())
        } else {
            Err(errors.join("; "))
        }
    }
}

// ---------------------------------------------------------------------------
// Commands
// ---------------------------------------------------------------------------

async fn cmd_vendor_rebase(app: &mut App, dir: &str, rev_opt: Option<&str>) -> Result<()> {
    let name = app.workspace_name();
    let workspace = name.as_str().to_string();
    let store = app.repo.store().clone();
    let wc_id = app
        .repo
        .view()
        .get_wc_commit_id(&name)
        .cloned()
        .ok_or_else(|| "workspace has no working-copy commit".to_string())?;
    let wc = store
        .get_commit_async(&wc_id)
        .await
        .map_err(|e| format!("read working-copy commit: {e}"))?;
    check_workspace_owner(wc.description(), &workspace)?;
    if is_marker(wc.description()) {
        return Err(
            "working copy @ is a legacy pipeline commit; run `jjpatch pop` first".to_string(),
        );
    }
    if wc.parent_ids().len() != 1 {
        return Err(
            "working copy @ must have exactly one parent to find the VENDOR commit".to_string(),
        );
    }
    let mut cur = wc.parent_ids()[0].clone();
    let mut matches: Vec<(CommitId, String, String)> = Vec::new();
    loop {
        let commit = store
            .get_commit_async(&cur)
            .await
            .map_err(|e| format!("read pipeline commit: {e}"))?;
        let desc = commit.description().to_string();
        if !is_marker(&desc) {
            break;
        }
        check_workspace_owner(&desc, &workspace)?;
        let line = first_line(&strip_marker(&desc)).trim().to_string();
        let entry = parse_directive(&line)?;
        if let EntryKind::Vendor { dir: d, repo, rev } = entry.kind {
            if d == dir {
                matches.push((commit.id().clone(), repo, rev.unwrap_or_default()));
            }
        }
        if commit.parent_ids().len() != 1 {
            return Err(format!(
                "pipeline commit {} must have exactly one parent",
                commit.id().hex()
            ));
        }
        cur = commit.parent_ids()[0].clone();
    }
    let (target_id, repo, _old_rev) = match matches.len() {
        0 => {
            return Err(format!(
                "no [VENDOR] {dir} directive in the current workspace pipeline chain"
            ))
        }
        1 => matches.pop().unwrap(),
        _ => {
            let ids: Vec<String> = matches
                .iter()
                .map(|(id, _, _)| id.hex()[..12].to_string())
                .collect();
            return Err(format!(
                "multiple [VENDOR] {dir} directives in the current chain ({ids:?}); use `jjpatch eval --replace <rev> <directive>` to pick one"
            ));
        }
    };
    let new_line = match rev_opt {
        Some(rev) => format!("[VENDOR] {dir} {repo}@{rev}"),
        None => format!("[VENDOR] {dir} {repo}"),
    };
    eval_replace(app, &target_id.hex(), Some(&new_line), None).await
}

async fn eval_entry(app: &mut App, entry: &Entry, series_opt: Option<&str>) -> Result<()> {
    let root = app.root.clone();
    let series_path = match &entry.kind {
        EntryKind::Patch { .. } => Some(discover_series(&app.root, series_opt)?),
        _ => None,
    };
    let series_dir = series_path
        .as_ref()
        .and_then(|p| p.parent())
        .map(|p| p.to_path_buf())
        .unwrap_or_else(|| root.clone());
    let name = app.workspace_name();
    let repo = app.repo.clone();
    let user_email = app.user_email.clone();
    let mut session =
        Session::start(&mut app.workspace, root.clone(), repo, name.clone()).await?;

    let result: Result<(String, String)> = async {
        let cleaned = cleanup_stray_chains(&mut session, &root, &user_email, &name).await?;
        if !cleaned.is_empty() {
            println!(
                "abandoned {} stray jjpatch temporary commit(s) for workspace {:?}",
                cleaned.len(),
                name.as_str()
            );
        }
        let working = session.working.clone();
        check_workspace_owner(working.description(), session.workspace())?;
        if is_marker(working.description()) {
            return Err(
                "working copy @ is a legacy pipeline commit; run `jjpatch pop` first".to_string(),
            );
        }
        if working.parent_ids().len() != 1 {
            return Err(
                "working copy @ must have exactly one parent to evaluate a directive".to_string(),
            );
        }
        let base_id = working.parent_ids()[0].clone();
        let mut preloaded_patches: HashMap<PathBuf, Vec<u8>> = HashMap::new();
        if let EntryKind::Patch { path } = &entry.kind {
            let patch_path = safe_join(&series_dir, path)?;
            if !patch_path.is_file() {
                return Err(format!("patch file not found: {}", patch_path.display()));
            }
            let bytes = fs::read(&patch_path)
                .map_err(|e| format!("read patch {}: {e}", patch_path.display()))?;
            preloaded_patches.insert(patch_path, bytes);
        }
        let base = session
            .tx
            .repo()
            .store()
            .get_commit_async(&base_id)
            .await
            .map_err(|e| format!("read base commit: {e}"))?;
        check_workspace_owner(base.description(), session.workspace())?;
        let temp = session.checkout_new_commit_on(&base).await?;
        let (force, body, line) =
            apply_entry(&root, &series_dir, entry, Some(&preloaded_patches)).await?;
        let tree = session.snapshot_tree(force.as_ref()).await?;
        let description =
            with_marker(&commit_description(&line, body.as_deref()), session.workspace());
        let marker = session.rewrite(&temp, Some(tree), Some(description)).await?;
        let marker_change = marker.change_id().reverse_hex();
        session.rebase_working_onto(&marker).await?;
        Ok((line, marker_change))
    }
    .await;
    match result {
        Ok((line, change)) => {
            let description = format!("jjpatch: eval {line}");
            session.finish(&description).await?;
            println!("created {} (change {})", line, change);
            Ok(())
        }
        Err(err) => match session.abort().await {
            Ok(()) => Err(format!("{err}\noperation rolled back")),
            Err(abort_err) => Err(format!("{err}\nrestore working copy failed: {abort_err}")),
        },
    }
}

async fn stage_commit(
    session: &mut Session<'_>,
    old: Option<&Commit>,
    parent: &Commit,
    tree: MergedTree,
    change_id: ChangeId,
    description: String,
) -> Result<Commit> {
    if let Some(old) = old {
        if old.parent_ids().len() == 1
            && old.parent_ids()[0] == *parent.id()
            && old.tree().tree_ids_and_labels() == tree.tree_ids_and_labels()
            && old.description() == description
        {
            return Ok(old.clone());
        }
    }
    let mut builder = session
        .tx
        .repo_mut()
        .new_commit(vec![parent.id().clone()], tree)
        .set_change_id(change_id)
        .set_description(description);
    if let Some(old) = old {
        // Record the evolution edge without registering a rewrite mapping, so
        // jj's evolog shows the regenerated commit as the successor of the old
        // one while we control descendant rewriting explicitly.
        builder = builder.set_predecessors(vec![old.id().clone()]);
    }
    builder
        .write()
        .await
        .map_err(|e| format!("create commit: {e}"))
}

async fn merge_trees_3(
    base: &MergedTree,
    side1: &MergedTree,
    side2: &MergedTree,
    labels: (&str, &str, &str),
) -> Result<MergedTree> {
    let merge = Merge::from_vec(vec![
        (side1.clone(), labels.0.to_string()),
        (base.clone(), labels.1.to_string()),
        (side2.clone(), labels.2.to_string()),
    ]);
    MergedTree::merge(merge)
        .await
        .map_err(|e| format!("merge trees: {e}"))
}

async fn tree_with_file(
    store: &Arc<Store>,
    base: &MergedTree,
    path: &str,
    content: &[u8],
) -> Result<MergedTree> {
    let repo_path = RepoPathBuf::from_internal_string(path)
        .map_err(|e| format!("invalid sentinel path {path:?}: {e}"))?;
    let mut reader: &[u8] = content;
    let file_id = store
        .write_file(&repo_path, &mut reader)
        .await
        .map_err(|e| format!("write sentinel {path}: {e}"))?;
    let value = TreeValue::File {
        id: file_id,
        executable: false,
        copy_id: CopyId::placeholder(),
    };
    let mut builder = MergedTreeBuilder::new(base.clone());
    builder.set_or_remove(repo_path, Some(value));
    builder
        .write_tree()
        .await
        .map_err(|e| format!("write sentinel tree: {e}"))
}

async fn run_exec_capture(root: &Path, cmd: &str) -> Result<(bool, String, String)> {
    #[cfg(windows)]
    let mut command = {
        let mut c = Command::new("cmd");
        c.args(["/C", cmd]);
        c
    };
    #[cfg(not(windows))]
    let mut command = {
        let mut c = Command::new("sh");
        c.args(["-c", cmd]);
        c
    };
    let output = command
        .current_dir(root)
        .stdin(Stdio::inherit())
        .stdout(Stdio::inherit())
        .stderr(Stdio::piped())
        .output()
        .map_err(|e| format!("failed to run EXEC command {cmd:?}: {e}"))?;
    let stderr = String::from_utf8_lossy(&output.stderr).into_owned();
    Ok((output.status.success(), output.status.to_string(), stderr))
}

fn truncate_stderr(stderr: &str, max_bytes: usize) -> String {
    if stderr.len() <= max_bytes {
        return stderr.to_string();
    }
    let mut start = stderr.len() - max_bytes;
    while start < stderr.len() && !stderr.is_char_boundary(start) {
        start += 1;
    }
    format!("... (truncated)\n{}", &stderr[start..])
}

fn with_failed_trailer(description: &str, detail: &str) -> String {
    let detail = detail.replace('\n', " ");
    format!(
        "{}\nJjpatch-Failed: {}\n",
        description.trim_end_matches('\n'),
        detail
    )
}

async fn eval_replace(
    app: &mut App,
    rev: &str,
    directive_opt: Option<&str>,
    series_opt: Option<&str>,
) -> Result<()> {
    let root = app.root.clone();
    let name = app.workspace_name();
    let repo = app.repo.clone();
    let user_email = app.user_email.clone();
    let mut session =
        Session::start(&mut app.workspace, root.clone(), repo, name.clone()).await?;

    let result: Result<(String, bool, bool)> = async {
        let cleaned = cleanup_stray_chains(&mut session, &root, &user_email, &name).await?;
        if !cleaned.is_empty() {
            println!(
                "abandoned {} stray jjpatch temporary commit(s) for workspace {:?}",
                cleaned.len(),
                name.as_str()
            );
        }
        let working = session.working.clone();
        check_workspace_owner(working.description(), session.workspace())?;
        if is_marker(working.description()) {
            return Err(
                "working copy @ is a legacy pipeline commit; run `jjpatch pop` first".to_string(),
            );
        }
        if working.parent_ids().len() != 1 {
            return Err(
                "working copy @ must have exactly one parent to replace a pipeline commit"
                    .to_string(),
            );
        }
        let store = session.tx.repo().store().clone();
        let mut chain_rev: Vec<(Commit, String)> = Vec::new();
        let mut cur_id = working.parent_ids()[0].clone();
        loop {
            let commit = store
                .get_commit_async(&cur_id)
                .await
                .map_err(|e| format!("read pipeline commit: {e}"))?;
            let desc = commit.description().to_string();
            if !is_marker(&desc) {
                break;
            }
            check_workspace_owner(&desc, session.workspace())?;
            if commit.parent_ids().len() != 1 {
                return Err(format!(
                    "pipeline commit {} must have exactly one parent",
                    commit.id().hex()
                ));
            }
            cur_id = commit.parent_ids()[0].clone();
            chain_rev.push((commit, desc));
        }
        if chain_rev.is_empty() {
            return Err("working copy @ has no pipeline commit at @-".to_string());
        }
        chain_rev.reverse();
        let base = store
            .get_commit_async(&cur_id)
            .await
            .map_err(|e| format!("read base commit: {e}"))?;

        let target_ids = evaluate_revset(
            &*session.tx.repo(),
            &root,
            &user_email,
            &name,
            rev,
            Some(2),
        )
        .await?;
        let target_id = match target_ids.len() {
            0 => return Err(format!("revision {rev:?} resolved to no commits")),
            1 => target_ids[0].clone(),
            _ => {
                return Err(format!(
                    "revision {rev:?} resolved to multiple commits (expected exactly 1)"
                ))
            }
        };
        let target_idx = chain_rev
            .iter()
            .position(|(commit, _)| commit.id() == &target_id)
            .ok_or_else(|| {
                format!(
                    "revision {rev:?} is not a pipeline commit in the current workspace chain"
                )
            })?;

        let mut old_parents: Vec<Commit> = Vec::with_capacity(chain_rev.len());
        for i in 0..chain_rev.len() {
            old_parents.push(if i == 0 {
                base.clone()
            } else {
                chain_rev[i - 1].0.clone()
            });
        }

        let target_old_desc = chain_rev[target_idx].1.clone();
        let directive_text = match directive_opt {
            Some(d) if !d.trim().is_empty() => d.trim().to_string(),
            _ => first_line(&strip_marker(&target_old_desc))
                .trim()
                .to_string(),
        };
        let target_entry = parse_directive(&directive_text)?;

        let series_path = match &target_entry.kind {
            EntryKind::Patch { .. } => Some(discover_series(&root, series_opt)?),
            _ => None,
        };
        let series_dir = series_path
            .as_ref()
            .and_then(|p| p.parent())
            .map(|p| p.to_path_buf())
            .unwrap_or_else(|| root.clone());
        let mut preloaded_patches: HashMap<PathBuf, Vec<u8>> = HashMap::new();
        if let EntryKind::Patch { path } = &target_entry.kind {
            let patch_path = safe_join(&series_dir, path)?;
            if !patch_path.is_file() {
                return Err(format!("patch file not found: {}", patch_path.display()));
            }
            let bytes = fs::read(&patch_path)
                .map_err(|e| format!("read patch {}: {e}", patch_path.display()))?;
            preloaded_patches.insert(patch_path, bytes);
        }

        let mut new_parent = old_parents[target_idx].clone();
        let mut new_chain: Vec<Commit> = Vec::new();
        let mut conflict_found = false;
        let mut conflict_change: Option<String> = None;

        for i in target_idx..chain_rev.len() {
            let old_commit = chain_rev[i].0.clone();
            let old_desc = chain_rev[i].1.clone();
            let old_parent = old_parents[i].clone();
            let is_target = i == target_idx;

            if !is_target && conflict_found {
                // Once a conflict exists, only rebase the rest with jj's
                // three-way tree merge; do not run further directives.
                let merged = merge_trees_3(
                    &old_parent.tree(),
                    &old_commit.tree(),
                    &new_parent.tree(),
                    (
                        &format!("old result {}", old_commit.change_id().reverse_hex()),
                        "old parent",
                        "new parent",
                    ),
                )
                .await?;
                let new_commit = stage_commit(
                    &mut session,
                    Some(&old_commit),
                    &new_parent,
                    merged,
                    old_commit.change_id().clone(),
                    old_desc,
                )
                .await?;
                new_parent = new_commit.clone();
                new_chain.push(new_commit);
                continue;
            }

            let entry = if is_target {
                target_entry.clone()
            } else {
                let line = first_line(&strip_marker(&old_desc)).trim().to_string();
                parse_directive(&line)?
            };

            match &entry.kind {
                EntryKind::Patch { .. } if !is_target => {
                    // Recursive PATCH: do not re-apply the patch file; let jj's
                    // three-way merge rebase the old patch commit.
                    let merged = merge_trees_3(
                        &old_parent.tree(),
                        &old_commit.tree(),
                        &new_parent.tree(),
                        (
                            &format!("old patch {}", old_commit.change_id().reverse_hex()),
                            "old parent",
                            "new parent",
                        ),
                    )
                    .await?;
                    let new_commit = stage_commit(
                        &mut session,
                        Some(&old_commit),
                        &new_parent,
                        merged,
                        old_commit.change_id().clone(),
                        old_desc,
                    )
                    .await?;
                    new_parent = new_commit.clone();
                    new_chain.push(new_commit);
                }
                EntryKind::Patch { .. } => {
                    // Actively replaced PATCH: same strict behavior as apply.
                    session
                        .locked
                        .locked_wc()
                        .check_out(&new_parent)
                        .await
                        .map_err(|e| format!("check out working copy: {e}"))?;
                    let (force, body, line) =
                        apply_entry(&root, &series_dir, &entry, Some(&preloaded_patches)).await?;
                    let tree = session.snapshot_tree(force.as_ref()).await?;
                    let description =
                        with_marker(&commit_description(&line, body.as_deref()), session.workspace());
                    let new_commit = stage_commit(
                        &mut session,
                        Some(&old_commit),
                        &new_parent,
                        tree,
                        old_commit.change_id().clone(),
                        description,
                    )
                    .await?;
                    new_parent = new_commit.clone();
                    new_chain.push(new_commit);
                }
                EntryKind::Vendor { .. } => {
                    session
                        .locked
                        .locked_wc()
                        .check_out(&new_parent)
                        .await
                        .map_err(|e| format!("check out working copy: {e}"))?;
                    let (force, body, line) = apply_entry(&root, &root, &entry, None).await?;
                    let tree = session.snapshot_tree(force.as_ref()).await?;
                    let description =
                        with_marker(&commit_description(&line, body.as_deref()), session.workspace());
                    let new_commit = stage_commit(
                        &mut session,
                        Some(&old_commit),
                        &new_parent,
                        tree,
                        old_commit.change_id().clone(),
                        description,
                    )
                    .await?;
                    new_parent = new_commit.clone();
                    new_chain.push(new_commit);
                }
                EntryKind::Exec { cmd } => {
                    session
                        .locked
                        .locked_wc()
                        .check_out(&new_parent)
                        .await
                        .map_err(|e| format!("check out working copy: {e}"))?;
                    let (success, status, stderr) = run_exec_capture(&root, cmd).await?;
                    if success {
                        let tree = session.snapshot_tree(None).await?;
                        let description = with_marker(&entry.line, session.workspace());
                        let new_commit = stage_commit(
                            &mut session,
                            Some(&old_commit),
                            &new_parent,
                            tree,
                            old_commit.change_id().clone(),
                            description,
                        )
                        .await?;
                        new_parent = new_commit.clone();
                        new_chain.push(new_commit);
                    } else {
                        if !stderr.is_empty() {
                            eprint!("{stderr}");
                        }
                        let failed_tree = session.snapshot_tree(None).await?;
                        let old_result = merge_trees_3(
                            &old_parent.tree(),
                            &old_commit.tree(),
                            &new_parent.tree(),
                            (
                                &format!("old result {}", old_commit.change_id().reverse_hex()),
                                "old parent",
                                "new parent",
                            ),
                        )
                        .await?;
                        let sentinel = format!(".jjpatch/exec-failed-{}", i + 1);
                        let old_note = format!("previous successful result of: {}\n", entry.line);
                        let stderr_tail = truncate_stderr(&stderr, 8192);
                        let fail_note =
                            format!("EXEC failed ({status}): {cmd}\n\n{stderr_tail}");
                        let old_side =
                            tree_with_file(&store, &old_result, &sentinel, old_note.as_bytes())
                                .await?;
                        let fail_side =
                            tree_with_file(&store, &failed_tree, &sentinel, fail_note.as_bytes())
                                .await?;
                        let tree = merge_trees_3(
                            &new_parent.tree(),
                            &old_side,
                            &fail_side,
                            (
                                &format!("old result {}", old_commit.change_id().reverse_hex()),
                                "new parent",
                                "failed exec",
                            ),
                        )
                        .await?;
                        let description = with_marker(&entry.line, session.workspace());
                        let description =
                            with_failed_trailer(&description, &format!("exec {status}"));
                        let new_commit = stage_commit(
                            &mut session,
                            Some(&old_commit),
                            &new_parent,
                            tree,
                            old_commit.change_id().clone(),
                            description,
                        )
                        .await?;
                        conflict_found = true;
                        conflict_change = Some(new_commit.change_id().reverse_hex());
                        new_parent = new_commit.clone();
                        new_chain.push(new_commit);
                    }
                }
            }
        }

        // Rebase the working-copy commit onto the new chain tip.
        let old_top = chain_rev
            .last()
            .map(|(commit, _)| commit.clone())
            .ok_or_else(|| "internal error: empty pipeline chain".to_string())?;
        let merged_at_tree = merge_trees_3(
            &old_top.tree(),
            &working.tree(),
            &new_parent.tree(),
            (
                &format!("working copy {}", working.change_id().reverse_hex()),
                "old pipeline tip",
                "new pipeline tip",
            ),
        )
        .await?;
        let new_at = stage_commit(
            &mut session,
            Some(&working),
            &new_parent,
            merged_at_tree,
            working.change_id().clone(),
            working.description().to_string(),
        )
        .await?;
        session.set_working(new_at.clone()).await?;

        // Abandon the replaced commits (unless they were reused unchanged).
        let mut keep_ids: Vec<CommitId> = new_chain.iter().map(|c| c.id().clone()).collect();
        keep_ids.push(new_at.id().clone());
        let mut old_ids: Vec<CommitId> = chain_rev[target_idx..]
            .iter()
            .map(|(commit, _)| commit.id().clone())
            .collect();
        old_ids.push(working.id().clone());
        let old_ids: Vec<CommitId> = old_ids
            .into_iter()
            .filter(|id| !keep_ids.contains(id))
            .collect();
        session.abandon_commits(&old_ids).await?;

        let changed = session.has_changes();
        let message = if let Some(change) = conflict_change {
            format!(
                "replaced {}; updated {} pipeline commit(s); EXEC failure recorded as a conflict in change {} (see .jjpatch/exec-failed-*); resolve it and run `jjpatch eval --replace <rev> ''` to retry",
                directive_text,
                new_chain.len(),
                change
            )
        } else {
            format!(
                "replaced {}; updated {} pipeline commit(s)",
                directive_text,
                new_chain.len()
            )
        };
        Ok((message, conflict_found, changed))
    }
    .await;

    match result {
        Ok((message, conflict, changed)) => {
            if changed {
                session
                    .finish(&format!("jjpatch: eval --replace {rev}"))
                    .await?;
            } else {
                session.release().await?;
            }
            if conflict {
                Err(format!(
                    "{message}\nthe replacement was recorded as one jj operation; remaining chain commits were rebased with 3-way merges"
                ))
            } else {
                println!("{message}");
                Ok(())
            }
        }
        Err(err) => match session.abort().await {
            Ok(()) => Err(format!("{err}\noperation rolled back")),
            Err(abort_err) => Err(format!("{err}\nrestore working copy failed: {abort_err}")),
        },
    }
}

fn check_workspace_owner(desc: &str, current_workspace: &str) -> Result<()> {
    if let Some(owner) = marker_workspace(desc) {
        if owner != current_workspace {
            return Err(format!(
                "pipeline commit belongs to workspace {owner:?}, current workspace is {current_workspace:?}"
            ));
        }
    }
    Ok(())
}

/// Marker commits in the active pipeline chain directly below the current
/// working-copy commit.
async fn active_chain_ids(session: &Session<'_>) -> Result<Vec<CommitId>> {
    let store = session.tx.repo().store().clone();
    let mut cur = session.working.clone();
    if !is_marker(cur.description()) {
        if cur.parent_ids().len() != 1 {
            return Ok(Vec::new());
        }
        cur = store
            .get_commit_async(&cur.parent_ids()[0])
            .await
            .map_err(|e| format!("read parent commit: {e}"))?;
    }
    let mut ids = Vec::new();
    while is_marker(cur.description()) {
        ids.push(cur.id().clone());
        if cur.parent_ids().len() != 1 {
            break;
        }
        cur = store
            .get_commit_async(&cur.parent_ids()[0])
            .await
            .map_err(|e| format!("read pipeline commit: {e}"))?;
    }
    Ok(ids)
}

/// Marker commits in the active chains of every workspace.
async fn active_chain_ids_all_workspaces(session: &Session<'_>) -> Result<Vec<CommitId>> {
    let store = session.tx.repo().store().clone();
    let wc_ids: Vec<CommitId> = session
        .tx
        .repo()
        .view()
        .wc_commit_ids()
        .values()
        .cloned()
        .collect();
    let mut ids = Vec::new();
    for wc_id in wc_ids {
        let mut cur = store
            .get_commit_async(&wc_id)
            .await
            .map_err(|e| format!("read working-copy commit: {e}"))?;
        if !is_marker(cur.description()) {
            if cur.parent_ids().len() != 1 {
                continue;
            }
            cur = store
                .get_commit_async(&cur.parent_ids()[0])
                .await
                .map_err(|e| format!("read parent commit: {e}"))?;
        }
        while is_marker(cur.description()) {
            let id = cur.id().clone();
            if !ids.contains(&id) {
                ids.push(id);
            }
            if cur.parent_ids().len() != 1 {
                break;
            }
            cur = store
                .get_commit_async(&cur.parent_ids()[0])
                .await
                .map_err(|e| format!("read pipeline commit: {e}"))?;
        }
    }
    Ok(ids)
}

/// Abandons visible marker commits of the current workspace that are not part
/// of the active chain. This is a no-op when the workspace has a single chain.
async fn cleanup_stray_chains(
    session: &mut Session<'_>,
    root: &Path,
    user_email: &str,
    ws_name: &WorkspaceNameBuf,
) -> Result<Vec<CommitId>> {
    let current = ws_name.as_str().to_string();
    let expr = format!(
        r#"description(substring:"Jjpatch-Workspace: {}")"#,
        escape_revset_string(&current)
    );
    let ids = evaluate_revset(
        &*session.tx.repo(),
        root,
        user_email,
        ws_name,
        &expr,
        None,
    )
    .await?;
    if ids.is_empty() {
        return Ok(Vec::new());
    }
    let store = session.tx.repo().store().clone();
    let own_chain = active_chain_ids(session).await?;
    // Never touch the active chain of any workspace.
    let protected = active_chain_ids_all_workspaces(session).await?;
    let mut to_abandon = Vec::new();
    for id in ids {
        let commit = store
            .get_commit_async(&id)
            .await
            .map_err(|e| format!("read pipeline commit: {e}"))?;
        let desc = commit.description().to_string();
        if marker_workspace(&desc).as_deref() != Some(current.as_str()) {
            continue;
        }
        if own_chain.contains(&id) {
            continue;
        }
        if protected.contains(&id) {
            return Err(format!(
                "workspace {current:?} has pipeline commits that are part of another workspace's active chain; resolve that shared chain before continuing"
            ));
        }
        if session.tx.repo().view().is_wc_commit_id(&id) {
            continue;
        }
        to_abandon.push(id);
    }
    if to_abandon.is_empty() {
        return Ok(Vec::new());
    }
    session.abandon_commits(&to_abandon).await?;
    if session.working.tree().has_conflict() {
        return Err(
            "abandoning stray pipeline commits left the working copy conflicted; resolve or restore it before retrying"
                .to_string(),
        );
    }
    Ok(to_abandon)
}

async fn cmd_apply(
    app: &mut App,
    series_opt: Option<&str>,
    base_opt: Option<&str>,
) -> Result<()> {
    let series_path = discover_series(&app.root, series_opt)?;
    let series_text = fs::read_to_string(&series_path)
        .map_err(|e| format!("read {}: {e}", series_path.display()))?;
    let entries = parse_series(&series_text)?;
    if entries.is_empty() {
        return Err("series contains no directives".to_string());
    }
    let root = app.root.clone();
    let name = app.workspace_name();
    let repo = app.repo.clone();
    let user_email = app.user_email.clone();
    let mut session =
        Session::start(&mut app.workspace, root.clone(), repo, name.clone()).await?;

    let result: Result<()> = async {
        let cleaned = cleanup_stray_chains(&mut session, &root, &user_email, &name).await?;
        if !cleaned.is_empty() {
            println!(
                "abandoned {} stray jjpatch temporary commit(s) for workspace {:?}",
                cleaned.len(),
                name.as_str()
            );
        }
        let working = session.working.clone();
        check_workspace_owner(working.description(), session.workspace())?;
        if is_marker(working.description()) {
            return Err(
                "working copy @ is already a pipeline commit; run `jjpatch pop` first"
                    .to_string(),
            );
        }
        if base_opt.is_none() && working.parent_ids().len() == 1 {
            let parent = session
                .tx
                .repo()
                .store()
                .get_commit_async(&working.parent_ids()[0])
                .await
                .map_err(|e| format!("read parent commit: {e}"))?;
            if is_marker(parent.description()) {
                check_workspace_owner(parent.description(), session.workspace())?;
                return Err(
                    "pipeline already ends at @-; run `jjpatch pop` first or pass --base"
                        .to_string(),
                );
            }
        }
        if working.parent_ids().len() != 1 && base_opt.is_none() {
            return Err(
                "working copy @ must have exactly one parent to apply series".to_string(),
            );
        }
        let base_id = if let Some(rev) = base_opt {
            resolve_single_rev(&*session.tx.repo(), &root, &user_email, &name, rev).await?
        } else {
            working.parent_ids()[0].clone()
        };
        let base = session
            .tx
            .repo()
            .store()
            .get_commit_async(&base_id)
            .await
            .map_err(|e| format!("read base commit: {e}"))?;
        check_workspace_owner(base.description(), session.workspace())?;
        let tip = apply_entries(&mut session, &root, &series_path, &entries, &base).await?;
        let rebased = session.rebase_working_onto(&tip).await?;
        println!(
            "applied {} series entries on top of {}; pipeline ends at {}; rebased working copy @ ({})",
            entries.len(),
            base_id.hex(),
            tip.id().hex(),
            rebased.change_id().reverse_hex()
        );
        Ok(())
    }
    .await;

    match result {
        Ok(()) => {
            let description = format!(
                "jjpatch: apply {} ({} entries)",
                series_path.display(),
                entries.len()
            );
            session.finish(&description).await?;
            Ok(())
        }
        Err(err) => match session.abort().await {
            Ok(()) => Err(format!("{err}\napply failed; nothing was recorded")),
            Err(abort_err) => Err(format!("{err}\nrestore working copy failed: {abort_err}")),
        },
    }
}

async fn apply_entries(
    session: &mut Session<'_>,
    root: &Path,
    series_path: &Path,
    entries: &[Entry],
    base: &Commit,
) -> Result<Commit> {
    let series_dir = series_path
        .parent()
        .ok_or_else(|| "series file has no parent directory".to_string())?;
    // Read patch file contents from the working copy as it is now (i.e. what
    // @ sees), before switching the workspace to temporary commits.
    let mut preloaded_patches: HashMap<PathBuf, Vec<u8>> = HashMap::new();
    for entry in entries {
        if let EntryKind::Patch { path } = &entry.kind {
            let patch_path = safe_join(series_dir, path)?;
            if !patch_path.is_file() {
                return Err(format!("patch file not found: {}", patch_path.display()));
            }
            let bytes = fs::read(&patch_path)
                .map_err(|e| format!("read patch {}: {e}", patch_path.display()))?;
            preloaded_patches.insert(patch_path, bytes);
        }
    }
    let mut cur = base.clone();
    for entry in entries {
        let temp = session.checkout_new_commit_on(&cur).await?;
        let (force, body, line) =
            apply_entry(root, series_dir, entry, Some(&preloaded_patches)).await?;
        let tree = session.snapshot_tree(force.as_ref()).await?;
        let description =
            with_marker(&commit_description(&line, body.as_deref()), session.workspace());
        cur = session
            .rewrite(&temp, Some(tree), Some(description))
            .await?;
    }
    Ok(cur)
}

async fn apply_entry(
    root: &Path,
    series_dir: &Path,
    entry: &Entry,
    preloaded_patches: Option<&HashMap<PathBuf, Vec<u8>>>,
) -> Result<(Option<ForceTrack>, Option<String>, String)> {
    match &entry.kind {
        EntryKind::Vendor { dir, repo, rev } => {
            let resolved = vendor::vendor_into(root, dir, repo, rev.as_deref())?;
            let line = if rev.is_some() {
                entry.line.clone()
            } else {
                eprintln!(
                    "warning: [VENDOR] {dir} {repo} has no ref; pinning to @{resolved}"
                );
                format!("[VENDOR] {dir} {repo}@{resolved}")
            };
            let path = RepoPathBuf::from_internal_string(dir)
                .map_err(|e| format!("invalid vendor dir {dir:?}: {e}"))?;
            Ok((Some(ForceTrack::Prefix(vec![path])), None, line))
        }
        EntryKind::Exec { cmd } => {
            #[cfg(windows)]
            let mut command = {
                let mut c = Command::new("cmd");
                c.args(["/C", cmd]);
                c
            };
            #[cfg(not(windows))]
            let mut command = {
                let mut c = Command::new("sh");
                c.args(["-c", cmd]);
                c
            };
            let status = command
                .current_dir(root)
                .status()
                .map_err(|e| format!("failed to run EXEC command {cmd:?}: {e}"))?;
            if !status.success() {
                return Err(format!("EXEC command failed with {status}: {cmd}"));
            }
            Ok((None, None, entry.line.clone()))
        }
        EntryKind::Patch { path } => {
            let patch_path = safe_join(series_dir, path)?;
            if !patch_path.is_file() {
                return Err(format!("patch file not found: {}", patch_path.display()));
            }
            let bytes = if let Some(map) = preloaded_patches {
                if let Some(bytes) = map.get(&patch_path) {
                    bytes.clone()
                } else {
                    fs::read(&patch_path)
                        .map_err(|e| format!("read patch {}: {e}", patch_path.display()))?
                }
            } else {
                fs::read(&patch_path)
                    .map_err(|e| format!("read patch {}: {e}", patch_path.display()))?
            };
            let parsed = patch::parse_patch(&bytes).map_err(|e| {
                format!("patch does not apply cleanly: {}: {e}", patch_path.display())
            })?;
            let mut paths = Vec::new();
            for fp in &parsed.files {
                for p in [
                    &fp.old_path,
                    &fp.new_path,
                    &fp.rename_from,
                    &fp.rename_to,
                    &fp.copy_from,
                    &fp.copy_to,
                ]
                .into_iter()
                .flatten()
                {
                    let rp = RepoPathBuf::from_internal_string(p.as_str())
                        .map_err(|e| format!("invalid patch path {p:?}: {e}"))?;
                    if !paths.contains(&rp) {
                        paths.push(rp);
                    }
                }
            }
            patch::apply_patch(root, &parsed).map_err(|e| {
                format!("patch does not apply cleanly: {}: {e}", patch_path.display())
            })?;
            let body = if parsed.description.is_empty() {
                None
            } else {
                Some(parsed.description.clone())
            };
            Ok((Some(ForceTrack::Files(paths)), body, entry.line.clone()))
        }
    }
}

async fn cmd_pop(app: &mut App, series_opt: Option<&str>) -> Result<()> {
    let series_path = series_path_for_pop(&app.root, series_opt)?;
    let root = app.root.clone();
    let name = app.workspace_name();
    let workspace = name.as_str().to_string();
    let repo = app.repo.clone();
    let mut session = Session::start(&mut app.workspace, root.clone(), repo, name).await?;

    let result: Result<(usize, CommitId)> = async {
        let store = session.tx.repo().store().clone();
        let at = session.working.clone();
        check_workspace_owner(at.description(), &workspace)?;
        let chain_start;
        if is_marker(at.description()) {
            // Legacy state: the working-copy commit itself is a pipeline commit.
            chain_start = at.clone();
        } else if at.parent_ids().len() == 1 {
            // Normal state: @ is just the working-copy commit; the pipeline chain
            // ends at @-.
            let parent = store
                .get_commit_async(&at.parent_ids()[0])
                .await
                .map_err(|e| format!("read parent commit: {e}"))?;
            check_workspace_owner(parent.description(), &workspace)?;
            if !is_marker(parent.description()) {
                return Err(
                    "working copy @ has no pipeline commit at @-; nothing to pop".to_string(),
                );
            }
            chain_start = parent;
        } else {
            return Err(
                "working copy @ has no pipeline commit at @-; nothing to pop".to_string(),
            );
        }

        let mut chain_tip_to_base: Vec<(Commit, String)> = Vec::new();
        let mut cur = chain_start;
        let base_commit;
        loop {
            let cur_desc = cur.description().to_string();
            if !is_marker(&cur_desc) {
                return Err("internal error: chain walk lost marker".to_string());
            }
            check_workspace_owner(&cur_desc, &workspace)?;
            if cur.parent_ids().len() != 1 {
                return Err(format!(
                    "pipeline commit {} must have exactly one parent",
                    cur.id().hex()
                ));
            }
            let parent_id = cur.parent_ids()[0].clone();
            chain_tip_to_base.push((cur, cur_desc));
            let parent = store
                .get_commit_async(&parent_id)
                .await
                .map_err(|e| format!("read pipeline commit: {e}"))?;
            if is_marker(parent.description()) {
                cur = parent;
            } else {
                base_commit = parent;
                break;
            }
        }
        chain_tip_to_base.reverse();
        let chain = chain_tip_to_base;

        let mut new_lines = Vec::new();
        let mut parsed_entries = Vec::new();
        for (_, desc) in &chain {
            let logical = strip_marker(desc);
            let line = first_line(&logical).trim().to_string();
            let entry = parse_directive(&line)?;
            new_lines.push(line);
            parsed_entries.push(entry);
        }

        // Collect patch contents while the chain commits are still readable.
        let series_dir = series_path
            .parent()
            .ok_or_else(|| "series file has no parent directory".to_string())?;
        let mut patch_writes: Vec<(PathBuf, Vec<u8>)> = Vec::new();
        for ((commit, _), entry) in chain.iter().zip(parsed_entries.iter()) {
            if let EntryKind::Patch { path } = &entry.kind {
                let parent = store
                    .get_commit_async(&commit.parent_ids()[0])
                    .await
                    .map_err(|e| format!("read parent commit: {e}"))?;
                let diff = export_commit_diff(&store, &parent.tree(), &commit.tree()).await?;
                let body = description_body(commit.description());
                let content = if body.is_empty() {
                    diff
                } else {
                    let mut out = body.into_bytes();
                    out.extend_from_slice(b"\n\n");
                    out.extend_from_slice(&diff);
                    out
                };
                let patch_path = safe_join(series_dir, path)?;
                patch_writes.push((patch_path, content));
            }
        }

        let mut updated_series = new_lines.join("\n");
        if !updated_series.is_empty() {
            updated_series.push('\n');
        }

        // Abandon the pipeline; jj rebases @ (and any other descendants) onto
        // the base commit while preserving their own changes.
        let base_id = base_commit.id().clone();
        let chain_ids: Vec<CommitId> = chain.iter().map(|(c, _)| c.id().clone()).collect();
        session.abandon_commits(&chain_ids).await?;
        if session.working.tree().has_conflict() {
            return Err(
                "popping the pipeline left the working copy conflicted; resolve or restore the working-copy changes first"
                    .to_string(),
            );
        }

        for (path, bytes) in patch_writes {
            if let Some(parent) = path.parent() {
                fs::create_dir_all(parent)
                    .map_err(|e| format!("create {}: {e}", parent.display()))?;
            }
            fs::write(&path, bytes).map_err(|e| format!("write {}: {e}", path.display()))?;
        }
        if let Some(parent) = series_path.parent() {
            fs::create_dir_all(parent)
                .map_err(|e| format!("create {}: {e}", parent.display()))?;
        }
        fs::write(&series_path, updated_series)
            .map_err(|e| format!("write {}: {e}", series_path.display()))?;
        // Place the popped result (updated patch files + series) into the working
        // commit @ for the user to review/commit.
        session.snapshot_working().await?;

        Ok((chain.len(), base_id))
    }
    .await;

    match result {
        Ok((count, base_id)) => {
            let description = format!("jjpatch: pop {} entries", count);
            session.finish(&description).await?;
            println!(
                "popped {} pipeline commits; @ is back on top of {} with the popped patch/series changes as working-copy edits",
                count,
                base_id.hex()
            );
            Ok(())
        }
        Err(err) => match session.abort().await {
            Ok(()) => Err(format!("{err}\npop failed; nothing was recorded")),
            Err(abort_err) => Err(format!("{err}\nrestore working copy failed: {abort_err}")),
        },
    }
}

async fn cmd_status(app: &mut App, series_opt: Option<&str>) -> Result<()> {
    let series_path = discover_series(&app.root, series_opt)?;
    let text = fs::read_to_string(&series_path)
        .map_err(|e| format!("read {}: {e}", series_path.display()))?;
    let entries = parse_series(&text)?;
    let root = app.root.clone();
    let name = app.workspace_name();
    let workspace = name.as_str().to_string();
    let repo = app.repo.clone();
    let session = Session::start(&mut app.workspace, root.clone(), repo, name).await?;

    let result: Result<()> = async {
        let at = session.working.clone();
        check_workspace_owner(at.description(), &workspace)?;
        let desc = first_line(at.description()).to_string();
        let repo = session.tx.repo();
        let empty = at
            .is_empty(repo.index())
            .await
            .map_err(|e| format!("check if commit is empty: {e}"))?;
        println!("repo: {}", root.display());
        println!(
            "series: {} ({} directives)",
            series_path.display(),
            entries.len()
        );
        println!("@ commit: {}", at.id().hex());
        println!("@ change: {}", at.change_id().reverse_hex());
        println!("@ empty: {empty}");
        println!("@ description: {desc}");
        if is_marker(at.description()) {
            println!("state: applied (legacy: working copy is a pipeline commit)");
        } else if at.parent_ids().len() == 1 {
            let parent = repo
                .store()
                .get_commit_async(&at.parent_ids()[0])
                .await
                .map_err(|e| format!("read parent commit: {e}"))?;
            check_workspace_owner(parent.description(), &workspace)?;
            if is_marker(parent.description()) {
                println!("state: applied (pipeline ends at @-; working copy is @)");
            } else {
                println!("state: base/clean");
            }
        } else {
            println!("state: base/clean");
        }
        Ok(())
    }
    .await;

    match result {
        Ok(()) => {
            if session.has_changes() {
                session.finish("jjpatch: snapshot working copy").await?;
            } else {
                session.release().await?;
            }
            Ok(())
        }
        Err(err) => match session.abort().await {
            Ok(()) => Err(err),
            Err(abort_err) => Err(format!("{err}\nrestore working copy failed: {abort_err}")),
        },
    }
}

async fn cmd_clean(
    app: &mut App,
    workspace_opt: Option<&str>,
    all_workspaces: bool,
) -> Result<()> {
    let root = app.root.clone();
    let name = app.workspace_name();
    let repo = app.repo.clone();
    let user_email = app.user_email.clone();
    let current_workspace = name.as_str().to_string();
    let target = workspace_opt.map(str::to_string);
    let mut session =
        Session::start(&mut app.workspace, root.clone(), repo, name.clone()).await?;

    let result: Result<(usize, usize)> = async {
        let expr = if all_workspaces {
            format!(
                r#"description(substring:"{WORKSPACE_MARKER_KEY}:") | description(substring:"[VENDOR] ") | description(substring:"[EXEC] ") | description(substring:"[PATCH] ")"#
            )
        } else {
            let ws = target.as_deref().unwrap_or(&current_workspace);
            let escaped = escape_revset_string(ws);
            format!(r#"description(substring:"{WORKSPACE_MARKER_KEY}: {escaped}")"#)
        };
        let ids = evaluate_revset(
            &*session.tx.repo(),
            &root,
            &user_email,
            &name,
            &expr,
            None,
        )
        .await?;
        let store = session.tx.repo().store().clone();
        let wanted = target.as_deref().unwrap_or(&current_workspace);
        let protected = active_chain_ids_all_workspaces(&session).await?;
        let mut to_abandon = Vec::new();
        let mut matched = 0usize;
        for id in ids {
            let commit = store
                .get_commit_async(&id)
                .await
                .map_err(|e| format!("read commit: {e}"))?;
            let desc = commit.description().to_string();
            let matches = if all_workspaces {
                is_marker(&desc)
            } else {
                // Only commits explicitly bound to the requested workspace are
                // cleaned; legacy description-only markers have no binding.
                marker_workspace(&desc).as_deref() == Some(wanted)
            };
            if !matches {
                continue;
            }
            matched += 1;
            if protected.contains(&id) {
                // Never abandon a marker commit that is part of a workspace's
                // active pipeline chain (an ancestor of its working copy).
                continue;
            }
            if session.tx.repo().view().is_wc_commit_id(&id) {
                continue;
            }
            to_abandon.push(id);
        }
        let abandoned = to_abandon.len();
        if abandoned > 0 {
            session.abandon_commits(&to_abandon).await?;
            if session.working.tree().has_conflict() {
                return Err(
                    "abandoning temporary commits left the working copy conflicted; resolve or restore it first"
                        .to_string(),
                );
            }
        }
        Ok((matched, abandoned))
    }
    .await;

    match result {
        Ok((matched, abandoned)) => {
            let label = if all_workspaces {
                "all workspaces".to_string()
            } else {
                format!(
                    "workspace {:?}",
                    target.as_deref().unwrap_or(&current_workspace)
                )
            };
            if abandoned == 0 {
                session.release().await?;
                println!(
                    "no stray jjpatch temporary commits to clean for {label} ({matched} marked commits matched, all in active chains or working copies)"
                );
            } else {
                session
                    .finish(&format!("jjpatch: clean {label}"))
                    .await?;
                println!(
                    "abandoned {} temporary commit(s) for {label} ({matched} marked commits matched)",
                    abandoned
                );
            }
            Ok(())
        }
        Err(err) => match session.abort().await {
            Ok(()) => Err(format!("{err}\nclean failed; nothing was recorded")),
            Err(abort_err) => Err(format!("{err}\nrestore working copy failed: {abort_err}")),
        },
    }
}

// ---------------------------------------------------------------------------
// Revset resolution for --base
// ---------------------------------------------------------------------------

async fn evaluate_revset(
    repo: &dyn Repo,
    root: &Path,
    user_email: &str,
    ws_name: &WorkspaceNameBuf,
    rev: &str,
    limit: Option<usize>,
) -> Result<Vec<CommitId>> {
    let extensions = Arc::new(RevsetExtensions::new());
    let aliases = RevsetAliasesMap::new();
    let fileset_aliases = FilesetAliasesMap::new();
    let ui_paths = RepoPathUiConverter::Fs {
        cwd: root.to_path_buf(),
        base: root.to_path_buf(),
    };
    let ws_ctx = RevsetWorkspaceContext {
        path_converter: &ui_paths,
        workspace_name: ws_name,
    };
    let now = jiff::Timestamp::now().to_zoned_datetime(jiff::tz::TimeZone::UTC);
    let context = RevsetParseContext {
        aliases_map: &aliases,
        local_variables: HashMap::new(),
        user_email,
        current_time: now,
        default_ignored_remote: None,
        fileset_aliases_map: &fileset_aliases,
        extensions: &extensions,
        workspace: Some(ws_ctx),
    };
    let mut diagnostics = RevsetDiagnostics::new();
    let expr = jj_lib::revset::parse(&mut diagnostics, rev, &context)
        .map_err(|e| format!("invalid revision {rev:?}: {e}"))?;
    let id_prefix_context = IdPrefixContext::new(extensions.clone());
    let resolver = SymbolResolver::new(repo, &extensions.symbol_resolvers())
        .with_id_prefix_context(&id_prefix_context);
    let resolved = expr
        .resolve_user_expression(repo, &resolver)
        .await
        .map_err(|e| format!("resolve revision {rev:?}: {e}"))?;
    let revset = resolved
        .evaluate()
        .map_err(|e| format!("evaluate revision {rev:?}: {e}"))?;
    let mut stream = revset.stream();
    let mut ids = Vec::new();
    while let Some(id) = stream.next().await {
        ids.push(id.map_err(|e| format!("evaluate revision {rev:?}: {e}"))?);
        if let Some(limit) = limit {
            if ids.len() >= limit {
                break;
            }
        }
    }
    Ok(ids)
}

async fn resolve_single_rev(
    repo: &dyn Repo,
    root: &Path,
    user_email: &str,
    ws_name: &WorkspaceNameBuf,
    rev: &str,
) -> Result<CommitId> {
    let ids = evaluate_revset(repo, root, user_email, ws_name, rev, Some(11)).await?;
    match ids.len() {
        0 => Err(format!("revision {rev:?} resolved to no commits")),
        1 => Ok(ids[0].clone()),
        _ => Err(format!(
            "revision {rev:?} resolved to multiple commits (expected exactly 1)"
        )),
    }
}

// ---------------------------------------------------------------------------
// Patch export for pop
// ---------------------------------------------------------------------------

async fn read_store_file(
    store: &Arc<Store>,
    path: &RepoPath,
    id: &jj_lib::backend::FileId,
) -> Result<Vec<u8>> {
    let mut reader = store
        .read_file(path, id)
        .await
        .map_err(|e| format!("read blob {}: {e}", path.as_internal_file_string()))?;
    let mut buf = Vec::new();
    reader
        .read_to_end(&mut buf)
        .await
        .map_err(|e| format!("read blob {}: {e}", path.as_internal_file_string()))?;
    Ok(buf)
}

async fn tree_value_to_content(
    store: &Arc<Store>,
    path: &RepoPath,
    value: &TreeValue,
) -> Result<Option<(Vec<u8>, u32, String)>> {
    match value {
        TreeValue::File { id, executable, .. } => {
            let bytes = read_store_file(store, path, id).await?;
            let mode = if *executable { 0o100755 } else { 0o100644 };
            Ok(Some((bytes, mode, id.hex())))
        }
        TreeValue::Symlink(id) => {
            let target = store
                .read_symlink(path, id)
                .await
                .map_err(|e| format!("read symlink {}: {e}", path.as_internal_file_string()))?;
            Ok(Some((target.into_bytes(), 0o120000, id.hex())))
        }
        TreeValue::GitSubmodule(_) => Err(format!(
            "submodule changes are not supported in patch export: {}",
            path.as_internal_file_string()
        )),
        TreeValue::Tree(_) => Ok(None),
    }
}

async fn export_commit_diff(
    store: &Arc<Store>,
    old_tree: &MergedTree,
    new_tree: &MergedTree,
) -> Result<Vec<u8>> {
    let matcher = EverythingMatcher;
    let mut stream = old_tree.diff(new_tree, &matcher);
    let mut out = Vec::new();
    while let Some(entry) = stream.next().await {
        let values = entry
            .values
            .map_err(|e| format!("diff {}: {e}", entry.path.as_internal_file_string()))?;
        let before = match values.before.as_resolved() {
            Some(v) => v.clone(),
            None => {
                return Err(format!(
                    "conflicted commit cannot be exported to a patch: {}",
                    entry.path.as_internal_file_string()
                ))
            }
        };
        let after = match values.after.as_resolved() {
            Some(v) => v.clone(),
            None => {
                return Err(format!(
                    "conflicted commit cannot be exported to a patch: {}",
                    entry.path.as_internal_file_string()
                ))
            }
        };
        let before_content = match &before {
            Some(v) => tree_value_to_content(store, &entry.path, v).await?,
            None => None,
        };
        let after_content = match &after {
            Some(v) => tree_value_to_content(store, &entry.path, v).await?,
            None => None,
        };
        let path = entry.path.as_internal_file_string().to_string();
        let diff = patch::format_file_diff(
            &path,
            before_content
                .as_ref()
                .map(|(b, m, h)| (b.as_slice(), *m, h.as_str())),
            after_content
                .as_ref()
                .map(|(b, m, h)| (b.as_slice(), *m, h.as_str())),
        )?;
        out.extend_from_slice(&diff);
    }
    Ok(out)
}

// ---------------------------------------------------------------------------
// Series parsing and small utilities
// ---------------------------------------------------------------------------

fn discover_series(root: &Path, opt: Option<&str>) -> Result<PathBuf> {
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

fn series_path_for_pop(root: &Path, opt: Option<&str>) -> Result<PathBuf> {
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

fn parse_series(text: &str) -> Result<Vec<Entry>> {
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
fn normalize_patch_path(raw: &str) -> Result<String> {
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

fn first_line(desc: &str) -> &str {
    desc.lines().next().unwrap_or("")
}

fn commit_description(line: &str, body: Option<&str>) -> String {
    match body {
        Some(body) if !body.is_empty() => format!("{line}\n\n{body}"),
        _ => line.to_string(),
    }
}

/// Trailer key attached to every jjpatch intermediate commit, binding it to
/// the workspace that created it.
const WORKSPACE_MARKER_KEY: &str = "Jjpatch-Workspace";

fn with_marker(description: &str, workspace: &str) -> String {
    let description = description.trim_end_matches('\n');
    let marker = format!("{WORKSPACE_MARKER_KEY}: {workspace}");
    if description.is_empty() {
        marker
    } else {
        format!("{description}\n\n{marker}")
    }
}

fn marker_workspace(desc: &str) -> Option<String> {
    jj_lib::trailer::parse_description_trailers(desc)
        .into_iter()
        .find(|trailer| trailer.key == WORKSPACE_MARKER_KEY)
        .map(|trailer| trailer.value)
}

/// Removes the trailing jjpatch workspace marker paragraph from a description.
fn strip_marker(desc: &str) -> String {
    let trimmed = desc.trim_end_matches('\n');
    if marker_workspace(desc).is_none() {
        return trimmed.to_string();
    }
    if let Some((head, tail)) = trimmed.rsplit_once("\n\n") {
        if !tail.is_empty()
            && tail
                .lines()
                .all(|line| line.trim_start().starts_with("Jjpatch-"))
        {
            return head.trim_end_matches('\n').to_string();
        }
    }
    trimmed.to_string()
}

fn is_legacy_marker(desc: &str) -> bool {
    let t = first_line(desc).trim();
    t.starts_with("[VENDOR] ") || t.starts_with("[EXEC] ") || t.starts_with("[PATCH] ")
}

/// Extracts the body of a commit description, dropping the first line and at
/// most one leading blank separator line (the format produced by apply).
fn description_body(desc: &str) -> String {
    let desc = strip_marker(desc);
    let rest = desc.split_once('\n').map(|(_, rest)| rest).unwrap_or("");
    let rest = rest.strip_prefix('\n').unwrap_or(rest);
    rest.trim_end_matches('\n').to_string()
}

fn is_marker(desc: &str) -> bool {
    marker_workspace(desc).is_some() || is_legacy_marker(desc)
}

fn is_colocated_git(store: &Arc<Store>, root: &Path) -> bool {
    match jj_lib::git::get_git_backend(store) {
        Ok(backend) => backend.open_git_repo_at_workdir(root).is_ok(),
        Err(_) => false,
    }
}

fn escape_revset_string(value: &str) -> String {
    value.replace('\\', "\\\\").replace('"', "\\\"")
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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn workspace_marker_round_trip() {
        let description = with_marker(
            &commit_description("[PATCH] 0001-change.patch", Some("preamble line")),
            "default",
        );
        assert_eq!(marker_workspace(&description).as_deref(), Some("default"));
        assert_eq!(description_body(&description), "preamble line");
        assert_eq!(
            strip_marker(&description),
            "[PATCH] 0001-change.patch\n\npreamble line"
        );
        assert_eq!(
            first_line(&strip_marker(&description)),
            "[PATCH] 0001-change.patch"
        );
        assert!(is_marker(&description));
    }

    #[test]
    fn marker_survives_description_edit() {
        let description = with_marker("edited description", "default");
        assert!(is_marker(&description));
        assert_eq!(marker_workspace(&description).as_deref(), Some("default"));
        assert_eq!(strip_marker(&description), "edited description");
    }

    #[test]
    fn legacy_marker_has_no_workspace_binding() {
        let description = commit_description("[EXEC] true", None);
        assert!(is_marker(&description));
        assert_eq!(marker_workspace(&description), None);
        assert_eq!(strip_marker(&description), "[EXEC] true");
    }

    #[test]
    fn failed_trailer_is_stripped_with_workspace_marker() {
        let description = with_failed_trailer(
            &with_marker(&commit_description("[EXEC] false", None), "default"),
            "exec exit status: 1",
        );
        assert_eq!(marker_workspace(&description).as_deref(), Some("default"));
        assert_eq!(strip_marker(&description), "[EXEC] false");
        assert_eq!(first_line(&strip_marker(&description)), "[EXEC] false");
    }

    #[test]
    fn workspace_owner_check_rejects_other_workspace() {
        let description = with_marker("[PATCH] x.patch", "other");
        assert!(check_workspace_owner(&description, "default").is_err());
        assert!(check_workspace_owner(&description, "other").is_ok());
        assert!(check_workspace_owner("[PATCH] x.patch", "default").is_ok());
    }
}
