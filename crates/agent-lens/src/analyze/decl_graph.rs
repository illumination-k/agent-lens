//! References between the declarations of a corpus: functions, types,
//! constants and variables.
//!
//! The call graph has calls only and the module graph stops at a
//! package's edge, so neither sees what holds one wide Go package
//! together: functions in many files using one struct's fields. This
//! graph joins three relations over one node set — resolved calls, field
//! uses, and every other mention of a declaration by name — and says
//! which is which, because a tangle of calls and a tangle of shared
//! state come apart in different ways.
//!
//! Go and Rust only: they are the languages whose field types are
//! written down.

use std::collections::{BTreeMap, HashMap, HashSet};

use lens_domain::DeclarationKind;

use super::call_graph::model::{Resolution, ResolutionMethod};
use super::call_graph::{CallGraph, CallGraphBuilder};
use super::runner::FilterConfig;
use super::type_state::{
    FunctionId, RustPaths, StateFile, StateLang, StateScan, TypeState, crate_of, join,
    scan_state_files,
};
use super::{AnalyzeRoots, AnalyzerError};

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub(super) enum NodeKind {
    Function,
    Type,
    Value,
}

#[derive(Debug, Clone)]
pub(super) struct DeclNode {
    /// `module::name`, with the owner for a method.
    pub qualified_name: String,
    /// Index into [`DeclGraph::files`].
    pub file: usize,
    pub kind: NodeKind,
    pub start_line: usize,
    pub end_line: usize,
    pub is_test: bool,
}

/// How one declaration refers to another.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub(super) enum RefKind {
    /// A resolved call.
    Call,
    /// A read or write of a field of the target type, construction left
    /// out.
    Field,
    /// Any other use of the target's name.
    Mention,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) struct DeclEdge {
    pub from: usize,
    pub to: usize,
    pub kind: RefKind,
    /// Call sites, distinct fields, or 1 for a mention.
    pub count: usize,
}

#[derive(Debug, Clone)]
pub(super) struct FileNode {
    pub path: String,
    pub module: String,
    /// Which of the two units a dependency cycle is not allowed between:
    /// the Go package or the Rust crate.
    pub home: String,
}

/// The graph, ordered by file and line.
#[derive(Debug)]
pub(super) struct DeclGraph {
    pub files: Vec<FileNode>,
    pub nodes: Vec<DeclNode>,
    pub edges: Vec<DeclEdge>,
    /// Parallel to the scan: the node of each file's functions.
    functions: Vec<Vec<usize>>,
    /// External packages by the node that names them, the standard
    /// library left out.
    pub external_packages: Vec<(usize, String)>,
    /// Parallel to `nodes`: calls and selectors in it whose target is
    /// not known, by the three reasons counted below.
    pub unresolved: Vec<usize>,
    /// Nodes of types and values by file, name and first line.
    declarations: Vec<Vec<usize>>,
    /// Scanned files in a language the graph does not read.
    pub unsupported_file_count: usize,
    /// Calls with several possible targets: edges that may be missing.
    pub ambiguous_call_count: usize,
    /// Calls the call graph matched by method name alone, from a file
    /// that never names the type. Left out: `info.Size()` on a file
    /// handle is no call of the one `Size` the corpus declares.
    pub guessed_call_count: usize,
    /// Selectors on values of unknown type: field uses that may be
    /// missing.
    pub untyped_selector_count: usize,
}

impl DeclGraph {
    pub(super) fn build(
        calls: &CallGraphBuilder,
        roots: &AnalyzeRoots,
    ) -> Result<Self, AnalyzerError> {
        let filter = FilterConfig::from(calls.path_filter());
        let scan = scan_state_files(&filter, roots)?;
        let types = join(&scan.files);
        Self::from_scan(calls, roots, &scan, &types)
    }

