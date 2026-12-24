//! Which functions touch which struct fields, for `cohesion --by-type`.
//!
//! Rust names most receivers outright: `self`, a typed parameter, an
//! annotated or literal-initialised `let`. Each field expression is read
//! against those bindings into a [`ValueTypeHint`] for the value it is
//! made on; the pass that sees every file resolves the hint. A value
//! whose type only inference knows is counted, not guessed.

use std::collections::{HashMap, HashSet};

use lens_domain::{
    AccessKind, FieldAccess, FieldRole, FieldTarget, StateField, StateFunction, StateType,
    TypeStateFacts, ValueTypeHint, qualify_module,
};
use syn::spanned::Spanned;
use syn::visit::Visit;
use syn::{
    BinOp, Block, Expr, ExprField, ExprMethodCall, ExprPath, ExprReference, ExprStruct, Fields,
    FnArg, ImplItem, Item, ItemStruct, Local, Macro, Member, Pat, PatStruct, PatTupleStruct, Path,
    ReturnType, Signature, Type, UnOp,
};

use crate::attrs::{has_cfg_test, is_test_function};
use crate::call_index::{absolutize_use_segments, use_leaves};
use crate::cohesion::{collect_pat_names, has_self_receiver};
use crate::common::split_guard;
use crate::macro_args::macro_argument_exprs;
use crate::parser::RustParseError;

/// Standard-library methods that change the collection or cell they are
/// called on. Without types a `&mut self` method is indistinguishable
/// from a `&self` one, so any other call on a field reads it.
const MUTATING_METHODS: &[&str] = &[
    "append",
    "as_mut",
    "clear",
    "dedup",
    "drain",
    "entry",
    "extend",
    "get_mut",
    "get_or_insert_with",
    "insert",
    "iter_mut",
    "pop",
    "pop_back",
    "pop_front",
    "push",
    "push_back",
    "push_front",
    "push_str",
    "remove",
    "replace",
    "retain",
    "sort",
    "sort_by",
    "sort_by_key",
    "sort_unstable",
    "swap",
    "take",
    "truncate",
];

/// The field-access facts of one Rust file whose root is `module`.
pub fn extract_type_state_with_module(
    source: &str,
    module: &str,
) -> Result<TypeStateFacts, RustParseError> {
    let file = syn::parse_file(source)?;
    let mut facts = TypeStateFacts::default();
    collect_scope(&file.items, module, false, &mut facts);
    Ok(facts)
}

/// The names one module scope can spell a type by.
struct ModuleScope<'a> {
    module: &'a str,
    declared: HashSet<String>,
    imported: HashMap<String, String>,
    has_glob: bool,
}

impl<'a> ModuleScope<'a> {
    fn new(items: &[Item], module: &'a str) -> Self {
        let child_modules: HashSet<String> = items
            .iter()
            .filter_map(|item| match item {
                Item::Mod(item_mod) => Some(item_mod.ident.to_string()),
                _ => None,
            })
            .collect();
        let mut scope = Self {
            module,
            declared: HashSet::new(),
            imported: HashMap::new(),
            has_glob: false,
        };
        for item in items {
            let declared = match item {
                Item::Struct(item) => &item.ident,
                Item::Mod(item) => &item.ident,
                Item::Enum(item) => &item.ident,
                Item::Fn(item) => &item.sig.ident,
                Item::Use(item) => {
                    scope.import(use_leaves(&child_modules, &item.tree));
                    continue;
                }
                _ => continue,
            };
            scope.declared.insert(declared.to_string());
        }
        scope
    }

    fn import(&mut self, leaves: Vec<(String, Vec<String>)>) {
        for (name, segments) in leaves {
            if name == "*" {
                self.has_glob = true;
                continue;
            }
            let target = absolutize_use_segments(self.module, &segments)
                .unwrap_or_else(|| segments.join("::"));
            self.imported.insert(name, target);
        }
    }

