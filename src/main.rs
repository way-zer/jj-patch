mod patch;
mod vendor;

use std::collections::HashMap;
use std::env;
use std::fs;
use std::path::{Component, Path, PathBuf};
use std::process::Command;
use std::sync::Arc;

use futures::executor::block_on;
use futures::AsyncReadExt as _;
use futures::StreamExt as _;

use jj_lib::backend::{CommitId, TreeValue};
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
use jj_lib::merged_tree::MergedTree;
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
use jj_lib::workspace::WorkingCopyFreshness;
use jj_lib::workspace::Workspace;
use jj_lib::working_copy::SnapshotOptions;

const BASIC_HELP: &str = "usage:\n  jjpatch apply [--series <path>] [--base <rev>]\n  jjpatch pop [--series <path>]\n  jjpatch status [--series <path>]\n  jjpatch eval '<directive>'\n  jjpatch vendor <dir> <repo[@<rev>]>\n  jjpatch exec <shell command...>";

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
    if args.is_empty() || args[0] == "-h" || args[0] == "--help" {
        println!("{BASIC_HELP}");
        return Ok(());
    }
    if args[0] == "-V" || args[0] == "--version" {
        println!("jjpatch {}", env!("CARGO_PKG_VERSION"));
        return Ok(());
    }
    let command = args[0].as_str();

    if command == "eval" || command == "vendor" || command == "exec" {
        if args.iter().skip(1).any(|a| a == "-h" || a == "--help") {
            println!("{BASIC_HELP}");
            return Ok(());
        }
        let directive = match command {
            "eval" => {
                if args.len() < 2 {
                    return Err(format!("usage: jjpatch eval '<directive>'\n{BASIC_HELP}"));
                }
                args[1..].join(" ")
            }
            "vendor" => {
                if args.len() != 3 {
                    return Err(format!(
                        "usage: jjpatch vendor <dir> <repo[@<rev>]>\n{BASIC_HELP}"
                    ));
                }
                format!("[VENDOR] {} {}", args[1], args[2])
            }
            "exec" => {
                if args.len() < 2 {
                    return Err(format!(
                        "usage: jjpatch exec <shell command...>\n{BASIC_HELP}"
                    ));
                }
                format!("[EXEC] {}", args[1..].join(" "))
            }
            _ => unreachable!(),
        };
        let entry = parse_directive(&directive)?;
        let mut app = App::open().await?;
        return eval_entry(&mut app, &entry).await;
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
                println!("{BASIC_HELP}");
                return Ok(());
            }
            other => return Err(format!("unknown argument: {other}\n{BASIC_HELP}")),
        }
        i += 1;
    }

    let mut app = App::open().await?;
    match command {
        "apply" => cmd_apply(&mut app, series_opt.as_deref(), base_opt.as_deref()).await,
        "pop" => cmd_pop(&mut app, series_opt.as_deref()).await,
        "status" => cmd_status(&mut app, series_opt.as_deref()).await,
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
}

