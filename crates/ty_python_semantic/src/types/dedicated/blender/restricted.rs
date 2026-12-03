//! The restricted context: what `bpy.context` and `bpy.data` are while Blender imports an add-on
//! and runs its `register()`.
//!
//! `addon_utils.enable` imports the add-on and calls `register()` inside `RestrictBlend`
//! (`_bpy_restrict_state.py`), which replaces both module attributes of `bpy` with stand-ins:
//! `bpy.context` has only `window_manager` and `preferences`, and `bpy.data` has nothing. Reading
//! any other member raises `AttributeError`, and the add-on fails to enable. A stand-in bound to a
//! module-level name (`C = bpy.context`, `from bpy import context`) stays one after `register()`
//! returned, so every later read through that name raises too. `unregister()` runs unrestricted.
//!
//! The `register()` walk runs exactly the code Blender runs then: the module bodies the add-on
//! imports, class bodies, and the functions they and `register()` call
//! ([`super::walk::Event::RestrictedRead`]). This module tells which expressions are the two
//! stand-ins, and which of the walk's reads raise.

use ruff_python_ast::name::Name;
use ruff_python_ast::visitor::{Visitor, walk_expr};
use ruff_python_ast::{self as ast, Expr};
use ruff_text_size::Ranged;
use ty_python_core::definition::DefinitionKind;
use ty_python_core::place::ScopedPlaceId;
use ty_python_core::place_table;
use ty_python_core::scope::ScopeId;

use crate::Db;
use crate::types::context::InferContext;
use crate::types::definition_resolution::ResolvedDefinition;

use super::follow::{Resolved, imported_definitions, nearest_definitions, resolve_expression};
use super::index::{AddonInProgram, addon_in_program};
use super::symbols::blender_module_name;
use super::walk::{Event, Site, register_walk};

/// One of the two `bpy` attributes that Blender replaces while it imports and registers an add-on.
#[derive(Copy, Clone, Debug, PartialEq, Eq, Hash, get_size2::GetSize, salsa::SalsaValue)]
pub(super) enum RestrictedObject {
    Context,
    Data,
}

impl RestrictedObject {
    fn from_name(name: &str) -> Option<Self> {
        match name {
            "context" => Some(Self::Context),
            "data" => Some(Self::Data),
            _ => None,
        }
    }

    pub(super) fn path(self) -> &'static str {
        match self {
            Self::Context => "bpy.context",
            Self::Data => "bpy.data",
        }
    }

    /// Whether the stand-in raises when `member` is read from it: `bpy.data` has no members at all,
    /// `bpy.context` only `window_manager` and `preferences`.
    pub(super) fn refuses(self, member: &str) -> bool {
        match self {
            Self::Context => !matches!(member, "window_manager" | "preferences"),
            Self::Data => true,
        }
    }

    /// What the stand-in is, for a diagnostic.
    pub(super) fn stand_in(self) -> &'static str {
        match self {
            Self::Context => "a stand-in that has only `window_manager` and `preferences`",
            Self::Data => "an empty stand-in",
        }
    }
}

/// A read the `register()` walk may find: a member read from a stand-in, or the stand-in itself
/// bound to a module-level name or a class attribute (`member` is then `None`).
#[derive(Clone, Debug, PartialEq, Eq, Hash, get_size2::GetSize, salsa::SalsaValue)]
pub(super) struct RestrictedRead {
    pub(super) object: RestrictedObject,
    pub(super) member: Option<Name>,
}

/// Which stand-in `expression`, evaluated in `scope`, is: `bpy.context` or `bpy.data` through the
/// `bpy` module however it was imported (`import bpy as b`), or a name imported from it
/// (`from bpy import context as C`). A name assigned from it (`C = bpy.context`) is not followed:
/// the assignment is where a module-level name keeps the stand-in.
pub(super) fn restricted_object<'db>(
    db: &'db dyn Db,
    scope: ScopeId<'db>,
    expression: &Expr,
) -> Option<RestrictedObject> {
    match expression {
        Expr::Attribute(attribute) => {
            let object = RestrictedObject::from_name(attribute.attr.id.as_str())?;
            let Some(Resolved::Module(module)) = resolve_expression(db, scope, &attribute.value)
            else {
                return None;
            };
            (blender_module_name(db, module)? == "bpy").then_some(object)
        }
        Expr::Name(name) => restricted_name(db, scope, name.id.as_str()),
        _ => None,
    }
}

