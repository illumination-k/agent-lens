//! `analyze cohesion --seams` / `--extract`: what it would take to move
//! a set of functions, files or types out of their package.
//!
//! A cut takes along the fields only it uses. What it still needs of the
//! rest has to be passed in, and that is its width: functions, values
//! and the fields both sides use. A cut worth making takes many fields
//! through a narrow interface. The rest needing the cut is fine; the two
//! needing each other is a dependency cycle, which Go refuses to build.
//!
//! "The rest" is the package for Go and the crate for Rust: the unit a
//! dependency cycle is not allowed between.

use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};
use std::fmt::Write as _;

use lens_domain::{CommunityAlgorithm, CommunityEdge, CommunityNode, FieldRole, partition_nodes};
use serde::Serialize;
use serde_json::Value;

use super::super::call_graph::CallGraphBuilder;
use super::super::decl_graph::{DeclEdge, DeclGraph, NodeKind, RefKind};
use super::super::format::{render_backticked_list, render_overflow};
use super::super::jsonl::JsonlSink;
use super::super::runner::FilterConfig;
use super::super::type_state::{TypeState, join, last_segment, scan_state_files};
use super::super::{AnalyzeRoots, AnalyzerError};

const DEFAULT_TOP: usize = 20;
/// Names listed per markdown line.
const LIST_CAP: usize = 12;

#[derive(Debug, Serialize)]
pub(super) struct SeamReport {
    root: String,
    file_count: usize,
    /// Scanned files in a language this report does not read.
    unsupported_file_count: usize,
    /// Most fields taken out for the width first.
    seams: Vec<Seam>,
}

/// What a cut consists of.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "kebab-case")]
enum CutKind {
    File,
    /// Files the references cluster together.
    Community,
    /// The names `--extract` gave.
    Selection,
}

/// One cut, measured.
#[derive(Debug, Serialize)]
struct Seam {
    kind: CutKind,
    /// Files, or the names given.
    cut: Vec<String>,
    /// The package or crate it leaves.
    home: Vec<String>,
    function_count: usize,
    type_count: usize,
    value_count: usize,
    /// Fields of types that stay which only the cut uses.
    fields_out: Vec<MovableField>,
    /// Fields of types that stay which both sides use.
    shared_fields: Vec<SharedField>,
    /// What the cut uses of the rest. A type of which it only uses
    /// fields is left to the two lists above.
    outbound: Surface,
    /// Functions, values and shared fields the cut needs passed in.
    width: usize,
    /// What the rest uses of the cut.
    inbound: Surface,
    /// Fields of types in the cut which the rest uses.
    inbound_fields: Vec<String>,
    leaves_cycle: bool,
    /// The packages closing the cycle.
    cycle_through: Vec<String>,
}

#[derive(Debug, Default, Serialize)]
struct Surface {
    functions: Vec<String>,
    types: Vec<String>,
    values: Vec<String>,
}

#[derive(Debug, Serialize)]
struct MovableField {
    name: String,
    /// Functions of the rest that only set it when building the value.
    constructors_left: Vec<String>,
    /// Test functions touching it, left out of every other number.
    test_function_count: usize,
    /// Selectors of this name on values of unknown type: a use by the
    /// rest may be among them.
    unresolved_selector_count: usize,
}

#[derive(Debug, Serialize)]
struct SharedField {
    name: String,
    is_lock: bool,
    functions_in_cut: usize,
    functions_left: usize,
    written_in_cut: bool,
    written_left: bool,
}

impl SeamReport {
    pub(super) fn build(
        filter: &FilterConfig,
        roots: &AnalyzeRoots,
        extract: &[String],
    ) -> Result<Self, AnalyzerError> {
        let scan = scan_state_files(filter, roots)?;
        let types = join(&scan.files);
        let calls = CallGraphBuilder::from(&filter.path_filter());
        let graph = DeclGraph::from_scan(&calls, roots, &scan, &types)?;
        let corpus = Corpus::new(&graph, &types);
        let seams = if extract.is_empty() {
            corpus.candidates()
        } else {
            vec![corpus.selection(extract)?]
        };
        Ok(Self {
            root: roots.display(),
            file_count: graph.files.len(),
            unsupported_file_count: graph.unsupported_file_count,
            seams,
        })
    }
}

