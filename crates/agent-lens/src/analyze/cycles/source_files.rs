//! Cycles between source files, read twice: over every reference, and
//! over calls alone.
//!
//! A Go package is one node of the module graph however many files it
//! has, so a package whose files all need each other looks clean there.
//! The two readings say what kind of tangle it is. Files that depend on
//! each other only through the types and fields they share come apart by
//! moving state; files that also call each other in a circle have a real
//! control-flow cycle, and moving fields leaves it standing.
//!
//! `--without` answers the next question, what one cut would buy, by
//! dropping a file, a declaration or the references between two of them
//! and measuring again.

use std::collections::{BTreeMap, BTreeSet};
use std::fmt::Write as _;

use lens_domain::graph_algo::{WeightedEdge, condense, greedy_feedback_arcs};
use serde::Serialize;

use super::super::decl_graph::{DeclEdge, DeclGraph, DeclNode, NodeKind, RefKind};
use super::super::{AnalyzeRoots, AnalyzerError};

const SCHEMA_VERSION: u32 = 1;

/// Shared declarations and break suggestions listed per tangle in
/// markdown. The members are never cut.
const LIST_CAP: usize = 8;

/// Declarations named per break suggestion in markdown.
const NAME_CAP: usize = 4;

#[derive(Debug, Serialize)]
pub(super) struct Report {
    schema_version: u32,
    granularity: &'static str,
    root: String,
    file_count: usize,
    /// Scanned files in a language this granularity does not read.
    unsupported_file_count: usize,
    /// Calls and selectors that may hide a reference.
    ambiguous_call_count: usize,
    guessed_call_count: usize,
    untyped_selector_count: usize,
    sccs: Vec<Tangle>,
    summary: Summary,
    #[serde(skip_serializing_if = "Option::is_none")]
    what_if: Option<WhatIf>,
}

#[derive(Debug, PartialEq, Eq, Serialize)]
struct Summary {
    /// Groups of two or more files over every reference.
    scc_count: usize,
    largest: usize,
    /// The same over calls alone.
    call_scc_count: usize,
    largest_by_calls: usize,
}

/// What holds a tangle together.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "kebab-case")]
enum Reading {
    /// No call cycle at all.
    SharedState,
    /// A call cycle of at most half of the files.
    Mixed,
    /// A call cycle of more than half of the files.
    ControlFlow,
}

/// Files that all reach each other.
#[derive(Debug, Serialize)]
struct Tangle {
    size: usize,
    largest_by_calls: usize,
    reading: Reading,
    files: Vec<String>,
    /// The groups that stay cyclic when only calls count.
    call_cycles: Vec<Vec<String>>,
    /// References between distinct members, by kind.
    references: References,
    /// Declarations two or more other members refer to, most shared
    /// first.
    shared: Vec<SharedDeclaration>,
    /// Removing all of these breaks the tangle; cheapest first.
    break_suggestions: Vec<BreakSuggestion>,
}

#[derive(Debug, Default, Serialize)]
struct References {
    calls: usize,
    fields: usize,
    mentions: usize,
}

impl References {
    fn add(&mut self, edge: &DeclEdge) {
        match edge.kind {
            RefKind::Call => self.calls += edge.count,
            RefKind::Field => self.fields += edge.count,
            RefKind::Mention => self.mentions += edge.count,
        }
    }
}

#[derive(Debug, Serialize)]
struct SharedDeclaration {
    name: String,
    kind: &'static str,
    file: String,
    line: usize,
    /// Other member files that refer to it.
    used_by_files: usize,
}

#[derive(Debug, Serialize)]
struct BreakSuggestion {
    from: String,
    to: String,
    /// References from one file to the other.
    references: usize,
    /// The declarations they lead to.
    declarations: Vec<String>,
}

#[derive(Debug, Serialize)]
struct WhatIf {
    without: Vec<String>,
    /// References dropped, those inside one file included.
    removed_references: usize,
    summary: Summary,
    /// Sizes of the groups left, largest first.
    sizes: Vec<usize>,
}