impl App {
    async fn open() -> Result<App> {
        let root = discover_workspace_root()?;
        let repo_dir = root.join(".jj").join("repo");
        let settings = load_settings(&root, &repo_dir)?;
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
        })
    }

    fn workspace_name(&self) -> jj_lib::ref_name::WorkspaceNameBuf {
        self.workspace.workspace_name().to_owned()
    }

    async fn reload_head(&mut self) -> Result<()> {
        self.repo = self
            .workspace
            .load_at_head()
            .await
            .map_err(|e| format!("load jj repo: {e}"))?;
        Ok(())
    }

    async fn wc_commit(&self) -> Result<Commit> {
        let name = self.workspace_name();
        let id = self
            .repo
            .view()
            .get_wc_commit_id(&name)
            .ok_or_else(|| "workspace has no working-copy commit".to_string())?
            .clone();
        self.repo
            .store()
            .get_commit_async(&id)
            .await
            .map_err(|e| format!("read working-copy commit: {e}"))
    }

    /// Snapshots the working copy into `@`. Commits a jj operation only if
    /// the tree changed.
    async fn snapshot(&mut self) -> Result<()> {
        self.snapshot_with_force(None).await
    }

    async fn snapshot_with_force(&mut self, force: Option<&ForceTrack>) -> Result<()> {
        let name = self.workspace_name();
        self.reload_head().await?;
        let repo = self.repo.clone();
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
        let mut locked_ws = self
            .workspace
            .start_working_copy_mutation()
            .await
            .map_err(|e| format!("lock working copy: {e}"))?;
        match WorkingCopyFreshness::check_stale(
            locked_ws.locked_wc(),
            &wc_commit,
            &repo,
        )
        .await
        .map_err(|e| format!("check working copy freshness: {e}"))?
        {
            WorkingCopyFreshness::Fresh => {}
            WorkingCopyFreshness::Updated(_) => {
                return Err("working copy operation is newer than repository; run jj first".to_string());
            }
            WorkingCopyFreshness::WorkingCopyStale => {
                return Err("working copy is stale; run jj first".to_string());
            }
            WorkingCopyFreshness::SiblingOperation => {
                return Err("working copy operation is a sibling of repository head; run jj first".to_string());
            }
        }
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
        let (new_tree, _stats) = locked_ws
            .locked_wc()
            .snapshot(&options)
            .await
            .map_err(|e| format!("snapshot working copy: {e}"))?;
        if new_tree.tree_ids_and_labels() != wc_commit.tree().tree_ids_and_labels() {
            let mut tx = repo.start_transaction();
            let new_wc = tx
                .repo_mut()
                .rewrite_commit(&wc_commit)
                .await
                .set_tree(new_tree)
                .write()
                .await
                .map_err(|e| format!("snapshot commit: {e}"))?;
            tx.repo_mut()
                .set_wc_commit(name.clone(), new_wc.id().clone())
                .map_err(|e| format!("set working-copy commit: {e}"))?;
            tx.repo_mut()
                .rebase_descendants()
                .await
                .map_err(|e| format!("rebase descendants: {e}"))?;
            let new_repo = tx
                .commit("jjpatch: snapshot working copy")
                .await
                .map_err(|e| format!("commit snapshot operation: {e}"))?;
            locked_ws
                .finish(new_repo.op_id().clone())
                .await
                .map_err(|e| format!("finish working-copy snapshot: {e}"))?;
            self.repo = new_repo;
        } else {
            locked_ws
                .finish(repo.op_id().clone())
                .await
                .map_err(|e| format!("finish working-copy snapshot: {e}"))?;
            self.repo = repo;
        }
        Ok(())
    }

    /// Updates the working copy and app state after a transaction that
    /// changed this workspace's working-copy commit.
    async fn after_tx(
        &mut self,
        tx: Transaction,
        description: &str,
        old_wc: &Commit,
        new_wc_id: CommitId,
    ) -> Result<Arc<ReadonlyRepo>> {
        let new_repo = tx
            .commit(description)
            .await
            .map_err(|e| format!("commit jj operation: {e}"))?;
        let new_wc = new_repo
            .store()
            .get_commit_async(&new_wc_id)
            .await
            .map_err(|e| format!("read new working-copy commit: {e}"))?;
        self.workspace
            .check_out(
                new_repo.op_id().clone(),
                Some(&old_wc.tree()),
                &new_wc,
            )
            .await
            .map_err(|e| format!("check out working copy: {e}"))?;
        self.repo = new_repo.clone();
        Ok(new_repo)
    }

    /// Creates a new empty working-copy commit on top of `parent_id` and
    /// checks out its tree (`jj new <parent>`).
    async fn new_commit_on(&mut self, parent_id: &CommitId) -> Result<Commit> {
        let name = self.workspace_name();
        let repo = self.repo.clone();
        let parent = repo
            .store()
            .get_commit_async(parent_id)
            .await
            .map_err(|e| format!("read parent commit: {e}"))?;
        let old_wc = self.wc_commit().await?;
        let mut tx = repo.start_transaction();
        let new_commit = tx
            .repo_mut()
            .new_commit(vec![parent_id.clone()], parent.tree())
            .write()
            .await
            .map_err(|e| format!("create commit: {e}"))?;
        tx.repo_mut()
            .edit(name, &new_commit)
            .await
            .map_err(|e| format!("set working-copy commit: {e}"))?;
        tx.repo_mut()
            .rebase_descendants()
            .await
            .map_err(|e| format!("rebase descendants: {e}"))?;
        self.after_tx(tx, "jjpatch: new commit", &old_wc, new_commit.id().clone())
            .await?;
        Ok(new_commit)
    }

    /// Creates a new commit on `parent_id` and switches the working copy to
    /// it without abandoning or rewriting the previous working-copy commit.
    /// Used to run pipeline directives while preserving `@` for a later
    /// rebase.
    async fn switch_to_new_work_commit(&mut self, parent_id: &CommitId) -> Result<Commit> {
        let name = self.workspace_name();
        let repo = self.repo.clone();
        let parent = repo
            .store()
            .get_commit_async(parent_id)
            .await
            .map_err(|e| format!("read parent commit: {e}"))?;
        let old_wc = self.wc_commit().await?;
        let mut tx = repo.start_transaction();
        let new_commit = tx
            .repo_mut()
            .new_commit(vec![parent_id.clone()], parent.tree())
            .write()
            .await
            .map_err(|e| format!("create working commit: {e}"))?;
        tx.repo_mut()
            .set_wc_commit(name, new_commit.id().clone())
            .map_err(|e| format!("set working-copy commit: {e}"))?;
        let new_repo = tx
            .commit("jjpatch: prepare working commit")
            .await
            .map_err(|e| format!("commit jj operation: {e}"))?;
        let new_wc = new_repo
            .store()
            .get_commit_async(new_commit.id())
            .await
            .map_err(|e| format!("read new working commit: {e}"))?;
        self.workspace
            .check_out(new_repo.op_id().clone(), Some(&old_wc.tree()), &new_wc)
            .await
            .map_err(|e| format!("check out working copy: {e}"))?;
        self.repo = new_repo;
        Ok(new_wc)
    }

    /// Rebases the original working-copy commit onto the newly built pipeline
    /// tip, preserving its content/change id and making it `@` again.
    async fn rebase_working_commit_onto(
        &mut self,
        working: &Commit,
        new_parent: &Commit,
    ) -> Result<Commit> {
        let name = self.workspace_name();
        let repo = self.repo.clone();
        let old_wc = self.wc_commit().await?;
        let mut tx = repo.start_transaction();
        let rebased = jj_lib::rewrite::rebase_commit(
            tx.repo_mut(),
            working.clone(),
            vec![new_parent.id().clone()],
        )
        .await
        .map_err(|e| format!("rebase working-copy commit: {e}"))?;
        tx.repo_mut()
            .set_wc_commit(name, rebased.id().clone())
            .map_err(|e| format!("set working-copy commit: {e}"))?;
        tx.repo_mut()
            .rebase_descendants()
            .await
            .map_err(|e| format!("rebase descendants: {e}"))?;
        self.after_tx(
            tx,
            "jjpatch: rebase working-copy commit",
            &old_wc,
            rebased.id().clone(),
        )
        .await?;
        Ok(rebased)
    }

    /// Rewrites the existing working-copy commit onto `new_parent` with the
    /// parent's tree (preserving its change id and description). Used by pop
    /// so the popped result stays in the same working `@` for the user.
    async fn reset_working_commit_onto(
        &mut self,
        working: &Commit,
        new_parent: &Commit,
    ) -> Result<Commit> {
        let name = self.workspace_name();
        let repo = self.repo.clone();
        let old_wc = self.wc_commit().await?;
        let mut tx = repo.start_transaction();
        let new_wc = tx
            .repo_mut()
            .rewrite_commit(working)
            .await
            .set_parents(vec![new_parent.id().clone()])
            .set_tree(new_parent.tree())
            .write()
            .await
            .map_err(|e| format!("reset working-copy commit: {e}"))?;
        tx.repo_mut()
            .set_wc_commit(name, new_wc.id().clone())
            .map_err(|e| format!("set working-copy commit: {e}"))?;
        tx.repo_mut()
            .rebase_descendants()
            .await
            .map_err(|e| format!("rebase descendants: {e}"))?;
        self.after_tx(tx, "jjpatch: pop onto working copy", &old_wc, new_wc.id().clone())
            .await?;
        Ok(new_wc)
    }

    async fn describe_wc(&mut self, description: &str) -> Result<()> {
        let name = self.workspace_name();
        let repo = self.repo.clone();
        let old_wc = self.wc_commit().await?;
        let mut tx = repo.start_transaction();
        let new_wc = tx
            .repo_mut()
            .rewrite_commit(&old_wc)
            .await
            .set_description(description)
            .write()
            .await
            .map_err(|e| format!("describe commit: {e}"))?;
        tx.repo_mut()
            .set_wc_commit(name, new_wc.id().clone())
            .map_err(|e| format!("set working-copy commit: {e}"))?;
        tx.repo_mut()
            .rebase_descendants()
            .await
            .map_err(|e| format!("rebase descendants: {e}"))?;
        self.after_tx(tx, "jjpatch: describe", &old_wc, new_wc.id().clone())
            .await?;
        Ok(())
    }

    /// Restores the repository view to `target` and checks out the target
    /// workspace commit. Equivalent to `jj op restore` for our purposes.
    async fn rollback_to(&mut self, target: &Arc<ReadonlyRepo>) -> Result<()> {
        let name = self.workspace_name();
        // Capture any partial working-tree mutations left by the failed
        // directive first, so the checkout back to the target commit knows to
        // restore/remove those files.
        self.snapshot().await?;
        let current = self
            .workspace
            .load_at_head()
            .await
            .map_err(|e| format!("load jj repo: {e}"))?;
        let target_view = target.view().store_view().clone();
        let mut tx = current.start_transaction();
        tx.repo_mut().set_view(target_view);
        let new_repo = tx
            .commit("jjpatch: rollback")
            .await
            .map_err(|e| format!("commit rollback operation: {e}"))?;
        let wc_id = target
            .view()
            .get_wc_commit_id(&name)
            .cloned()
            .ok_or_else(|| "target operation has no working-copy commit".to_string())?;
        let wc_commit = target
            .store()
            .get_commit_async(&wc_id)
            .await
            .map_err(|e| format!("read target working-copy commit: {e}"))?;
        self.workspace
            .check_out(new_repo.op_id().clone(), None, &wc_commit)
            .await
            .map_err(|e| format!("check out rollback target: {e}"))?;
        self.repo = new_repo;
        Ok(())
    }

    async fn hide_commits(&mut self, commit_ids: &[CommitId]) -> Result<()> {
        let repo = self.repo.clone();
        let mut tx = repo.start_transaction();
        for id in commit_ids {
            tx.repo_mut().remove_head(id);
        }
        self.repo = tx
            .commit("jjpatch: hide pipeline commits")
            .await
            .map_err(|e| format!("commit hide operation: {e}"))?;
        Ok(())
    }
}