/// One field of a declared type, by the nodes that use it.
struct Field<'a> {
    owner: usize,
    name: &'a str,
    is_lock: bool,
    /// Production users outside construction, and whether each writes.
    users: BTreeMap<usize, bool>,
    constructors: Vec<usize>,
    test_functions: usize,
    unresolved_selectors: usize,
    /// Nodes of the types the field holds.
    holds: BTreeSet<usize>,
}

/// The declaration graph indexed for measuring many cuts: what one cut
/// costs depends on its own references, not on the corpus.
struct Corpus<'a> {
    graph: &'a DeclGraph,
    fields: Vec<Field<'a>>,
    /// Node to the fields it uses.
    uses: HashMap<usize, Vec<usize>>,
    /// Type node to its fields.
    fields_of: HashMap<usize, Vec<usize>>,
    /// Method node to its type's node.
    receiver: HashMap<usize, usize>,
    outgoing: Vec<Vec<usize>>,
    incoming: Vec<Vec<usize>>,
    /// Home to the homes it refers to, with the number of edges.
    homes: BTreeMap<&'a str, BTreeMap<&'a str, usize>>,
}

impl<'a> Corpus<'a> {
    fn new(graph: &'a DeclGraph, types: &'a [TypeState<'a>]) -> Self {
        let mut corpus = Self {
            graph,
            fields: Vec::new(),
            uses: HashMap::new(),
            fields_of: HashMap::new(),
            receiver: HashMap::new(),
            outgoing: vec![Vec::new(); graph.nodes.len()],
            incoming: vec![Vec::new(); graph.nodes.len()],
            homes: BTreeMap::new(),
        };
        let nodes: Vec<Option<usize>> = types.iter().map(|ty| graph.type_node(ty)).collect();
        for (ty, node) in types.iter().zip(&nodes) {
            if let Some(node) = *node {
                corpus.add_type(ty, node, &nodes);
            }
        }
        for (index, edge) in graph.edges.iter().enumerate() {
            if graph.nodes[edge.from].is_test || graph.nodes[edge.to].is_test {
                continue;
            }
            corpus.outgoing[edge.from].push(index);
            corpus.incoming[edge.to].push(index);
            let (from, to) = (graph.home(edge.from), graph.home(edge.to));
            if from != to {
                let targets = corpus.homes.entry(from).or_default();
                *targets.entry(to).or_default() += 1;
            }
        }
        corpus
    }

    fn add_type(&mut self, ty: &'a TypeState<'a>, node: usize, nodes: &[Option<usize>]) {
        for &id in &ty.methods {
            self.receiver.insert(self.graph.function_node(id), node);
        }
        for (index, decl) in ty.decl.fields.iter().enumerate() {
            let mut field = Field {
                owner: node,
                name: &decl.name,
                is_lock: decl.role != FieldRole::State,
                users: BTreeMap::new(),
                constructors: Vec::new(),
                test_functions: 0,
                unresolved_selectors: ty.unresolved_selectors[index],
                holds: ty.holds[index].iter().filter_map(|&ty| nodes[ty]).collect(),
            };
            let field_index = self.fields.len();
            for (&id, usage) in &ty.usage[index] {
                let user = self.graph.function_node(id);
                if self.graph.nodes[user].is_test {
                    field.test_functions += 1;
                } else if usage.uses_state() {
                    field.users.insert(user, usage.writes);
                    self.uses.entry(user).or_default().push(field_index);
                } else {
                    field.constructors.push(user);
                }
            }
            self.fields_of.entry(node).or_default().push(field_index);
            self.fields.push(field);
        }
    }

    /// The production declarations of each file.
    fn file_members(&self) -> Vec<Vec<usize>> {
        let mut members = vec![Vec::new(); self.graph.files.len()];
        for (index, node) in self.graph.nodes.iter().enumerate() {
            if !node.is_test {
                members[node.file].push(index);
            }
        }
        members
    }

    /// Every file and every cluster of files, where something is left
    /// behind to be cut from.
    fn candidates(&self) -> Vec<Seam> {
        let members = self.file_members();
        let mut home_files: BTreeMap<&str, usize> = BTreeMap::new();
        for file in &members {
            if let Some(&node) = file.first() {
                *home_files.entry(self.graph.home(node)).or_default() += 1;
            }
        }
        let files = (0..members.len()).map(|file| (CutKind::File, vec![file]));
        let communities = self.communities(&members);
        let communities = communities
            .into_iter()
            .filter(|files| files.len() >= 2)
            .map(|files| (CutKind::Community, files));
        let mut seams: Vec<Seam> = files
            .chain(communities)
            .filter_map(|(kind, files)| {
                let nodes = files.iter().flat_map(|&file| members[file].iter().copied());
                let nodes: HashSet<usize> = nodes.collect();
                let home = self.graph.home(*nodes.iter().next()?);
                let names = files.iter().map(|&f| self.graph.files[f].path.clone());
                (home_files[home] > files.len())
                    .then(|| self.measure(kind, names.collect(), &nodes))
            })
            .collect();
        seams.sort_by(|a, b| {
            let net = |seam: &Seam| seam.fields_out.len().cast_signed() - seam.width.cast_signed();
            net(b)
                .cmp(&net(a))
                .then_with(|| b.fields_out.len().cmp(&a.fields_out.len()))
                .then_with(|| a.leaves_cycle.cmp(&b.leaves_cycle))
                .then_with(|| b.function_count.cmp(&a.function_count))
                .then_with(|| a.cut.cmp(&b.cut))
        });
        seams
    }

    /// Files clustered by the references between them, home by home.
    fn communities(&self, members: &[Vec<usize>]) -> Vec<Vec<usize>> {
        let id = |file: usize| format!("{file:08}");
        let nodes: Vec<CommunityNode> = (0..members.len())
            .filter(|&file| !members[file].is_empty())
            .map(|file| CommunityNode::new(id(file), ""))
            .collect();
        let mut weights: BTreeMap<(usize, usize), usize> = BTreeMap::new();
        for &index in self.outgoing.iter().flatten() {
            let edge = &self.graph.edges[index];
            let (from, to) = self.graph.file_pair(edge);
            if from != to && self.graph.home(edge.from) == self.graph.home(edge.to) {
                *weights.entry((from, to)).or_default() += edge.count;
            }
        }
        let edges: Vec<CommunityEdge> = weights
            .into_iter()
            .map(|((a, b), weight)| {
                let weight = u32::try_from(weight).unwrap_or(u32::MAX);
                CommunityEdge::new(id(a), id(b), weight)
            })
            .collect();
        let partition = partition_nodes(&nodes, &edges, CommunityAlgorithm::Leiden, 1.0);
        let mut groups: BTreeMap<usize, Vec<usize>> = BTreeMap::new();
        for (file, group) in partition.community_of {
            groups
                .entry(group)
                .or_default()
                .extend(file.parse::<usize>().ok());
        }
        groups.into_values().collect()
    }

    fn selection(&self, names: &[String]) -> Result<Seam, AnalyzerError> {
        let mut cut = HashSet::new();
        for name in names {
            let selected = self.graph.select(name);
            let before = cut.len();
            cut.extend(
                (0..selected.len())
                    .filter(|&node| selected[node] && !self.graph.nodes[node].is_test),
            );
            if cut.len() == before && !selected.contains(&true) {
                return Err(AnalyzerError::DeclarationNoMatch {
                    flag: "--extract",
                    name: name.clone(),
                });
            }
        }
        Ok(self.measure(CutKind::Selection, names.to_vec(), &cut))
    }

    fn measure(&self, kind: CutKind, names: Vec<String>, cut: &HashSet<usize>) -> Seam {
        let homes: BTreeSet<&str> = cut.iter().map(|&node| self.graph.home(node)).collect();
        let count = |kind: NodeKind| {
            cut.iter()
                .filter(|&&node| self.graph.nodes[node].kind == kind)
                .count()
        };
        let touched = self.touched_fields(cut, &homes);
        let (out, shared): (Vec<usize>, Vec<usize>) = touched.into_iter().partition(|&field| {
            self.fields[field]
                .users
                .keys()
                .all(|user| cut.contains(user))
        });
        let out: BTreeSet<usize> = out.into_iter().collect();
        let outgoing = self.outgoing(cut);
        let incoming = self.incoming(cut, &out);
        let outbound: BTreeSet<usize> = outgoing
            .iter()
            .map(|edge| edge.to)
            .filter(|&node| homes.contains(self.graph.home(node)))
            .collect();
        let inbound = incoming.iter().map(|edge| edge.to).collect();
        let cycle_through = self.cycle_through(cut, &outgoing, &incoming, &shared);
        let outbound = self.surface(&outbound);
        Seam {
            kind,
            cut: names,
            home: homes.iter().map(|&home| home.to_owned()).collect(),
            function_count: count(NodeKind::Function),
            type_count: count(NodeKind::Type),
            value_count: count(NodeKind::Value),
            width: outbound.functions.len() + outbound.values.len() + shared.len(),
            outbound,
            inbound: self.surface(&inbound),
            inbound_fields: self.inbound_fields(cut),
            fields_out: out.iter().map(|&f| self.movable(f, cut)).collect(),
            shared_fields: shared.iter().map(|&f| self.shared(f, cut)).collect(),
            leaves_cycle: !cycle_through.is_empty(),
            cycle_through: cycle_through.into_iter().map(str::to_owned).collect(),
        }
    }

    /// Fields the cut uses of types it leaves behind.
    fn touched_fields(&self, cut: &HashSet<usize>, homes: &BTreeSet<&str>) -> BTreeSet<usize> {
        cut.iter()
            .filter_map(|node| self.uses.get(node))
            .flatten()
            .copied()
            .filter(|&field| {
                let owner = self.fields[field].owner;
                !cut.contains(&owner) && homes.contains(self.graph.home(owner))
            })
            .collect()
    }

    /// References the cut keeps to declarations outside it. A field use
    /// is weighed field by field instead, and a method names its
    /// receiver's type only because it is still a method of it.
    fn outgoing(&self, cut: &HashSet<usize>) -> Vec<&DeclEdge> {
        cut.iter()
            .flat_map(|&node| &self.outgoing[node])
            .map(|&edge| &self.graph.edges[edge])
            .filter(|edge| !cut.contains(&edge.to))
            .filter(|edge| {
                let foreign = self.graph.home(edge.from) != self.graph.home(edge.to);
                let is_receiver = self.receiver.get(&edge.from) == Some(&edge.to);
                foreign || (edge.kind != RefKind::Field && !is_receiver)
            })
            .collect()
    }

    /// References from outside the cut that stay. A struct names a type
    /// of the cut in its fields; once those fields move, it does not.
    fn incoming(&self, cut: &HashSet<usize>, out: &BTreeSet<usize>) -> Vec<&DeclEdge> {
        let moves_along = |edge: &DeclEdge| {
            let fields = self.fields_of.get(&edge.from).into_iter().flatten();
            let mut holding = fields
                .filter(|&&field| self.fields[field].holds.contains(&edge.to))
                .peekable();
            holding.peek().is_some() && holding.all(|field| out.contains(field))
        };
        cut.iter()
            .flat_map(|&node| &self.incoming[node])
            .map(|&edge| &self.graph.edges[edge])
            .filter(|edge| !cut.contains(&edge.from) && !moves_along(edge))
            .collect()
    }

    /// The homes that are reached from the cut and refer back to it.
    fn cycle_through(
        &self,
        cut: &HashSet<usize>,
        outgoing: &[&DeclEdge],
        incoming: &[&DeclEdge],
        shared: &[usize],
    ) -> BTreeSet<&'a str> {
        let taken = self.references_of(cut);
        let mut reached: BTreeSet<&'a str> = outgoing
            .iter()
            .map(|edge| self.graph.home(edge.to))
            .chain(
                shared
                    .iter()
                    .map(|&f| self.graph.home(self.fields[f].owner)),
            )
            .collect();
        let mut queue: Vec<&'a str> = reached.iter().copied().collect();
        while let Some(home) = queue.pop() {
            for (&next, &count) in self.homes.get(home).into_iter().flatten() {
                // A home keeps the references that did not leave with
                // the cut.
                let left = count - taken.get(&(home, next)).copied().unwrap_or(0);
                if left > 0 && reached.insert(next) {
                    queue.push(next);
                }
            }
        }
        incoming
            .iter()
            .map(|edge| self.graph.home(edge.from))
            .filter(|home| reached.contains(home))
            .collect()
    }

