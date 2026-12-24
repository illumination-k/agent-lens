//! Language-neutral syntax facts shared by graph and similarity analyzers.
//!
//! These types are deliberately syntax-only. Language adapters should fill
//! facts they can read cheaply from the parser they already use, mark facts
//! as [`SyntaxFact::Unknown`] when they cannot, and leave semantic enrichment
//! (type inference, language servers, cross-package resolution) as a later
//! optional pass.

use crate::function::{FunctionDef, FunctionSignature, ReceiverShape};
use crate::tree::TreeNode;

/// A fact that may be unavailable for a language or parser backend.
///
/// Optional facts use `Known(None)` when the adapter knows the concept is
/// absent, and `Unknown` when it did not or could not determine the answer.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SyntaxFact<T> {
    Known(T),
    Unknown,
}

impl<T> SyntaxFact<T> {
    pub fn as_ref(&self) -> SyntaxFact<&T> {
        match self {
            Self::Known(value) => SyntaxFact::Known(value),
            Self::Unknown => SyntaxFact::Unknown,
        }
    }

    pub fn known_value(&self) -> Option<&T> {
        match self {
            Self::Known(value) => Some(value),
            Self::Unknown => None,
        }
    }
}

/// 1-based inclusive source line span.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct SourceSpan {
    pub start_line: usize,
    pub end_line: usize,
}

impl SourceSpan {
    pub fn line_count(self) -> usize {
        self.end_line.saturating_sub(self.start_line) + 1
    }
}

/// Neutral representation of a function-like definition.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FunctionShape {
    pub display_name: String,
    pub qualified_name: SyntaxFact<String>,
    pub module_path: SyntaxFact<String>,
    pub owner: SyntaxFact<Option<OwnerShape>>,
    pub visibility: SyntaxFact<VisibilityShape>,
    pub signature: SyntaxFact<SignatureShape>,
    /// Documentation text attached to the definition, comment markers
    /// stripped. `None` when absent or not extracted by the adapter.
    pub doc: Option<String>,
    /// Non-doc annotations attached to the definition, as written and
    /// without their arguments: Rust attribute paths (`no_mangle`,
    /// `tokio::main`), Go compiler directives read off the doc comment
    /// (`go:linkname`, `export`). `Known(vec![])` means the adapter
    /// looked and found none; `Unknown` means it does not extract them,
    /// which reachability analysis must read as "an entry marker may be
    /// hiding here" rather than "there is none".
    pub attributes: SyntaxFact<Vec<String>>,
    pub body: BodyShape,
    pub span: SourceSpan,
    pub is_test: bool,
}

impl FunctionShape {
    pub fn line_count(&self) -> usize {
        self.span.line_count()
    }

    pub fn body_tree(&self) -> &TreeNode {
        &self.body.tree
    }

    pub fn signature_shape(&self) -> Option<&SignatureShape> {
        self.signature.known_value()
    }
}

impl From<FunctionDef> for FunctionShape {
    fn from(def: FunctionDef) -> Self {
        let body_tree = def.body_tree().clone();
        Self {
            display_name: def.name,
            qualified_name: SyntaxFact::Unknown,
            module_path: SyntaxFact::Unknown,
            owner: SyntaxFact::Unknown,
            visibility: SyntaxFact::Unknown,
            signature: def
                .signature
                .map(SignatureShape::from)
                .map_or(SyntaxFact::Unknown, SyntaxFact::Known),
            doc: def.doc,
            attributes: SyntaxFact::Unknown,
            body: BodyShape { tree: body_tree },
            span: SourceSpan {
                start_line: def.start_line,
                end_line: def.end_line,
            },
            is_test: def.is_test,
        }
    }
}

/// Neutral representation of an interface-like declaration: the named
/// method set a concrete type satisfies structurally (Go `interface`;
/// a Rust `trait` would project the same way).
///
/// Only directly declared methods are carried. Embedded interfaces are
/// not expanded — an embedded interface's methods are collected from
/// its own declaration when that declaration is in scope, and an
/// out-of-scope embed has no method set to expand anyway.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct InterfaceShape {
    pub display_name: String,
    pub qualified_name: SyntaxFact<String>,
    pub methods: Vec<InterfaceMethodShape>,
}

/// One method an interface declares directly.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct InterfaceMethodShape {
    pub name: String,
    /// Parameter slots, with grouped names expanded: `Do(a, b int)`
    /// declares 2, `Do(int)` declares 1, a variadic slot counts as 1.
    pub param_count: usize,
}