    /// The absolute spelling of `path`, or `None` for a name this scope
    /// neither declares nor imports: a prelude type or a type parameter.
    /// A glob import could bring any name in, so then the bare name is
    /// placed in this module for the cross-file pass to look further.
    fn qualify(&self, path: &Path, self_type: Option<&str>) -> Option<String> {
        let mut segments: Vec<String> = path.segments.iter().map(|s| s.ident.to_string()).collect();
        let first = segments.first()?.clone();
        if first == "Self" {
            segments[0] = self_type?.to_owned();
            return Some(segments.join("::"));
        }
        if let Some(absolute) = matches!(first.as_str(), "crate" | "self" | "super")
            .then(|| absolutize_use_segments(self.module, &segments))
            .flatten()
        {
            return Some(absolute);
        }
        if let Some(target) = self.imported.get(&first) {
            segments[0].clone_from(target);
            return Some(segments.join("::"));
        }
        if segments.len() > 1 && !self.declared.contains(&first) {
            return Some(segments.join("::"));
        }
        (self.declared.contains(&first) || self.has_glob)
            .then(|| qualify_module(self.module, &segments.join("::")))
    }

    /// The type a field expression on a value of `ty` reads from:
    /// references and the owning pointers dereference on their own.
    fn value_type(&self, ty: &Type, self_type: Option<&str>) -> Option<ValueTypeHint> {
        match peel_pointers(ty) {
            Type::Path(path) if path.qself.is_none() => self
                .qualify(&path.path, self_type)
                .map(ValueTypeHint::Named),
            _ => None,
        }
    }
}

/// `ty` through references, parentheses, `Box`, `Rc` and `Arc`.
fn peel_pointers(ty: &Type) -> &Type {
    match ty {
        Type::Reference(reference) => peel_pointers(&reference.elem),
        Type::Paren(paren) => peel_pointers(&paren.elem),
        Type::Path(path) => match path.path.segments.last() {
            Some(last) if matches!(last.ident.to_string().as_str(), "Box" | "Rc" | "Arc") => {
                first_type_argument(last).map_or(ty, peel_pointers)
            }
            _ => ty,
        },
        _ => ty,
    }
}

fn first_type_argument(segment: &syn::PathSegment) -> Option<&Type> {
    let syn::PathArguments::AngleBracketed(arguments) = &segment.arguments else {
        return None;
    };
    arguments.args.iter().find_map(|argument| match argument {
        syn::GenericArgument::Type(ty) => Some(ty),
        _ => None,
    })
}

fn collect_scope(items: &[Item], module: &str, in_test: bool, facts: &mut TypeStateFacts) {
    let scope = ModuleScope::new(items, module);
    for item in items {
        match item {
            Item::Struct(item) => facts.types.push(state_type(item, &scope, in_test)),
            // No fields to report, but declaring the name keeps it from
            // being taken for a struct of that name elsewhere.
            Item::Enum(item) => facts.types.push(StateType {
                qualified_name: qualify_module(module, &item.ident.to_string()),
                start_line: item.span().start().line,
                end_line: item.span().end().line,
                is_test: in_test || has_cfg_test(&item.attrs),
                fields: Vec::new(),
            }),
            Item::Fn(item) => facts.functions.push(state_function(
                &item.sig,
                &item.block,
                None,
                in_test || is_test_function(&item.attrs),
                &scope,
            )),
            Item::Impl(item) => collect_impl(item, &scope, in_test, facts),
            Item::Mod(item) => {
                if let Some((_, items)) = &item.content {
                    let nested = qualify_module(module, &item.ident.to_string());
                    let in_test = in_test || has_cfg_test(&item.attrs);
                    collect_scope(items, &nested, in_test, facts);
                }
            }
            _ => {}
        }
    }
}

fn collect_impl(
    item: &syn::ItemImpl,
    scope: &ModuleScope<'_>,
    in_test: bool,
    facts: &mut TypeStateFacts,
) {
    let in_test = in_test || has_cfg_test(&item.attrs);
    let Some(ValueTypeHint::Named(owner)) = scope.value_type(&item.self_ty, None) else {
        return;
    };
    for member in &item.items {
        if let ImplItem::Fn(method) = member {
            facts.functions.push(state_function(
                &method.sig,
                &method.block,
                Some((&owner, has_self_receiver(method))),
                in_test || is_test_function(&method.attrs),
                scope,
            ));
        }
    }
}

