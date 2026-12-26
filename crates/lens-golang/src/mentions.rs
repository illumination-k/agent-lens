//! Which package-level declarations a piece of Go refers to by name.
//!
//! Calls and selectors tie functions together; so does naming a type in a
//! signature, reading a package variable or passing a function as a
//! value. This module spells every such name as a path. Whether the path
//! is a declaration of the corpus is only known once every file is seen,
//! so a builtin or an external name is emitted too and the join drops it.

use std::collections::{BTreeSet, HashSet};

use lens_domain::{Declaration, DeclarationKind, ValueTypeHint, qualify_module};
use tree_sitter::Node;

use crate::node_text::node_str;
use crate::value_types::{ImportAliases, TypeScope, type_parameter_names};

/// Every type, constant and variable declared at package scope.
pub(crate) fn declarations(
    root: Node<'_>,
    source: &[u8],
    module: &str,
    aliases: &ImportAliases<'_>,
) -> Vec<Declaration> {
    let mut out = Vec::new();
    let mut cursor = root.walk();
    for decl in root.named_children(&mut cursor) {
        let kind = match decl.kind() {
            "type_declaration" => DeclarationKind::Type,
            "const_declaration" | "var_declaration" => DeclarationKind::Value,
            _ => continue,
        };
        collect_specs(decl, kind, source, module, aliases, &mut out);
    }
    out
}

fn collect_specs(
    node: Node<'_>,
    kind: DeclarationKind,
    source: &[u8],
    module: &str,
    aliases: &ImportAliases<'_>,
    out: &mut Vec<Declaration>,
) {
    let mut cursor = node.walk();
    for spec in node.named_children(&mut cursor) {
        if spec.kind() == "var_spec_list" {
            collect_specs(spec, kind, source, module, aliases, out);
            continue;
        }
        if !matches!(
            spec.kind(),
            "type_spec" | "type_alias" | "const_spec" | "var_spec"
        ) {
            continue;
        }
        let scope = TypeScope::new(source, module, aliases, type_parameter_names(spec, source));
        let mentions = mentions_in(spec, source, module, &scope);
        let mut names = spec.walk();
        for name in spec
            .children_by_field_name("name", &mut names)
            .filter_map(|name| node_str(name, source))
            .filter(|name| *name != "_")
        {
            out.push(Declaration {
                qualified_name: qualify_module(module, name),
                kind,
                start_line: spec.start_position().row + 1,
                end_line: spec.end_position().row + 1,
                is_test: false,
                mentions: mentions.clone(),
            });
        }
    }
}

/// The paths a declaration names, its own name left out.
pub(crate) fn mentions_in(
    decl: Node<'_>,
    source: &[u8],
    module: &str,
    scope: &TypeScope<'_>,
) -> Vec<String> {
    let mut collector = Collector {
        source,
        module,
        scope,
        results: HashSet::new(),
        out: BTreeSet::new(),
    };
    if let Some(result) = decl.child_by_field_name("result") {
        collector.bind_results(result);
    }
    let mut cursor = decl.walk();
    let names: HashSet<usize> = decl
        .children_by_field_name("name", &mut cursor)
        .map(|name| name.id())
        .collect();
    let mut cursor = decl.walk();
    for child in decl.named_children(&mut cursor) {
        if !names.contains(&child.id()) {
            collector.visit(child);
        }
    }
    collector.out.into_iter().collect()
}

struct Collector<'a> {
    source: &'a [u8],
    module: &'a str,
    scope: &'a TypeScope<'a>,
    /// Named results, which the scope does not bind.
    results: HashSet<&'a str>,
    out: BTreeSet<String>,
}