    /// The graph over a scan the caller goes on to read itself.
    pub(super) fn from_scan(
        calls: &CallGraphBuilder,
        roots: &AnalyzeRoots,
        scan: &StateScan,
        types: &[TypeState<'_>],
    ) -> Result<Self, AnalyzerError> {
        if scan.files.is_empty() && scan.unsupported_file_count > 0 {
            return Err(AnalyzerError::SourceFileLanguage {
                root: roots.display(),
            });
        }
        let calls = calls.build(roots)?;
        Ok(Self::join(scan, types, &calls))
    }

    fn join(scan: &StateScan, types: &[TypeState<'_>], calls: &CallGraph) -> Self {
        let table = NodeTable::new(&scan.files);
        let mut edges = EdgeSet::default();
        for ty in types {
            add_field_edges(ty, &table, &mut edges);
        }
        let external_packages = add_mention_edges(&scan.files, &table, &mut edges);
        let mut unresolved = vec![0; table.nodes.len()];
        for (file, nodes) in scan.files.iter().zip(&table.functions) {
            for (function, &node) in file.facts.functions.iter().zip(nodes) {
                unresolved[node] = function.untyped_selectors.len();
            }
        }
        let guessed_call_count = add_call_edges(calls, &table, &mut edges, &mut unresolved);
        let functions = scan.files.iter().flat_map(|file| &file.facts.functions);
        Self {
            files: scan
                .files
                .iter()
                .map(|file| FileNode {
                    path: file.display_path.clone(),
                    module: file.module.clone(),
                    home: match file.lang {
                        StateLang::Go => file.module.clone(),
                        StateLang::Rust => crate_of(&file.module).to_owned(),
                    },
                })
                .collect(),
            external_packages,
            unresolved,
            functions: table.functions,
            declarations: table.declarations,
            nodes: table.nodes,
            edges: edges.finish(),
            unsupported_file_count: scan.unsupported_file_count,
            ambiguous_call_count: calls
                .module_summary
                .iter()
                .map(|module| module.calls.ambiguous_call_count)
                .sum(),
            guessed_call_count,
            untyped_selector_count: functions.map(|f| f.untyped_selectors.len()).sum(),
        }
    }

    pub(super) fn function_node(&self, (file, function): FunctionId) -> usize {
        self.functions[file][function]
    }

    pub(super) fn type_node(&self, ty: &TypeState<'_>) -> Option<usize> {
        type_node(ty, &self.nodes, &self.declarations)
    }

    /// The Go package or Rust module a declaration is in.
    pub(super) fn module(&self, node: usize) -> &str {
        &self.files[self.nodes[node].file].module
    }

    /// The package or crate a declaration is in.
    pub(super) fn home(&self, node: usize) -> &str {
        &self.files[self.nodes[node].file].home
    }

    /// Which declarations `name` picks: those of the file it is a path
    /// or a path suffix of, or the ones called so.
    pub(super) fn select(&self, name: &str) -> Vec<bool> {
        let is_or_ends = |full: &str, separator: &str| {
            full.strip_suffix(name)
                .is_some_and(|rest| rest.is_empty() || rest.ends_with(separator))
        };
        let selects = |node: &DeclNode| {
            !name.is_empty()
                && (is_or_ends(&self.files[node.file].path, "/")
                    || is_or_ends(&node.qualified_name, "::"))
        };
        self.nodes.iter().map(selects).collect()
    }

    /// The files an edge leads from and to.
    pub(super) fn file_pair(&self, edge: &DeclEdge) -> (usize, usize) {
        (self.nodes[edge.from].file, self.nodes[edge.to].file)
    }

    /// The node's name without its file's module.
    pub(super) fn short_name(&self, node: usize) -> &str {
        let node = &self.nodes[node];
        let module = self.files[node.file].module.as_str();
        node.qualified_name
            .strip_prefix(module)
            .and_then(|rest| rest.strip_prefix("::"))
            .unwrap_or(&node.qualified_name)
    }
}

/// Distinct edges with their counts; a reference from a declaration to
/// itself says nothing.
#[derive(Default)]
struct EdgeSet(BTreeMap<(usize, usize, RefKind), usize>);

impl EdgeSet {
    fn add(&mut self, from: usize, to: usize, kind: RefKind, count: usize) {
        if from != to {
            *self.0.entry((from, to, kind)).or_default() += count;
        }
    }

    /// A call or a field use already mentions its target.
    fn finish(self) -> Vec<DeclEdge> {
        let implied = |from, to, kind| {
            kind == RefKind::Mention
                && [RefKind::Call, RefKind::Field]
                    .iter()
                    .any(|other| self.0.contains_key(&(from, to, *other)))
        };
        self.0
            .iter()
            .filter(|((from, to, kind), _)| !implied(*from, *to, *kind))
            .map(|(&(from, to, kind), &count)| DeclEdge {
                from,
                to,
                kind,
                count,
            })
            .collect()
    }
}

/// Every declaration as a node, with the ways to find one.
struct NodeTable<'a> {
    nodes: Vec<DeclNode>,
    langs: Vec<StateLang>,
    /// Parallel to the files: the node of each function and declaration.
    functions: Vec<Vec<usize>>,
    declarations: Vec<Vec<usize>>,
    by_name: HashMap<(StateLang, &'a str), usize>,
    by_file: HashMap<&'a str, usize>,
    rust: RustPaths<'a>,
}

impl<'a> NodeTable<'a> {
    fn new(files: &'a [StateFile]) -> Self {
        let mut table = Self {
            nodes: Vec::new(),
            langs: files.iter().map(|file| file.lang).collect(),
            functions: Vec::new(),
            declarations: Vec::new(),
            by_name: HashMap::new(),
            by_file: HashMap::new(),
            rust: RustPaths::default(),
        };
        for (index, file) in files.iter().enumerate() {
            table.by_file.insert(&file.display_path, index);
            let declarations = file.facts.declarations.iter().map(|decl| {
                let kind = match decl.kind {
                    DeclarationKind::Type => NodeKind::Type,
                    DeclarationKind::Value => NodeKind::Value,
                };
                let lines = (decl.start_line, decl.end_line);
                (&decl.qualified_name, kind, lines, decl.is_test)
            });
            let declarations = declarations
                .map(|decl| table.push(index, file.lang, decl))
                .collect();
            table.declarations.push(declarations);
            let functions = file.facts.functions.iter().map(|function| {
                let lines = (function.start_line, function.end_line);
                let name = &function.qualified_name;
                (name, NodeKind::Function, lines, function.is_test)
            });
            let functions = functions
                .map(|function| table.push(index, file.lang, function))
                .collect();
            table.functions.push(functions);
        }
        table
    }

    /// Declarations of one name (two build-tagged Go files, two trait
    /// impls of a method) are nodes of their own; the name leads to the
    /// first.
    fn push(
        &mut self,
        file: usize,
        lang: StateLang,
        (name, kind, lines, is_test): (&'a String, NodeKind, (usize, usize), bool),
    ) -> usize {
        let node = self.nodes.len();
        self.nodes.push(DeclNode {
            qualified_name: name.clone(),
            file,
            kind,
            start_line: lines.0,
            end_line: lines.1,
            is_test,
        });
        self.by_name.entry((lang, name)).or_insert(node);
        if lang == StateLang::Rust {
            self.rust.add(name);
        }
        node
    }

    /// The type a method belongs to, as far as its name tells.
    fn owner(&self, method: usize) -> Option<usize> {
        let node = &self.nodes[method];
        let (owner, _) = node.qualified_name.rsplit_once("::")?;
        self.named(self.langs[node.file], owner)
    }

    fn function(&self, (file, function): FunctionId) -> usize {
        self.functions[file][function]
    }

    /// The node a mentioned path names. A Rust path can go one segment
    /// further, to a variant or an associated item.
    fn named(&self, lang: StateLang, path: &str) -> Option<usize> {
        let find = |name: &str| self.by_name.get(&(lang, name)).copied();
        match lang {
            StateLang::Go => std::iter::once(path)
                .chain(path.match_indices("::").map(|(at, _)| &path[at + 2..]))
                .filter(|suffix| suffix.contains("::"))
                .find_map(find),
            StateLang::Rust => {
                let owner = path.rsplit_once("::").map(|(owner, _)| owner);
                let known = self.rust.named(path);
                known.or_else(|| self.rust.named(owner?)).and_then(find)
            }
        }
    }

    /// The declaration a call graph node stands for: the function of its
    /// name closest to its line, or whatever declaration its line is in
    /// (a trait's default method).
    fn called(&self, file: &str, name: &str, line: usize) -> Option<usize> {
        let file = *self.by_file.get(file)?;
        let named = self.functions[file]
            .iter()
            .copied()
            .filter(|&node| self.nodes[node].qualified_name == name)
            .min_by_key(|&node| self.nodes[node].start_line.abs_diff(line));
        named.or_else(|| {
            let within = |&&node: &&usize| {
                let node = &self.nodes[node];
                (node.start_line..=node.end_line).contains(&line)
            };
            self.declarations[file].iter().find(within).copied()
        })
    }
}

fn type_node(ty: &TypeState<'_>, nodes: &[DeclNode], declarations: &[Vec<usize>]) -> Option<usize> {
    declarations[ty.file].iter().copied().find(|&node| {
        let node = &nodes[node];
        node.qualified_name == ty.decl.qualified_name && node.start_line == ty.decl.start_line
    })
}

fn add_field_edges(ty: &TypeState<'_>, table: &NodeTable<'_>, edges: &mut EdgeSet) {
    let Some(target) = type_node(ty, &table.nodes, &table.declarations) else {
        return;
    };
    for usage in &ty.usage {
        for (&id, _) in usage.iter().filter(|(_, usage)| usage.uses_state()) {
            edges.add(table.function(id), target, RefKind::Field, 1);
        }
    }
    for (id, method) in &ty.method_uses {
        if let Some(method) = table.named(StateLang::Go, method) {
            edges.add(table.function(*id), method, RefKind::Mention, 1);
        }
    }
}

/// Add the resolved calls and return how many call sites were left out
/// as guesses: matched by name, in a file with no other sign of the
/// target. Every other edge has to be in `edges` already.
fn add_call_edges(
    calls: &CallGraph,
    table: &NodeTable<'_>,
    edges: &mut EdgeSet,
    unresolved: &mut [usize],
) -> usize {
    let mut guessed = 0;
    let named: HashSet<(usize, usize)> = edges
        .0
        .keys()
        .map(|&(from, to, _)| (table.nodes[from].file, to))
        .collect();
    let is_guess = |from: usize, to: usize| {
        let (from, to_file) = (table.nodes[from].file, table.nodes[to].file);
        let shows = |target: usize| named.contains(&(from, target));
        from != to_file && !shows(to) && !table.owner(to).is_some_and(shows)
    };
    let nodes: HashMap<&str, usize> = calls
        .nodes
        .iter()
        .filter_map(|node| {
            let declared = table.called(&node.file, &node.qualified_name, node.start_line)?;
            Some((node.id.as_str(), declared))
        })
        .collect();
    let node = |id: &Option<String>| nodes.get(id.as_deref()?).copied();
    for edge in &calls.edges {
        let Some(from) = node(&edge.from) else {
            continue;
        };
        match (edge.resolution, node(&edge.to)) {
            (Resolution::Ambiguous, _) => unresolved[from] += edge.call_count,
            (Resolution::Resolved, Some(to)) => {
                let by_name = edge
                    .resolution_method
                    .is_some_and(ResolutionMethod::is_name_fallback);
                if by_name && is_guess(from, to) {
                    guessed += edge.call_count;
                    unresolved[from] += edge.call_count;
                } else {
                    edges.add(from, to, RefKind::Call, edge.call_count);
                }
            }
            _ => {}
        }
    }
    guessed
}

/// Add the mentions of declarations and return the external packages
/// that are named, each with the node that does.
fn add_mention_edges(
    files: &[StateFile],
    table: &NodeTable<'_>,
    edges: &mut EdgeSet,
) -> Vec<(usize, String)> {
    let mut external = Vec::new();
    for (index, file) in files.iter().enumerate() {
        let functions = file.facts.functions.iter().map(|f| &f.mentions);
        let declarations = file.facts.declarations.iter().map(|d| &d.mentions);
        let functions = table.functions[index].iter().zip(functions);
        let declarations = table.declarations[index].iter().zip(declarations);
        let mentions = functions
            .chain(declarations)
            .flat_map(|(&from, mentions)| mentions.iter().map(move |path| (from, path)));
        for (from, path) in mentions {
            if let Some(to) = table.named(file.lang, path) {
                // Two paths can lead to one target; that is one mention.
                edges.0.entry((from, to, RefKind::Mention)).or_insert(1);
            } else if let Some(package) = external_package(file, path) {
                external.push((from, package));
            }
        }
    }
    external
}

/// The external package a path that names no declaration leads to: a Go
/// package or a Rust crate. `None` for the standard library, a builtin,
/// and an item of the corpus the extraction missed.
fn external_package(file: &StateFile, path: &str) -> Option<String> {
    match file.lang {
        StateLang::Go => {
            let (package, _) = path.rsplit_once("::")?;
            // Only an import path that starts with a host name leaves
            // the standard library.
            let host = package.split("::").next()?;
            (package != file.module && host.contains('.')).then(|| package.to_owned())
        }
        StateLang::Rust => {
            let krate = crate_of(path);
            let is_crate = path != krate
                && krate != crate_of(&file.module)
                && !krate.starts_with(char::is_uppercase)
                && !RUST_BUILTIN_PATHS.contains(&krate);
            is_crate.then(|| krate.to_owned())
        }
    }
}

/// First segments of Rust paths that are no external crate.
const RUST_BUILTIN_PATHS: &[&str] = &[
    "std", "core", "alloc", "bool", "char", "str", "u8", "u16", "u32", "u64", "u128", "usize",
    "i8", "i16", "i32", "i64", "i128", "isize", "f32", "f64",
];

#[cfg(test)]
mod tests {
    use rstest::rstest;

    use super::*;
    use crate::test_support::write_file;

    fn unresolved(graph: &DeclGraph, name: &str) -> usize {
        let node = (0..graph.nodes.len()).find(|&node| graph.short_name(node) == name);
        graph.unresolved[node.unwrap()]
    }

    /// `file:from -> file:to kind count` for every edge.
    fn edges(files: &[(&str, &str)]) -> Vec<String> {
        let dir = tempfile::tempdir().unwrap();
        for (name, source) in files {
            write_file(dir.path(), name, source);
        }
        let graph = DeclGraph::build(&CallGraphBuilder::new(), &dir.path().into()).unwrap();
        let name = |node: usize| {
            let file = &graph.files[graph.nodes[node].file].path;
            format!("{file}:{}", graph.short_name(node))
        };
        let mut edges: Vec<String> = graph
            .edges
            .iter()
            .map(|e| {
                format!(
                    "{} -> {} {:?} {}",
                    name(e.from),
                    name(e.to),
                    e.kind,
                    e.count
                )
            })
            .collect();
        edges.sort();
        edges
    }

    #[test]
    fn go_declarations_refer_to_each_other_by_kind() {
        assert_eq!(
            edges(&[
                (
                    "a/s.go",
                    "package a\n\ntype S struct {\n\tx, y int\n\tp *P\n}\nconst Max = 3\nvar pick = low\n",
                ),
                (
                    "a/m.go",
                    "package a\n\ntype P struct{ n int }\n\
                     func (s *S) Sum() int { return s.x + s.y + low() + low() }\n\
                     func low() int { return Max }\n\
                     func New() *S { return &S{x: 1} }\n",
                ),
                (
                    "b/u.go",
                    "package b\n\nimport \"example.com/m/a\"\n\n\
                     func Use(s *a.S) int { return a.Max + s.Sum() }\n",
                ),
            ]),
            [
                "a/m.go:New -> a/s.go:S Mention 1",
                "a/m.go:S::Sum -> a/m.go:low Call 2",
                "a/m.go:S::Sum -> a/s.go:S Field 2",
                "a/m.go:low -> a/s.go:Max Mention 1",
                "a/s.go:S -> a/m.go:P Mention 1",
                "a/s.go:pick -> a/m.go:low Mention 1",
                "b/u.go:Use -> a/m.go:S::Sum Call 1",
                "b/u.go:Use -> a/s.go:Max Mention 1",
                "b/u.go:Use -> a/s.go:S Mention 1",
            ]
        );
    }

    #[test]
    fn rust_items_refer_to_each_other_by_kind() {
        assert_eq!(
            edges(&[
                ("Cargo.toml", "[package]\nname = \"demo\"\n"),
                (
                    "src/lib.rs",
                    "mod ops;\npub use ops::Kind;\npub struct S { a: u32 }\n\
                     pub trait T { fn go(&self) { ops::run(); } }\n\
                     impl T for S { fn go(&self) { self.a; } }\n\
                     fn table() { [ops::run]; Kind::A; }\n",
                ),
                (
                    "src/ops.rs",
                    "pub enum Kind { A }\npub fn run() { crate::Kind::A; }\n",
                ),
            ]),
            [
                "src/lib.rs:S::go -> src/lib.rs:S Field 1",
                "src/lib.rs:S::go -> src/lib.rs:T Mention 1",
                "src/lib.rs:T -> src/ops.rs:run Call 1",
                "src/lib.rs:table -> src/ops.rs:Kind Mention 1",
                "src/lib.rs:table -> src/ops.rs:run Mention 1",
                "src/ops.rs:run -> src/ops.rs:Kind Mention 1",
            ]
        );
    }

    /// `Size` is declared once, so the call graph takes every `.Size()`
    /// for it. Only a file that names the type has reason to.
    #[test]
    fn a_call_matched_by_name_needs_the_type_named_in_the_file() {
        let dir = tempfile::tempdir().unwrap();
        for (name, source) in [
            (
                "t.go",
                "type T struct{}\n\nfunc (t *T) Size() int { return 0 }",
            ),
            // Keeps `T` off the first two places in the graph.
            ("first.go", "func first() {}\n\nfunc second() {}"),
            ("with.go", "var all []T\n\nfunc with() { all[0].Size() }"),
            (
                "without.go",
                "func without() { first(); info().Size(); info().Size() }",
            ),
        ] {
            write_file(dir.path(), name, &format!("package a\n\n{source}\n"));
        }
        let graph = DeclGraph::build(&CallGraphBuilder::new(), &dir.path().into()).unwrap();
        let callers: Vec<&str> = graph
            .edges
            .iter()
            .filter(|edge| edge.kind == RefKind::Call && graph.short_name(edge.to) == "T::Size")
            .map(|edge| graph.short_name(edge.from))
            .collect();
        assert_eq!(callers, ["with"]);
        assert_eq!(graph.guessed_call_count, 2);
        assert_eq!(unresolved(&graph, "without"), 2);
        assert_eq!(unresolved(&graph, "first"), 0);
    }

    /// `s.fast` without a call hands the method on, its own or one an
    /// embedded struct declares.
    #[test]
    fn a_method_taken_as_a_value_is_a_mention() {
        assert_eq!(
            edges(&[
                (
                    "a/e.go",
                    "package a\n\ntype E struct{}\n\nfunc (e *E) slow() {}\n"
                ),
                (
                    "a/s.go",
                    "package a\n\ntype S struct {\n\tE\n\trun func()\n}\n\nfunc (s *S) fast() {}\n",
                ),
                (
                    "a/n.go",
                    "package a\n\nfunc pick(s *S) { s.run = s.fast; s.run = s.slow; s.nope() }\n",
                ),
            ]),
            [
                "a/e.go:E::slow -> a/e.go:E Mention 1",
                "a/n.go:pick -> a/e.go:E::slow Mention 1",
                "a/n.go:pick -> a/s.go:S Field 1",
                "a/n.go:pick -> a/s.go:S::fast Mention 1",
                "a/s.go:S -> a/e.go:E Mention 1",
                "a/s.go:S::fast -> a/s.go:S Mention 1",
            ]
        );
    }

    /// The type a field belongs to is found by its name and its line.
    #[test]
    fn types_on_one_line_keep_their_own_fields() {
        assert_eq!(
            edges(&[(
                "lib.rs",
                "struct A { x: u32 } struct B { x: u32 }\nfn f(b: B) { b.x; }\n",
            )]),
            ["lib.rs:f -> lib.rs:B Field 1"]
        );
    }

    #[rstest]
    #[case::none(|f: CallGraphBuilder| f, &["Unit", "a", "unit", "b", "TestA"])]
    #[case::exclude_tests(|f: CallGraphBuilder| f.with_exclude_tests(true), &["a", "b"])]
    #[case::only_tests(|f: CallGraphBuilder| f.with_only_tests(true), &["TestA"])]
    #[case::exclude(
        |f: CallGraphBuilder| f.with_exclude_patterns(vec!["b.go".to_owned()]),
        &["Unit", "a", "unit", "TestA"]
    )]
    fn the_filter_reaches_the_scan(
        #[case] filter: fn(CallGraphBuilder) -> CallGraphBuilder,
        #[case] expected: &[&str],
    ) {
        let dir = tempfile::tempdir().unwrap();
        write_file(
            dir.path(),
            "a.rs",
            "fn a() {}\n#[cfg(test)] const Unit: u32 = 1;\n#[test] fn unit() {}\n",
        );
        write_file(dir.path(), "b.go", "package p\n\nfunc b() {}\n");
        write_file(dir.path(), "c_test.go", "package p\n\nfunc TestA() {}\n");
        let filter = filter(CallGraphBuilder::new());
        let graph = DeclGraph::build(&filter, &dir.path().into()).unwrap();
        let mut names: Vec<&str> = (0..graph.nodes.len())
            .map(|n| graph.short_name(n))
            .collect();
        let mut expected = expected.to_vec();
        names.sort_unstable();
        expected.sort_unstable();
        assert_eq!(names, expected);
    }

    /// Only the Go toolchain knows which `Do` an interface call reaches.
    #[rstest]
    #[case::by_syntax(false, &[])]
    #[case::by_the_go_callgraph(true, &["B::Do"])]
    fn the_go_callgraph_settles_an_interface_call(#[case] joined: bool, #[case] expected: &[&str]) {
        let dir = tempfile::tempdir().unwrap();
        let run = "package p\n\ntype Doer interface{ Do() }\n\nfunc Run(d Doer) { d.Do() }\n";
        write_file(dir.path(), "run.go", run);
        let types = "package p\n\ntype A struct{}\n\nfunc (A) Do() {}\n\n\
                     type B struct{}\n\nfunc (B) Do() {}\n";
        write_file(dir.path(), "types.go", types);
        let path = dir.path().display();
        let row = format!("{path}/run.go:5:24\tdynamic\t{path}/types.go:9:10\tDo\n");
        write_file(dir.path(), "calls.tsv", &row);
        let calls = joined.then(|| dir.path().join("calls.tsv"));
        let builder = CallGraphBuilder::new().with_go_callgraph(calls);
        let graph = DeclGraph::build(&builder, &dir.path().into()).unwrap();
        let called: Vec<&str> = graph
            .edges
            .iter()
            .filter(|edge| edge.kind == RefKind::Call)
            .map(|edge| graph.short_name(edge.to))
            .collect();
        assert_eq!(called, expected);
    }

    /// Two impls of one method share a name but not their callers' lines.
    #[test]
    fn same_named_methods_keep_their_own_edges() {
        let edges = edges(&[(
            "lib.rs",
            "struct S; fn one() {} fn two() {}\ntrait A {} trait B {}\n\
             impl A for S { fn go(&self) { one(); } }\n\n\n\
             impl B for S { fn go(&self) { two(); } }\n",
        )]);
        let to = |trait_name: &str| format!("lib.rs:S::go -> lib.rs:{trait_name} Mention 1");
        assert!(
            edges.contains(&to("A")) && edges.contains(&to("B")),
            "{edges:?}"
        );
        let calls = edges.iter().filter(|e| e.contains("Call")).count();
        assert_eq!(calls, 2, "{edges:?}");
    }

    #[rstest]
    #[case::untyped("a.go", "package a\nfunc f(xs []T) { for _, x := range xs { _ = x.a } }\n", (0, 1))]
    #[case::ambiguous(
        "a.go",
        "package a\ntype P struct{}\ntype Q struct{}\nfunc (p P) go1() {}\nfunc (q Q) go1() {}\n\
         func f(xs []P) { for _, x := range xs { x.go1(); x.go1(); x.go1() } }\n",
        (3, 3)
    )]
    fn what_the_graph_cannot_see_is_counted(
        #[case] name: &str,
        #[case] source: &str,
        #[case] expected: (usize, usize),
    ) {
        let dir = tempfile::tempdir().unwrap();
        write_file(dir.path(), name, source);
        let graph = DeclGraph::build(&CallGraphBuilder::new(), &dir.path().into()).unwrap();
        let counted = (graph.ambiguous_call_count, graph.untyped_selector_count);
        assert_eq!(counted, expected);
        assert_eq!(unresolved(&graph, "f"), expected.0 + expected.1);
    }

    #[test]
    fn unread_languages_are_counted_beside_others_and_refused_alone() {
        let dir = tempfile::tempdir().unwrap();
        let build = || DeclGraph::build(&CallGraphBuilder::new(), &dir.path().into());
        assert!(build().unwrap().files.is_empty());
        write_file(dir.path(), "x.py", "x = 1\n");
        let err = build().unwrap_err();
        assert!(matches!(err, AnalyzerError::SourceFileLanguage { .. }));
        write_file(dir.path(), "a.go", "package a\n");
        assert_eq!(build().unwrap().unsupported_file_count, 1);
    }
}