/// A named abstraction declaration — a Rust `trait` or a Go
/// `interface` — with the location and visibility facts an implementor
/// census needs on top of the method set [`InterfaceShape`] carries.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TraitDeclShape {
    pub display_name: String,
    pub qualified_name: String,
    /// Every directly declared method, body-less signatures included,
    /// by name and parameter-slot count (receivers not counted).
    pub methods: Vec<InterfaceMethodShape>,
    pub span: SourceSpan,
    pub visibility: SyntaxFact<VisibilityShape>,
    /// Declared in a test context the adapter could see
    /// (`#[cfg(test)]`). File-level test classification is the
    /// consumer's to apply on top.
    pub is_test: bool,
}

/// One `impl Trait for Type` block, the unit a Rust implementor census
/// counts. Go has no analogue — satisfaction there is structural and
/// is computed from method sets instead.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TraitImplShape {
    /// Trailing identifier of the implemented trait's path, as written
    /// (`Display` for `impl fmt::Display for Foo`).
    pub trait_name: String,
    /// Trailing identifier of the implementing type, or `None` when
    /// the self type is not a path (a reference, a tuple).
    pub self_type: Option<String>,
    pub span: SourceSpan,
    /// Declared in a test context the adapter could see; file-level
    /// classification is the consumer's, as on [`TraitDeclShape`].
    pub is_test: bool,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct OwnerShape {
    pub display_name: String,
    pub kind: OwnerKind,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum OwnerKind {
    Class,
    /// An inherent `impl` block: the methods are reached by name.
    Impl,
    /// A trait declaration: the methods are the interface itself.
    Trait,
    /// A trait `impl` block (`impl Trait for Type`): the methods are
    /// reachable through the trait, so a call site can name the trait
    /// method and never this definition.
    TraitImpl,
    Receiver,
    Namespace,
    Module,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum VisibilityShape {
    Public,
    Restricted(String),
    Private,
    Exported,
    Unexported,
}

/// Neutral representation of function signature facts.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SignatureShape {
    pub name_tokens: SyntaxFact<Vec<String>>,
    pub params: Vec<ParameterShape>,
    pub return_type: SyntaxFact<Option<String>>,
    pub return_type_paths: Vec<String>,
    pub receiver: SyntaxFact<ReceiverShape>,
    pub generics: SyntaxFact<Vec<String>>,
    pub bounds: SyntaxFact<Vec<String>>,
}

impl SignatureShape {
    pub fn parameter_count(&self) -> usize {
        self.params.len()
    }

    pub fn parameter_names(&self) -> impl Iterator<Item = &str> {
        self.params
            .iter()
            .filter_map(|param| param.name.known_value().and_then(Option::as_ref))
            .map(String::as_str)
    }

    pub fn parameter_type_paths(&self) -> impl Iterator<Item = &str> {
        self.params
            .iter()
            .flat_map(|param| param.type_paths.iter().map(String::as_str))
    }

    pub fn name_tokens(&self) -> impl Iterator<Item = &str> {
        self.name_tokens
            .known_value()
            .into_iter()
            .flat_map(|tokens| tokens.iter().map(String::as_str))
    }

    pub fn generics(&self) -> impl Iterator<Item = &str> {
        self.generics
            .known_value()
            .into_iter()
            .flat_map(|items| items.iter().map(String::as_str))
    }

    pub fn receiver_shape(&self) -> Option<ReceiverShape> {
        self.receiver.known_value().copied()
    }
}

impl From<FunctionSignature> for SignatureShape {
    fn from(signature: FunctionSignature) -> Self {
        let mut params = Vec::with_capacity(signature.parameter_count);
        let mut names = signature.parameter_names.into_iter();
        let mut types = signature.parameter_type_paths.into_iter();
        for _ in 0..signature.parameter_count {
            let name = names.next();
            let ty = types.next();
            params.push(ParameterShape {
                name: SyntaxFact::Known(name),
                type_annotation: SyntaxFact::Known(ty.clone()),
                type_paths: ty.into_iter().collect(),
            });
        }
        Self {
            name_tokens: SyntaxFact::Known(signature.name_tokens),
            params,
            return_type: SyntaxFact::Unknown,
            return_type_paths: signature.return_type_paths,
            receiver: SyntaxFact::Known(signature.receiver),
            generics: SyntaxFact::Known(signature.generics),
            bounds: SyntaxFact::Unknown,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ParameterShape {
    pub name: SyntaxFact<Option<String>>,
    pub type_annotation: SyntaxFact<Option<String>>,
    pub type_paths: Vec<String>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BodyShape {
    pub tree: TreeNode,
}

/// Syntactic shape of one argument at a call site.
///
/// Adapters classify each argument expression during the same parse
/// that reads the callee, so this costs no extra pass. The kinds are
/// deliberately coarse: what the constant-argument analyzer needs is
/// "does the same text denote the same value at every call site", and
/// only [`Self::Literal`] and [`Self::Const`] can answer yes — an
/// identifier names a different binding per caller scope, and anything
/// else is an arbitrary expression.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ArgumentShape {
    /// A literal token (`1`, `"x"`, `true`, `nil`, `None`), carried as
    /// its normalized source text.
    Literal { text: String },
    /// An expression the language anchors to one global value wherever
    /// the same text is written: a multi-segment path (`Color::Red`),
    /// or a name the language's own naming convention reserves for
    /// types, variants, and constants (uppercase-initial). Weaker than
    /// a literal — an alias or shadow can break the "same text, same
    /// value" claim — but each adapter only emits it where the
    /// convention holds.
    Const { text: String },
    /// A bare identifier: a local, a parameter — a different binding at
    /// every call site, so never evidence of a constant argument.
    Identifier { text: String },
    /// A named argument (Python `f(x=1)`), carrying the shape of its
    /// value. Position does not line up with the parameter list; the
    /// name does.
    Keyword {
        name: String,
        value: Box<ArgumentShape>,
    },
    /// A spread/unpacking/variadic argument (`...xs`, `*args`,
    /// `**kwargs`, `xs...`): positions after it cannot be lined up.
    Spread,
    /// Anything else (a call, arithmetic, a closure, a struct literal).
    Other,
}

impl ArgumentShape {
    /// The text under which this argument can claim "the same value at
    /// every site", or `None` for shapes that cannot make that claim.
    pub fn constant_text(&self) -> Option<&str> {
        match self {
            Self::Literal { text } | Self::Const { text } => Some(text),
            _ => None,
        }
    }
}

/// Neutral representation of a call expression.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CallShape {
    pub caller_qualified_name: SyntaxFact<Option<String>>,
    pub caller_module: SyntaxFact<String>,
    pub caller_owner: SyntaxFact<Option<String>>,
    pub callee_display_name: SyntaxFact<Option<String>>,
    pub callee_path_segments: SyntaxFact<Vec<String>>,
    pub receiver_expr_kind: SyntaxFact<ReceiverExprKind>,
    /// The argument expressions at this call site, in source order.
    /// `Unknown` for an adapter that does not extract them.
    pub arguments: SyntaxFact<Vec<ArgumentShape>>,
    /// Whether the callee name is bound in the caller's own local scope
    /// — a closure or nested function assigned to a local name, or a
    /// function-typed parameter — or, where the adapter can tell, to a
    /// value its own file computes at module scope (TypeScript's
    /// `const { isFrozen } = Object`). Such a call targets the binding,
    /// which shadows anything the workspace defines under that name, so
    /// resolution must not attribute it to a global definition.
    ///
    /// `Unknown` when the adapter does not track local scopes; consumers
    /// then behave as if the callee were not locally bound.
    pub callee_is_locally_bound: SyntaxFact<bool>,
    /// The declaration the callee's leading name refers to, when the
    /// adapter bound the reference semantically (scopes and imports, not
    /// name matching). `Unknown` when it did not, or when the callee is
    /// not a plain name or path; consumers then fall back to name-based
    /// resolution.
    pub callee_binding: SyntaxFact<CalleeBinding>,
    /// For a call on a receiver value (`x.m()`), what the adapter read
    /// about that value's static type from declarations — see
    /// [`ValueTypeHint`]. A pass that sees every file can turn it into a
    /// [`Self::callee_binding`]. `Unknown` when the adapter does not
    /// track types or the receiver's type is not written anywhere it
    /// reads.
    pub receiver_type: SyntaxFact<ValueTypeHint>,
    pub lexical_resolution: LexicalResolutionStatus,
    pub visible_imports: Vec<ImportShape>,
    pub line: usize,
    /// Where the language's own toolchain says the call is, for joining a
    /// call graph that toolchain computed onto the sites read here. Go
    /// reports it; `Unknown` for every other adapter.
    pub position: SyntaxFact<CallPosition>,
}

/// A 1-based line and byte column, spelled as `go/token.Position` does.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct CallPosition {
    pub line: usize,
    pub column: usize,
}

/// What a call's callee was bound to — see [`CallShape::callee_binding`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum CalleeBinding {
    /// A workspace declaration: the fully qualified name the call
    /// targets (`app::util::helper`, or `app::api::Client::create` for a
    /// path through an imported class).
    Declaration(String),
    /// Nothing the workspace declares: an ambient global (`fetch`,
    /// `describe`) or an import from an external package (`react`).
    External,
}

/// The static type of a value as its declarations spell it, before any
/// lookup across files: the adapter sees one file, so a type that comes
/// from another file's declaration (a function's result, a package
/// variable, a struct field) stays a reference to that declaration.
///
/// Every path is qualified: under the caller's module (`pflag::FlagSet`)
/// or, through an import, rooted at the import path
/// (`github.com::google::go-cmp::cmp::Path`), which names the workspace
/// declaration whose qualified name it ends with.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub enum ValueTypeHint {
    /// A named type (a pointer to it folds to it).
    Named(String),
    /// Result `index` of a call to the function at `callee` — or a
    /// conversion, when `callee` names a type.
    CallResult { callee: String, index: usize },
    /// Result `index` of calling `method` on a value of `receiver`.
    MethodResult {
        receiver: Box<ValueTypeHint>,
        method: String,
        index: usize,
    },
    /// The package-scope variable at this path.
    PackageVar(String),
    /// Field `field` of a value of `owner`.
    Field {
        owner: Box<ValueTypeHint>,
        field: String,
    },
}

