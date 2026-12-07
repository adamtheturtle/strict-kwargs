//! Model generated initializers using locally known classes and stdlib imports.

use ruff_python_ast::visitor::Visitor;
use ruff_python_ast::{self as ast, Expr, Stmt};
use ruff_text_size::Ranged;
use rustc_hash::FxHashMap;

use super::{Binding, DefinitionChecker, Scope};
use crate::diagnostic::{Diagnostic, DiagnosticKind};

#[derive(Clone, Copy)]
struct Field<'a> {
    name: &'a str,
    positional: bool,
}

#[derive(Default)]
struct OwnFields<'a> {
    annotations: Vec<(&'a str, Binding)>,
    defaults: FxHashMap<&'a str, Option<FieldOptions>>,
}

#[derive(Clone, Copy)]
struct FieldOptions {
    init: bool,
    kw_only: Option<bool>,
}

pub(super) struct LocalClass<'a> {
    mro: Vec<usize>,
    // A plain subclass can expose its first dataclass ancestor's field map.
    field_owner: Option<usize>,
    fields: Vec<Field<'a>>,
    scope: Scope<'a>,
}

pub(super) struct ClassHeader {
    ancestors: Vec<usize>,
    dataclass: Option<DataclassOptions>,
}

#[derive(Clone, Copy)]
struct DataclassOptions {
    init: bool,
    kw_only: bool,
}

impl Binding {
    pub(super) fn attribute(self, name: &str, classes: &[LocalClass<'_>]) -> Self {
        match (self, name) {
            (Self::TypingModule, "override") => Self::Override,
            (Self::TypingModule, "ClassVar") => Self::ClassVar,
            (Self::BuiltinsModule, "staticmethod") => Self::StaticMethod,
            (Self::BuiltinsModule, "object") => Self::Object,
            (Self::DataclassesModule, "dataclass") => Self::Dataclass,
            (Self::DataclassesModule, "field") => Self::DataclassField,
            (Self::DataclassesModule, "KW_ONLY") => Self::KeywordOnlyMarker,
            (Self::LocalClass(id), _) => classes[id]
                .scope
                .bindings
                .get(name)
                .copied()
                .unwrap_or(Self::Other),
            _ => Self::Other,
        }
    }

    pub(super) const fn dataclass_alias(self) -> bool {
        matches!(
            self,
            Self::Dataclass
                | Self::DataclassesModule
                | Self::DataclassField
                | Self::KeywordOnlyMarker
                | Self::ClassVar
                | Self::Object
                | Self::LocalClass(_)
        )
    }
}

impl<'a> DefinitionChecker<'a> {
    pub(super) fn class_header(&self, class: &ast::StmtClassDef) -> Option<ClassHeader> {
        let mut dataclass = None;
        for decorator in &class.decorator_list {
            let (reference, arguments) = match &decorator.expression {
                Expr::Call(call) => (call.func.as_ref(), Some(&call.arguments)),
                reference => (reference, None),
            };
            if !matches!(self.resolve_binding(reference), Binding::Dataclass)
                || dataclass.is_some()
                || arguments.is_some_and(has_unpacked_options)
            {
                return None;
            }
            dataclass = Some(DataclassOptions {
                init: boolean_option(arguments, "init", true)?,
                kw_only: boolean_option(arguments, "kw_only", false)?,
            });
        }

        let mut bases = Vec::new();
        if let Some(arguments) = &class.arguments {
            if !arguments.keywords.is_empty() {
                return None;
            }
            for base in &arguments.args {
                match self.resolve_binding(unsubscript(base)) {
                    Binding::LocalClass(id) => bases.push(id),
                    Binding::Object => {}
                    _ => return None,
                }
            }
        }
        Some(ClassHeader {
            ancestors: self.linearize(&bases)?,
            dataclass,
        })
    }

