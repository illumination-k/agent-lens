//! `analyze hubs --movable`: functions that could live in a module
//! further down without that module needing anything new.
//!
//! The "misplaced?" list weighs call traffic, so a function that only
//! works on another module's types, calling nothing, never shows. This
//! one follows everything a function refers to, through the helpers of
//! its own module: when all of it is one module and what that module
//! already depends on, the function can move there and no dependency is
//! added. That it can is no reason that it should.

use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::fmt::Write as _;

use serde::Serialize;

use super::super::call_graph::CallGraphBuilder;
use super::super::decl_graph::{DeclGraph, NodeKind};
use super::super::format::{render_backticked_list, render_overflow};
use super::super::{AnalyzeRoots, AnalyzerError};

/// Names listed per markdown cell.
const LIST_CAP: usize = 4;

#[derive(Debug, Serialize)]
pub(super) struct MovableReport {
    root: String,
    /// Scanned files in a language this report does not read.
    unsupported_file_count: usize,
    /// Functions judged: no method, no test, no entry point.
    candidate_count: usize,
    /// Of those, the ones that stay for each reason.
    stays: Stays,
    /// Fully resolved first, then by how much of the target they use.
    movable: Vec<Movable>,
}

#[derive(Debug, Default, Serialize)]
struct Stays {
    /// Needs a type or method of its own module.
    uses_own_types: usize,
    /// Refers to no other module, so nothing says where it belongs.
    uses_no_other_module: usize,
    /// No module it refers to already reaches all the others.
    no_single_target: usize,
    /// The target depends on the function's own module.
    target_depends_on_it: usize,
    /// Needs an external package the target does not reach.
    external_package: usize,
}

#[derive(Debug, Serialize)]
struct Movable {
    name: String,
    file: String,
    line: usize,
    loc: usize,
    module: String,
    target: String,
    /// What it refers to in the target.
    uses: Vec<String>,
    /// Functions and values of its own module it needs, which have to
    /// move too.
    moves_along: Vec<String>,
    /// Modules that refer to it, tests left out.
    used_by: Vec<String>,
    /// Calls and selectors, its own and of what moves along, whose
    /// target is not known: any could tie it to its module.
    unresolved_count: usize,
}

/// Why a function stays, or where it can go.
enum Verdict {
    Movable(Box<Movable>),
    Stays(fn(&mut Stays) -> &mut usize),
}

impl MovableReport {
    pub(super) fn build(
        calls: &CallGraphBuilder,
        roots: &AnalyzeRoots,
        allow: &[String],
    ) -> Result<Self, AnalyzerError> {
        let graph = DeclGraph::build(calls, roots)?;
        let modules = Modules::new(&graph, allow);
        let mut stays = Stays::default();
        let mut movable = Vec::new();
        let mut candidate_count = 0;
        for node in (0..graph.nodes.len()).filter(|&node| is_candidate(&graph, node)) {
            candidate_count += 1;
            match modules.judge(node) {
                Verdict::Movable(row) => movable.push(*row),
                Verdict::Stays(reason) => *reason(&mut stays) += 1,
            }
        }
        movable.sort_by(|a, b| {
            (a.unresolved_count > 0)
                .cmp(&(b.unresolved_count > 0))
                .then_with(|| b.uses.len().cmp(&a.uses.len()))
                .then_with(|| a.moves_along.len().cmp(&b.moves_along.len()))
                .then_with(|| b.loc.cmp(&a.loc))
                .then_with(|| (&a.file, a.line).cmp(&(&b.file, b.line)))
        });
        Ok(Self {
            root: roots.display(),
            unsupported_file_count: graph.unsupported_file_count,
            candidate_count,
            stays,
            movable,
        })
    }
}

fn is_free(graph: &DeclGraph, node: usize) -> bool {
    !graph.short_name(node).contains("::")
}

fn is_candidate(graph: &DeclGraph, node: usize) -> bool {
    let decl = &graph.nodes[node];
    decl.kind == NodeKind::Function
        && !decl.is_test
        && is_free(graph, node)
        && !matches!(graph.short_name(node), "main" | "init")
}