impl CallShape {
    pub fn callee_name(&self) -> Option<&str> {
        self.callee_display_name
            .known_value()
            .and_then(Option::as_ref)
            .map(String::as_str)
    }

    pub fn callee_path(&self) -> Option<String> {
        self.callee_path_segments
            .known_value()
            .map(|segments| segments.join("::"))
    }

    pub fn caller_qualified_name(&self) -> Option<&str> {
        self.caller_qualified_name
            .known_value()
            .and_then(Option::as_ref)
            .map(String::as_str)
    }

    pub fn caller_module(&self) -> Option<&str> {
        self.caller_module.known_value().map(String::as_str)
    }

    pub fn caller_owner(&self) -> Option<&str> {
        self.caller_owner
            .known_value()
            .and_then(Option::as_ref)
            .map(String::as_str)
    }

    /// True only when the adapter positively determined that the callee
    /// name is bound in the caller's local scope. [`SyntaxFact::Unknown`]
    /// reads as "not locally bound", keeping adapters that do not track
    /// scopes on the pre-existing resolution path.
    pub fn callee_is_locally_bound(&self) -> bool {
        matches!(self.callee_is_locally_bound, SyntaxFact::Known(true))
    }

    pub fn callee_binding(&self) -> Option<&CalleeBinding> {
        self.callee_binding.known_value()
    }