// ---------------------------------------------------------------------------
// Commands
// ---------------------------------------------------------------------------

async fn eval_entry(app: &mut App, entry: &Entry) -> Result<()> {
    app.snapshot().await?;
    let rollback = app.repo.clone();
    let result: Result<(String, String)> = async {
        let working = app.wc_commit().await?;
        if is_marker(first_line(working.description())) {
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
            let patch_path = safe_join(&app.root, path)?;
            if !patch_path.is_file() {
                return Err(format!("patch file not found: {}", patch_path.display()));
            }
            let bytes = fs::read(&patch_path)
                .map_err(|e| format!("read patch {}: {e}", patch_path.display()))?;
            preloaded_patches.insert(patch_path, bytes);
        }
        app.switch_to_new_work_commit(&base_id).await?;
        let (force, body, line) = apply_entry(app, &app.root.clone(), entry, Some(&preloaded_patches)).await?;
        app.snapshot_with_force(force.as_ref()).await?;
        let description = commit_description(&line, body.as_deref());
        app.describe_wc(&description).await?;
        let marker = app.wc_commit().await?;
        let marker_change = marker.change_id().reverse_hex();
        app.rebase_working_commit_onto(&working, &marker).await?;
        Ok((line, marker_change))
    }
    .await;
    match result {
        Ok((line, change)) => {
            println!("created {} (change {})", line, change);
            Ok(())
        }
        Err(err) => match app.rollback_to(&rollback).await {
            Ok(()) => Err(format!(
                "{err}\nrolled back to operation {}",
                rollback.op_id().hex()
            )),
            Err(rb) => Err(format!(
                "{err}\nrollback to operation {} failed: {rb}",
                rollback.op_id().hex()
            )),
        },
    }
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

    app.snapshot().await?;
    let working = app.wc_commit().await?;
    let initial_desc = first_line(working.description()).to_string();
    if is_marker(&initial_desc) {
        return Err(
            "working copy @ is already a pipeline commit; run `jjpatch pop` first".to_string(),
        );
    }
    if base_opt.is_none() && working.parent_ids().len() == 1 {
        let parent = app
            .repo
            .store()
            .get_commit_async(&working.parent_ids()[0])
            .await
            .map_err(|e| format!("read parent commit: {e}"))?;
        if is_marker(first_line(parent.description())) {
            return Err(
                "pipeline already ends at @-; run `jjpatch pop` first or pass --base".to_string(),
            );
        }
    }
    if working.parent_ids().len() != 1 && base_opt.is_none() {
        return Err(
            "working copy @ must have exactly one parent to apply series".to_string(),
        );
    }
    let base_commit = if let Some(rev) = base_opt {
        resolve_single_rev(app, rev).await?
    } else {
        working.parent_ids()[0].clone()
    };
    let rollback = app.repo.clone();

    let result = apply_entries(app, &series_path, &entries, &base_commit, &working).await;
    match result {
        Ok(()) => Ok(()),
        Err(err) => match app.rollback_to(&rollback).await {
            Ok(()) => Err(format!(
                "{err}\napply failed; rolled back to operation {}",
                rollback.op_id().hex()
            )),
            Err(rollback_err) => Err(format!(
                "{err}\nrollback to operation {} failed: {rollback_err}",
                rollback.op_id().hex()
            )),
        },
    }
}

