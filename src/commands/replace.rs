use std::collections::HashMap;
use std::fs;
use std::path::PathBuf;
use std::sync::Arc;

use jj_lib::backend::{ChangeId, CommitId, CopyId, TreeValue};
use jj_lib::commit::Commit;
use jj_lib::merge::Merge;
use jj_lib::merged_tree::MergedTree;
use jj_lib::merged_tree_builder::MergedTreeBuilder;
use jj_lib::object_id::ObjectId as _;
use jj_lib::repo::Repo;
use jj_lib::repo_path::RepoPathBuf;
use jj_lib::store::Store;

use crate::chains::{check_workspace_owner, cleanup_stray_chains};
use crate::commands::apply::apply_entry;
use crate::exec::{run_exec_capture, truncate_stderr};
use crate::marker::{
    commit_description, first_line, is_marker, strip_marker, with_failed_trailer, with_marker,
};
use crate::revset::evaluate_revset;
use crate::series::{discover_series, parse_directive, EntryKind};
use crate::session::{App, Session};
use crate::util::safe_join;
use crate::Result;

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

pub(crate) async fn eval_replace(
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

pub(crate) async fn cmd_vendor_rebase(app: &mut App, dir: &str, rev_opt: Option<&str>) -> Result<()> {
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