/// Which stand-in the name `name`, read in `scope`, is: one imported from `bpy`
/// (`from bpy import context as C`), by every definition that reaches the read.
pub(super) fn restricted_name<'db>(
    db: &'db dyn Db,
    scope: ScopeId<'db>,
    name: &str,
) -> Option<RestrictedObject> {
    let definitions = nearest_definitions(db, scope, name)?;
    if !definitions
        .iter()
        .all(|definition| matches!(definition.kind(db), DefinitionKind::ImportFrom(_)))
    {
        return None;
    }
    let mut objects = definitions.iter().map(|definition| {
        match imported_definitions(db, *definition, name).as_slice() {
            [ResolvedDefinition::Definition(imported)] => {
                if blender_module_name(db, imported.program_file(db))? != "bpy" {
                    return None;
                }
                let ScopedPlaceId::Symbol(symbol) = imported.place(db) else {
                    return None;
                };
                let table = place_table(db, imported.scope(db));
                RestrictedObject::from_name(table.symbol(symbol).name().as_str())
            }
            _ => None,
        }
    });
    let first = objects.next()??;
    objects.all(|object| object == Some(first)).then_some(first)
}

/// The member reads of a stand-in inside an expression, innermost first: `bpy.context.scene` in
/// `bpy.context.scene.render`, `bpy.data.objects` in `len(bpy.data.objects) > 0`. Lambdas are not
/// entered: their body runs only when they are called.
pub(super) struct RestrictedReads<'db, 'a> {
    db: &'db dyn Db,
    scope: ScopeId<'db>,
    pub(super) reads: Vec<&'a ast::ExprAttribute>,
}

impl<'db> RestrictedReads<'db, '_> {
    pub(super) fn new(db: &'db dyn Db, scope: ScopeId<'db>) -> Self {
        Self {
            db,
            scope,
            reads: Vec::new(),
        }
    }
}

impl<'a> Visitor<'a> for RestrictedReads<'_, 'a> {
    fn visit_expr(&mut self, expression: &'a Expr) {
        match expression {
            Expr::Attribute(attribute)
                if restricted_object(self.db, self.scope, &attribute.value)
                    .is_some_and(|object| object.refuses(attribute.attr.id.as_str())) =>
            {
                self.reads.push(attribute);
            }
            Expr::Lambda(_) => {}
            _ => walk_expr(self, expression),
        }
    }
}

/// The member reads of `bpy.context` and `bpy.data` that raise while Blender imports the add-on
/// `key` and runs its `register()`. Such a read of an assumed context member (`bpy.context.scene`
/// at module level) is reported as this mistake, not as the Assumption that the member is set.
#[salsa::tracked(
    returns(deref),
    cycle_initial=|_, _, _, _| Box::default(),
    heap_size=ruff_memory_usage::heap_size
)]
pub(super) fn restricted_member_reads<'db>(
    db: &'db dyn Db,
    key: AddonInProgram<'db>,
) -> Box<[Site]> {
    register_walk(db, key)
        .events
        .iter()
        .filter_map(|event| match event {
            Event::RestrictedRead {
                site,
                read: RestrictedRead {
                    member: Some(_), ..
                },
                deferred: false,
            } => Some(*site),
            _ => None,
        })
        .collect()
}

/// Whether `attribute`, read in the file being checked, raises while Blender imports its add-on
/// and runs `register()` (reported as `blender-restricted-context`).
pub(super) fn is_restricted_read(context: &InferContext, attribute: &ast::ExprAttribute) -> bool {
    let db = context.db();
    let Some(key) = addon_in_program(db, context.program_file()) else {
        return false;
    };
    let site = Site {
        file: context.file(),
        range: attribute.range(),
    };
    restricted_member_reads(db, key).contains(&site)
}