    /// References between homes with an end in the cut, by home pair.
    fn references_of(&self, cut: &HashSet<usize>) -> HashMap<(&str, &str), usize> {
        let edges: HashSet<usize> = cut
            .iter()
            .flat_map(|&node| self.outgoing[node].iter().chain(&self.incoming[node]))
            .copied()
            .collect();
        let mut taken = HashMap::new();
        for index in edges {
            let edge = &self.graph.edges[index];
            let pair = (self.graph.home(edge.from), self.graph.home(edge.to));
            *taken.entry(pair).or_default() += 1;
        }
        taken
    }

    fn surface(&self, nodes: &BTreeSet<usize>) -> Surface {
        let mut surface = Surface::default();
        for &node in nodes {
            let names = match self.graph.nodes[node].kind {
                NodeKind::Function => &mut surface.functions,
                NodeKind::Type => &mut surface.types,
                NodeKind::Value => &mut surface.values,
            };
            names.push(self.graph.short_name(node).to_owned());
        }
        surface
    }

    fn inbound_fields(&self, cut: &HashSet<usize>) -> Vec<String> {
        let own = cut.iter().filter_map(|node| self.fields_of.get(node));
        let used = own.flatten().filter(|&&field| {
            self.fields[field]
                .users
                .keys()
                .any(|user| !cut.contains(user))
        });
        let names: BTreeSet<String> = used.map(|&field| self.field_name(field)).collect();
        names.into_iter().collect()
    }

