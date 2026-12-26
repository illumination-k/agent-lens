//! Which items a piece of Rust refers to by path.
//!
//! The counterpart of the call index for everything that is no call: a
//! type in a signature, a constant, a function passed as a value, the
//! trait an `impl` is for. Paths are spelled as the module scope reads
//! them; the pass that sees every file keeps the ones naming an item.

use std::collections::BTreeSet;

use lens_domain::{Declaration, qualify_module};
use syn::spanned::Spanned;
use syn::visit::Visit;
use syn::{Attribute, Item, Macro, Path};

use crate::attrs::has_cfg_test;
use crate::macro_args::macro_argument_exprs;
use crate::module_scope::{ModuleScope, named_item};

/// Collects the paths some syntax names.
pub(crate) struct Mentions<'a> {
    scope: &'a ModuleScope<'a>,
    self_type: Option<&'a str>,
    /// Whether a bare name is bound by the function rather than an item.
    is_local: &'a dyn Fn(&str) -> bool,
    out: BTreeSet<String>,
}

impl<'a> Mentions<'a> {
    pub(crate) fn new(
        scope: &'a ModuleScope<'a>,
        self_type: Option<&'a str>,
        is_local: &'a dyn Fn(&str) -> bool,
    ) -> Self {
        Self {
            scope,
            self_type,
            is_local,
            out: BTreeSet::new(),
        }
    }

    pub(crate) fn finish(self) -> Vec<String> {
        self.out.into_iter().collect()
    }
}

impl<'ast> Visit<'ast> for Mentions<'_> {
    fn visit_attribute(&mut self, _: &'ast Attribute) {}

    /// An item inside a body has a scope of its own.
    fn visit_item(&mut self, _: &'ast Item) {}

    fn visit_path(&mut self, path: &'ast Path) {
        let bound = path
            .get_ident()
            .is_some_and(|name| name == "self" || (self.is_local)(&name.to_string()));
        if !bound {
            self.out.extend(self.scope.qualify(path, self.self_type));
        }
        syn::visit::visit_path(self, path);
    }

    fn visit_macro(&mut self, mac: &'ast Macro) {
        for expr in macro_argument_exprs(mac) {
            self.visit_expr(&expr);
        }
    }
}

/// `item` as a declaration, unless it is a function, an `impl` or a
/// module, whose facts are kept per function and per file.
pub(crate) fn declaration(
    item: &Item,
    scope: &ModuleScope<'_>,
    in_test: bool,
) -> Option<Declaration> {
    let (name, kind, attrs) = named_item(item)?;
    let qualified_name = qualify_module(scope.module(), &name.to_string());
    let mut mentions = Mentions::new(scope, Some(&qualified_name), &|_| false);
    // `visit_item` stops at items, so enter this one by its own kind.
    syn::visit::visit_item(&mut mentions, item);
    let mentions = mentions.finish();
    Some(Declaration {
        start_line: item.span().start().line,
        end_line: item.span().end().line,
        is_test: in_test || has_cfg_test(attrs),
        kind,
        mentions,
        qualified_name,
    })
}

#[cfg(test)]
mod tests {
    use rstest::rstest;

    use lens_domain::DeclarationKind;

    const PRELUDE: &str = "use crate::other::Other; use dep::Dep; struct S; \
                           const LIMIT: u32 = 1; mod child; fn make() {}\n";

    fn facts(body: &str) -> lens_domain::TypeStateFacts {
        crate::extract_type_state_with_module(&format!("{PRELUDE}{body}"), "app::m").unwrap()
    }

    #[rstest]
    #[case::signature("fn f(a: &Other) -> Vec<Dep> { todo!() }", &["app::other::Other", "dep::Dep"])]
    #[case::value("fn f() { g(LIMIT, make); }", &["app::m::LIMIT", "app::m::make"])]
    #[case::path("fn f() { child::Kind::A; }", &["app::m::child::Kind::A"])]
    #[case::shadowed("fn f(make: u32) { make + 1; }", &[])]
    #[case::macro_argument("fn f() { println!(\"{}\", LIMIT); }", &["app::m::LIMIT"])]
    #[case::nested_item("fn f() { fn g(s: S) {} }", &[])]
    #[case::attribute("#[make] fn f() {}", &[])]
    #[case::method("impl S { fn f(&self) { self.go(); } }", &["app::m::S"])]
    #[case::trait_impl("impl child::T for S { fn f(&self) {} }", &["app::m::S", "app::m::child::T"])]
    #[case::trait_impl_of_foreign_type("impl child::T for Other { fn f() {} }", &["app::m::child::T", "app::other::Other"])]
    fn functions_mention_items(#[case] source: &str, #[case] expected: &[&str]) {
        let facts = facts(source);
        assert_eq!(facts.functions.last().unwrap().mentions, expected);
    }

    /// Name, kind, line range, whether test code, mentions.
    type Summary<'a> = (&'a str, DeclarationKind, usize, usize, bool, Vec<&'a str>);

    #[test]
    fn module_scope_declares_types_and_values() {
        let facts = facts(
            "enum E { A(S) }\nunion U { a: u32 }\ntrait T {\n fn d() -> S { make() }\n}\n\
             type A = Dep;\nstatic X: Other = make();\n#[cfg(test)] const Y: u32 = LIMIT;",
        );
        let summary: Vec<Summary<'_>> = facts
            .declarations
            .iter()
            .map(|d| {
                (
                    d.qualified_name.as_str(),
                    d.kind,
                    d.start_line,
                    d.end_line,
                    d.is_test,
                    d.mentions.iter().map(String::as_str).collect(),
                )
            })
            .collect();
        let (ty, value) = (DeclarationKind::Type, DeclarationKind::Value);
        assert_eq!(
            summary,
            [
                ("app::m::S", ty, 1, 1, false, vec![]),
                ("app::m::LIMIT", value, 1, 1, false, vec![]),
                ("app::m::E", ty, 2, 2, false, vec!["app::m::S"]),
                ("app::m::U", ty, 3, 3, false, vec![]),
                (
                    "app::m::T",
                    ty,
                    4,
                    6,
                    false,
                    vec!["app::m::S", "app::m::make"]
                ),
                ("app::m::A", ty, 7, 7, false, vec!["dep::Dep"]),
                (
                    "app::m::X",
                    value,
                    8,
                    8,
                    false,
                    vec!["app::m::make", "app::other::Other"]
                ),
                ("app::m::Y", value, 9, 9, true, vec!["app::m::LIMIT"]),
            ]
        );
    }
}
