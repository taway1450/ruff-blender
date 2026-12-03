//! The Visible add-ons of a file: the other add-ons whose registrations it reads as its own add-on's.
//!
//! Blender shares one `bpy.types` between everything it loads, so once Cycles is enabled every
//! scene has `scene.cycles`. A file reads the Registered properties of its own add-on first
//! ([`super::index::registered_properties`]); a name none of them gives comes from, in order:
//!
//! 1. the add-ons its add-on declares in `blender_manifest.toml` (`[tool.blender] uses =
//!    ["cycles"]`), named as the modules Blender imports;
//! 2. with `[blender] addon-visibility = "workspace"`, every workspace add-on (a top-level module
//!    of a first-party root that is an add-on), in module-name order;
//! 3. the startup packages Blender always loads ([`STARTUP_PACKAGES`]);
//! 4. the add-ons Blender enables by default ([`DEFAULT_ADDONS`]). A user can disable these, so a
//!    read is reported under `blender-assumed-default-addon`.
//!
//! Each is found the way the file would import it at runtime, and read through its own `register()`
//! walk. A module the program cannot resolve, or one only stubs give, adds nothing (a declared one
//! is reported under `blender-invalid-addon-metadata`). The relation is not transitive: what a
//! visible add-on declares stays unseen.
//!
//! Only an extension can declare: a legacy add-on or a file in no add-on gets the workspace add-ons
//! (under `"workspace"`), the startup packages and the default add-ons alone. Under the default
//! `"declared"`, a read that only an undeclared workspace add-on gives is still missing, and its
//! diagnostic names that add-on ([`undeclared_registration`]).
//!
//! The operators of the declared and workspace add-ons count as the file's own too
//! ([`super::operators::operators_of`]); the startup packages' and default add-ons' are Blender's,
//! which the stubs give. A visible add-on's Registered properties read as the file's own do: on
//! instances, in completions and on `id_data` owners, a registration that add-on makes only on a
//! branch is reported as `blender-assumed-registration`, and a class read
//! (`bpy.types.Scene.cycles`) gives the declaration, the `_PropertyDeferred` it is at runtime.
//!
//! Editor navigation follows a name into the visible add-on that declares it, and its references
//! cover that add-on and every workspace add-on that sees it ([`reference_files`]), from either
//! side. A rename edits them all, and is refused when the declaring add-on is outside the
//! workspace ([`is_renamable_addon`]).

use ruff_python_ast::name::Name;
use ty_blender::{DEFAULT_ADDONS, STARTUP_PACKAGES, module_addon};
use ty_module_resolver::{ModuleName, list_modules, resolve_real_module_confident};
use ty_python_core::ProgramFile;

use crate::types::{ClassBase, StaticClassLiteral};
use crate::{Db, ProgramEnvironment};

use super::addon::{addon_of_file, is_first_party};
use super::index::{AddonInProgram, RegisteredProperty, addon_in_program, addon_index};

/// Which other add-ons an add-on sees, besides the startup packages and the default add-ons
/// (`[blender] addon-visibility`, which defaults to `"declared"` only under `strictness =
/// "strict"`).
#[derive(Copy, Clone, Debug, Default, PartialEq, Eq, Hash, get_size2::GetSize)]
pub enum BlenderAddonVisibility {
    /// The add-ons its manifest declares (`[tool.blender] uses`).
    Declared,
    /// Every workspace add-on, after the declared ones.
    #[default]
    Workspace,
}

/// Why another add-on's registrations count in a file.
#[derive(Copy, Clone, Debug, PartialEq, Eq, Hash, get_size2::GetSize)]
pub(super) enum ExternalSource {
    /// The file's add-on declares it in its manifest.
    Declared,
    /// A workspace add-on, under `[blender] addon-visibility = "workspace"`.
    Workspace,
    /// A startup package: Blender always loads it.
    Startup,
    /// An add-on Blender enables by default, which a user can disable.
    Default,
}

/// An add-on, or a startup package, whose registrations a file may read.
#[derive(Clone, Debug, PartialEq, Eq, Hash, get_size2::GetSize, salsa::SalsaValue)]
pub(super) struct ExternalAddon<'db> {
    /// The module Blender imports it as.
    pub(super) name: Name,
    // An interned id: its data lives in salsa's own tables, so it adds nothing to measure here.
    #[get_size(ignore)]
    pub(super) key: AddonInProgram<'db>,
    pub(super) source: ExternalSource,
}