    fn field_name(&self, field: usize) -> String {
        let field = &self.fields[field];
        let owner = &self.graph.nodes[field.owner].qualified_name;
        format!("{}.{}", last_segment(owner), field.name)
    }

    fn movable(&self, index: usize, cut: &HashSet<usize>) -> MovableField {
        let field = &self.fields[index];
        let left = field.constructors.iter().filter(|node| !cut.contains(node));
        MovableField {
            name: self.field_name(index),
            constructors_left: left
                .map(|&node| self.graph.short_name(node).to_owned())
                .collect(),
            test_function_count: field.test_functions,
            unresolved_selector_count: field.unresolved_selectors,
        }
    }

    fn shared(&self, index: usize, cut: &HashSet<usize>) -> SharedField {
        let field = &self.fields[index];
        let side = |inside: bool| {
            field
                .users
                .iter()
                .filter(move |(user, _)| cut.contains(user) == inside)
        };
        SharedField {
            name: self.field_name(index),
            is_lock: field.is_lock,
            functions_in_cut: side(true).count(),
            functions_left: side(false).count(),
            written_in_cut: side(true).any(|(_, &writes)| writes),
            written_left: side(false).any(|(_, &writes)| writes),
        }
    }
}

/// One `seam` JSONL record per cut.
pub(super) fn records(report: &Value, sink: &mut JsonlSink) -> Result<(), AnalyzerError> {
    sink.push_all("seam", None, &report["seams"], &[])
}

