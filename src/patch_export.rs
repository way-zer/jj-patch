use std::sync::Arc;

use futures::AsyncReadExt as _;
use futures::StreamExt as _;
use jj_lib::backend::TreeValue;
use jj_lib::matchers::EverythingMatcher;
use jj_lib::object_id::ObjectId as _;
use jj_lib::merged_tree::MergedTree;
use jj_lib::repo_path::RepoPath;
use jj_lib::store::Store;

use crate::patch;
use crate::Result;

pub(crate) async fn read_store_file(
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

pub(crate) async fn tree_value_to_content(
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

pub(crate) async fn export_commit_diff(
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