impl Collector<'_> {
    fn bind_results(&mut self, result: Node<'_>) {
        let mut cursor = result.walk();
        for decl in result.named_children(&mut cursor) {
            let mut names = decl.walk();
            self.results.extend(
                decl.children_by_field_name("name", &mut names)
                    .filter_map(|name| node_str(name, self.source)),
            );
        }
    }

    fn visit(&mut self, node: Node<'_>) {
        match node.kind() {
            "type_identifier" | "qualified_type" => {
                if let Some(ValueTypeHint::Named(path)) = self.scope.type_hint(node) {
                    self.out.insert(path);
                }
            }
            "identifier" => {
                if let Some(name) = node_str(node, self.source)
                    && !self.results.contains(name)
                    && self.scope.is_free(name)
                {
                    self.out.insert(qualify_module(self.module, name));
                }
            }
            "selector_expression" => self.visit_selector(node),
            "keyed_element" => self.visit_keyed_element(node),
            _ => self.visit_children(node),
        }
    }

    fn visit_children(&mut self, node: Node<'_>) {
        let mut cursor = node.walk();
        for child in node.named_children(&mut cursor) {
            self.visit(child);
        }
    }

    fn visit_selector(&mut self, selector: Node<'_>) {
        let Some(operand) = selector.child_by_field_name("operand") else {
            return;
        };
        let Some(package) = self.scope.alias_operand(operand) else {
            return self.visit(operand);
        };
        if let Some(name) = selector
            .child_by_field_name("field")
            .and_then(|field| node_str(field, self.source))
        {
            self.out.insert(format!("{package}::{name}"));
        }
    }

    /// `T{a: 1}` spells the field `a` like a name; `map[K]V{a: 1}` reads
    /// the constant `a`. Only the second is told apart by syntax.
    fn visit_keyed_element(&mut self, element: Node<'_>) {
        let literal = element.parent().and_then(|body| body.parent());
        let is_map = literal
            .and_then(|literal| literal.child_by_field_name("type"))
            .is_some_and(|ty| matches!(ty.kind(), "map_type" | "array_type" | "slice_type"));
        let key = element.child_by_field_name("key");
        let skipped = key
            .filter(|key| !is_map && node_str(*key, self.source).is_some_and(is_identifier))
            .map(|key| key.id());
        let mut cursor = element.walk();
        for child in element.named_children(&mut cursor) {
            if Some(child.id()) != skipped {
                self.visit(child);
            }
        }
    }
}

fn is_identifier(text: &str) -> bool {
    text.chars().all(|c| c == '_' || c.is_alphanumeric())
}

#[cfg(test)]
mod tests {
    use rstest::rstest;

    use super::*;

    fn facts(body: &str) -> lens_domain::TypeStateFacts {
        let source = format!("package m\n\nimport \"x/cmp\"\n\n{body}\n");
        crate::extract_type_state_with_module(&source, "m")
            .unwrap()
            .0
    }

    #[rstest]
    #[case::signature("func f(a *T, b []cmp.U) map[string]V { return nil }", &["m::T", "m::V", "x::cmp::U"])]
    #[case::receiver("func (s *S) M() {}", &["m::S"])]
    #[case::type_parameter("func f[K any](a K) {}", &[])]
    #[case::values("func f() { g(limit, cmp.Default) }", &["m::g", "m::limit", "x::cmp::Default"])]
    #[case::locals("func f(a int) (n int) { b := a; n = b; return }", &[])]
    #[case::shadowed_import("func f(cmp *T) { cmp.Run() }", &["m::T"])]
    #[case::struct_key("func f() { _ = T{limit: max} }", &["m::T", "m::_", "m::max"])]
    #[case::map_key("func f() { _ = map[string]int{limit: 1} }", &["m::_", "m::limit"])]
    #[case::computed_key("func f() { _ = Set{key(1): 1} }", &["m::Set", "m::_", "m::key"])]
    #[case::method_value("func f(s *S) { s.a.b() }", &["m::S"])]
    fn functions_mention_free_names(#[case] source: &str, #[case] expected: &[&str]) {
        let facts = facts(source);
        assert_eq!(facts.functions[0].mentions, expected);
    }

    /// Name, kind, line range, mentions.
    type Summary<'a> = (&'a str, DeclarationKind, usize, usize, Vec<&'a str>);

    #[test]
    fn package_scope_declares_types_and_values() {
        let facts = facts(
            "type S struct {\n\tnext *T\n}\ntype I interface{ Do(T) U }\ntype A = cmp.B\n\
             type G[K any] map[K]T\nconst (\n\tx = iota\n\ty\n)\nvar p, q T = f(), x\n\
             var (\n\tr = &S{}\n\t_ = y\n)",
        );
        let summary: Vec<Summary<'_>> = facts
            .declarations
            .iter()
            .map(|d| {
                let mentions = d.mentions.iter().map(String::as_str).collect();
                (
                    d.qualified_name.as_str(),
                    d.kind,
                    d.start_line,
                    d.end_line,
                    mentions,
                )
            })
            .collect();
        let (ty, value) = (DeclarationKind::Type, DeclarationKind::Value);
        assert_eq!(
            summary,
            [
                ("m::S", ty, 5, 7, vec!["m::T"]),
                ("m::I", ty, 8, 8, vec!["m::T", "m::U"]),
                ("m::A", ty, 9, 9, vec!["x::cmp::B"]),
                ("m::G", ty, 10, 10, vec!["m::T"]),
                ("m::x", value, 12, 12, vec![]),
                ("m::y", value, 13, 13, vec![]),
                ("m::p", value, 15, 15, vec!["m::T", "m::f", "m::x"]),
                ("m::q", value, 15, 15, vec!["m::T", "m::f", "m::x"]),
                ("m::r", value, 17, 17, vec!["m::S"]),
            ]
        );
    }
}