impl SeamReport {
    pub(super) fn render_markdown(&self, top: Option<usize>) -> String {
        let mut out = format!(
            "# Seams: {} ({} file(s), {} cut(s) measured)\n",
            self.root,
            self.file_count,
            self.seams.len(),
        );
        if self.unsupported_file_count > 0 {
            let _ = writeln!(
                out,
                "\n{} file(s) not read: seams cover Go and Rust.",
                self.unsupported_file_count
            );
        }
        if let [seam] = self.seams.as_slice()
            && seam.kind == CutKind::Selection
        {
            seam.render(&mut out);
            return out;
        }
        let limit = top.unwrap_or(DEFAULT_TOP);
        let (state, rest): (Vec<&Seam>, Vec<&Seam>) = self
            .seams
            .iter()
            .partition(|seam| !seam.fields_out.is_empty());
        let clean: Vec<&Seam> = rest.into_iter().filter(|seam| !seam.leaves_cycle).collect();
        out.push_str(
            "\nCandidates, not verdicts. Width counts what the cut needs of the package it leaves: \
             functions, values and fields both sides use. Read one with `--extract <FILE>`.\n",
        );
        render_table(&mut out, "Cuts that take fields out", &state, limit);
        render_table(
            &mut out,
            "Cuts that take no field but leave no cycle",
            &clean,
            limit,
        );
        out
    }
}