impl Report {
    pub(super) fn build(
        graph: &DeclGraph,
        roots: &AnalyzeRoots,
        without: &[String],
    ) -> Result<Self, AnalyzerError> {
        let cuts = without
            .iter()
            .map(|cut| Cut::parse(cut, graph))
            .collect::<Result<Vec<_>, _>>()?;
        let groups = Groups::new(graph, &graph.edges);
        let what_if = (!cuts.is_empty()).then(|| {
            let kept: Vec<DeclEdge> = graph
                .edges
                .iter()
                .filter(|edge| !cuts.iter().any(|cut| cut.drops(edge)))
                .copied()
                .collect();
            let left = Groups::new(graph, &kept);
            WhatIf {
                without: without.to_vec(),
                removed_references: reference_count(&graph.edges) - reference_count(&kept),
                summary: left.summary(),
                sizes: left.all.iter().map(Vec::len).collect(),
            }
        });
        Ok(Self {
            schema_version: SCHEMA_VERSION,
            granularity: "source-file",
            root: roots.display(),
            file_count: graph.files.len(),
            unsupported_file_count: graph.unsupported_file_count,
            ambiguous_call_count: graph.ambiguous_call_count,
            guessed_call_count: graph.guessed_call_count,
            untyped_selector_count: graph.untyped_selector_count,
            summary: groups.summary(),
            sccs: groups
                .all
                .iter()
                .map(|members| Tangle::new(graph, members, &groups.by_calls))
                .collect(),
            what_if,
        })
    }
}

fn reference_count(edges: &[DeclEdge]) -> usize {
    edges.iter().map(|edge| edge.count).sum()
}

/// One `--without` argument.
enum Cut {
    /// Drop every reference to or from these declarations.
    Node(Vec<bool>),
    /// Drop the references from the first set to the second.
    Edge(Vec<bool>, Vec<bool>),
}

impl Cut {
    fn parse(text: &str, graph: &DeclGraph) -> Result<Self, AnalyzerError> {
        let side = |name: &str| {
            let name = name.trim();
            let selected = select(name, graph);
            if selected.contains(&true) {
                Ok(selected)
            } else {
                Err(AnalyzerError::CyclesWithoutNoMatch {
                    name: name.to_owned(),
                })
            }
        };
        match text.split_once("->") {
            Some((from, to)) => Ok(Self::Edge(side(from)?, side(to)?)),
            None => side(text).map(Self::Node),
        }
    }

    fn drops(&self, edge: &DeclEdge) -> bool {
        match self {
            Self::Node(nodes) => nodes[edge.from] || nodes[edge.to],
            Self::Edge(from, to) => from[edge.from] && to[edge.to],
        }
    }
}

/// The declarations of the file `name` is a path or a path suffix of,
/// or the ones called `name`.
fn select(name: &str, graph: &DeclGraph) -> Vec<bool> {
    let is_or_ends = |full: &str, separator: &str| {
        full.strip_suffix(name)
            .is_some_and(|rest| rest.is_empty() || rest.ends_with(separator))
    };
    let selects = |node: &DeclNode| {
        !name.is_empty()
            && (is_or_ends(&graph.files[node.file].path, "/")
                || is_or_ends(&node.qualified_name, "::"))
    };
    graph.nodes.iter().map(selects).collect()
}

/// The cyclic file groups under both readings, largest first.
struct Groups {
    all: Vec<Vec<usize>>,
    by_calls: Vec<Vec<usize>>,
}

impl Groups {
    fn new(graph: &DeclGraph, edges: &[DeclEdge]) -> Self {
        Self {
            all: cyclic_groups(graph, edges, |_| true),
            by_calls: cyclic_groups(graph, edges, |edge| edge.kind == RefKind::Call),
        }
    }

    fn summary(&self) -> Summary {
        Summary {
            scc_count: self.all.len(),
            largest: self.all.first().map_or(0, Vec::len),
            call_scc_count: self.by_calls.len(),
            largest_by_calls: self.by_calls.first().map_or(0, Vec::len),
        }
    }
}

fn cyclic_groups(
    graph: &DeclGraph,
    edges: &[DeclEdge],
    counts: impl Fn(&DeclEdge) -> bool,
) -> Vec<Vec<usize>> {
    let mut adjacency = vec![BTreeSet::new(); graph.files.len()];
    for edge in edges.iter().filter(|edge| counts(edge)) {
        let (from, to) = graph.file_pair(edge);
        if from != to {
            adjacency[from].insert(to);
        }
    }
    let adjacency: Vec<Vec<usize>> = adjacency
        .into_iter()
        .map(|targets| targets.into_iter().collect())
        .collect();
    let mut groups = condense(&adjacency).components;
    groups.retain(|members| members.len() >= 2);
    groups.sort_by(|a, b| b.len().cmp(&a.len()).then_with(|| a.cmp(b)));
    groups
}

