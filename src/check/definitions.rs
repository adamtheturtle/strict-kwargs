//! Check written signatures independently of call resolution.

use std::path::Path;

use ruff_python_ast::visitor::{walk_expr, walk_stmt, Visitor};
use ruff_python_ast::{self as ast, Expr, Stmt};
use ruff_text_size::{Ranged, TextSize};
use rustc_hash::{FxHashMap, FxHashSet};

use crate::ast_util::{line_column_from_starts, line_starts};
use crate::diagnostic::{Diagnostic, DiagnosticKind};
use crate::noqa::NoqaDirectives;

use super::bound_import_name;

pub(super) fn check_definitions(
    suite: &[Stmt],
    path: &Path,
    module_name: &str,
    source: &str,
    noqa: &NoqaDirectives,
    ignore: &[String],
    report_unused_noqa: bool,
) -> Vec<Diagnostic> {
    let mut checker = DefinitionChecker {
        path,
        module_name,
        source,
        noqa,
        ignore,
        scopes: vec![Scope::default()],
        line_starts: None,
        diagnostics: Vec::new(),
        used_noqa: FxHashSet::default(),
    };
    checker.visit_body(suite);
    if report_unused_noqa {
        checker.report_unused_noqa();
    }
    checker.diagnostics
}

#[derive(Clone, Copy)]
enum Binding {
    TypingModule,
    BuiltinsModule,
    Override,
    StaticMethod,
    Other,
}

#[derive(Default)]
struct Scope<'a> {
    name: Option<&'a str>,
    is_class: bool,
    // A non-import binding shadows an import of the same name.
    bindings: FxHashMap<&'a str, Binding>,
}

struct DefinitionChecker<'a> {
    path: &'a Path,
    module_name: &'a str,
    source: &'a str,
    noqa: &'a NoqaDirectives,
    ignore: &'a [String],
    scopes: Vec<Scope<'a>>,
    line_starts: Option<Vec<usize>>,
    diagnostics: Vec<Diagnostic>,
    used_noqa: FxHashSet<usize>,
}

impl<'a> DefinitionChecker<'a> {
    fn bind(&mut self, local: &'a str, binding: Binding) {
        #[allow(clippy::expect_used, reason = "the module scope is never popped")]
        let scope = self.scopes.last_mut().expect("definition scope");
        scope.bindings.insert(local, binding);
    }

    fn decorator_binding(&self, expr: &Expr) -> Binding {
        match expr {
            Expr::Name(name) => {
                let name = name.id.as_str();
                // Only the immediate class namespace is visible here. An
                // enclosing class is not a closure for methods or classes.
                for (depth, scope) in self.scopes.iter().rev().enumerate() {
                    if depth == 0 || !scope.is_class {
                        if let Some(binding) = scope.bindings.get(name) {
                            return *binding;
                        }
                    }
                }
                if name == "staticmethod" {
                    Binding::StaticMethod
                } else {
                    Binding::Other
                }
            }
            Expr::Attribute(attr) => {
                match (self.decorator_binding(&attr.value), attr.attr.as_str()) {
                    (Binding::TypingModule, "override") => Binding::Override,
                    (Binding::BuiltinsModule, "staticmethod") => Binding::StaticMethod,
                    _ => Binding::Other,
                }
            }
            _ => Binding::Other,
        }
    }

    fn check_function(&mut self, function: &ast::StmtFunctionDef) {
        let name = function.name.as_str();
        let method = self.scopes.last().is_some_and(|scope| scope.is_class);
        // Initializers, allocators and callable instances can have APIs
        // chosen by the project. Python's other special methods are exempt.
        if method
            && name.starts_with("__")
            && name.ends_with("__")
            && !matches!(name, "__init__" | "__new__" | "__call__")
        {
            return;
        }

        let mut static_method = false;
        if method {
            for decorator in &function.decorator_list {
                match self.decorator_binding(&decorator.expression) {
                    Binding::Override => return,
                    Binding::StaticMethod => static_method = true,
                    _ => {}
                }
            }
        }
        if !self.ignore.is_empty() {
            let fullname = std::iter::once(self.module_name)
                .chain(self.scopes.iter().filter_map(|scope| scope.name))
                .chain(std::iter::once(name))
                .collect::<Vec<_>>()
                .join(".");
            if self.ignore.contains(&fullname) {
                return;
            }
        }
        // An explicitly positional-only receiver already occupies the first
        // slot. __new__ gets a class receiver even when explicitly static.
        let skip_receiver = method
            && (!static_method || name == "__new__")
            && function.parameters.posonlyargs.is_empty();
        self.check_parameters(
            function.name.start(),
            &function.parameters,
            usize::from(skip_receiver),
        );
    }

