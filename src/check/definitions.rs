//! Check written signatures and generated dataclass initializers.

mod dataclasses;

use std::path::Path;

use ruff_python_ast::visitor::{walk_expr, walk_stmt, Visitor};
use ruff_python_ast::{self as ast, Expr, Stmt};
use ruff_text_size::{Ranged, TextSize};
use rustc_hash::{FxHashMap, FxHashSet};

use crate::ast_util::{line_column_from_starts, line_starts};
use crate::config::Config;
use crate::diagnostic::{Diagnostic, DiagnosticKind};
use crate::noqa::NoqaDirectives;

use super::bound_import_name;

pub(super) fn check_definitions(
    suite: &[Stmt],
    path: &Path,
    module_name: &str,
    source: &str,
    noqa: &NoqaDirectives,
    config: &Config,
    report_unused_noqa: bool,
) -> Vec<Diagnostic> {
    let mut checker = DefinitionChecker {
        path,
        module_name,
        source,
        noqa,
        config,
        classes: Vec::new(),
        scopes: vec![Scope::default()],
        line_starts: None,
        diagnostics: Vec::new(),
        used_noqa: FxHashSet::default(),
    };
    checker.visit_body(suite);
    if report_unused_noqa {
        if config.require_explicit_parameter_kinds {
            checker.report_unused_noqa(
                Diagnostic::DEFINITION_CODE,
                &DiagnosticKind::UnusedDefinitionNoqa,
            );
        }
        if config.require_keyword_only_dataclasses {
            checker.report_unused_noqa(
                Diagnostic::DATACLASS_CODE,
                &DiagnosticKind::UnusedDataclassNoqa,
            );
        }
    }
    checker.diagnostics
}

#[derive(Clone, Copy)]
enum Binding {
    TypingModule,
    BuiltinsModule,
    Override,
    StaticMethod,
    DataclassesModule,
    Dataclass,
    DataclassField,
    KeywordOnlyMarker,
    ClassVar,
    Object,
    LocalClass(usize),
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
    config: &'a Config,
    classes: Vec<dataclasses::LocalClass<'a>>,
    scopes: Vec<Scope<'a>>,
    line_starts: Option<Vec<usize>>,
    diagnostics: Vec<Diagnostic>,
    used_noqa: FxHashSet<(usize, &'static str)>,
}

impl<'a> DefinitionChecker<'a> {
    fn bind(&mut self, local: &'a str, binding: Binding) {
        #[allow(clippy::expect_used, reason = "the module scope is never popped")]
        let scope = self.scopes.last_mut().expect("definition scope");
        scope.bindings.insert(local, binding);
    }

    fn resolve_binding(&self, expr: &Expr) -> Binding {
        match expr {
            Expr::Name(name) => self.resolve_name(name.id.as_str()),
            Expr::Attribute(attr) => self
                .resolve_binding(&attr.value)
                .attribute(attr.attr.as_str(), &self.classes),
            _ => Binding::Other,
        }
    }

    fn resolve_name(&self, name: &str) -> Binding {
        // Only the immediate class namespace is visible here. An
        // enclosing class is not a closure for methods or classes.
        for (depth, scope) in self.scopes.iter().rev().enumerate() {
            if depth == 0 || !scope.is_class {
                if let Some(binding) = scope.bindings.get(name) {
                    return *binding;
                }
            }
        }
        match name {
            "staticmethod" => Binding::StaticMethod,
            "object" => Binding::Object,
            _ => Binding::Other,
        }
    }

    fn ignores(&self, name: &str) -> bool {
        !self.config.ignore_definitions.is_empty()
            && self.config.ignore_definitions.contains(
                &std::iter::once(self.module_name)
                    .chain(self.scopes.iter().filter_map(|scope| scope.name))
                    .chain(std::iter::once(name))
                    .collect::<Vec<_>>()
                    .join("."),
            )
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
                match self.resolve_binding(&decorator.expression) {
                    Binding::Override => return,
                    Binding::StaticMethod => static_method = true,
                    _ => {}
                }
            }
        }
        if self.ignores(name) {
            return;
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
        self.report(
            offset,
            Diagnostic::DEFINITION_CODE,
            DiagnosticKind::AmbiguousParameters {
                names: parameters
                    .iter()
                    .map(|param| param.parameter.name.to_string())
                    .collect(),
            },
        );
    }

    fn report(&mut self, offset: TextSize, code: &'static str, kind: DiagnosticKind) {
        let starts = self
            .line_starts
            .get_or_insert_with(|| line_starts(self.source));
        let (line, column) = line_column_from_starts(self.source, starts, offset);
        if self.noqa.suppresses(offset.to_usize(), code) {
            self.used_noqa.insert((line, code));
            return;
        }
        self.diagnostics.push(Diagnostic {
            path: self.path.to_path_buf(),
            line,
            column,
            kind,
        });
    }

    fn report_unused_noqa(&mut self, code: &'static str, kind: &DiagnosticKind) {
        for (line, column) in self
            .noqa
            .explicit_code_directive_positions(self.source, code)
        {
            if !self.used_noqa.contains(&(line, code)) {
                self.diagnostics.push(Diagnostic {
                    path: self.path.to_path_buf(),
                    line,
                    column,
                    kind: kind.clone(),
                });
            }
        }
    }
}

impl<'a> Visitor<'a> for DefinitionChecker<'a> {
    fn visit_stmt(&mut self, stmt: &'a Stmt) {
        match stmt {
            Stmt::FunctionDef(function) => {
                if self.config.require_explicit_parameter_kinds {
                    self.check_function(function);
                }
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
                let dataclass = self
                    .config
                    .require_keyword_only_dataclasses
                    .then(|| self.class_header(class))
                    .flatten();
                self.scopes.push(Scope {
                    name: Some(class.name.as_str()),
                    is_class: true,
                    ..Scope::default()
                });
                let model = self.visit_class_body(class, dataclass);
                self.bind(class.name.as_str(), model);
            }
            Stmt::Import(import) => {
                for alias in &import.names {
                    let local = bound_import_name(alias);
                    let imported = alias.asname.as_ref().map_or(local, |_| alias.name.as_str());
                    let binding = match imported {
                        "typing" | "typing_extensions" => Binding::TypingModule,
                        "builtins" => Binding::BuiltinsModule,
                        "dataclasses" => Binding::DataclassesModule,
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
                        (0, Some("builtins"), "object") => Binding::Object,
                        (0, Some("typing" | "typing_extensions"), "ClassVar") => Binding::ClassVar,
                        (0, Some("dataclasses"), "dataclass") => Binding::Dataclass,
                        (0, Some("dataclasses"), "field") => Binding::DataclassField,
                        (0, Some("dataclasses"), "KW_ONLY") => Binding::KeywordOnlyMarker,
                        _ => Binding::Other,
                    };
                    self.bind(local.as_str(), binding);
                }
            }
            Stmt::Assign(assign) if self.config.require_keyword_only_dataclasses => {
                let binding = self.resolve_binding(&assign.value);
                walk_stmt(self, stmt);
                if binding.dataclass_alias() {
                    for target in &assign.targets {
                        if let Expr::Name(name) = target {
                            self.bind(name.id.as_str(), binding);
                        }
                    }
                }
            }
            _ => walk_stmt(self, stmt),
        }
    }

    fn visit_expr(&mut self, expr: &'a Expr) {
        match expr {
            Expr::Lambda(lambda) => {
                if let Some(parameters) = &lambda.parameters {
                    if self.config.require_explicit_parameter_kinds {
                        self.check_parameters(lambda.start(), parameters, 0);
                    }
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