impl Tangle {
    fn new(graph: &DeclGraph, members: &[usize], by_calls: &[Vec<usize>]) -> Self {
        let names = |files: &[usize]| -> Vec<String> {
            let path = |&file: &usize| graph.files[file].path.clone();
            files.iter().map(path).collect()
        };
        // A call cycle never leaves the tangle it is in.
        let call_cycles: Vec<&Vec<usize>> = by_calls
            .iter()
            .filter(|group| members.binary_search(&group[0]).is_ok())
            .collect();
        let largest_by_calls = call_cycles.first().map_or(0, |group| group.len());
        let edges = InnerEdges::new(graph, members);
        Self {
            size: members.len(),
            largest_by_calls,
            reading: match largest_by_calls {
                0 => Reading::SharedState,
                n if n * 2 > members.len() => Reading::ControlFlow,
                _ => Reading::Mixed,
            },
            files: names(members),
            call_cycles: call_cycles.into_iter().map(|group| names(group)).collect(),
            shared: edges.shared(graph),
            break_suggestions: edges.break_suggestions(graph, members),
            references: edges.references,
        }
    }
}

/// The references between distinct members of one tangle.
#[derive(Default)]
struct InnerEdges {
    references: References,
    /// Declaration to the other member files that refer to it.
    used_by: BTreeMap<usize, BTreeSet<usize>>,
    /// File pair to its reference count and the declarations named.
    pairs: BTreeMap<(usize, usize), (usize, BTreeSet<usize>)>,
}

impl InnerEdges {
    fn new(graph: &DeclGraph, members: &[usize]) -> Self {
        let mut inner = Self::default();
        for edge in &graph.edges {
            let (from, to) = graph.file_pair(edge);
            let is_member = |file| members.binary_search(&file).is_ok();
            if from == to || !is_member(from) || !is_member(to) {
                continue;
            }
            inner.references.add(edge);
            inner.used_by.entry(edge.to).or_default().insert(from);
            let pair = inner.pairs.entry((from, to)).or_default();
            pair.0 += edge.count;
            pair.1.insert(edge.to);
        }
        inner
    }

    fn shared(&self, graph: &DeclGraph) -> Vec<SharedDeclaration> {
        let mut shared: Vec<SharedDeclaration> = self
            .used_by
            .iter()
            .filter(|(_, files)| files.len() >= 2)
            .map(|(&node, files)| {
                let decl = &graph.nodes[node];
                SharedDeclaration {
                    name: graph.short_name(node).to_owned(),
                    kind: kind_name(decl.kind),
                    file: graph.files[decl.file].path.clone(),
                    line: decl.start_line,
                    used_by_files: files.len(),
                }
            })
            .collect();
        shared.sort_by_key(|decl| std::cmp::Reverse(decl.used_by_files));
        shared
    }

    fn break_suggestions(&self, graph: &DeclGraph, members: &[usize]) -> Vec<BreakSuggestion> {
        let local = |file: usize| members.partition_point(|&member| member < file);
        let pairs: Vec<_> = self.pairs.iter().collect();
        let weighted: Vec<WeightedEdge> = pairs
            .iter()
            .map(|&(&(from, to), &(weight, _))| WeightedEdge {
                from: local(from),
                to: local(to),
                weight,
            })
            .collect();
        let mut arcs = greedy_feedback_arcs(members.len(), &weighted);
        arcs.sort_by_key(|&arc| (weighted[arc].weight, *pairs[arc].0));
        arcs.into_iter()
            .map(|arc| {
                let (&(from, to), (references, declarations)) = pairs[arc];
                BreakSuggestion {
                    from: graph.files[from].path.clone(),
                    to: graph.files[to].path.clone(),
                    references: *references,
                    declarations: declarations
                        .iter()
                        .map(|&node| graph.short_name(node).to_owned())
                        .collect(),
                }
            })
            .collect()
    }
}

fn kind_name(kind: NodeKind) -> &'static str {
    match kind {
        NodeKind::Function => "function",
        NodeKind::Type => "type",
        NodeKind::Value => "value",
    }
}

