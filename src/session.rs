use std::path::{Path, PathBuf};
use std::sync::Arc;

use jj_lib::backend::CommitId;
use jj_lib::commit::Commit;
use jj_lib::default_backend_factories::default_backend_factories;
use jj_lib::default_backend_factories::default_working_copy_factories;
use jj_lib::default_backend_factories::default_workspace_loader_factory;
use jj_lib::gitignore::GitIgnoreFile;
use jj_lib::matchers::EverythingMatcher;
use jj_lib::matchers::FilesMatcher;
use jj_lib::matchers::NothingMatcher;
use jj_lib::matchers::PrefixMatcher;
use jj_lib::merged_tree::MergedTree;
use jj_lib::op_store::OperationId;
use jj_lib::ref_name::WorkspaceNameBuf;
use jj_lib::repo::ReadonlyRepo;
use jj_lib::repo::Repo;
use jj_lib::repo_path::RepoPathBuf;
use jj_lib::store::Store;
use jj_lib::transaction::Transaction;
use jj_lib::workspace::LockedWorkspace;
use jj_lib::workspace::WorkingCopyFreshness;
use jj_lib::workspace::Workspace;
use jj_lib::working_copy::SnapshotOptions;

use crate::config::{discover_workspace_root, load_settings};
use crate::Result;

#[derive(Debug, Clone)]
pub(crate) enum ForceTrack {
    Files(Vec<RepoPathBuf>),
    Prefix(Vec<RepoPathBuf>),
}

pub(crate) struct App {
    pub(crate) root: PathBuf,
    pub(crate) workspace: Workspace,
    pub(crate) repo: Arc<ReadonlyRepo>,
    pub(crate) user_email: String,
}

impl App {
    pub(crate) async fn open() -> Result<App> {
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

    pub(crate) fn workspace_name(&self) -> WorkspaceNameBuf {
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
pub(crate) struct Session<'a> {
    pub(crate) root: PathBuf,
    pub(crate) name: WorkspaceNameBuf,
    pub(crate) locked: LockedWorkspace<'a>,
    pub(crate) tx: Transaction,
    pub(crate) orig_op_id: OperationId,
    /// Working-copy commit from the base operation, before the initial
    /// snapshot. Used to update the colocated Git HEAD/index consistently.
    pub(crate) orig_wc: Commit,
    /// Working-copy commit after the initial snapshot (includes the user's
    /// uncommitted edits). This is what a failed command restores.
    pub(crate) initial_wc: Commit,
    /// Current working-copy commit in the staged transaction.
    pub(crate) working: Commit,
}

impl<'a> Session<'a> {
    pub(crate) async fn start(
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
    pub(crate) async fn snapshot_tree(&mut self, force: Option<&ForceTrack>) -> Result<MergedTree> {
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
    pub(crate) async fn snapshot_working(&mut self) -> Result<()> {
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
    pub(crate) async fn rewrite(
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
    pub(crate) async fn set_working(&mut self, new_wc: Commit) -> Result<()> {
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
    pub(crate) async fn checkout_new_commit_on(&mut self, parent: &Commit) -> Result<Commit> {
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
    pub(crate) async fn rebase_working_onto(&mut self, new_parent: &Commit) -> Result<Commit> {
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
    pub(crate) async fn abandon_commits(&mut self, commit_ids: &[CommitId]) -> Result<()> {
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

    pub(crate) fn has_changes(&self) -> bool {
        self.tx.repo().has_changes()
    }

    pub(crate) fn workspace(&self) -> &str {
        self.name.as_str()
    }

    /// Commits the staged transaction as one jj operation and finishes the
    /// working-copy update.
    pub(crate) async fn finish(mut self, description: &str) -> Result<Arc<ReadonlyRepo>> {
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
    pub(crate) async fn release(self) -> Result<()> {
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
    pub(crate) async fn abort(mut self) -> Result<()> {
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

pub(crate) fn is_colocated_git(store: &Arc<Store>, root: &Path) -> bool {
    match jj_lib::git::get_git_backend(store) {
        Ok(backend) => backend.open_git_repo_at_workdir(root).is_ok(),
        Err(_) => false,
    }
}

