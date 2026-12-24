use std::fs;

use jj_lib::object_id::ObjectId as _;
use jj_lib::repo::Repo;

use crate::chains::check_workspace_owner;
use crate::marker::{first_line, is_marker};
use crate::series::{discover_series, parse_series};
use crate::session::{App, Session};
use crate::Result;

pub(crate) async fn cmd_status(app: &mut App, series_opt: Option<&str>) -> Result<()> {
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

