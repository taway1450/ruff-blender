//! Editor navigation for Blender's name strings (`layout.operator("my_addon.run")`) and the
//! operator names of `bpy.ops` chains, which ty's own navigation sees as plain strings and members
//! of a synthesised type.

use ruff_db::files::FileRange;
use ruff_db::parsed::parsed_module;
use ruff_text_size::{TextRange, TextSize};
use ty_python_core::ProgramFile;
use ty_python_semantic::SemanticModel;
use ty_python_semantic::types::{
    BlenderNavigationTarget, blender_can_rename, blender_definition, blender_references,
    blender_rename as semantic_rename,
};

use crate::goto::find_goto_target;
use crate::references::{ReferencesMode, references as symbol_references};
use crate::{Db, NavigationTarget, NavigationTargets, RangedValue, ReferenceKind, ReferenceTarget};

/// The definitions of the Blender name at `offset`, when there is one there.
pub(crate) fn goto_definition(
    db: &dyn Db,
    file: ProgramFile<'_>,
    offset: TextSize,
) -> Option<RangedValue<NavigationTargets>> {
    let (range, targets) = blender_definition(db, file, offset)?;
    Some(RangedValue {
        range: FileRange::new(file.file(db), range),
        value: NavigationTargets::unique(targets.into_iter().map(navigation_target)),
    })
}

/// The references of the Blender name at `offset`, when there is one there: its Name sites, and
/// ty's own references of the add-on class that defines it or the definition of a built-in one.
pub(crate) fn references(
    db: &dyn Db,
    file: ProgramFile<'_>,
    offset: TextSize,
    mode: ReferencesMode,
) -> Option<Vec<ReferenceTarget>> {
    let found = blender_references(db, file, offset)?;
    let declarations = !matches!(mode, ReferencesMode::ReferencesSkipDeclaration);
    let mut targets: Vec<ReferenceTarget> = found
        .sites
        .iter()
        .filter(|site| declarations || !site.declaration)
        .map(|site| {
            let kind = if site.declaration {
                ReferenceKind::Other
            } else {
                ReferenceKind::Read
            };
            ReferenceTarget::new(site.file, site.range, kind)
        })
        .collect();
    if declarations && let Some(definition) = found.definition {
        targets.push(ReferenceTarget::new(
            definition.file,
            definition.focus_range,
            ReferenceKind::Other,
        ));
    }
    if let Some(class) = found.class {
        // The class's own references are searched from its name, in every file; a document
        // highlight keeps those of the current file below.
        let class_mode = match mode {
            ReferencesMode::ReferencesSkipDeclaration => mode,
            _ => ReferencesMode::References,
        };
        let class_file = ProgramFile::new(db, class.file, file.program(db));
        let module = parsed_module(db, class_file.python_file(db)).load(db);
        let model = SemanticModel::new(db, class_file);
        if let Some(target) = find_goto_target(&model, &module, class.focus_range.start()) {
            targets
                .extend(symbol_references(db, class_file, &target, class_mode).unwrap_or_default());
        }
    }
    if matches!(mode, ReferencesMode::DocumentHighlights) {
        targets.retain(|target| target.file() == file.file(db));
    }
    targets.sort_by_key(|target| (target.file(), target.range().start()));
    targets.dedup();
    Some(targets)
}

/// The range a rename of the Blender name at `offset` replaces: `None` when there is no Blender
/// name there, `Some(None)` when there is one that cannot be renamed.
pub(crate) fn can_rename(
    db: &dyn Db,
    file: ProgramFile<'_>,
    offset: TextSize,
) -> Option<Option<TextRange>> {
    blender_can_rename(db, file, offset)
}

/// The edits that rename the Blender name at `offset` to `new_name`, each with its own text (every
/// site keeps its spelling), or why the rename is refused. `None` when there is no Blender name at
/// `offset`.
pub fn blender_rename(
    db: &dyn Db,
    file: ProgramFile<'_>,
    offset: TextSize,
    new_name: &str,
) -> Option<Result<Vec<RangedValue<String>>, String>> {
    let edits = semantic_rename(db, file, offset, new_name)?;
    Some(edits.map(|edits| {
        edits
            .into_iter()
            .map(|(file, range, text)| RangedValue {
                range: FileRange::new(file, range),
                value: text,
            })
            .collect()
    }))
}

fn navigation_target(target: BlenderNavigationTarget) -> NavigationTarget {
    NavigationTarget {
        file: target.file,
        focus_range: target.focus_range,
        full_range: target.full_range,
    }
}
