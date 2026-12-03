//! Which add-on a file belongs to.
//!
//! - An add-on is *(kind, root, name)*: an extension (a folder with `blender_manifest.toml`), a legacy
//!   package (a folder whose `__init__.py` has a top-level `bl_info`) or a single file with `bl_info`.
//! - A package or module in a folder named `startup` is a startup unit: Blender imports each one in
//!   the `startup` folders of its script paths and calls its `register()` at every start
//!   (`bpy.utils.load_scripts`), with no metadata. It is checked as an add-on of its own.
//! - The probe walks up from the file's folder; the nearest root wins, so nested add-ons own their files.
//!   A single file counts only when no folder root encloses it.
//! - A `[tool.blender]` table in the nearest `pyproject.toml` replaces the probe in its folder tree.
//! - Every read goes through the db (`system_path_to_file`, `source_text`), so the callers' queries are
//!   invalidated when a manifest, `bl_info` or `pyproject.toml` changes, appears or disappears.

use ruff_db::Db;
use ruff_db::files::{File, system_path_to_file};
use ruff_db::system::{SystemPath, SystemPathBuf};

use crate::metadata::{MANIFEST_FILE, manifest, tool_blender_addons};
use crate::source::bl_info;

/// The folder of a script path whose modules Blender imports and registers at every start.
const STARTUP_FOLDER: &str = "startup";

#[derive(Copy, Clone, Debug, PartialEq, Eq, Hash, get_size2::GetSize)]
pub enum AddonKind {
    Extension,
    LegacyPackage,
    SingleFile,
    /// A package in a `startup` folder of a script path (`scripts/startup/bl_ui`): Blender imports
    /// it and calls its `register()`, when it has one, at every start (`bpy.utils.load_scripts`).
    StartupPackage,
    /// A module in a `startup` folder (`scripts/startup/keyingsets_builtins.py`).
    StartupModule,
}

impl AddonKind {
    /// Whether Blender loads the unit from a `startup` folder rather than enabling it as an add-on:
    /// it has no metadata, `unregister` is optional, and a missing `register` only gets a warning.
    pub fn is_startup(self) -> bool {
        matches!(self, Self::StartupPackage | Self::StartupModule)
    }

    /// Whether the unit is one module rather than a package.
    pub fn is_module(self) -> bool {
        matches!(self, Self::SingleFile | Self::StartupModule)
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Hash, get_size2::GetSize)]
pub struct Addon {
    pub kind: AddonKind,
    /// The add-on's folder, or the file itself for a single-file add-on.
    pub root: SystemPathBuf,
    /// The name Blender knows the add-on by (not ty's module name).
    pub name: String,
}

impl Addon {
    /// The module Blender imports: the package's `__init__.py`, or the single file.
    pub fn root_module(&self) -> SystemPathBuf {
        if self.kind.is_module() {
            self.root.clone()
        } else {
            self.root.join("__init__.py")
        }
    }

    /// The manifest of an extension, if the file exists.
    pub fn manifest_file(&self, db: &dyn Db) -> Option<File> {
        match self.kind {
            AddonKind::Extension => existing_file(db, &self.root.join(MANIFEST_FILE)),
            _ => None,
        }
    }
}

/// Whether Blender imports the modules in `folder` as startup units.
pub(crate) fn is_startup_folder(folder: &SystemPath) -> bool {
    folder.file_name() == Some(STARTUP_FOLDER)
}

/// The add-on `path` belongs to. `bound` is the outermost folder searched: the outermost first-party root
/// that contains `path`. Returns `None` for a file in no add-on.
pub fn addon_for_path(db: &dyn Db, path: &SystemPath, bound: &SystemPath) -> Option<Addon> {
    let start = path.parent()?;
    let folders = || {
        start
            .ancestors()
            .take_while(|folder| folder.starts_with(bound))
    };

    if let Some((pyproject_folder, listed)) = folders().find_map(|folder| {
        let pyproject = existing_file(db, &folder.join("pyproject.toml"))?;
        tool_blender_addons(db, pyproject)
            .as_ref()
            .map(|listed| (folder, listed))
    }) {
        return listed
            .iter()
            .map(|root| pyproject_folder.join(root))
            .filter(|root| path.starts_with(root))
            .max_by_key(|root| root.components().count())
            .map(|root| extension(db, root));
    }

    // An add-on owns every file under it, a `startup` folder inside it included: Blender imports
    // startup units only from the `startup` folder of a script path, which no add-on encloses.
    if let Some(addon) = folders()
        .find_map(|folder| folder_addon(db, folder))
        .or_else(|| folders().find_map(|folder| startup_package(db, folder)))
    {
        return Some(addon);
    }

    let is_module = path.extension() == Some("py") && path.file_name() != Some("__init__.py");
    let kind = if is_module && is_startup_folder(start) {
        AddonKind::StartupModule
    } else if is_module && existing_file(db, path).is_some_and(|file| bl_info(db, file).is_some()) {
        AddonKind::SingleFile
    } else {
        return None;
    };
    Some(Addon {
        kind,
        root: path.to_path_buf(),
        name: path.file_stem().unwrap_or_default().to_string(),
    })
}

/// The startup unit rooted at `folder`: a package in a `startup` folder.
fn startup_package(db: &dyn Db, folder: &SystemPath) -> Option<Addon> {
    (folder.parent().is_some_and(is_startup_folder)
        && existing_file(db, &folder.join("__init__.py")).is_some())
    .then(|| Addon {
        kind: AddonKind::StartupPackage,
        root: folder.to_path_buf(),
        name: folder.file_name().unwrap_or_default().to_string(),
    })
}

/// The add-on rooted at `folder`, when it has a manifest that is not a theme's (an extension) or an
/// `__init__.py` with a top-level `bl_info` (a legacy package).
pub(crate) fn folder_addon(db: &dyn Db, folder: &SystemPath) -> Option<Addon> {
    if let Some(manifest_file) = existing_file(db, &folder.join(MANIFEST_FILE)) {
        return (!manifest(db, manifest_file).is_theme())
            .then(|| extension(db, folder.to_path_buf()));
    }
    existing_file(db, &folder.join("__init__.py"))
        .is_some_and(|init| bl_info(db, init).is_some())
        .then(|| Addon {
            kind: AddonKind::LegacyPackage,
            root: folder.to_path_buf(),
            name: folder.file_name().unwrap_or_default().to_string(),
        })
}

/// An extension rooted at `root`: named by its manifest `id`, or by the folder when `id` is missing or invalid.
fn extension(db: &dyn Db, root: SystemPathBuf) -> Addon {
    let name = existing_file(db, &root.join(MANIFEST_FILE))
        .and_then(|file| manifest(db, file).valid_id().map(str::to_string))
        .unwrap_or_else(|| root.file_name().unwrap_or_default().to_string());
    Addon {
        kind: AddonKind::Extension,
        root,
        name,
    }
}

pub(crate) fn existing_file(db: &dyn Db, path: &SystemPath) -> Option<File> {
    system_path_to_file(db, path).ok()
}
