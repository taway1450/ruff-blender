//! A property declaration on the class object, where code takes it for the property's value.
//!
//! `bpy.types.Scene.flag = BoolProperty()` registers `flag` and also keeps the declaration (a
//! `bpy.props._PropertyDeferred`) as a class attribute, so a class read gives the declaration, not
//! a value. The mistakes that follow from mixing the two up are runtime-checked in the
//! `props_class_access` feature test:
//!
//! - `blender-declaration-as-value`: the declaration read on the class in a truth test
//!   (`if Scene.flag:`, always taken), a comparison (`Scene.flag == False`, always `False`) or
//!   formatting (`f"{Scene.flag}"`, `str()`, `repr()`, `print()`, `%` and `.format()` on a
//!   `str`, the arguments of a `logging` call), where an instance's value was meant. Stock ty's
//!   `redundant-condition` leaves such a truth test to this rule;
//! - `blender-remove-property`: `RemoveProperty(Scene, attr="x")` for a property an assignment
//!   registered, which frees the property but leaves the declaration on the class, so every scene
//!   then reads the declaration. `del Scene.x` removes both. The name may also be a variable whose
//!   type is a string literal or a union of them (a constant, a loop over literal names).
//!
//! A value written to the class (`Scene.flag = True`) is reported where ty infers the write
//! ([`super::member::check_property_write`]), and stock ty already rejects the annotated statement
//! `bpy.types.Object.x: FloatProperty()`, which registers nothing (`invalid-type-form`).

use ruff_db::parsed::ParsedModuleRef;
use ruff_python_ast::visitor::{Visitor, walk_expr, walk_stmt};
use ruff_python_ast::{self as ast, Expr};
use ty_module_resolver::{KnownModule, file_to_module};
use ty_python_core::{SemanticIndex, semantic_index};

use crate::ProgramEnvironment;
use crate::types::context::InferContext;
use crate::types::function::KnownFunction;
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
    /// `f"{x}"`, `str(x)`, `print(x)`, `"%s" % x`: shows the declaration's repr.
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
        if !is_declaration(db, env, ty) {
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
        let Some(attr) = call
            .arguments
            .find_keyword("attr")
            .map(|keyword| &keyword.value)
        else {
            return;
        };
        let Some(class) = self.class_object(owner) else {
            return;
        };
        // `attr="x"`, or a name whose type is `Literal["x"]` or `Literal["x", "y"]`.
        let Some(attr_ty) = self.expression_type(attr) else {
            return;
        };
        let file = self.context.program_file();
        let names: Vec<&str> = string_literals(db, attr_ty)
            .into_iter()
            .filter(|name| registration_on_class(db, file, class, name).is_some())
            .collect();
        let Some(name) = names.first() else {
            return;
        };
        let Some(builder) = self.context.report_lint(&BLENDER_REMOVE_PROPERTY, call) else {
            return;
        };
        let mut diagnostic = if names.len() == 1 {
            builder.into_diagnostic(format_args!(
                "`RemoveProperty` frees the property `{name}` but leaves its declaration as a \
                 class attribute, which every instance then reads",
            ))
        } else {
            builder.into_diagnostic(format_args!(
                "`RemoveProperty` frees the properties {} but leaves their declarations as class \
                 attributes, which every instance then reads",
                names
                    .iter()
                    .map(|name| format!("`{name}`"))
                    .collect::<Vec<_>>()
                    .join(", "),
            ))
        };
        if matches!(attr, Expr::StringLiteral(_)) {
            diagnostic.help(format_args!("`del {}.{name}` removes both", dotted(owner)));
        } else {
            diagnostic.help(format_args!(
                "`delattr({}, {})` removes both",
                dotted(owner),
                dotted(attr)
            ));
        }
    }

    /// Whether ty infers `expression` as a `str` (a literal, a `str` variable), and not as an
    /// unknown type.
    fn is_str(&self, expression: &Expr) -> bool {
        let db = self.context.db();
        let env = self.context.program_environment();
        self.expression_type(expression).is_some_and(|ty| {
            !ty.is_never() && ty.is_subtype_of(db, env, KnownClass::Str.to_instance(db, env))
        })
    }

    /// The arguments of `call` that it formats as text: `str(x)`, `repr(x)`, `ascii(x)`,
    /// `format(x)`, every positional argument of `print(...)` and of `template.format(...)` on a
    /// `str` (and its keyword arguments), and the arguments after the message of a `logging` call
    /// (`logging.info("%s", x)`, `logger.warning(...)`, `logger.log(level, "%s", x)`).
    fn check_formatting_call(&self, call: &ast::ExprCall) {
        let db = self.context.db();
        if let Expr::Attribute(attribute) = &*call.func
            && attribute.attr.id == "format"
            && self.is_str(&attribute.value)
        {
            for argument in &call.arguments.args {
                self.check_use(argument, Use::Formatting);
            }
            for keyword in &call.arguments.keywords {
                self.check_use(&keyword.value, Use::Formatting);
            }
            return;
        }
        let Some(callee) = self.expression_type(&call.func) else {
            return;
        };
        let formatted = match formatter(db, callee) {
            Some(Formatter::First) => &call.arguments.args[..call.arguments.args.len().min(1)],
            Some(Formatter::After(skipped)) => {
                &call.arguments.args[skipped.min(call.arguments.args.len())..]
            }
            None => return,
        };
        for argument in formatted {
            self.check_use(argument, Use::Formatting);
        }
    }

    /// `"..." % x`, `"..." % (x, y)`, `"..." % {"k": x}`, also on a `str` variable.
    fn check_percent_format(&self, operation: &ast::ExprBinOp) {
        if operation.op != ast::Operator::Mod || !self.is_str(&operation.left) {
            return;
        }
        match &*operation.right {
            Expr::Tuple(tuple) => {
                for element in &tuple.elts {
                    self.check_use(element, Use::Formatting);
                }
            }
            Expr::Dict(dict) => {
                for item in &dict.items {
                    self.check_use(&item.value, Use::Formatting);
                }
            }
            value => self.check_use(value, Use::Formatting),
        }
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
                self.check_formatting_call(call);
                self.check_remove_property(call);
            }
            Expr::BinOp(operation) => self.check_percent_format(operation),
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