/// The add-ons whose registrations `file` may read besides its own add-on's, in the order they
/// are looked up: declared, workspace (under `"workspace"`), startup, default. Its own add-on is
/// never one of them.
#[salsa::tracked(returns(deref), heap_size=ruff_memory_usage::heap_size)]
pub(super) fn external_addons<'db>(
    db: &'db dyn Db,
    file: ProgramFile<'db>,
) -> Box<[ExternalAddon<'db>]> {
    let own = addon_in_program(db, file);
    let declared = addon_of_file(db, file)
        .as_ref()
        .and_then(|addon| addon.manifest_file(db))
        .map(|manifest| ty_blender::manifest(db, manifest).uses.clone())
        .unwrap_or_default();
    let workspace = match visibility(db, file) {
        BlenderAddonVisibility::Declared => &[][..],
        BlenderAddonVisibility::Workspace => workspace_addons(db, file),
    };
    let resolved = |names: &'static [&'static str], source| {
        names
            .iter()
            .filter_map(move |name| Some((Name::new(name), resolve_addon(db, file, name)?, source)))
    };
    let candidates = declared
        .iter()
        .filter_map(|name| {
            Some((
                Name::new(name),
                resolve_addon(db, file, name)?,
                ExternalSource::Declared,
            ))
        })
        .chain(
            workspace
                .iter()
                .map(|addon| (addon.name.clone(), addon.key, addon.source)),
        )
        .chain(resolved(&STARTUP_PACKAGES, ExternalSource::Startup))
        .chain(resolved(&DEFAULT_ADDONS, ExternalSource::Default));
    let mut addons: Vec<ExternalAddon<'db>> = Vec::new();
    for (name, key, source) in candidates {
        if Some(key) == own || addons.iter().any(|addon| addon.key == key) {
            continue;
        }
        addons.push(ExternalAddon { name, key, source });
    }
    addons.into_boxed_slice()
}

/// The add-ons besides `file`'s own whose classes, operators and preferences it reads as its own
/// add-on's: those it declares and, under `"workspace"`, the workspace add-ons. The startup
/// packages' and default add-ons' are Blender's own, which the stubs give.
pub(super) fn seen_addons<'db>(
    db: &'db dyn Db,
    file: ProgramFile<'db>,
) -> impl Iterator<Item = &'db ExternalAddon<'db>> {
    external_addons(db, file).iter().filter(|addon| {
        matches!(
            addon.source,
            ExternalSource::Declared | ExternalSource::Workspace
        )
    })
}

/// The files a search for the references of a name that the add-on `defining` declares covers,
/// from `file`: the files of `defining`, those of every workspace add-on that sees it (it declares
/// it, or reads the workspace under `"workspace"`), and `file` itself.
pub(super) fn reference_files<'db>(
    db: &'db dyn Db,
    file: ProgramFile<'db>,
    defining: AddonInProgram<'db>,
) -> Vec<ProgramFile<'db>> {
    let mut files: Vec<ProgramFile<'db>> = defining.all_files(db).collect();
    for user in workspace_addons(db, file) {
        if user.key == defining {
            continue;
        }
        // An add-on's files share its manifest, so any one of them tells what it sees.
        let sees =
            user.key.files(db).next().is_some_and(|user_file| {
                seen_addons(db, user_file).any(|addon| addon.key == defining)
            });
        if sees {
            files.extend(user.key.all_files(db));
        }
    }
    if !files.contains(&file) {
        files.push(file);
    }
    files
}

/// Whether a name that the add-on `defining` declares can be renamed from `file`: `defining` is
/// `file`'s own add-on or a workspace add-on, whose source the rename may edit.
pub(super) fn is_renamable_addon<'db>(
    db: &'db dyn Db,
    file: ProgramFile<'db>,
    defining: AddonInProgram<'db>,
) -> bool {
    addon_in_program(db, file) == Some(defining)
        || workspace_addons(db, file)
            .iter()
            .any(|addon| addon.key == defining)
}

/// `file`'s own add-on, then its [`seen_addons`].
pub(super) fn own_and_seen_addons<'db>(
    db: &'db dyn Db,
    file: ProgramFile<'db>,
) -> impl Iterator<Item = AddonInProgram<'db>> {
    addon_in_program(db, file)
        .into_iter()
        .chain(seen_addons(db, file).map(|addon| addon.key))
}

/// The `[blender] addon-visibility` that applies to `file`.
pub(super) fn visibility(db: &dyn Db, file: ProgramFile<'_>) -> BlenderAddonVisibility {
    db.analysis_settings(file.file(db)).blender_addon_visibility
}

/// The workspace add-ons of the program `file` is in, by module name: each top-level module of a
/// first-party root (not a stub) that is the root of an add-on.
#[salsa::tracked(returns(deref), heap_size=ruff_memory_usage::heap_size)]
pub(super) fn workspace_addons<'db>(
    db: &'db dyn Db,
    file: ProgramFile<'db>,
) -> Box<[ExternalAddon<'db>]> {
    let env = ProgramEnvironment::from_file(file);
    let mut addons: Vec<ExternalAddon<'db>> = list_modules(db, env.resolver_environment(db))
        .iter()
        .filter_map(|module| {
            let module_file = ProgramFile::new(db, module.file(db)?, file.program(db));
            if !is_first_party(db, module_file) {
                return None;
            }
            let key = addon_in_program(db, module_file)?;
            let path = module_file.file(db).path(db).as_system_path()?;
            let root = if path.file_name() == Some("__init__.py") {
                path.parent()?
            } else {
                path
            };
            (key.addon(db).root.as_path() == root).then(|| ExternalAddon {
                name: Name::new(module.name(db).as_str()),
                key,
                source: ExternalSource::Workspace,
            })
        })
        .collect();
    addons.sort_by(|a, b| a.name.cmp(&b.name));
    addons.into_boxed_slice()
}

