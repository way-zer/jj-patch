use std::collections::HashMap;
use std::path::Path;
use std::sync::Arc;

use futures::StreamExt as _;
use jj_lib::backend::CommitId;
use jj_lib::fileset::FilesetAliasesMap;
use jj_lib::id_prefix::IdPrefixContext;
use jj_lib::ref_name::WorkspaceNameBuf;
use jj_lib::repo::Repo;
use jj_lib::revset::RevsetAliasesMap;
use jj_lib::revset::RevsetDiagnostics;
use jj_lib::revset::RevsetExtensions;
use jj_lib::revset::RevsetParseContext;
use jj_lib::revset::RevsetWorkspaceContext;
use jj_lib::revset::SymbolResolver;
use jj_lib::ui_path::RepoPathUiConverter;

use crate::Result;

pub(crate) async fn evaluate_revset(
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

pub(crate) async fn resolve_single_rev(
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

pub(crate) fn escape_revset_string(value: &str) -> String {
    value.replace('\\', "\\\\").replace('"', "\\\"")
}