async fn apply_entries(
    app: &mut App,
    series_path: &Path,
    entries: &[Entry],
    base_commit: &CommitId,
    working: &Commit,
) -> Result<()> {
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
    let mut cur = app.switch_to_new_work_commit(base_commit).await?;
    for (idx, entry) in entries.iter().enumerate() {
        if idx > 0 {
            let parent_id = cur.id().clone();
            app.switch_to_new_work_commit(&parent_id).await?;
        }
        let (force, body, line) = apply_entry(app, series_dir, entry, Some(&preloaded_patches)).await?;
        app.snapshot_with_force(force.as_ref()).await?;
        let description = commit_description(&line, body.as_deref());
        app.describe_wc(&description).await?;
        cur = app.wc_commit().await?;
    }
    let rebased = app.rebase_working_commit_onto(working, &cur).await?;
    println!(
        "applied {} series entries on top of {}; pipeline ends at {}; rebased working copy @ ({})",
        entries.len(),
        base_commit.hex(),
        cur.id().hex(),
        rebased.change_id().reverse_hex()
    );
    Ok(())
}

async fn apply_entry(
    app: &App,
    series_dir: &Path,
    entry: &Entry,
    preloaded_patches: Option<&HashMap<PathBuf, Vec<u8>>>,
) -> Result<(Option<ForceTrack>, Option<String>, String)> {
    match &entry.kind {
        EntryKind::Vendor { dir, repo, rev } => {
            let resolved = vendor::vendor_into(&app.root, dir, repo, rev.as_deref())?;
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
                .current_dir(&app.root)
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
            let parsed = patch::parse_patch(&bytes)
                .map_err(|e| format!("patch does not apply cleanly: {}: {e}", patch_path.display()))?;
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
            patch::apply_patch(&app.root, &parsed)
                .map_err(|e| format!("patch does not apply cleanly: {}: {e}", patch_path.display()))?;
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

    app.snapshot().await?;
    let at = app.wc_commit().await?;
    let repo = app.repo.clone();
    let at_desc = first_line(at.description()).to_string();
    let (chain_start, working_tip) = if is_marker(&at_desc) {
        // Legacy state: the working-copy commit itself is a pipeline commit.
        (at, None)
    } else if at.parent_ids().len() == 1 {
        // Normal state: @ is just the working-copy commit; the pipeline chain
        // ends at @-.
        let parent = repo
            .store()
            .get_commit_async(&at.parent_ids()[0])
            .await
            .map_err(|e| format!("read parent commit: {e}"))?;
        if !is_marker(first_line(parent.description())) {
            return Err("working copy @ has no pipeline commit at @-; nothing to pop".to_string());
        }
        (parent, Some(at))
    } else {
        return Err("working copy @ has no pipeline commit at @-; nothing to pop".to_string());
    };

    let mut chain_tip_to_base: Vec<(Commit, String)> = Vec::new();
    let mut cur = chain_start;
    let base_commit;
    loop {
        let cur_desc = first_line(cur.description()).to_string();
        if !is_marker(&cur_desc) {
            return Err("internal error: chain walk lost marker".to_string());
        }
        if cur.parent_ids().len() != 1 {
            return Err(format!(
                "pipeline commit {} must have exactly one parent",
                cur.id().hex()
            ));
        }
        let parent_id = cur.parent_ids()[0].clone();
        chain_tip_to_base.push((cur, cur_desc));
        let parent = repo
            .store()
            .get_commit_async(&parent_id)
            .await
            .map_err(|e| format!("read pipeline commit: {e}"))?;
        if is_marker(first_line(parent.description())) {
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
        let line = desc.trim().to_string();
        let entry = parse_directive(&line)?;
        new_lines.push(line);
        parsed_entries.push(entry);
    }

    // Collect patch contents while the chain commits are still visible.
    let series_dir = series_path
        .parent()
        .ok_or_else(|| "series file has no parent directory".to_string())?;
    let mut patch_writes: Vec<(PathBuf, Vec<u8>)> = Vec::new();
    for ((commit, _), entry) in chain.iter().zip(parsed_entries.iter()) {
        if let EntryKind::Patch { path } = &entry.kind {
            let parent = repo
                .store()
                .get_commit_async(&commit.parent_ids()[0])
                .await
                .map_err(|e| format!("read parent commit: {e}"))?;
            let diff = export_commit_diff(&repo.store(), &parent.tree(), &commit.tree()).await?;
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

    // Move working copy back onto the base tree (removing vendored/exec files
    // and applied patch changes), preserving the existing @ commit when it is
    // the normal working commit above the pipeline.
    let base_id = base_commit.id().clone();
    if let Some(tip) = &working_tip {
        app.reset_working_commit_onto(tip, &base_commit).await?;
    } else {
        app.new_commit_on(&base_id).await?;
    }

    let mut commit_ids: Vec<CommitId> = chain.iter().map(|(c, _)| c.id().clone()).collect();
    if let Some(tip) = &working_tip {
        if !commit_ids.contains(tip.id()) {
            commit_ids.push(tip.id().clone());
        }
    }
    app.hide_commits(&commit_ids).await?;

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
    app.snapshot().await?;

    println!(
        "popped {} pipeline commits; @ is back on top of {} with the popped patch/series changes as working-copy edits",
        chain.len(),
        base_id.hex()
    );
    Ok(())
}

async fn cmd_status(app: &mut App, series_opt: Option<&str>) -> Result<()> {
    let series_path = discover_series(&app.root, series_opt)?;
    let text = fs::read_to_string(&series_path)
        .map_err(|e| format!("read {}: {e}", series_path.display()))?;
    let entries = parse_series(&text)?;
    app.snapshot().await?;
    let at = app.wc_commit().await?;
    let desc = first_line(at.description()).to_string();
    let empty = at
        .is_empty(app.repo.index())
        .await
        .map_err(|e| format!("check if commit is empty: {e}"))?;
    println!("repo: {}", app.root.display());
    println!(
        "series: {} ({} directives)",
        series_path.display(),
        entries.len()
    );
    println!("@ commit: {}", at.id().hex());
    println!("@ change: {}", at.change_id().reverse_hex());
    println!("@ empty: {empty}");
    println!("@ description: {desc}");
    if is_marker(&desc) {
        println!("state: applied (legacy: working copy is a pipeline commit)");
    } else if at.parent_ids().len() == 1 {
        let parent = app
            .repo
            .store()
            .get_commit_async(&at.parent_ids()[0])
            .await
            .map_err(|e| format!("read parent commit: {e}"))?;
        if is_marker(first_line(parent.description())) {
            println!("state: applied (pipeline ends at @-; working copy is @)");
        } else {
            println!("state: base/clean");
        }
    } else {
        println!("state: base/clean");
    }
    Ok(())
}

// ---------------------------------------------------------------------------
// Revset resolution for --base
// ---------------------------------------------------------------------------

async fn resolve_single_rev(app: &App, rev: &str) -> Result<CommitId> {
    let extensions = Arc::new(RevsetExtensions::new());
    let aliases = RevsetAliasesMap::new();
    let fileset_aliases = FilesetAliasesMap::new();
    let ui_paths = RepoPathUiConverter::Fs {
        cwd: app.root.clone(),
        base: app.root.clone(),
    };
    let ws_name = app.workspace_name();
    let ws_ctx = RevsetWorkspaceContext {
        path_converter: &ui_paths,
        workspace_name: &ws_name,
    };
    let now = jiff::Timestamp::now().to_zoned_datetime(jiff::tz::TimeZone::UTC);
    let context = RevsetParseContext {
        aliases_map: &aliases,
        local_variables: HashMap::new(),
        user_email: app.workspace.settings().user_email(),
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
    let resolver = SymbolResolver::new(app.repo.as_ref(), &extensions.symbol_resolvers())
        .with_id_prefix_context(&id_prefix_context);
    let resolved = expr
        .resolve_user_expression(app.repo.as_ref(), &resolver)
        .await
        .map_err(|e| format!("resolve revision {rev:?}: {e}"))?;
    let revset = resolved
        .evaluate()
        .map_err(|e| format!("evaluate revision {rev:?}: {e}"))?;
    let mut stream = revset.stream();
    let mut ids = Vec::new();
    while let Some(id) = stream.next().await {
        ids.push(id.map_err(|e| format!("evaluate revision {rev:?}: {e}"))?);
        if ids.len() > 10 {
            break;
        }
    }
    match ids.len() {
        0 => Err(format!("revision {rev:?} resolved to no commits")),
        1 => Ok(ids.pop().unwrap()),
        n => {
            if n > 10 {
                Err(format!(
                    "revision {rev:?} resolved to multiple commits (expected exactly 1)"
                ))
            } else {
                Err(format!(
                    "revision {rev:?} resolved to multiple commits (expected exactly 1)"
                ))
            }
        }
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

/// Extracts the body of a commit description, dropping the first line and at
/// most one leading blank separator line (the format produced by apply).
fn description_body(desc: &str) -> String {
    let rest = desc.split_once('\n').map(|(_, rest)| rest).unwrap_or("");
    let rest = rest.strip_prefix('\n').unwrap_or(rest);
    rest.trim_end_matches('\n').to_string()
}

fn is_marker(desc: &str) -> bool {
    let t = desc.trim();
    t.starts_with("[VENDOR] ") || t.starts_with("[EXEC] ") || t.starts_with("[PATCH] ")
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