    // Python's C3 merge takes a head that no other sequence requires to
    // follow one of its remaining classes.
    fn linearize(&self, bases: &[usize]) -> Option<Vec<usize>> {
        let mut sequences: Vec<_> = bases
            .iter()
            .map(|&id| self.classes[id].mro.as_slice())
            .chain(std::iter::once(bases))
            .filter(|sequence| !sequence.is_empty())
            .collect();
        let mut result = Vec::new();
        while !sequences.is_empty() {
            let head = sequences.iter().map(|sequence| sequence[0]).find(|head| {
                sequences
                    .iter()
                    .all(|sequence| !sequence[1..].contains(head))
            })?;
            result.push(head);
            for sequence in &mut sequences {
                if sequence.first() == Some(&head) {
                    *sequence = &sequence[1..];
                }
            }
            sequences.retain(|sequence| !sequence.is_empty());
        }
        Some(result)
    }

    pub(super) fn visit_class_body(
        &mut self,
        class: &'a ast::StmtClassDef,
        header: Option<ClassHeader>,
    ) -> Binding {
        let mut own = OwnFields::default();
        let mut valid = true;
        for stmt in &class.body {
            if header
                .as_ref()
                .is_some_and(|header| header.dataclass.is_some())
            {
                valid &= self.collect_field(stmt, &mut own);
            }
            self.visit_stmt(stmt);
        }

        #[allow(clippy::expect_used, reason = "the caller pushed this class scope")]
        let scope = self.scopes.pop().expect("class definition scope");
        let Some(header) = header.filter(|_| valid) else {
            return Binding::Other;
        };
        let own_fields = if let Some(options) = header.dataclass {
            let Some(fields) = own.initializer_fields(options.kw_only) else {
                return Binding::Other;
            };
            fields
        } else {
            Vec::new()
        };
        self.record_class(class, header, own_fields, scope)
    }

    fn collect_field(&self, stmt: &'a Stmt, own: &mut OwnFields<'a>) -> bool {
        match stmt {
            Stmt::AnnAssign(assignment) => {
                if let Expr::Name(name) = assignment.target.as_ref() {
                    let name = name.id.as_str();
                    if assignment.simple {
                        let annotation = unsubscript(&assignment.annotation);
                        let binding = if let Expr::StringLiteral(literal) = annotation {
                            self.string_annotation(literal.value.to_str())
                        } else {
                            self.resolve_binding(annotation)
                        };
                        if let Some((_, previous)) =
                            own.annotations.iter_mut().find(|(key, _)| *key == name)
                        {
                            *previous = binding;
                        } else {
                            own.annotations.push((name, binding));
                        }
                    }
                    if let Some(value) = &assignment.value {
                        own.defaults.insert(name, self.field_options(value));
                    }
                }
            }
            Stmt::Assign(assignment) => {
                for target in &assignment.targets {
                    if let Expr::Name(name) = target {
                        own.defaults
                            .insert(name.id.as_str(), self.field_options(&assignment.value));
                    }
                }
            }
            // These statements can change the namespace or its annotations
            // at runtime. Only model fields declared in a straight-line body.
            Stmt::If(_)
            | Stmt::Match(_)
            | Stmt::For(_)
            | Stmt::While(_)
            | Stmt::With(_)
            | Stmt::Try(_)
            | Stmt::AugAssign(_)
            | Stmt::Delete(_) => return false,
            _ => {}
        }
        true
    }

    fn field_options(&self, value: &Expr) -> Option<FieldOptions> {
        if let Expr::Call(call) = value {
            if matches!(self.resolve_binding(&call.func), Binding::DataclassField) {
                if has_unpacked_options(&call.arguments) {
                    return None;
                }
                let arguments = Some(&call.arguments);
                let init = boolean_option(arguments, "init", true)?;
                let kw_only = if call.arguments.find_keyword("kw_only").is_some() {
                    Some(boolean_option(arguments, "kw_only", false)?)
                } else {
                    None
                };
                return Some(FieldOptions { init, kw_only });
            }
        }
        Some(FieldOptions {
            init: true,
            kw_only: None,
        })
    }