fn state_type(item: &ItemStruct, scope: &ModuleScope<'_>, in_test: bool) -> StateType {
    let qualified_name = qualify_module(scope.module, &item.ident.to_string());
    let fields = match &item.fields {
        Fields::Named(fields) => fields.named.iter().collect(),
        Fields::Unnamed(fields) => fields.unnamed.iter().collect(),
        Fields::Unit => Vec::new(),
    };
    let fields = fields
        .into_iter()
        .enumerate()
        .map(|(index, field): (usize, &syn::Field)| {
            let mut held = HeldTypes {
                scope,
                self_type: &qualified_name,
                out: Vec::new(),
            };
            held.visit_type(&field.ty);
            StateField {
                name: field
                    .ident
                    .as_ref()
                    .map_or_else(|| index.to_string(), ToString::to_string),
                role: field_role(&field.ty),
                value_type: scope.value_type(&field.ty, Some(&qualified_name)),
                holds: held.out,
            }
        })
        .collect();
    StateType {
        start_line: item.span().start().line,
        end_line: item.span().end().line,
        is_test: in_test || has_cfg_test(&item.attrs),
        fields,
        qualified_name,
    }
}

fn field_role(ty: &Type) -> FieldRole {
    let Type::Path(path) = peel_pointers(ty) else {
        return FieldRole::State;
    };
    let Some(last) = path.path.segments.last() else {
        return FieldRole::State;
    };
    if !matches!(last.ident.to_string().as_str(), "Mutex" | "RwLock") {
        return FieldRole::State;
    }
    match first_type_argument(last) {
        Some(Type::Tuple(tuple)) if tuple.elems.is_empty() => FieldRole::Lock,
        _ => FieldRole::LockedState,
    }
}

/// Every named type an annotation mentions as a value: a function type or
/// trait bound mentions types without holding one.
struct HeldTypes<'a> {
    scope: &'a ModuleScope<'a>,
    self_type: &'a str,
    out: Vec<ValueTypeHint>,
}

impl<'ast> Visit<'ast> for HeldTypes<'_> {
    fn visit_type(&mut self, ty: &'ast Type) {
        if matches!(ty, Type::TraitObject(_) | Type::ImplTrait(_)) {
            return;
        }
        if let Type::Path(path) = ty
            && let Some(name) = self.scope.qualify(&path.path, Some(self.self_type))
        {
            let hint = ValueTypeHint::Named(name);
            if !self.out.contains(&hint) {
                self.out.push(hint);
            }
        }
        if !matches!(ty, Type::FnPtr(_)) {
            syn::visit::visit_type(self, ty);
        }
    }
}

/// Facts of one function. `owner` is the enclosing `impl`'s type and
/// whether the function takes a `self` receiver.
fn state_function(
    sig: &Signature,
    block: &Block,
    owner: Option<(&str, bool)>,
    is_test: bool,
    scope: &ModuleScope<'_>,
) -> StateFunction {
    let self_type = owner.map(|(name, _)| name);
    let receiver = owner
        .filter(|(_, has_receiver)| *has_receiver)
        .map(|(name, _)| ValueTypeHint::Named(name.to_owned()));
    let result = match &sig.output {
        ReturnType::Type(_, ty) => scope.value_type(ty, self_type),
        ReturnType::Default => None,
    };
    let consumes_self = matches!(
        sig.inputs.first(),
        Some(FnArg::Receiver(receiver)) if matches!(receiver.kind, syn::ReceiverKind::Value)
    );
    let mut visitor = AccessVisitor {
        scope,
        self_type,
        locals: HashMap::new(),
        constructed: HashSet::new(),
        // `fn with_limit(mut self, n: u32) -> Self`: a builder step.
        builds_self: consumes_self && receiver.is_some() && result == receiver,
        accesses: Vec::new(),
        receiver_calls: Vec::new(),
        untyped_selectors: Vec::new(),
    };
    if let Some(receiver) = &receiver {
        visitor.bind("self".to_owned(), Some(receiver.clone()));
    }
    for input in &sig.inputs {
        if let FnArg::Typed(input) = input {
            visitor.bind_pat(&input.pat, scope.value_type(&input.ty, self_type));
        }
    }
    Binder(&mut visitor).visit_block(block);
    visitor.visit_block(block);
    let name = sig.ident.to_string();
    StateFunction {
        qualified_name: match self_type {
            Some(owner) => qualify_module(owner, &name),
            None => qualify_module(scope.module, &name),
        },
        receiver,
        result,
        start_line: sig.span().start().line,
        end_line: block.span().end().line,
        is_test,
        accesses: visitor.accesses,
        receiver_calls: visitor.receiver_calls,
        untyped_selectors: visitor.untyped_selectors,
    }
}