/// What a function refers to, with its module's helpers followed.
#[derive(Default)]
struct Reach<'a> {
    own: BTreeSet<usize>,
    foreign: BTreeSet<usize>,
    external: BTreeSet<&'a str>,
}

/// The module graph the declarations add up to.
struct Modules<'a> {
    graph: &'a DeclGraph,
    allow: &'a [String],
    outgoing: Vec<Vec<usize>>,
    incoming: Vec<Vec<usize>>,
    /// Node to the external packages it names.
    external: HashMap<usize, BTreeSet<&'a str>>,
    /// Module to every module it reaches, itself included.
    reached: BTreeMap<&'a str, BTreeSet<&'a str>>,
    /// Module to the external packages it names.
    module_external: BTreeMap<&'a str, BTreeSet<&'a str>>,
}

impl<'a> Modules<'a> {
    fn new(graph: &'a DeclGraph, allow: &'a [String]) -> Self {
        let mut outgoing = vec![Vec::new(); graph.nodes.len()];
        let mut incoming = vec![Vec::new(); graph.nodes.len()];
        let mut direct: BTreeMap<&str, BTreeSet<&str>> = BTreeMap::new();
        for edge in &graph.edges {
            if graph.nodes[edge.from].is_test || graph.nodes[edge.to].is_test {
                continue;
            }
            outgoing[edge.from].push(edge.to);
            incoming[edge.to].push(edge.from);
            let targets = direct.entry(graph.module(edge.from)).or_default();
            targets.insert(graph.module(edge.to));
        }
        let mut external: HashMap<usize, BTreeSet<&str>> = HashMap::new();
        let mut module_external: BTreeMap<&str, BTreeSet<&str>> = BTreeMap::new();
        for (node, package) in &graph.external_packages {
            if graph.nodes[*node].is_test {
                continue;
            }
            external.entry(*node).or_default().insert(package.as_str());
            let named = module_external.entry(graph.module(*node)).or_default();
            named.insert(package);
        }
        let modules: BTreeSet<&str> = graph.files.iter().map(|f| f.module.as_str()).collect();
        let reached = modules
            .into_iter()
            .map(|module| (module, closure(module, &direct)))
            .collect();
        Self {
            graph,
            allow,
            outgoing,
            incoming,
            external,
            reached,
            module_external,
        }
    }

    fn judge(&self, node: usize) -> Verdict {
        let Some(reach) = self.reach(node) else {
            return Verdict::Stays(|stays| &mut stays.uses_own_types);
        };
        let referred: BTreeSet<&str> = reach
            .foreign
            .iter()
            .map(|&node| self.graph.module(node))
            .collect();
        if referred.is_empty() {
            return Verdict::Stays(|stays| &mut stays.uses_no_other_module);
        }
        let covers = |module: &&&str| referred.is_subset(&self.reached[**module]);
        let Some(&target) = referred.iter().find(covers) else {
            return Verdict::Stays(|stays| &mut stays.no_single_target);
        };
        if self.reached[target].contains(self.graph.module(node)) {
            return Verdict::Stays(|stays| &mut stays.target_depends_on_it);
        }
        if !reach.external.iter().all(|p| self.is_available(p, target)) {
            return Verdict::Stays(|stays| &mut stays.external_package);
        }
        Verdict::Movable(Box::new(self.row(node, target, &reach)))
    }