    pub fn has_receiver_expression(&self) -> bool {
        matches!(
            self.receiver_expr_kind,
            SyntaxFact::Known(
                ReceiverExprKind::Expression
                    | ReceiverExprKind::SelfValue
                    | ReceiverExprKind::LocalValue
            )
        )
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ReceiverExprKind {
    None,
    SelfValue,
    Expression,
    /// A receiver the caller's own file binds to a value — a local, a
    /// parameter, a module-scope variable holding a computed value — so
    /// never a module, namespace, or type. `v.f()` on such a receiver is
    /// a method call: no free function is reachable through it by name.
    /// An adapter that cannot tell reports [`Self::Expression`].
    LocalValue,
}

/// Whether a call site's callee is a bare name that the caller's own
/// scope binds to a callable — the fact [`CallShape::callee_is_locally_bound`]
/// carries.
///
/// Only single-segment plain calls qualify. A receiver call (`emit.run()`)
/// names a method, not the binding, and a multi-segment path
/// (`pkg::run()`) is already anchored by its prefix, so neither is
/// shadowed by a local of that name.
pub fn callee_names_local_binding(
    receiver: ReceiverExprKind,
    callee_path_segments: Option<&[String]>,
    locally_bound: &std::collections::HashSet<String>,
) -> bool {
    if receiver != ReceiverExprKind::None || locally_bound.is_empty() {
        return false;
    }
    matches!(callee_path_segments, Some([only]) if locally_bound.contains(only))
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LexicalResolutionStatus {
    NotAttempted,
    Resolved,
    Unresolved,
    Ambiguous,
}

/// The [`ImportShape::local_alias`] of a glob import (`use m::*;`): it
/// binds no single name, and its [`ImportShape::imported_module`] is the
/// module whose items it brings into scope.
pub const GLOB_IMPORT_ALIAS: &str = "*";

/// A name one module exposes on behalf of another: a TypeScript barrel's
/// `export { render } from './render'` or `export * from './render'`, a
/// Python package's `from .core import Command` in `__init__.py`.
///
/// An adapter sees one file, so an import of `render` from the barrel
/// binds `barrel::render`, which is no declaration. A pass over every
/// file's re-exports follows that path to `render::render`, where the
/// function is.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ReExportShape {
    /// The re-exporting module (`barrel`).
    pub module: String,
    /// The name it exposes (`render`, or `ns` for `export * as ns from
    /// …`), or `None` for a star re-export, which exposes every name of
    /// [`Self::target`] under [`Self::module`] itself.
    pub name: Option<String>,
    /// The qualified path the exposed name stands for: a declaration
    /// (`render::render`) or a module (`render`, for a star or namespace
    /// re-export).
    pub target: String,
}

/// Neutral representation of an import/export fact visible in a scope.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ImportShape {
    pub imported_module: SyntaxFact<String>,
    pub local_alias: SyntaxFact<Option<String>>,
    pub exported_symbol: SyntaxFact<Option<String>>,
}

impl ImportShape {
    /// An import whose three parts the adapter read straight off the
    /// syntax tree, so every field is [`SyntaxFact::Known`].
    ///
    /// This is the shape a language with explicit import statements
    /// produces — TypeScript and Python both build every import this
    /// way. It lives here rather than in each adapter because "all three
    /// facts are known" is a statement about [`ImportShape`], not about
    /// any one language.
    pub fn known(
        imported_module: String,
        local_alias: Option<String>,
        exported_symbol: Option<String>,
    ) -> Self {
        Self {
            imported_module: SyntaxFact::Known(imported_module),
            local_alias: SyntaxFact::Known(local_alias),
            exported_symbol: SyntaxFact::Known(exported_symbol),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{FunctionDef, FunctionSignature};

    #[test]
    fn syntax_fact_known_value_distinguishes_known_from_unknown() {
        let known = SyntaxFact::Known("value".to_owned());
        let unknown: SyntaxFact<String> = SyntaxFact::Unknown;

        assert_eq!(known.known_value().map(String::as_str), Some("value"));
        assert_eq!(unknown.known_value(), None);
    }

    #[test]
    fn import_shape_known_marks_every_field_as_known() {
        let shape = ImportShape::known(
            "./mod".to_owned(),
            Some("alias".to_owned()),
            Some("symbol".to_owned()),
        );
        assert_eq!(
            shape,
            ImportShape {
                imported_module: SyntaxFact::Known("./mod".to_owned()),
                local_alias: SyntaxFact::Known(Some("alias".to_owned())),
                exported_symbol: SyntaxFact::Known(Some("symbol".to_owned())),
            }
        );
    }

    /// An absent alias or symbol is a *known* absence — a default import
    /// really has no named symbol — not an unread fact.
    #[test]
    fn import_shape_known_treats_none_as_a_known_absence() {
        let shape = ImportShape::known("./mod".to_owned(), None, None);
        assert_eq!(shape.local_alias, SyntaxFact::Known(None));
        assert_eq!(shape.exported_symbol, SyntaxFact::Known(None));
    }

    #[test]
    fn source_span_and_function_shape_line_counts_are_inclusive() {
        let span = SourceSpan {
            start_line: 10,
            end_line: 14,
        };
        let shape = FunctionShape {
            display_name: "f".to_owned(),
            qualified_name: SyntaxFact::Unknown,
            module_path: SyntaxFact::Unknown,
            owner: SyntaxFact::Known(None),
            visibility: SyntaxFact::Unknown,
            signature: SyntaxFact::Unknown,
            doc: None,
            attributes: SyntaxFact::Unknown,
            body: BodyShape {
                tree: TreeNode::leaf("Block"),
            },
            span,
            is_test: false,
        };

        assert_eq!(span.line_count(), 5);
        assert_eq!(shape.line_count(), 5);
    }

    #[test]
    fn function_shape_from_function_def_preserves_body_and_signature() {
        let def = FunctionDef {
            name: "parse_user".to_owned(),
            start_line: 3,
            end_line: 8,
            is_test: true,
            signature: Some(signature()),
            doc: Some("Parse a user from its id.".to_owned()),
            implements: None,
            tree: TreeNode::with_children(
                "Function",
                "",
                vec![TreeNode::leaf("FnSignature"), TreeNode::leaf("Block")],
            ),
        };

        let shape = FunctionShape::from(def);

        assert_eq!(shape.display_name, "parse_user");
        assert_eq!(shape.span.line_count(), 6);
        assert!(shape.is_test);
        assert_eq!(shape.body_tree().label, "Block");
        assert_eq!(shape.doc.as_deref(), Some("Parse a user from its id."));
        assert_eq!(
            shape
                .signature_shape()
                .map(|sig| sig.name_tokens().collect::<Vec<_>>()),
            Some(vec!["parse", "user"]),
        );
    }

    #[test]
    fn signature_shape_projects_comparable_signature_facts() {
        let sig = SignatureShape::from(signature());

        assert_eq!(sig.parameter_count(), 2);
        assert_eq!(sig.name_tokens().collect::<Vec<_>>(), ["parse", "user"]);
        assert_eq!(
            sig.parameter_names().collect::<Vec<_>>(),
            ["id", "fallback"]
        );
        assert_eq!(
            sig.parameter_type_paths().collect::<Vec<_>>(),
            ["UserId", "Option<User>"]
        );
        assert_eq!(sig.return_type_paths, ["Result<User>"]);
        assert_eq!(sig.generics().collect::<Vec<_>>(), ["T: Clone"]);
        assert_eq!(sig.receiver_shape(), Some(ReceiverShape::Ref));
    }

    #[test]
    fn call_shape_accessors_return_known_call_facts() {
        let call = CallShape {
            caller_qualified_name: SyntaxFact::Known(Some("crate::m::S::caller".to_owned())),
            caller_module: SyntaxFact::Known("crate::m".to_owned()),
            caller_owner: SyntaxFact::Known(Some("S".to_owned())),
            callee_display_name: SyntaxFact::Known(Some("parse".to_owned())),
            callee_path_segments: SyntaxFact::Known(vec![
                "crate".to_owned(),
                "m".to_owned(),
                "parse".to_owned(),
            ]),
            receiver_expr_kind: SyntaxFact::Known(ReceiverExprKind::Expression),
            arguments: SyntaxFact::Unknown,
            callee_is_locally_bound: SyntaxFact::Known(false),
            callee_binding: SyntaxFact::Unknown,
            receiver_type: SyntaxFact::Unknown,
            lexical_resolution: LexicalResolutionStatus::NotAttempted,
            visible_imports: Vec::new(),
            line: 12,
            position: SyntaxFact::Unknown,
        };
        let path_call = CallShape {
            receiver_expr_kind: SyntaxFact::Known(ReceiverExprKind::None),
            ..call.clone()
        };

        assert_eq!(call.callee_name(), Some("parse"));
        assert_eq!(call.callee_path().as_deref(), Some("crate::m::parse"));
        assert_eq!(call.caller_qualified_name(), Some("crate::m::S::caller"));
        assert_eq!(call.caller_module(), Some("crate::m"));
        assert_eq!(call.caller_owner(), Some("S"));
        assert!(call.has_receiver_expression());
        assert!(!path_call.has_receiver_expression());
    }

    /// `Unknown` means "the adapter does not track scopes", which must
    /// read as not-shadowed — the same as an explicit `Known(false)`.
    #[test]
    fn callee_is_locally_bound_treats_unknown_as_not_bound() {
        let call = CallShape {
            callee_is_locally_bound: SyntaxFact::Known(true),
            ..call_shape()
        };
        let not_bound = CallShape {
            callee_is_locally_bound: SyntaxFact::Known(false),
            ..call_shape()
        };
        let unknown = CallShape {
            callee_is_locally_bound: SyntaxFact::Unknown,
            ..call_shape()
        };

        assert!(call.callee_is_locally_bound());
        assert!(!not_bound.callee_is_locally_bound());
        assert!(!unknown.callee_is_locally_bound());
    }

    #[test]
    fn callee_binding_reads_only_a_known_binding() {
        let bound = CallShape {
            callee_binding: SyntaxFact::Known(CalleeBinding::External),
            receiver_type: SyntaxFact::Unknown,
            ..call_shape()
        };
        assert_eq!(bound.callee_binding(), Some(&CalleeBinding::External));
        assert_eq!(call_shape().callee_binding(), None);
    }

    #[test]
    fn callee_names_local_binding_matches_only_bare_calls_on_a_bound_name() {
        let bound: std::collections::HashSet<String> = ["emit".to_owned()].into_iter().collect();
        let empty = std::collections::HashSet::new();
        let bare = ["emit".to_owned()];
        let other = ["send".to_owned()];
        let path = ["pkg".to_owned(), "emit".to_owned()];

        // A bare call on a bound name is the one shadowed shape.
        assert!(callee_names_local_binding(
            ReceiverExprKind::None,
            Some(&bare),
            &bound
        ));
        // A receiver call names a method on the receiver's type, and a
        // multi-segment path is anchored by its prefix — a local of the
        // same name shadows neither.
        assert!(!callee_names_local_binding(
            ReceiverExprKind::Expression,
            Some(&bare),
            &bound
        ));
        assert!(!callee_names_local_binding(
            ReceiverExprKind::SelfValue,
            Some(&bare),
            &bound
        ));
        assert!(!callee_names_local_binding(
            ReceiverExprKind::None,
            Some(&path),
            &bound
        ));
        // Nothing bound under that name, or nothing bound at all.
        assert!(!callee_names_local_binding(
            ReceiverExprKind::None,
            Some(&other),
            &bound
        ));
        assert!(!callee_names_local_binding(
            ReceiverExprKind::None,
            Some(&bare),
            &empty
        ));
        // An anonymous callee has no name to shadow.
        assert!(!callee_names_local_binding(
            ReceiverExprKind::None,
            None,
            &bound
        ));
    }

    /// Only literals and const-like paths can claim "same text, same
    /// value" — and the claim carries the verbatim text, since it is
    /// what the analyzer compares across call sites.
    #[test]
    fn constant_text_is_the_verbatim_text_of_constant_shapes_only() {
        assert_eq!(
            ArgumentShape::Literal {
                text: "1".to_owned()
            }
            .constant_text(),
            Some("1"),
        );
        assert_eq!(
            ArgumentShape::Const {
                text: "Color::Red".to_owned()
            }
            .constant_text(),
            Some("Color::Red"),
        );
        assert_eq!(
            ArgumentShape::Identifier {
                text: "x".to_owned()
            }
            .constant_text(),
            None,
        );
        assert_eq!(ArgumentShape::Spread.constant_text(), None);
        assert_eq!(ArgumentShape::Other.constant_text(), None);
        assert_eq!(
            ArgumentShape::Keyword {
                name: "mode".to_owned(),
                value: Box::new(ArgumentShape::Literal {
                    text: "1".to_owned()
                }),
            }
            .constant_text(),
            None,
        );
    }

    fn call_shape() -> CallShape {
        CallShape {
            caller_qualified_name: SyntaxFact::Known(Some("crate::m::caller".to_owned())),
            caller_module: SyntaxFact::Known("crate::m".to_owned()),
            caller_owner: SyntaxFact::Known(None),
            callee_display_name: SyntaxFact::Known(Some("emit".to_owned())),
            callee_path_segments: SyntaxFact::Known(vec!["emit".to_owned()]),
            receiver_expr_kind: SyntaxFact::Known(ReceiverExprKind::None),
            arguments: SyntaxFact::Unknown,
            callee_is_locally_bound: SyntaxFact::Unknown,
            callee_binding: SyntaxFact::Unknown,
            receiver_type: SyntaxFact::Unknown,
            lexical_resolution: LexicalResolutionStatus::NotAttempted,
            visible_imports: Vec::new(),
            line: 1,
            position: SyntaxFact::Unknown,
        }
    }

    fn signature() -> FunctionSignature {
        FunctionSignature {
            name_tokens: vec!["parse".to_owned(), "user".to_owned()],
            parameter_count: 2,
            parameter_names: vec!["id".to_owned(), "fallback".to_owned()],
            parameter_type_paths: vec!["UserId".to_owned(), "Option<User>".to_owned()],
            return_type_paths: vec!["Result<User>".to_owned()],
            generics: vec!["T: Clone".to_owned()],
            receiver: ReceiverShape::Ref,
        }
    }
}