struct AccessVisitor<'a> {
    scope: &'a ModuleScope<'a>,
    self_type: Option<&'a str>,
    /// Name → its type, `None` when some binding of it has none or two
    /// disagree. The body is read as one scope, which costs a shadowed
    /// name its hint and never gives it a wrong one.
    locals: HashMap<String, Option<ValueTypeHint>>,
    /// Types the body writes a struct literal of.
    constructed: HashSet<ValueTypeHint>,
    builds_self: bool,
    accesses: Vec<FieldAccess>,
    receiver_calls: Vec<String>,
    untyped_selectors: Vec<String>,
}

impl AccessVisitor<'_> {
    fn bind(&mut self, name: String, hint: Option<ValueTypeHint>) {
        self.locals
            .entry(name)
            .and_modify(|existing| {
                if *existing != hint {
                    *existing = None;
                }
            })
            .or_insert(hint);
    }

    /// Bind a plain name to `hint`; a destructuring pattern's names get
    /// none.
    fn bind_pat(&mut self, pat: &Pat, hint: Option<ValueTypeHint>) {
        let mut names = HashSet::new();
        collect_pat_names(pat, &mut names);
        let hint = hint.filter(|_| matches!(pat, Pat::Ident(ident) if ident.subpat.is_none()));
        for name in names {
            self.bind(name, hint.clone());
        }
    }

    fn named(&self, path: &Path) -> Option<ValueTypeHint> {
        self.scope
            .qualify(path, self.self_type)
            .map(ValueTypeHint::Named)
    }

    fn type_of(&self, expr: &Expr) -> Option<ValueTypeHint> {
        match expr {
            Expr::Path(ExprPath {
                qself: None, path, ..
            }) => self.locals.get(&path.get_ident()?.to_string())?.clone(),
            Expr::Field(field) => Some(ValueTypeHint::Field {
                owner: Box::new(self.type_of(&field.base)?),
                field: member_name(&field.member),
            }),
            Expr::Reference(reference) => self.type_of(&reference.expr),
            Expr::Paren(paren) => self.type_of(&paren.expr),
            Expr::Unary(unary) if matches!(unary.op, UnOp::Deref(_)) => self.type_of(&unary.expr),
            Expr::Struct(literal) => self.named(&literal.path),
            Expr::Call(call) => {
                let Expr::Path(ExprPath {
                    qself: None, path, ..
                }) = &*call.func
                else {
                    return None;
                };
                Some(ValueTypeHint::CallResult {
                    callee: self.scope.qualify(path, self.self_type)?,
                    index: 0,
                })
            }
            Expr::MethodCall(call) => Some(ValueTypeHint::MethodResult {
                receiver: Box::new(self.type_of(&call.receiver)?),
                method: call.method.to_string(),
                index: 0,
            }),
            _ => None,
        }
    }

    /// Visit an expression whose place is written, marking every field on
    /// the way to it.
    fn visit_target(&mut self, expr: &Expr) {
        match expr {
            Expr::Field(field) => {
                self.record(field, true);
                self.visit_target(&field.base);
            }
            Expr::Index(index) => {
                self.visit_target(&index.expr);
                self.visit_expr(&index.index);
            }
            Expr::Paren(paren) => self.visit_target(&paren.expr),
            Expr::Unary(unary) if matches!(unary.op, UnOp::Deref(_)) => {
                self.visit_target(&unary.expr);
            }
            Expr::Tuple(tuple) => {
                for element in &tuple.elems {
                    self.visit_target(element);
                }
            }
            other => self.visit_expr(other),
        }
    }

    fn record(&mut self, field: &ExprField, writes: bool) {
        let name = member_name(&field.member);
        let Some(owner) = self.type_of(&field.base) else {
            self.untyped_selectors.push(name);
            return;
        };
        let on_self = is_self(&field.base);
        let builds = if on_self {
            self.builds_self && writes
        } else {
            matches!(&*field.base, Expr::Path(_)) && self.constructed.contains(&owner)
        };
        let kind = match (builds, writes) {
            (true, _) => AccessKind::Construct,
            (false, true) => AccessKind::Write,
            (false, false) => AccessKind::Read,
        };
        self.push(owner, FieldTarget::Named(name), kind);
    }

    fn push(&mut self, owner: ValueTypeHint, field: FieldTarget, kind: AccessKind) {
        self.accesses.push(FieldAccess { owner, field, kind });
    }

    /// The members a struct literal or pattern of type `path` names.
    fn push_members<'m>(
        &mut self,
        path: &Path,
        members: impl Iterator<Item = &'m Member>,
        kind: AccessKind,
    ) {
        let Some(owner) = self.named(path) else {
            return;
        };
        for member in members {
            let field = FieldTarget::Named(member_name(member));
            self.push(owner.clone(), field, kind);
        }
    }

    fn read_macro(&mut self, mac: &Macro) {
        for expr in macro_argument_exprs(mac) {
            self.visit_expr(&expr);
        }
    }
}

