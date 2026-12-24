use std::fs;
use std::path::PathBuf;

use jj_lib::backend::CommitId;
use jj_lib::commit::Commit;
use jj_lib::object_id::ObjectId as _;
use jj_lib::repo::Repo;

use crate::chains::check_workspace_owner;
use crate::marker::{description_body, first_line, is_marker, strip_marker};
use crate::patch_export::export_commit_diff;
use crate::series::{parse_directive, series_path_for_pop, EntryKind};
use crate::session::{App, Session};
use crate::util::safe_join;
use crate::Result;

pub(crate) async fn cmd_pop(app: &mut App, series_opt: Option<&str>) -> Result<()> {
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

