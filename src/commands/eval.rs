use std::collections::HashMap;
use std::fs;
use std::path::PathBuf;

use jj_lib::repo::Repo;

use crate::chains::{check_workspace_owner, cleanup_stray_chains};
use crate::commands::apply::apply_entry;
use crate::marker::{commit_description, is_marker, with_marker};
use crate::series::{discover_series, Entry, EntryKind};
use crate::session::{App, Session};
use crate::util::safe_join;
use crate::Result;

pub(crate) async fn eval_entry(app: &mut App, entry: &Entry, series_opt: Option<&str>) -> Result<()> {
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