    /// `None` when it needs a type or a method of its own module, which
    /// cannot follow it.
    fn reach(&self, node: usize) -> Option<Reach<'a>> {
        let own_module = self.graph.module(node);
        let mut reach = Reach::default();
        reach.own.insert(node);
        let mut queue = vec![node];
        while let Some(node) = queue.pop() {
            reach
                .external
                .extend(self.external.get(&node).into_iter().flatten());
            for &to in &self.outgoing[node] {
                if self.graph.module(to) != own_module {
                    reach.foreign.insert(to);
                } else if self.graph.nodes[to].kind == NodeKind::Type || !is_free(self.graph, to) {
                    return None;
                } else if reach.own.insert(to) {
                    queue.push(to);
                }
            }
        }
        Some(reach)
    }

    fn is_available(&self, package: &str, target: &str) -> bool {
        let is_allowed = |prefix: &String| {
            let prefix = prefix.replace('/', "::");
            package
                .strip_prefix(prefix.as_str())
                .is_some_and(|rest| rest.is_empty() || rest.starts_with("::"))
        };
        self.allow.iter().any(is_allowed)
            || self.reached[target]
                .iter()
                .filter_map(|module| self.module_external.get(module))
                .any(|packages| packages.contains(package))
    }

    fn row(&self, node: usize, target: &str, reach: &Reach<'_>) -> Movable {
        let decl = &self.graph.nodes[node];
        let name = |&node: &usize| self.graph.short_name(node).to_owned();
        let used_by: BTreeSet<&str> = self.incoming[node]
            .iter()
            .map(|&from| self.graph.module(from))
            .collect();
        Movable {
            name: name(&node),
            file: self.graph.files[decl.file].path.clone(),
            line: decl.start_line,
            loc: decl.end_line + 1 - decl.start_line,
            module: self.graph.module(node).to_owned(),
            target: target.to_owned(),
            uses: reach
                .foreign
                .iter()
                .filter(|&&node| self.graph.module(node) == target)
                .map(name)
                .collect(),
            moves_along: reach
                .own
                .iter()
                .filter(|&&own| own != node)
                .map(name)
                .collect(),
            used_by: used_by.into_iter().map(str::to_owned).collect(),
            unresolved_count: reach
                .own
                .iter()
                .map(|&own| self.graph.unresolved[own])
                .sum(),
        }
    }
}

fn closure<'a>(
    module: &'a str,
    direct: &BTreeMap<&'a str, BTreeSet<&'a str>>,
) -> BTreeSet<&'a str> {
    let mut reached = BTreeSet::from([module]);
    let mut queue = vec![module];
    while let Some(module) = queue.pop() {
        for &next in direct.get(module).into_iter().flatten() {
            if reached.insert(next) {
                queue.push(next);
            }
        }
    }
    reached
}

impl MovableReport {
    pub(super) fn render_markdown(&self, limit: usize) -> String {
        let mut out = format!(
            "# Movable functions: {} ({} of {} judged)\n",
            self.root,
            self.movable.len(),
            self.candidate_count,
        );
        if self.unsupported_file_count > 0 {
            let _ = writeln!(
                out,
                "\n{} file(s) not read: `--movable` covers Go and Rust.",
                self.unsupported_file_count
            );
        }
        let stays = &self.stays;
        let _ = writeln!(
            out,
            "\nEverything these functions refer to is in the target module or in what it already \
             depends on, so moving them there adds no dependency. Candidates, not verdicts.\n\n\
             Left where they are: {} need a type of their own module, {} refer to no other module, \
             {} have no single target, {} would close a cycle, {} need an external package the \
             target does not (`--allow <PACKAGE>`).",
            stays.uses_own_types,
            stays.uses_no_other_module,
            stays.no_single_target,
            stays.target_depends_on_it,
            stays.external_package,
        );
        if self.movable.is_empty() {
            return out;
        }
        out.push_str(
            "\n| function | loc | target | uses there | moves along | used by | unresolved |\n\
             | --- | ---: | --- | --- | --- | ---: | ---: |\n",
        );
        for row in self.movable.iter().take(limit) {
            let _ = writeln!(
                out,
                "| `{}` ({}:{}) | {} | `{}` | {} | {} | {} module(s) | {} |",
                row.name,
                row.file,
                row.line,
                row.loc,
                row.target,
                render_backticked_list(&row.uses, LIST_CAP),
                render_backticked_list(&row.moves_along, LIST_CAP),
                row.used_by.len(),
                row.unresolved_count,
            );
        }
        let shown = self.movable.len().min(limit);
        render_overflow(&mut out, self.movable.len(), shown, "function(s)");
        out
    }
}
