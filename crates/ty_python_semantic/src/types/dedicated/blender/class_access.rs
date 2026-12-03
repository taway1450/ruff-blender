//! A property declaration on the class object, where code takes it for the property's value.
//!
//! `bpy.types.Scene.flag = BoolProperty()` registers `flag` and also keeps the declaration (a
//! `bpy.props._PropertyDeferred`) as a class attribute, so a class read gives the declaration, not
//! a value. The mistakes that follow from mixing the two up are runtime-checked in the
//! `props_class_access` feature test:
//!
//! - `blender-declaration-as-value`: the declaration read on the class in a truth test
//!   (`if Scene.flag:`, always taken), a comparison (`Scene.flag == False`, always `False`) or
//!   formatting (`f"{Scene.flag}"`), where an instance's value was meant;
//! - `blender-remove-property`: `RemoveProperty(Scene, attr="x")` for a property an assignment
//!   registered, which frees the property but leaves the declaration on the class, so every scene
//!   then reads the declaration. `del Scene.x` removes both.
//!
//! A value written to the class (`Scene.flag = True`) is reported where ty infers the write
//! ([`super::member::check_property_write`]), and stock ty already rejects the annotated statement
//! `bpy.types.Object.x: FloatProperty()`, which registers nothing (`invalid-type-form`).

use ruff_db::parsed::ParsedModuleRef;
use ruff_python_ast::visitor::{Visitor, walk_expr, walk_stmt};
use ruff_python_ast::{self as ast, Expr};
use ty_python_core::{SemanticIndex, semantic_index};

use crate::types::context::InferContext;
use crate::types::infer::infer_complete_scope_types;
use crate::types::{KnownClass, StaticClassLiteral, Type};

use super::lints::{BLENDER_DECLARATION_AS_VALUE, BLENDER_REMOVE_PROPERTY};
use super::member::{class_object_class, registration_on_class};
use super::symbols::{blender_function_name, is_property_deferred};

/// Report the rules about property declarations on the class object in the file `context`
/// checks, whose syntax tree is `module`.
pub(super) fn check_class_access(context: &InferContext<'_, '_>, module: &ParsedModuleRef) {
    let mut checker = Checker {
        context,
        index: semantic_index(context.db(), context.program_file()),
    };
    checker.visit_body(module.suite());
}

/// How code uses a value: what goes wrong when the value is a declaration.
#[derive(Copy, Clone)]
enum Use {
    /// `if x:`, `not x`, `x and y`: a declaration is always true.
    Truth,
    /// `x == y`, `x < y`, `x in y`: a declaration equals nothing but itself.
    Comparison,
    /// `f"{x}"`, `str(x)`: shows the declaration's repr.
    Formatting,
}

struct Checker<'c, 'db, 'ast> {
    context: &'c InferContext<'db, 'ast>,
    index: &'db SemanticIndex<'db>,
}

impl<'db> Checker<'_, 'db, '_> {
    /// The type ty inferred for `expression`, in the scope it is in.
    fn expression_type(&self, expression: &Expr) -> Option<Type<'db>> {
        let db = self.context.db();
        let scope = self
            .index
            .try_expression_scope_id(expression)?
            .to_scope_id(db, self.context.program_file());
        infer_complete_scope_types(db, scope).try_expression_type(expression)
    }

    /// The class of `receiver` when it is a class object (`bpy.types.Scene`, `type[Scene]`, `cls`).
    fn class_object(&self, receiver: &Expr) -> Option<StaticClassLiteral<'db>> {
        let ty = self.expression_type(receiver)?;
        class_object_class(self.context.db(), self.context.program_environment(), ty)
    }

    /// `expression` used as `usage`: report it when it reads a declaration on the class.
    fn check_use(&self, expression: &Expr, usage: Use) {
        let Expr::Attribute(attribute) = expression else {
            return;
        };
        let db = self.context.db();
        let env = self.context.program_environment();
        let Some(ty) = self.expression_type(expression) else {
            return;
        };
        // An earlier truth test narrows the read (`_PropertyDeferred & ~AlwaysFalsy`).
        let is_declaration = match ty {
            Type::Intersection(intersection) => intersection
                .positive(db)
                .iter()
                .any(|element| is_property_deferred(db, env, *element)),
            ty => is_property_deferred(db, env, ty),
        };
        if !is_declaration {
            return;
        }
        let Some(class) = self.class_object(&attribute.value) else {
            return;
        };
        let Some(builder) = self
            .context
            .report_lint(&BLENDER_DECLARATION_AS_VALUE, attribute)
        else {
            return;
        };
        let name = attribute.attr.id.as_str();
        let what = match usage {
            Use::Truth => "a truth test on it is always true",
            Use::Comparison => "comparing it never compares the property's value",
            Use::Formatting => "formatting it shows the declaration",
        };
        let mut diagnostic = builder.into_diagnostic(format_args!(
            "`{}` read on the class is the declaration of the property `{name}`, not its value: \
             {what}",
            dotted(expression),
        ));
        diagnostic.help(format_args!(
            "Read the value from an instance of `{}`",
            class.name(db)
        ));
    }

    /// The `if` conditions of a comprehension's generators.
    fn check_conditions(&self, generators: &[ast::Comprehension]) {
        for condition in generators.iter().flat_map(|generator| &generator.ifs) {
            self.check_use(condition, Use::Truth);
        }
    }

    /// `RemoveProperty(Scene, attr="x")` for a property that an assignment in the add-on
    /// registered on `Scene` or a base.
    fn check_remove_property(&self, call: &ast::ExprCall) {
        let db = self.context.db();
        let Some(callee) = self.expression_type(&call.func) else {
            return;
        };
        if blender_function_name(db, callee, "bpy.props") != Some("RemoveProperty") {
            return;
        }
        // `cls` is positional-only and `attr` keyword-only: any other call raises.
        let Some(owner) = call.arguments.args.first() else {
            return;
        };
        let Some(Expr::StringLiteral(attr)) = call
            .arguments
            .find_keyword("attr")
            .map(|keyword| &keyword.value)
        else {
            return;
        };
        let Some(class) = self.class_object(owner) else {
            return;
        };
        let name = attr.value.to_str();
        if registration_on_class(db, self.context.program_file(), class, name).is_none() {
            return;
        }
        let Some(builder) = self.context.report_lint(&BLENDER_REMOVE_PROPERTY, call) else {
            return;
        };
        let mut diagnostic = builder.into_diagnostic(format_args!(
            "`RemoveProperty` frees the property `{name}` but leaves its declaration as a class \
             attribute, which every instance then reads",
        ));
        diagnostic.help(format_args!("`del {}.{name}` removes both", dotted(owner)));
    }
}