fn render_table(out: &mut String, title: &str, seams: &[&Seam], limit: usize) {
    let _ = writeln!(out, "\n## {title} ({})\n", seams.len());
    if seams.is_empty() {
        out.push_str("_None._\n");
        return;
    }
    out.push_str(
        "| cut | functions taken | fields out | width | functions | values | shared fields | types named | used by rest | cycle |\n\
         | --- | ---: | ---: | ---: | ---: | ---: | ---: | ---: | ---: | --- |\n",
    );
    for seam in seams.iter().take(limit) {
        let used = seam.inbound.len() + seam.inbound_fields.len();
        let _ = writeln!(
            out,
            "| {} | {} | {} | {} | {} | {} | {} | {} | {used} | {} |",
            render_backticked_list(&seam.cut, 4),
            seam.function_count,
            seam.fields_out.len(),
            seam.width,
            seam.outbound.functions.len(),
            seam.outbound.values.len(),
            seam.shared_fields.len(),
            seam.outbound.types.len(),
            if seam.leaves_cycle { "yes" } else { "no" },
        );
    }
    render_overflow(out, seams.len(), seams.len().min(limit), "cut(s)");
}

impl Surface {
    fn len(&self) -> usize {
        self.functions.len() + self.types.len() + self.values.len()
    }

    fn render(&self, out: &mut String) {
        for (what, names) in [
            ("functions", &self.functions),
            ("values", &self.values),
            ("types", &self.types),
        ] {
            render_names(out, what, names);
        }
    }
}

fn render_names(out: &mut String, what: &str, names: &[String]) {
    if !names.is_empty() {
        let list = render_backticked_list(names, LIST_CAP);
        let _ = writeln!(out, "- {what} ({}): {list}", names.len());
    }
}

impl Seam {
    fn render(&self, out: &mut String) {
        let _ = writeln!(
            out,
            "\n## Extract {} from {}\n\n- takes {} function(s), {} type(s), {} value(s), {} field(s)\n\
             - width {}: what it needs passed in\n- {}",
            render_backticked_list(&self.cut, LIST_CAP),
            render_backticked_list(&self.home, LIST_CAP),
            self.function_count,
            self.type_count,
            self.value_count,
            self.fields_out.len(),
            self.width,
            if self.leaves_cycle {
                format!(
                    "leaves a dependency cycle through {}",
                    render_backticked_list(&self.cycle_through, LIST_CAP)
                )
            } else {
                "leaves no dependency cycle".to_owned()
            },
        );
        if !self.fields_out.is_empty() {
            out.push_str("\nFields only the cut uses:\n");
            for field in &self.fields_out {
                field.render(out);
            }
        }
        if !self.shared_fields.is_empty() {
            out.push_str("\nFields both sides use:\n");
            for field in &self.shared_fields {
                field.render(out);
            }
        }
        if self.outbound.len() > 0 {
            out.push_str("\nNeeds of the rest:\n");
            self.outbound.render(out);
        }
        if self.inbound.len() + self.inbound_fields.len() > 0 {
            out.push_str("\nUsed by the rest:\n");
            self.inbound.render(out);
            render_names(out, "fields", &self.inbound_fields);
        }
    }
}

impl MovableField {
    fn render(&self, out: &mut String) {
        let mut notes = Vec::new();
        if !self.constructors_left.is_empty() {
            let names = render_backticked_list(&self.constructors_left, 4);
            notes.push(format!("set when built by {names}"));
        }
        if self.test_function_count > 0 {
            notes.push(format!("touched by {} test(s)", self.test_function_count));
        }
        if self.unresolved_selector_count > 0 {
            notes.push(format!(
                "{} use(s) of that name on unknown types",
                self.unresolved_selector_count
            ));
        }
        let notes = if notes.is_empty() {
            String::new()
        } else {
            format!(": {}", notes.join("; "))
        };
        let _ = writeln!(out, "- `{}`{notes}", self.name);
    }
}

impl SharedField {
    fn render(&self, out: &mut String) {
        let writers = match (self.written_in_cut, self.written_left) {
            (true, true) => "both write",
            (true, false) => "only the cut writes",
            (false, true) => "only the rest writes",
            (false, false) => "neither writes",
        };
        let _ = writeln!(
            out,
            "- `{}`{}: {} function(s) in the cut, {} left; {writers}",
            self.name,
            if self.is_lock { " (lock)" } else { "" },
            self.functions_in_cut,
            self.functions_left,
        );
    }
}