    fn check_parameters(&mut self, offset: TextSize, parameters: &ast::Parameters, skip: usize) {
        let Some(parameters) = parameters.args.get(skip..).filter(|args| !args.is_empty()) else {
            return;
        };
        let starts = self
            .line_starts
            .get_or_insert_with(|| line_starts(self.source));
        let (line, column) = line_column_from_starts(self.source, starts, offset);
        if self
            .noqa
            .suppresses(offset.to_usize(), Diagnostic::DEFINITION_CODE)
        {
            self.used_noqa.insert(line);
            return;
        }
        self.diagnostics.push(Diagnostic {
            path: self.path.to_path_buf(),
            line,
            column,
            kind: DiagnosticKind::AmbiguousParameters {
                names: parameters
                    .iter()
                    .map(|param| param.parameter.name.to_string())
                    .collect(),
            },
        });
    }

    fn report_unused_noqa(&mut self) {
        for (line, column) in self
            .noqa
            .explicit_code_directive_positions(self.source, Diagnostic::DEFINITION_CODE)
        {
            if !self.used_noqa.contains(&line) {
                self.diagnostics.push(Diagnostic {
                    path: self.path.to_path_buf(),
                    line,
                    column,
                    kind: DiagnosticKind::UnusedDefinitionNoqa,
                });
            }
        }
    }
}

impl<'a> Visitor<'a> for DefinitionChecker<'a> {
    fn visit_stmt(&mut self, stmt: &'a Stmt) {
        match stmt {
            Stmt::FunctionDef(function) => {
                self.check_function(function);
                for decorator in &function.decorator_list {
                    self.visit_decorator(decorator);
                }
                if let Some(type_params) = &function.type_params {
                    self.visit_type_params(type_params);
                }
                self.visit_parameters(&function.parameters);
                if let Some(returns) = &function.returns {
                    self.visit_annotation(returns);
                }
                self.bind(function.name.as_str(), Binding::Other);
                self.scopes.push(Scope {
                    name: Some(function.name.as_str()),
                    ..Scope::default()
                });
                for parameter in &function.parameters {
                    self.bind(parameter.name().as_str(), Binding::Other);
                }
                self.visit_body(&function.body);
                self.scopes.pop();
            }
            Stmt::ClassDef(class) => {
                for decorator in &class.decorator_list {
                    self.visit_decorator(decorator);
                }
                if let Some(type_params) = &class.type_params {
                    self.visit_type_params(type_params);
                }
                if let Some(arguments) = &class.arguments {
                    self.visit_arguments(arguments);
                }
                self.scopes.push(Scope {
                    name: Some(class.name.as_str()),
                    is_class: true,
                    ..Scope::default()
                });
                self.visit_body(&class.body);
                self.scopes.pop();
                self.bind(class.name.as_str(), Binding::Other);
            }
            Stmt::Import(import) => {
                for alias in &import.names {
                    let local = bound_import_name(alias);
                    let imported = alias.asname.as_ref().map_or(local, |_| alias.name.as_str());
                    let binding = match imported {
                        "typing" | "typing_extensions" => Binding::TypingModule,
                        "builtins" => Binding::BuiltinsModule,
                        _ => Binding::Other,
                    };
                    self.bind(local, binding);
                }
            }
            Stmt::ImportFrom(import) => {
                for alias in &import.names {
                    let local = alias.asname.as_ref().unwrap_or(&alias.name);
                    let module = import.module.as_ref().map(ast::Identifier::as_str);
                    let binding = match (import.level, module, alias.name.as_str()) {
                        (0, Some("typing" | "typing_extensions"), "override") => Binding::Override,
                        (0, Some("builtins"), "staticmethod") => Binding::StaticMethod,
                        _ => Binding::Other,
                    };
                    self.bind(local.as_str(), binding);
                }
            }
            _ => walk_stmt(self, stmt),
        }
    }

    fn visit_expr(&mut self, expr: &'a Expr) {
        match expr {
            Expr::Lambda(lambda) => {
                if let Some(parameters) = &lambda.parameters {
                    self.check_parameters(lambda.start(), parameters, 0);
                    self.visit_parameters(parameters);
                }
                // A lambda body cannot rebind names in its enclosing scope.
                self.scopes.push(Scope::default());
                self.visit_expr(&lambda.body);
                self.scopes.pop();
            }
            Expr::Name(name) if !name.ctx.is_load() => self.bind(name.id.as_str(), Binding::Other),
            _ => walk_expr(self, expr),
        }
    }
}