fn member_name(member: &Member) -> String {
    match member {
        Member::Named(ident) => ident.to_string(),
        Member::Unnamed(index) => index.index.to_string(),
    }
}

fn is_self(expr: &Expr) -> bool {
    matches!(expr, Expr::Path(path) if path.path.is_ident("self"))
}

/// Binds a body's names and notes the types it builds, before any access
/// is read.
struct Binder<'v, 'a>(&'v mut AccessVisitor<'a>);

impl<'ast> Visit<'ast> for Binder<'_, '_> {
    /// Nested items have scopes of their own.
    fn visit_item(&mut self, _: &'ast Item) {}

    fn visit_local(&mut self, local: &'ast Local) {
        let hint = match &local.pat {
            Pat::Type(typed) => self.0.scope.value_type(&typed.ty, self.0.self_type),
            _ => local
                .init
                .as_ref()
                .and_then(|init| self.0.type_of(&init.expr)),
        };
        let pat = match &local.pat {
            Pat::Type(typed) => &typed.pat,
            other => other,
        };
        self.0.bind_pat(pat, hint);
        // The pattern is bound; walk only what else can bind names.
        if let Some(init) = &local.init {
            self.visit_expr(&init.expr);
            if let Some((_, diverge)) = &init.diverge {
                self.visit_expr(diverge);
            }
        }
    }

    fn visit_pat(&mut self, pat: &'ast Pat) {
        let (pat, guard) = split_guard(pat);
        if let Some(guard) = guard {
            self.visit_expr(guard);
        }
        match pat {
            Pat::Type(typed) => {
                let hint = self.0.scope.value_type(&typed.ty, self.0.self_type);
                self.0.bind_pat(&typed.pat, hint);
            }
            _ => self.0.bind_pat(pat, None),
        }
    }

    fn visit_expr_struct(&mut self, literal: &'ast ExprStruct) {
        let built = self.0.named(&literal.path);
        self.0.constructed.extend(built);
        syn::visit::visit_expr_struct(self, literal);
    }
}

impl<'ast> Visit<'ast> for AccessVisitor<'_> {
    fn visit_item(&mut self, _: &'ast Item) {}

    fn visit_expr_field(&mut self, field: &'ast ExprField) {
        self.record(field, false);
        syn::visit::visit_expr_field(self, field);
    }

    fn visit_expr_assign(&mut self, assign: &'ast syn::ExprAssign) {
        self.visit_target(&assign.left);
        self.visit_expr(&assign.right);
    }

    fn visit_expr_binary(&mut self, binary: &'ast syn::ExprBinary) {
        if is_assignment(&binary.op) {
            self.visit_target(&binary.left);
        } else {
            self.visit_expr(&binary.left);
        }
        self.visit_expr(&binary.right);
    }

    fn visit_expr_reference(&mut self, reference: &'ast ExprReference) {
        if reference.mutability.is_some() {
            self.visit_target(&reference.expr);
        } else {
            self.visit_expr(&reference.expr);
        }
    }

    fn visit_expr_method_call(&mut self, call: &'ast ExprMethodCall) {
        let method = call.method.to_string();
        if MUTATING_METHODS.contains(&method.as_str()) {
            self.visit_target(&call.receiver);
        } else {
            self.visit_expr(&call.receiver);
        }
        if is_self(&call.receiver) {
            self.receiver_calls.push(method);
        }
        for argument in &call.args {
            self.visit_expr(argument);
        }
    }

    fn visit_expr_call(&mut self, call: &'ast syn::ExprCall) {
        if let Expr::Path(ExprPath {
            qself: None, path, ..
        }) = &*call.func
        {
            if path.segments.len() == 2 && path.segments[0].ident == "Self" {
                self.receiver_calls.push(path.segments[1].ident.to_string());
            }
            // `Point(1, 2)` builds a tuple struct. A function's path is
            // no type, so the join drops it.
            if let Some(owner) = self.named(path) {
                self.push(owner, FieldTarget::All, AccessKind::Construct);
            }
        }
        syn::visit::visit_expr_call(self, call);
    }

    fn visit_expr_struct(&mut self, literal: &'ast ExprStruct) {
        let members = literal.fields.iter().map(|field| &field.member);
        self.push_members(&literal.path, members, AccessKind::Construct);
        syn::visit::visit_expr_struct(self, literal);
    }

    /// `let Self { a, b, .. } = self` reads the fields it names.
    fn visit_pat_struct(&mut self, pat: &'ast PatStruct) {
        let members = pat.fields.iter().map(|field| &field.member);
        self.push_members(&pat.path, members, AccessKind::Read);
        syn::visit::visit_pat_struct(self, pat);
    }

    fn visit_pat_tuple_struct(&mut self, pat: &'ast PatTupleStruct) {
        if let Some(owner) = self.named(&pat.path) {
            self.push(owner, FieldTarget::All, AccessKind::Read);
        }
        syn::visit::visit_pat_tuple_struct(self, pat);
    }

    fn visit_expr_macro(&mut self, mac: &'ast syn::ExprMacro) {
        self.read_macro(&mac.mac);
    }

    fn visit_stmt_macro(&mut self, mac: &'ast syn::StmtMacro) {
        self.read_macro(&mac.mac);
    }
}

fn is_assignment(op: &BinOp) -> bool {
    matches!(
        op,
        BinOp::AddAssign(_)
            | BinOp::SubAssign(_)
            | BinOp::MulAssign(_)
            | BinOp::DivAssign(_)
            | BinOp::RemAssign(_)
            | BinOp::BitXorAssign(_)
            | BinOp::BitAndAssign(_)
            | BinOp::BitOrAssign(_)
            | BinOp::ShlAssign(_)
            | BinOp::ShrAssign(_)
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use rstest::rstest;

    const PRELUDE: &str = "use std::fmt; use crate::other::Other; use dep::Dep; \
                           struct S; struct T; struct P(u32); mod child; fn make() -> T { T }\n";

    fn facts(body: &str) -> TypeStateFacts {
        extract_type_state_with_module(&format!("{PRELUDE}{body}"), "app::m").unwrap()
    }

    fn spell(hint: &ValueTypeHint) -> String {
        match hint {
            ValueTypeHint::Named(path) => path.clone(),
            ValueTypeHint::Field { owner, field } => format!("{}.{field}", spell(owner)),
            ValueTypeHint::CallResult { callee, .. } => format!("{callee}()"),
            ValueTypeHint::MethodResult {
                receiver, method, ..
            } => format!("{}.{method}()", spell(receiver)),
            ValueTypeHint::PackageVar(path) => format!("var {path}"),
        }
    }

    fn accesses(function: &StateFunction) -> Vec<String> {
        function
            .accesses
            .iter()
            .map(|access| {
                let field = match &access.field {
                    FieldTarget::Named(name) => name,
                    FieldTarget::All => "*",
                };
                format!("{}.{field}:{:?}", spell(&access.owner), access.kind)
            })
            .collect()
    }

    fn last_function(source: &str) -> StateFunction {
        facts(source).functions.pop().unwrap()
    }

    #[rstest]
    #[case::read("self.a", &["app::m::S.a:Read"])]
    #[case::assign("self.a = self.b;", &["app::m::S.a:Write", "app::m::S.b:Read"])]
    #[case::compound("self.a += 1;", &["app::m::S.a:Write"])]
    #[case::comparison("self.a < 1;", &["app::m::S.a:Read"])]
    #[case::index_target("self.m[self.k] = 1;", &["app::m::S.m:Write", "app::m::S.k:Read"])]
    #[case::deref_target("*self.p = 1;", &["app::m::S.p:Write"])]
    #[case::paren_target("(self.p) = 1;", &["app::m::S.p:Write"])]
    #[case::tuple_target("(self.a, self.b) = x;", &["app::m::S.a:Write", "app::m::S.b:Write"])]
    #[case::not_deref("!self.p;", &["app::m::S.p:Read"])]
    #[case::nested_target(
        "self.cfg.n = 1;",
        &["app::m::S.cfg.n:Write", "app::m::S.cfg:Write"]
    )]
    #[case::mutable_borrow("f(&mut self.a);", &["app::m::S.a:Write"])]
    #[case::shared_borrow("f(&self.a);", &["app::m::S.a:Read"])]
    #[case::mutating_method("self.v.push(self.a);", &["app::m::S.v:Write", "app::m::S.a:Read"])]
    #[case::other_method("self.v.len();", &["app::m::S.v:Read"])]
    #[case::macro_argument("println!(\"{}\", self.a);", &["app::m::S.a:Read"])]
    #[case::literal("Self { a: self.b }", &["app::m::S.a:Construct", "app::m::S.b:Read"])]
    #[case::built_local(
        "let mut t = T { a: 1 }; t.b = 2;",
        &["app::m::T.a:Construct", "app::m::T.b:Construct"]
    )]
    #[case::parameter("t.a = 1;", &["app::m::T.a:Write"])]
    #[case::annotated_local("let x: &Other = y; x.a", &["app::other::Other.a:Read"])]
    #[case::destructured("let Self { a, .. } = self;", &["app::m::S.a:Read"])]
    #[case::tuple_struct("let P(x) = p;", &["app::m::P.*:Read"])]
    #[case::call_result("let x = make(); x.a", &["app::m::make.*:Construct", "app::m::make().a:Read"])]
    #[case::method_result("self.get().a", &["app::m::S.get().a:Read"])]
    #[case::child_module("let c: child::C = y; c.a", &["app::m::child::C.a:Read"])]
    #[case::boxed("b.a", &["dep::Dep.a:Read"])]
    #[case::undeclared_crate("let d: krate::D = y; d.a", &["krate::D.a:Read"])]
    #[case::paren_type("let x: (Other) = y; x.a", &["app::other::Other.a:Read"])]
    #[case::borrowed_base("(&t).a", &["app::m::T.a:Read"])]
    #[case::dereferenced_base("(*t).a", &["app::m::T.a:Read"])]
    #[case::borrowed_negation("f(&mut !self.p);", &["app::m::S.p:Read"])]
    #[case::typed_closure("f(|x: &T| x.a);", &["app::m::T.a:Read"])]
    #[case::macro_value("let x = format!(\"{}\", self.a);", &["app::m::S.a:Read"])]
    fn method_accesses(#[case] body: &str, #[case] expected: &[&str]) {
        let function = last_function(&format!(
            "impl S {{ fn go(&mut self, t: &mut T, b: std::sync::Arc<Box<Dep>>) {{ {body} }} }}"
        ));
        assert_eq!(accesses(&function), expected);
    }

    #[rstest]
    #[case::builder("fn with(mut self) -> Self { self.a = 1; self }", "Construct")]
    #[case::builder_by_name("fn with(mut self) -> S { self.a = 1; self }", "Construct")]
    #[case::builder_read("fn with(self) -> Self { f(self.a); self }", "Read")]
    #[case::mutator("fn set(&mut self) -> &mut Self { self.a = 1; self }", "Write")]
    #[case::consumer("fn take(mut self) -> u32 { self.a = 1; 2 }", "Write")]
    fn a_by_value_step_returning_self_constructs(#[case] method: &str, #[case] kind: &str) {
        let function = last_function(&format!("impl S {{ {method} }}"));
        assert_eq!(accesses(&function), [format!("app::m::S.a:{kind}")]);
    }

    /// A name bound to two types, a pattern binding and a closure
    /// parameter without a type all lose the hint and are counted.
    #[rstest]
    #[case::two_types("let x = make(); let x = Other { q: 1 }; x.a;")]
    #[case::pattern("if let Some(x) = y { x.a; }")]
    #[case::closure("f(|x| x.a);")]
    #[case::loop_variable("for x in xs { x.a; }")]
    #[case::associated_type("let x: <S as Iterator>::Item = y; x.a;")]
    #[case::negated("let x: S = y; (!x).a;")]
    #[case::guarded_arm("let x = make(); match y { Some(x) if x.b => (), _ => { } } x.a;")]
    fn untyped_values_are_counted(#[case] body: &str) {
        let function = last_function(&format!("fn go() {{ {body} }}"));
        assert_eq!(function.untyped_selectors.last().unwrap(), "a");
        assert!(!accesses(&function).iter().any(|a| a.contains(".a:")));
    }

    #[test]
    fn an_enum_is_declared_without_fields() {
        let facts = facts("enum Kind { A { x: u32 } }");
        let kind = facts.types.last().unwrap();
        assert_eq!(kind.qualified_name, "app::m::Kind");
        assert!(kind.fields.is_empty() && !kind.is_test);
    }

    /// Either the item's own attribute or the module around it is enough.
    #[rstest]
    #[case::own_attribute("#[cfg(test)] enum E {} #[cfg(test)] impl S { fn m(&self) {} }")]
    #[case::module("#[cfg(test)] mod tests { enum E {} impl super::S { fn m(&self) {} } }")]
    fn test_scope_reaches_enums_and_methods(#[case] source: &str) {
        let facts = facts(source);
        assert!(facts.types.last().unwrap().is_test);
        assert!(facts.functions.last().unwrap().is_test);
    }

    #[test]
    fn only_self_paths_are_receiver_calls() {
        let function = last_function("impl S { fn m(&self) { child::free(); Self::own(); } }");
        assert_eq!(function.receiver_calls, ["own"]);
    }

    #[test]
    fn methods_carry_receiver_and_calls() {
        let facts = facts(
            "impl fmt::Display for S { fn fmt(&self) { self.load(); Self::free(); } }\n\
             impl S { fn new() -> Self { S } }\n\
             impl Vec<S> { fn skipped(&self) {} }\n\
             #[cfg(test)] mod tests { use super::*; struct Fake { a: u32 } \
             fn helper(s: S) { s.a; } }",
        );
        let method = &facts.functions[1];
        assert_eq!(method.qualified_name, "app::m::S::fmt");
        assert_eq!(
            method.receiver,
            Some(ValueTypeHint::Named("app::m::S".to_owned()))
        );
        assert_eq!(method.receiver_calls, ["load", "free"]);
        let new = &facts.functions[2];
        assert_eq!((new.receiver.is_none(), new.is_test), (true, false));
        assert_eq!(
            new.result,
            Some(ValueTypeHint::Named("app::m::S".to_owned()))
        );
        let helper = &facts.functions[3];
        assert!(helper.is_test);
        // The glob import places the name for the join to look further.
        assert_eq!(accesses(helper), ["app::m::tests::S.a:Read"]);
        let fake = facts.types.last().unwrap();
        assert_eq!(fake.qualified_name, "app::m::tests::Fake");
        assert!(fake.is_test);
    }

    #[test]
    fn struct_fields_carry_locks_and_held_types() {
        let facts = facts(
            "struct W {\n a: u32,\n gate: Mutex<()>,\n data: Arc<RwLock<Vec<S>>>,\n \
             peers: HashMap<String, Box<T>>,\n back: Option<Rc<Self>>,\n \
             cb: fn(S) -> T,\n dynamic: Box<dyn Fn(S)>,\n pair: Mutex<(u32,)>,\n}\nstruct Pair(S, Dep);",
        );
        let summary = |name: &str| -> Vec<(String, FieldRole, Vec<String>)> {
            let ty = facts
                .types
                .iter()
                .find(|ty| ty.qualified_name == format!("app::m::{name}"))
                .unwrap();
            ty.fields
                .iter()
                .map(|f| (f.name.clone(), f.role, f.holds.iter().map(spell).collect()))
                .collect()
        };
        let own = |names: &[&str]| names.iter().map(|n| (*n).to_owned()).collect::<Vec<_>>();
        assert_eq!(
            summary("W"),
            [
                ("a".to_owned(), FieldRole::State, own(&[])),
                ("gate".to_owned(), FieldRole::Lock, own(&[])),
                (
                    "data".to_owned(),
                    FieldRole::LockedState,
                    own(&["app::m::S"])
                ),
                ("peers".to_owned(), FieldRole::State, own(&["app::m::T"])),
                ("back".to_owned(), FieldRole::State, own(&["app::m::W"])),
                ("cb".to_owned(), FieldRole::State, own(&[])),
                ("dynamic".to_owned(), FieldRole::State, own(&[])),
                ("pair".to_owned(), FieldRole::LockedState, own(&[])),
            ]
        );
        assert_eq!(
            summary("Pair"),
            [
                ("0".to_owned(), FieldRole::State, own(&["app::m::S"])),
                ("1".to_owned(), FieldRole::State, own(&["dep::Dep"])),
            ]
        );
    }
}