impl<'ast> Visitor<'ast> for Checker<'_, '_, '_> {
    fn visit_stmt(&mut self, statement: &'ast ast::Stmt) {
        match statement {
            ast::Stmt::If(if_statement) => {
                self.check_use(&if_statement.test, Use::Truth);
                for clause in &if_statement.elif_else_clauses {
                    if let Some(test) = &clause.test {
                        self.check_use(test, Use::Truth);
                    }
                }
            }
            ast::Stmt::While(while_statement) => self.check_use(&while_statement.test, Use::Truth),
            ast::Stmt::Assert(assert) => self.check_use(&assert.test, Use::Truth),
            _ => {}
        }
        walk_stmt(self, statement);
    }

    fn visit_expr(&mut self, expression: &'ast Expr) {
        match expression {
            Expr::BoolOp(bool_op) => {
                for value in &bool_op.values {
                    self.check_use(value, Use::Truth);
                }
            }
            Expr::UnaryOp(unary) if unary.op == ast::UnaryOp::Not => {
                self.check_use(&unary.operand, Use::Truth);
            }
            Expr::If(if_expression) => self.check_use(&if_expression.test, Use::Truth),
            Expr::Compare(compare) => {
                for operand in &compare.operands {
                    self.check_use(operand, Use::Comparison);
                }
            }
            Expr::FString(fstring) => {
                for element in fstring.value.elements() {
                    if let Some(interpolation) = element.as_interpolation() {
                        self.check_use(&interpolation.expression, Use::Formatting);
                    }
                }
            }
            Expr::Call(call) => {
                if let Some(argument) = call.arguments.args.first()
                    && call.arguments.len() == 1
                    && self
                        .expression_type(&call.func)
                        .is_some_and(|callee| is_str_class(self.context, callee))
                {
                    self.check_use(argument, Use::Formatting);
                }
                self.check_remove_property(call);
            }
            Expr::ListComp(ast::ExprListComp { generators, .. })
            | Expr::SetComp(ast::ExprSetComp { generators, .. })
            | Expr::Generator(ast::ExprGenerator { generators, .. }) => {
                self.check_conditions(generators);
            }
            Expr::DictComp(ast::ExprDictComp { generators, .. }) => {
                self.check_conditions(generators);
            }
            _ => {}
        }
        walk_expr(self, expression);
    }
}

/// Whether `callee` is the class `str`.
fn is_str_class(context: &InferContext<'_, '_>, callee: Type<'_>) -> bool {
    matches!(callee, Type::ClassLiteral(class) if class.is_known(context.db(), KnownClass::Str))
}

/// The dotted source of `expression`, as far as it is names and attributes
/// (`bpy.types.Scene.flag`), or `...` for anything else.
fn dotted(expression: &Expr) -> String {
    match expression {
        Expr::Name(name) => name.id.to_string(),
        Expr::Attribute(attribute) => format!("{}.{}", dotted(&attribute.value), attribute.attr.id),
        _ => "...".to_string(),
    }
}
