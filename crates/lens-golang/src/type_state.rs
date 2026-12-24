//! Which functions touch which struct fields, for `cohesion --by-type`.
//!
//! Every selector `x.f` is an access to field `f` of `x`'s type, read off
//! the declarations the way receiver calls are ([`TypeScope`]). Whether
//! `f` is a field or a method is only known once every file is seen, so
//! all of them are emitted and the join drops the methods.

use std::collections::HashSet;

use lens_domain::{
    AccessKind, FieldAccess, FieldRole, FieldTarget, StateField, StateFunction, StateType,
    TypeStateFacts, ValueTypeHint, qualify, qualify_module,
};
use tree_sitter::Node;

use crate::call_index::{collect_imports, expression_list_children};
use crate::cohesion::receiver_name;
use crate::mentions::{declarations, mentions_in};
use crate::node_text::node_str;
use crate::parser::{GoParseError, parse_tree};
use crate::value_types::{
    GoTypeFacts, ImportAliases, TypeScope, import_aliases, type_facts_in_tree, type_parameter_names,
};
use crate::walk::{FnSite, walk_top_level_fns};

/// The field-access facts of one Go file with the package-level type
/// facts they are resolved against, from one parse.
pub fn extract_type_state_with_module(
    source: &str,
    module: &str,
) -> Result<(TypeStateFacts, GoTypeFacts), GoParseError> {
    let tree = parse_tree(source)?;
    let root = tree.root_node();
    let bytes = source.as_bytes();
    let imports = collect_imports(root, bytes);
    let aliases = import_aliases(&imports);
    let mut facts = TypeStateFacts {
        declarations: declarations(root, bytes, module, &aliases),
        ..TypeStateFacts::default()
    };
    let mut cursor = root.walk();
    for decl in root.named_children(&mut cursor) {
        if decl.kind() == "type_declaration" {
            collect_struct_types(decl, bytes, module, &aliases, &mut facts.types);
        }
    }
    walk_top_level_fns(root, bytes, &mut |site| {
        facts
            .functions
            .push(state_function(&site, bytes, module, &aliases));
    });
    Ok((facts, type_facts_in_tree(root, bytes, module, &aliases)))
}

fn collect_struct_types(
    decl: Node<'_>,
    source: &[u8],
    module: &str,
    aliases: &ImportAliases<'_>,
    out: &mut Vec<StateType>,
) {
    let mut cursor = decl.walk();
    for spec in decl.named_children(&mut cursor) {
        let Some(name) = spec
            .child_by_field_name("name")
            .and_then(|n| node_str(n, source))
        else {
            continue;
        };
        let Some(body) = spec
            .child_by_field_name("type")
            .filter(|ty| spec.kind() == "type_spec" && ty.kind() == "struct_type")
        else {
            continue;
        };
        let scope = TypeScope::new(source, module, aliases, type_parameter_names(spec, source));
        out.push(StateType {
            qualified_name: qualify_module(module, name),
            start_line: spec.start_position().row + 1,
            end_line: spec.end_position().row + 1,
            is_test: false,
            fields: struct_fields(body, source, &scope),
        });
    }
}

fn struct_fields(body: Node<'_>, source: &[u8], scope: &TypeScope<'_>) -> Vec<StateField> {
    let mut fields = Vec::new();
    let mut cursor = body.walk();
    for list in body.named_children(&mut cursor) {
        let mut inner = list.walk();
        for field in list.named_children(&mut inner) {
            if field.kind() == "field_declaration" {
                push_fields(field, source, scope, &mut fields);
            }
        }
    }
    fields
}

/// The fields of one declaration: `a, b T`, or an embedded `T`, which is
/// a field named after its type.
fn push_fields(field: Node<'_>, source: &[u8], scope: &TypeScope<'_>, out: &mut Vec<StateField>) {
    let Some(ty) = field.child_by_field_name("type") else {
        return;
    };
    let type_text = node_str(ty, source).unwrap_or_default();
    let role = match type_text.trim_start_matches('*') {
        "sync.Mutex" | "sync.RWMutex" => FieldRole::Lock,
        _ => FieldRole::State,
    };
    let mut holds = Vec::new();
    collect_held_types(ty, scope, &mut holds);
    let mut cursor = field.walk();
    let mut names: Vec<&str> = field
        .children_by_field_name("name", &mut cursor)
        .filter_map(|name| node_str(name, source))
        .collect();
    if names.is_empty() {
        let bare = type_text.split('[').next().unwrap_or_default();
        names.extend(bare.trim_start_matches('*').rsplit('.').next());
    }
    out.extend(names.into_iter().map(|name| StateField {
        name: name.to_owned(),
        role,
        value_type: scope.type_hint(ty),
        holds: holds.clone(),
    }));
}

