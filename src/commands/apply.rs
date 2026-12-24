use std::collections::HashMap;
use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;

use jj_lib::commit::Commit;
use jj_lib::object_id::ObjectId as _;
use jj_lib::repo_path::RepoPathBuf;
use jj_lib::repo::Repo;

use crate::chains::{check_workspace_owner, cleanup_stray_chains};
use crate::marker::{commit_description, is_marker, with_marker};
use crate::revset::resolve_single_rev;
use crate::series::{discover_series, parse_series, Entry, EntryKind};
use crate::session::{App, ForceTrack, Session};
use crate::util::safe_join;
use crate::vendor;
use crate::patch;
use crate::Result;

pub(crate) async fn cmd_apply(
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

pub(crate) async fn apply_entry(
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

