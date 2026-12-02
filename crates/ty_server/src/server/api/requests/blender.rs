//! Rename for Blender's name strings (`layout.operator("my_addon.run")`): unlike a Python name,
//! every site keeps its own spelling, so each edit carries its own text, and a new name Blender
//! would refuse is an error rather than an empty result.

use std::collections::HashMap;

use lsp_server::ErrorCode;
use lsp_types::WorkspaceEdit;
use ruff_db::files::File;
use ruff_text_size::TextSize;
use ty_ide::blender_rename;
use ty_project::{ProjectDatabase, SemanticDb as _};

use crate::document::extend_lsp_edits;
use crate::server;
use crate::server::api::LSPResult;
use crate::session::DocumentSnapshot;

/// The workspace edit that renames the Blender name at `offset`, or the error that refuses
/// `new_name`. `None` when there is no Blender name at `offset`.
pub(super) fn rename(
    db: &ProjectDatabase,
    snapshot: &DocumentSnapshot,
    file: File,
    offset: TextSize,
    new_name: &str,
) -> Option<server::Result<Option<WorkspaceEdit>>> {
    let edits = match blender_rename(db, db.program_file(file), offset, new_name)? {
        Ok(edits) => edits,
        Err(message) => {
            return Some(Err(anyhow::anyhow!(message)).with_failure_code(ErrorCode::InvalidParams));
        }
    };
    let mut changes = HashMap::new();
    extend_lsp_edits(db, snapshot.encoding(), edits, &mut changes);
    Some(Ok((!changes.is_empty()).then(|| WorkspaceEdit {
        changes: Some(changes),
        document_changes: None,
        change_annotations: None,
    })))
}
