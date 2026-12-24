use jj_lib::repo::Repo;

use crate::chains::active_chain_ids_all_workspaces;
use crate::marker::{is_marker, marker_workspace, WORKSPACE_MARKER_KEY};
use crate::revset::{escape_revset_string, evaluate_revset};
use crate::session::{App, Session};
use crate::Result;

pub(crate) async fn cmd_clean(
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