/// The add-on Blender imports as `name`, found as `file` would import it at runtime (stubs
/// skipped: fake-bpy-module ships `bl_operators` stubs, which have no `register()` body): the
/// first-party add-on that holds the module, or the package or file the module is.
fn resolve_addon<'db>(
    db: &'db dyn Db,
    file: ProgramFile<'db>,
    name: &str,
) -> Option<AddonInProgram<'db>> {
    let env = ProgramEnvironment::from_file(file);
    let module =
        resolve_real_module_confident(db, env.resolver_environment(db), &ModuleName::new(name)?)?;
    let module = ProgramFile::new(db, module.file(db)?, file.program(db));
    if let Some(key) = addon_in_program(db, module) {
        return Some(key);
    }
    let path = module.file(db).path(db).as_system_path()?;
    let addon = module_addon(db, name, path)?;
    Some(AddonInProgram::new(db, addon, file.program(db)))
}

/// Whether `name` in a manifest's `uses` names a module `file` can import at runtime.
pub(super) fn resolves_addon<'db>(db: &'db dyn Db, file: ProgramFile<'db>, name: &str) -> bool {
    resolve_addon(db, file, name).is_some()
}

/// The registration of `name` that another add-on gives instances of `class` in `file`: from the
/// first add-on of [`external_addons`] that registers it on a class in the method resolution order
/// of `class`, its last one on the first such class. A declared add-on's registration on a base
/// (`ID`) so wins over a default add-on's on the class itself (`Scene`).
pub(super) fn external_registration<'db>(
    db: &'db dyn Db,
    file: ProgramFile<'db>,
    class: StaticClassLiteral<'db>,
    name: &str,
) -> Option<(&'db RegisteredProperty<'db>, &'db ExternalAddon<'db>)> {
    let addons = external_addons(db, file);
    if addons.is_empty() {
        return None;
    }
    let bases = mro_bases(db, class);
    addons.iter().find_map(|addon| {
        registration_in(db, addon.key, &bases, name).map(|property| (property, addon))
    })
}

/// The workspace add-on that registers `name` on `class` (or a base) when `file` does not see it,
/// under `[blender] addon-visibility = "declared"`: what a missing attribute's diagnostic names.
pub(super) fn undeclared_registration<'db>(
    db: &'db dyn Db,
    file: ProgramFile<'db>,
    class: StaticClassLiteral<'db>,
    name: &str,
) -> Option<&'db Name> {
    let bases = mro_bases(db, class);
    undeclared_addons(db, file)
        .find(|addon| registration_in(db, addon.key, &bases, name).is_some())
        .map(|addon| &addon.name)
}

/// The workspace add-ons that `file` does not see under `[blender] addon-visibility =
/// "declared"`, its own aside; none under `"workspace"`.
pub(super) fn undeclared_addons<'db>(
    db: &'db dyn Db,
    file: ProgramFile<'db>,
) -> impl Iterator<Item = &'db ExternalAddon<'db>> {
    let declared = visibility(db, file) == BlenderAddonVisibility::Declared;
    let own = addon_in_program(db, file);
    let seen = external_addons(db, file);
    workspace_addons(db, file).iter().filter(move |addon| {
        declared && Some(addon.key) != own && !seen.iter().any(|seen| seen.key == addon.key)
    })
}

/// The help a diagnostic adds for a name that the workspace add-on `addon` gives, which `file`
/// does not see.
pub(super) fn undeclared_help(db: &dyn Db, file: ProgramFile<'_>, addon: &Name) -> String {
    let declares = addon_of_file(db, file)
        .as_ref()
        .is_some_and(|own| own.manifest_file(db).is_some());
    if declares {
        format!(
            "The workspace add-on `{addon}` gives it: declare it in `[tool.blender] uses` in \
             `blender_manifest.toml`, or set `[blender] addon-visibility = \"workspace\"`"
        )
    } else {
        format!(
            "The workspace add-on `{addon}` gives it: set `[blender] addon-visibility = \
             \"workspace\"` to read the workspace's add-ons"
        )
    }
}

/// `class` and its bases that are classes, in method resolution order.
fn mro_bases<'db>(db: &'db dyn Db, class: StaticClassLiteral<'db>) -> Vec<StaticClassLiteral<'db>> {
    class
        .iter_mro(db, None)
        .filter_map(|base| match base {
            ClassBase::Class(base) => base.class_literal(db).as_static(),
            _ => None,
        })
        .collect()
}

/// The registration of `name` that the add-on `key` makes on the first of `bases` it registers it
/// on, its last one there.
fn registration_in<'db>(
    db: &'db dyn Db,
    key: AddonInProgram<'db>,
    bases: &[StaticClassLiteral<'db>],
    name: &str,
) -> Option<&'db RegisteredProperty<'db>> {
    let registered = &addon_index(db, key).registered_properties;
    bases.iter().find_map(|base| {
        registered
            .iter()
            .rev()
            .find(|property| property.accepted && property.owner == *base && property.name == name)
    })
}
