use std::path::Path;

use jj_lib::backend::CommitId;
use jj_lib::ref_name::WorkspaceNameBuf;
use jj_lib::repo::Repo;

use crate::marker::{is_marker, marker_workspace};
use crate::revset::{escape_revset_string, evaluate_revset};
use crate::session::Session;
use crate::Result;

pub(crate) fn check_workspace_owner(desc: &str, current_workspace: &str) -> Result<()> {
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
pub(crate) async fn active_chain_ids(session: &Session<'_>) -> Result<Vec<CommitId>> {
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
pub(crate) async fn active_chain_ids_all_workspaces(session: &Session<'_>) -> Result<Vec<CommitId>> {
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
pub(crate) async fn cleanup_stray_chains(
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


#[cfg(test)]
mod tests {
    use super::*;
    use crate::marker::with_marker;

    #[test]
    fn workspace_owner_check_rejects_other_workspace() {
        let description = with_marker("[PATCH] x.patch", "other");
        assert!(check_workspace_owner(&description, "default").is_err());
        assert!(check_workspace_owner(&description, "other").is_ok());
        assert!(check_workspace_owner("[PATCH] x.patch", "default").is_ok());
    }
}