/// Which positional arguments a function that formats its arguments as text formats.
#[derive(Copy, Clone)]
enum Formatter {
    /// `str(x)`, `repr(x)`, `ascii(x)`, `format(x, spec)`.
    First,
    /// The arguments after the first `n`: `print(x, y)` (0), `logging.info(msg, x)` (1),
    /// `logging.log(level, msg, x)` (2).
    After(usize),
}

/// Whether `ty` is a declaration, a `_PropertyDeferred`. An earlier truth test narrows a read to
/// `_PropertyDeferred & ~AlwaysFalsy`.
fn is_declaration<'db>(
    db: &'db dyn crate::Db,
    env: &ProgramEnvironment<'db>,
    ty: Type<'db>,
) -> bool {
    match ty {
        Type::Intersection(intersection) => intersection
            .positive(db)
            .iter()
            .any(|element| is_property_deferred(db, env, *element)),
        ty => is_property_deferred(db, env, ty),
    }
}

/// Whether `blender-declaration-as-value` reports the truth test of `expression`: a declaration
/// (`ty`) read on a class object (`receiver_type` gives the receiver's type), as in
/// `if Scene.flag:`. Stock ty's `redundant-condition` then leaves that test to the Blender rule,
/// which says why it is always true (`_PropertyDeferred` is final and defines no `__bool__`).
pub(crate) fn is_declaration_truth_test<'db>(
    context: &InferContext<'db, '_>,
    expression: &Expr,
    ty: Type<'db>,
    receiver_type: impl FnOnce(&Expr) -> Option<Type<'db>>,
) -> bool {
    let db = context.db();
    let env = context.program_environment();
    let Expr::Attribute(attribute) = expression else {
        return false;
    };
    context.is_lint_enabled(&BLENDER_DECLARATION_AS_VALUE)
        && is_declaration(db, env, ty)
        && receiver_type(&attribute.value)
            .is_some_and(|receiver| class_object_class(db, env, receiver).is_some())
}

/// What `callee` formats, when it is `str`, a builtin that formats its arguments as text, or a
/// `logging` function or `Logger` method that formats its arguments into the message.
fn formatter(db: &dyn crate::Db, callee: Type<'_>) -> Option<Formatter> {
    let function = match callee {
        Type::ClassLiteral(class) if class.is_known(db, KnownClass::Str) => {
            return Some(Formatter::First);
        }
        Type::FunctionLiteral(function) => function,
        Type::BoundMethod(method) => method.function(db)?,
        _ => return None,
    };
    if function.is_known(db, KnownFunction::Repr) {
        return Some(Formatter::First);
    }
    let module = file_to_module(db, function.program_file(db).resolver_file(db))?;
    let name = function.name(db).as_str();
    if module.is_known(db, KnownModule::Builtins) && matches!(callee, Type::FunctionLiteral(_)) {
        return match name {
            "ascii" | "format" => Some(Formatter::First),
            "print" => Some(Formatter::After(0)),
            _ => None,
        };
    }
    if module.name(db).as_str() == "logging" {
        return match name {
            "debug" | "info" | "warning" | "error" | "critical" | "exception" => {
                Some(Formatter::After(1))
            }
            "log" => Some(Formatter::After(2)),
            _ => None,
        };
    }
    None
}

/// The strings of a string literal type, or of a union of them (`Literal["x", "y"]`); empty for
/// any other type.
fn string_literals<'db>(db: &'db dyn crate::Db, ty: Type<'db>) -> Vec<&'db str> {
    let literal = |ty: Type<'db>| {
        ty.as_literal_value()
            .and_then(|literal| literal.as_string())
            .map(|string| string.value(db))
    };
    match ty {
        Type::Union(union) => union
            .elements(db)
            .iter()
            .map(|element| literal(*element))
            .collect::<Option<Vec<_>>>()
            .unwrap_or_default(),
        ty => literal(ty).into_iter().collect(),
    }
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