/// Every named type inside `ty`, through containers. A function type
/// mentions types without holding a value of them.
fn collect_held_types(ty: Node<'_>, scope: &TypeScope<'_>, out: &mut Vec<ValueTypeHint>) {
    if matches!(ty.kind(), "function_type" | "interface_type") {
        return;
    }
    if matches!(ty.kind(), "type_identifier" | "qualified_type") {
        out.extend(scope.type_hint(ty).filter(|hint| !out.contains(hint)));
        return;
    }
    let mut cursor = ty.walk();
    for child in ty.named_children(&mut cursor) {
        collect_held_types(child, scope, out);
    }
}

fn state_function(
    site: &FnSite<'_, '_>,
    source: &[u8],
    module: &str,
    aliases: &ImportAliases<'_>,
) -> StateFunction {
    let scope = TypeScope::for_function(source, module, aliases, site.node, site.body);
    let receiver = site.is_method.then(|| receiver_name(site.node, source));
    let mut constructed = Vec::new();
    collect_constructed(site.body, &scope, &mut constructed);
    let mut visitor = AccessVisitor {
        source,
        scope: &scope,
        receiver: receiver.flatten(),
        constructed,
        setter_params: HashSet::new(),
        is_method: site.is_method,
        accesses: Vec::new(),
        receiver_calls: Vec::new(),
        untyped_selectors: Vec::new(),
    };
    visitor.visit(site.body, false);
    StateFunction {
        qualified_name: qualify_module(module, &qualify(site.owner.as_deref(), site.name)),
        receiver: site
            .owner
            .as_deref()
            .map(|owner| ValueTypeHint::Named(qualify_module(module, owner))),
        // Results are resolved through `GoTypeFacts::function_results`.
        result: None,
        start_line: site.node.start_position().row + 1,
        end_line: site.node.end_position().row + 1,
        is_test: site.is_test(),
        accesses: visitor.accesses,
        receiver_calls: visitor.receiver_calls,
        untyped_selectors: visitor.untyped_selectors,
        mentions: mentions_in(site.node, source, module, &scope),
    }
}

/// The types `node` builds a value of: `T{}`, `new(T)`, `var x T`.
fn collect_constructed(node: Node<'_>, scope: &TypeScope<'_>, out: &mut Vec<ValueTypeHint>) {
    let hint = match node.kind() {
        "composite_literal" => node
            .child_by_field_name("type")
            .and_then(|ty| scope.type_hint(ty)),
        "call_expression" => scope
            .expr_hint(node, 0)
            .filter(|hint| matches!(hint, ValueTypeHint::Named(_))),
        "var_spec" if node.child_by_field_name("value").is_none() => node
            .child_by_field_name("type")
            .filter(|ty| ty.kind() != "pointer_type")
            .and_then(|ty| scope.type_hint(ty)),
        _ => None,
    };
    out.extend(hint);
    let mut cursor = node.walk();
    for child in node.named_children(&mut cursor) {
        collect_constructed(child, scope, out);
    }
}

struct AccessVisitor<'a> {
    source: &'a [u8],
    scope: &'a TypeScope<'a>,
    receiver: Option<String>,
    constructed: Vec<ValueTypeHint>,
    /// Parameters of the function literals this function returns: an
    /// option setter (`return func(s *S) { s.limit = n }`) configures a
    /// value under construction.
    setter_params: HashSet<String>,
    is_method: bool,
    accesses: Vec<FieldAccess>,
    receiver_calls: Vec<String>,
    untyped_selectors: Vec<String>,
}