    fn string_annotation(&self, annotation: &str) -> Binding {
        // dataclasses resolves bare and module-qualified string annotations
        // in the defining module's namespace.
        let annotation = annotation.split('[').next().unwrap_or_default().trim();
        let module = &self.scopes[0].bindings;
        let lookup = |name| module.get(name).copied().unwrap_or(Binding::Other);
        if let Some((qualifier, name)) = annotation.split_once('.') {
            lookup(qualifier).attribute(name, &self.classes)
        } else {
            lookup(annotation)
        }
    }

    fn record_class(
        &mut self,
        class: &ast::StmtClassDef,
        header: ClassHeader,
        own_fields: Vec<Field<'a>>,
        scope: Scope<'a>,
    ) -> Binding {
        let id = self.classes.len();
        let mut fields = Vec::new();
        let owners = header
            .ancestors
            .iter()
            .filter_map(|&base| self.classes[base].field_owner);
        let field_owner = if let Some(options) = header.dataclass {
            // dataclasses folds field maps in reverse MRO. A replacement
            // keeps the original field's position in the ordered mapping.
            for owner in owners.rev() {
                for &field in &self.classes[owner].fields {
                    set_field(&mut fields, field);
                }
            }
            for field in own_fields {
                set_field(&mut fields, field);
            }
            if options.init
                && !scope.bindings.contains_key("__init__")
                && !self.ignores(class.name.as_str())
            {
                let names: Vec<_> = fields
                    .iter()
                    .filter(|field| field.positional)
                    .map(|field| field.name.to_string())
                    .collect();
                if !names.is_empty() {
                    self.report(
                        class.name.start(),
                        Diagnostic::DATACLASS_CODE,
                        DiagnosticKind::PositionalDataclassFields { names },
                    );
                }
            }
            Some(id)
        } else {
            owners.into_iter().next()
        };

        self.classes.push(LocalClass {
            mro: std::iter::once(id).chain(header.ancestors).collect(),
            field_owner,
            fields,
            scope,
        });
        Binding::LocalClass(id)
    }
}

impl<'a> OwnFields<'a> {
    fn initializer_fields(self, mut kw_only: bool) -> Option<Vec<Field<'a>>> {
        let mut fields = Vec::new();
        for (name, annotation) in self.annotations {
            let positional = match annotation {
                Binding::KeywordOnlyMarker => {
                    kw_only = true;
                    continue;
                }
                Binding::ClassVar => false,
                _ => match self.defaults.get(name) {
                    Some(options) => {
                        let options = (*options)?;
                        options.init && !options.kw_only.unwrap_or(kw_only)
                    }
                    None => !kw_only,
                },
            };
            fields.push(Field { name, positional });
        }
        Some(fields)
    }
}

fn unsubscript(expression: &Expr) -> &Expr {
    match expression {
        Expr::Subscript(subscript) => &subscript.value,
        other => other,
    }
}

fn set_field<'a>(fields: &mut Vec<Field<'a>>, field: Field<'a>) {
    if let Some(existing) = fields
        .iter_mut()
        .find(|existing| existing.name == field.name)
    {
        *existing = field;
    } else {
        fields.push(field);
    }
}

fn has_unpacked_options(arguments: &ast::Arguments) -> bool {
    !arguments.args.is_empty()
        || arguments
            .keywords
            .iter()
            .any(|keyword| keyword.arg.is_none())
}

fn boolean_option(arguments: Option<&ast::Arguments>, name: &str, default: bool) -> Option<bool> {
    match arguments.and_then(|arguments| arguments.find_keyword(name)) {
        Some(ast::Keyword {
            value: Expr::BooleanLiteral(value),
            ..
        }) => Some(value.value),
        Some(_) => None,
        None => Some(default),
    }
}