pub(super) fn format_markdown(report: &Report) -> String {
    let summary = &report.summary;
    let mut out = format!(
        "# File cycles: {} ({} file(s), {})\n",
        report.root,
        report.file_count,
        summary_text(summary),
    );
    let blind = [
        (report.unsupported_file_count, "file(s) not Go or Rust"),
        (
            report.ambiguous_call_count,
            "call(s) with several possible targets",
        ),
        (report.guessed_call_count, "call(s) matched by name only"),
        (
            report.untyped_selector_count,
            "selector(s) on values of unknown type",
        ),
    ];
    let blind: Vec<String> = blind
        .iter()
        .filter(|(count, _)| *count > 0)
        .map(|(count, what)| format!("{count} {what}"))
        .collect();
    if !blind.is_empty() {
        let _ = writeln!(out, "\nNot counted as references: {}.", blind.join(", "));
    }
    if let Some(what_if) = &report.what_if {
        render_what_if(&mut out, summary, what_if);
    }
    if report.sccs.is_empty() {
        out.push_str("\n_No cycles between files._\n");
    }
    for tangle in &report.sccs {
        render_tangle(&mut out, tangle);
    }
    out
}

fn summary_text(summary: &Summary) -> String {
    format!(
        "{} tangle(s), largest {}; by calls alone {}, largest {}",
        summary.scc_count, summary.largest, summary.call_scc_count, summary.largest_by_calls,
    )
}

fn render_what_if(out: &mut String, before: &Summary, what_if: &WhatIf) {
    let without: Vec<String> = what_if
        .without
        .iter()
        .map(|cut| format!("`{cut}`"))
        .collect();
    let after = &what_if.summary;
    let _ = writeln!(
        out,
        "\n## Without {}\n\n- references removed: {}\n- largest: {} -> {}, by calls alone: {} -> {}",
        without.join(", "),
        what_if.removed_references,
        before.largest,
        after.largest,
        before.largest_by_calls,
        after.largest_by_calls,
    );
    if !what_if.sizes.is_empty() {
        let sizes: Vec<String> = what_if.sizes.iter().map(ToString::to_string).collect();
        let _ = writeln!(out, "- tangle sizes left: {}", sizes.join(", "));
    }
}

fn render_tangle(out: &mut String, tangle: &Tangle) {
    let reading = match tangle.reading {
        Reading::SharedState => "held by shared declarations, no call cycle",
        Reading::Mixed => "mostly shared declarations around a smaller call cycle",
        Reading::ControlFlow => "calls go round most of it",
    };
    let _ = writeln!(
        out,
        "\n## {} file(s), {} by calls alone: {reading}\n",
        tangle.size, tangle.largest_by_calls,
    );
    let _ = writeln!(out, "- files: {}", tangle.files.join(", "));
    for cycle in &tangle.call_cycles {
        let _ = writeln!(out, "- call cycle: {}", cycle.join(", "));
    }
    let References {
        calls,
        fields,
        mentions,
    } = tangle.references;
    let _ = writeln!(
        out,
        "- references: {calls} call(s), {fields} field use(s), {mentions} other"
    );
    if !tangle.shared.is_empty() {
        out.push_str("\nMost shared (candidates to move, or to split by field):\n");
        for decl in tangle.shared.iter().take(LIST_CAP) {
            let _ = writeln!(
                out,
                "- `{}` ({}, {}:{}): used by {} other file(s)",
                decl.name, decl.kind, decl.file, decl.line, decl.used_by_files,
            );
        }
        render_rest(out, tangle.shared.len());
    }
    let suggestions = &tangle.break_suggestions;
    let _ = writeln!(
        out,
        "\nBreak suggestions (advisory, cheapest first; all {} together leave no cycle):",
        suggestions.len(),
    );
    for cut in suggestions.iter().take(LIST_CAP) {
        let named = cut.declarations.iter().take(NAME_CAP).cloned();
        let mut named = named.collect::<Vec<_>>().join(", ");
        if cut.declarations.len() > NAME_CAP {
            let _ = write!(named, ", +{}", cut.declarations.len() - NAME_CAP);
        }
        let _ = writeln!(
            out,
            "- {} -> {}: {} reference(s) to {named}",
            cut.from, cut.to, cut.references,
        );
    }
    render_rest(out, suggestions.len());
}

fn render_rest(out: &mut String, total: usize) {
    if total > LIST_CAP {
        let _ = writeln!(out, "- +{} more in the JSON report", total - LIST_CAP);
    }
}