impl AccessVisitor<'_> {
    /// Walk `node`. `writes` holds when the expression is the target of
    /// an assignment, and is passed down the chain the target is reached
    /// through but not into index or argument expressions.
    fn visit(&mut self, node: Node<'_>, writes: bool) {
        match node.kind() {
            "selector_expression" => return self.visit_selector(node, writes),
            "index_expression" | "slice_expression" => {
                return self.visit_operand(node, "operand", writes);
            }
            "assignment_statement" => return self.visit_operand(node, "left", true),
            // `for s.i = range xs` assigns; `for i := range xs` binds
            // names, which are no selectors.
            "range_clause" => return self.visit_operand(node, "left", true),
            "expression_list" | "parenthesized_expression" => {
                return self.visit_children(node, writes);
            }
            "inc_statement" | "dec_statement" => return self.visit_children(node, true),
            "unary_expression" => {
                let operator = node.child_by_field_name("operator").map(|op| op.kind());
                let writes = operator == Some("&") || (writes && operator == Some("*"));
                return self.visit_children(node, writes);
            }
            "call_expression" => return self.visit_call(node),
            "composite_literal" => self.record_literal(node),
            "return_statement" if !self.is_method => self.collect_setter_params(node),
            _ => {}
        }
        self.visit_children(node, false);
    }

    fn visit_children(&mut self, node: Node<'_>, writes: bool) {
        let mut cursor = node.walk();
        for child in node.named_children(&mut cursor) {
            self.visit(child, writes);
        }
    }

    /// Visit `node`'s children, passing `writes` to the one in `field`.
    fn visit_operand(&mut self, node: Node<'_>, field: &str, writes: bool) {
        let target = node.child_by_field_name(field).map(|child| child.id());
        let mut cursor = node.walk();
        for child in node.named_children(&mut cursor) {
            self.visit(child, writes && Some(child.id()) == target);
        }
    }

    fn visit_call(&mut self, call: Node<'_>) {
        let Some(function) = call.child_by_field_name("function") else {
            return self.visit_children(call, false);
        };
        if let Some(receiver) = &self.receiver
            && function.kind() == "selector_expression"
            && let Some(operand) = function.child_by_field_name("operand")
            && node_str(operand, self.source) == Some(receiver)
            && let Some(name) = function
                .child_by_field_name("field")
                .and_then(|field| node_str(field, self.source))
        {
            self.receiver_calls.push(name.to_owned());
        }
        self.visit(function, false);
        // `delete(s.m, k)` and `clear(s.m)` empty their first argument.
        let mutates = matches!(node_str(function, self.source), Some("delete" | "clear"));
        let Some(arguments) = call.child_by_field_name("arguments") else {
            return;
        };
        let mut cursor = arguments.walk();
        for (index, argument) in arguments.named_children(&mut cursor).enumerate() {
            self.visit(argument, mutates && index == 0);
        }
    }

    fn visit_selector(&mut self, selector: Node<'_>, writes: bool) {
        let Some(operand) = selector.child_by_field_name("operand") else {
            return;
        };
        if self.scope.alias_operand(operand).is_some() {
            return;
        }
        self.visit(operand, writes);
        let Some(field) = selector
            .child_by_field_name("field")
            .and_then(|field| node_str(field, self.source))
        else {
            return;
        };
        let Some(owner) = self.scope.expr_hint(operand, 0) else {
            self.untyped_selectors.push(field.to_owned());
            return;
        };
        let kind = if self.is_construction(operand, &owner) {
            AccessKind::Construct
        } else if writes {
            AccessKind::Write
        } else {
            AccessKind::Read
        };
        self.accesses.push(FieldAccess {
            owner,
            field: FieldTarget::Named(field.to_owned()),
            kind,
        });
    }

    fn is_construction(&self, operand: Node<'_>, owner: &ValueTypeHint) -> bool {
        let base = node_str(operand, self.source);
        if base.is_some_and(|name| self.setter_params.contains(name)) {
            return true;
        }
        base != self.receiver.as_deref()
            && operand.kind() == "identifier"
            && self.constructed.contains(owner)
    }

    /// `T{a: 1}` constructs the fields it names, `T{1, 2}` all of them.
    fn record_literal(&mut self, literal: Node<'_>) {
        let (Some(ty), Some(body)) = (
            literal.child_by_field_name("type"),
            literal.child_by_field_name("body"),
        ) else {
            return;
        };
        let Some(owner) = self.scope.type_hint(ty) else {
            return;
        };
        let mut cursor = body.walk();
        for element in body.named_children(&mut cursor) {
            let field = match element.kind() {
                "keyed_element" => {
                    let key = element.child_by_field_name("key");
                    key.and_then(|key| node_str(key, self.source))
                        .map(|name| FieldTarget::Named(name.to_owned()))
                }
                "literal_element" => Some(FieldTarget::All),
                _ => None,
            };
            self.accesses.extend(field.map(|field| FieldAccess {
                owner: owner.clone(),
                field,
                kind: AccessKind::Construct,
            }));
        }
    }

    fn collect_setter_params(&mut self, statement: Node<'_>) {
        let mut cursor = statement.walk();
        for list in statement.named_children(&mut cursor) {
            for value in expression_list_children(list) {
                let Some(params) = value
                    .child_by_field_name("parameters")
                    .filter(|_| value.kind() == "func_literal")
                else {
                    continue;
                };
                let mut inner = params.walk();
                for param in params.named_children(&mut inner) {
                    let mut names = param.walk();
                    self.setter_params.extend(
                        param
                            .children_by_field_name("name", &mut names)
                            .filter_map(|name| node_str(name, self.source))
                            .map(str::to_owned),
                    );
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use rstest::rstest;

    fn facts(body: &str) -> TypeStateFacts {
        let source = format!("package m\n\nimport \"x/cmp\"\n\n{body}\n");
        extract_type_state_with_module(&source, "m").unwrap().0
    }

    /// `Owner.field:kind` for every access to a named type.
    fn accesses(function: &StateFunction) -> Vec<String> {
        function
            .accesses
            .iter()
            .filter_map(|access| {
                let ValueTypeHint::Named(owner) = &access.owner else {
                    return None;
                };
                let field = match &access.field {
                    FieldTarget::Named(name) => name.as_str(),
                    FieldTarget::All => "*",
                };
                Some(format!("{owner}.{field}:{:?}", access.kind))
            })
            .collect()
    }

    #[rstest]
    #[case::read("return s.a", &["m::S.a:Read"])]
    #[case::assign("s.a = s.b", &["m::S.a:Write", "m::S.b:Read"])]
    #[case::compound("s.a += 1", &["m::S.a:Write"])]
    #[case::increment("s.a++", &["m::S.a:Write"])]
    #[case::decrement("s.a--", &["m::S.a:Write"])]
    #[case::map_entry("s.m[s.k] = 1", &["m::S.m:Write", "m::S.k:Read"])]
    #[case::map_read("_ = s.m[s.k]", &["m::S.m:Read", "m::S.k:Read"])]
    #[case::through_pointer("*s.p = 1", &["m::S.p:Write"])]
    #[case::deref_read("_ = *s.p", &["m::S.p:Read"])]
    #[case::address("f(&s.a)", &["m::S.a:Write"])]
    #[case::delete("delete(s.m, s.k)", &["m::S.m:Write", "m::S.k:Read"])]
    #[case::clear("clear(s.m)", &["m::S.m:Write"])]
    #[case::other_call("f(s.m)", &["m::S.m:Read"])]
    #[case::range_target("for s.i = range s.m {}", &["m::S.i:Write", "m::S.m:Read"])]
    #[case::closure("go func() { s.a = 1 }()", &["m::S.a:Write"])]
    #[case::package("_ = cmp.Default", &[])]
    #[case::keyed_literal("return S{a: s.b}", &["m::S.a:Construct", "m::S.b:Read"])]
    #[case::positional_literal("return T{1}", &["m::T.*:Construct"])]
    #[case::built_local("c := &T{}; c.a = 1", &["m::T.a:Construct"])]
    #[case::new_local("c := new(T); c.a = 1", &["m::T.a:Construct"])]
    #[case::zero_local("var c T; c.a = 1", &["m::T.a:Construct"])]
    #[case::initialised_local("var c T = f(); c.a = 1", &["m::T.a:Write"])]
    #[case::pointer_local("var c *T; c.a = 1", &["m::T.a:Write"])]
    #[case::receiver_beside_literal("c := S{}; c.a = s.a", &["m::S.a:Construct", "m::S.a:Read"])]
    fn method_accesses(#[case] body: &str, #[case] expected: &[&str]) {
        let facts = facts(&format!("func (s *S) M() {{ {body} }}"));
        assert_eq!(accesses(&facts.functions[0]), expected);
    }

    /// `s.cfg.limit = 1` changes state reached through `cfg` as well.
    #[test]
    fn a_nested_target_writes_every_field_on_the_way() {
        let facts = facts("func (s *S) M() { s.cfg.limit = 1 }");
        let written: Vec<_> = facts.functions[0]
            .accesses
            .iter()
            .map(|a| (&a.field, a.kind))
            .collect();
        assert_eq!(
            written,
            [
                (&FieldTarget::Named("cfg".to_owned()), AccessKind::Write),
                (&FieldTarget::Named("limit".to_owned()), AccessKind::Write),
            ]
        );
    }

    #[rstest]
    #[case::option_setter(
        "func With(n int) Option { return func(s *S) { s.a = n } }",
        "m::S.a:Construct"
    )]
    #[case::method_returning_a_closure(
        "func (o *O) With() func(*S) { return func(s *S) { s.a = 1 } }",
        "m::S.a:Write"
    )]
    #[case::parameter("func Set(s *S) { s.a = 1 }", "m::S.a:Write")]
    fn setters_construct_only_from_free_functions(#[case] source: &str, #[case] expected: &str) {
        assert_eq!(accesses(&facts(source).functions[0]), [expected]);
    }

    #[test]
    fn methods_carry_receiver_calls_and_untyped_selectors() {
        let facts = facts(
            "func (s *S) M(xs []T) { s.load(); xs[0].save(); for _, x := range xs { _ = x.a } }\n\
             func TestM(t *T) {\n}",
        );
        let lines = facts.functions.iter().map(|f| (f.start_line, f.end_line));
        assert_eq!(lines.collect::<Vec<_>>(), [(5, 5), (6, 7)]);
        let method = &facts.functions[0];
        assert_eq!(method.qualified_name, "m::S::M");
        assert_eq!(
            method.receiver,
            Some(ValueTypeHint::Named("m::S".to_owned()))
        );
        assert_eq!(method.receiver_calls, ["load"]);
        assert_eq!(method.untyped_selectors, ["save", "a"]);
        assert!(!method.is_test);
        assert!(facts.functions[1].is_test);
        assert_eq!(facts.functions[1].receiver, None);
    }

    #[test]
    fn struct_fields_carry_locks_and_held_types() {
        let facts = facts(concat!(
            "type S struct {\n\tmu sync.Mutex\n\trw *sync.RWMutex\n\ta, b int\n",
            "\tpeers map[string]*Peer\n\tnext *S\n\tcb func(*Peer)\n\t*cmp.Path\n\tList[int]\n}\n",
            "type N int\ntype I interface{}",
        ));
        assert_eq!(facts.types.len(), 1);
        let ty = &facts.types[0];
        assert_eq!((ty.start_line, ty.end_line), (5, 14));
        let summary: Vec<(&str, FieldRole, Vec<&str>)> = ty
            .fields
            .iter()
            .map(|f| {
                let holds = f.holds.iter().map(|hint| match hint {
                    ValueTypeHint::Named(path) => path.as_str(),
                    other => panic!("unexpected hint {other:?}"),
                });
                (f.name.as_str(), f.role, holds.collect())
            })
            .collect();
        assert_eq!(
            summary,
            [
                ("mu", FieldRole::Lock, vec![]),
                ("rw", FieldRole::Lock, vec![]),
                ("a", FieldRole::State, vec![]),
                ("b", FieldRole::State, vec![]),
                ("peers", FieldRole::State, vec!["m::Peer"]),
                ("next", FieldRole::State, vec!["m::S"]),
                ("cb", FieldRole::State, vec![]),
                ("Path", FieldRole::State, vec!["x::cmp::Path"]),
                ("List", FieldRole::State, vec!["m::List"]),
            ]
        );
    }
}
