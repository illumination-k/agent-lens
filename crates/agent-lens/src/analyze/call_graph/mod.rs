//! Shared static call-graph substrate.
//!
//! Builds a per-function call graph for Rust / TypeScript / Python /
//! Go from the lens adapters' `FunctionShape` / `CallShape` /
//! `FunctionComplexity` facts. `analyze graph` serializes the
//! graph verbatim; the planned analyzer family (hubs, cycles, impact,
//! …) consumes the same [`CallGraph`] plus the traversal algorithms in
//! [`lens_domain::graph_algo`] instead of re-deriving the pipeline per analyzer.
//!
//! The graph is static and heuristic: no type inference, macro
//! expansion, cross-crate resolution, runtime timing, or git history
//! traversal is attempted here. For Go, the type-checked call graph the
//! Go toolchain prints can be read in instead ([`go_callgraph`]).

pub(crate) mod go_callgraph;
pub(crate) mod go_types;
#[cfg(test)]
mod metamorphic_tests;
pub(crate) mod model;
pub(crate) mod module_path;
pub(crate) mod resolve;

use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, PoisonError};

use lens_domain::{
    CallPosition, CallShape, FunctionComplexity, FunctionShape, InterfaceShape, ReExportShape,
    WrapperFinding,
};
use lens_rust::{CallIndexOptions, ValueReferenceShape};

use super::cargo_meta::CrateNameCache;
use super::index::{AnalysisIndex, SourceKey};
use super::{
    AnalyzePathFilter, AnalyzeRoots, AnalyzerError, DiffScope, LineRange, SourceFile, SourceLang,
    changed_line_ranges, collect_source_files, read_source, scan_files_par,
    skip_file_error_if_walked,
};
use go_callgraph::{GoCallgraph, TypedCallees};
use model::{
    CallGraphEdge, CallGraphNode, DelegationFacts, EdgeWeights, GraphLanguage,
    ModuleResolutionSummary, NodeVisibility, NodeWeights, Resolution, ResolutionCallCounts,
    ValueReference, node_id, node_local_name,
};
use resolve::{CallerIndex, Resolver};

/// The assembled call graph: deterministic node and edge orderings,
/// static degrees applied, per-module resolution confidence attached.
#[derive(Debug, Clone)]
pub(crate) struct CallGraph {
    /// Label of the (single) source language, or `"mixed"` /
    /// `"unknown"`.
    pub(crate) language: &'static str,
    pub(crate) nodes: Vec<CallGraphNode>,
    pub(crate) edges: Vec<CallGraphEdge>,
    pub(crate) module_summary: Vec<ModuleResolutionSummary>,
    /// Interface method sets declared in the scanned files. Empty
    /// unless the graph was built with
    /// [`CallGraphBuilder::with_interface_facts`]; only the Go adapter
    /// extracts them today.
    pub(crate) interfaces: Vec<InterfaceShape>,
    /// Places a function is named by path without being called — passed
    /// as a value or imported with `use` — that resolved to a node or to
    /// a candidate set. Empty unless the graph was built with
    /// [`CallGraphBuilder::with_value_reference_facts`]; only the Rust
    /// adapter extracts them today. They are deliberately not edges:
    /// naming a function is evidence that it must be visible from
    /// there, not that control flows into it.
    pub(crate) value_references: Vec<ValueReference>,
}

impl CallGraph {
    pub(crate) fn build(files: Vec<FileGraphInput>, argument_facts: bool) -> Self {
        let mut nodes = build_nodes(&files);
        let (mut edges, module_summary) = build_edges(&files, &nodes, argument_facts);
        let value_references = build_value_references(&files, &nodes);
        apply_static_degrees(&mut nodes, &edges);
        edges.sort_by(|a, b| {
            a.from
                .cmp(&b.from)
                .then_with(|| a.to.cmp(&b.to))
                .then_with(|| a.callee_name.cmp(&b.callee_name))
                .then_with(|| a.resolution.cmp(&b.resolution))
                .then_with(|| a.resolution_method.cmp(&b.resolution_method))
                .then_with(|| a.candidates.cmp(&b.candidates))
        });
        Self {
            language: graph_language_label(&files),
            nodes,
            edges,
            module_summary,
            value_references,
            interfaces: collect_interfaces(files),
        }
    }

    /// Map node ids to their index in `nodes`.
    pub(crate) fn node_index_by_id(&self) -> HashMap<&str, usize> {
        self.nodes
            .iter()
            .enumerate()
            .map(|(idx, node)| (node.id.as_str(), idx))
            .collect()
    }

    /// Adjacency over resolved edges only, by node index, neighbor
    /// lists sorted and deduplicated. This is the traversal substrate
    /// for [`lens_domain::graph_algo::condense`] / [`lens_domain::graph_algo::bfs`]; unresolved, ambiguous,
    /// and anonymous edges are invisible to it — consult
    /// [`CallGraphNode::outgoing_calls`] and
    /// [`CallGraph::module_summary`] for how much of the graph that
    /// hides.
    pub(crate) fn resolved_adjacency(&self) -> Vec<Vec<usize>> {
        let index_by_id = self.node_index_by_id();
        let mut adjacency: Vec<Vec<usize>> = vec![Vec::new(); self.nodes.len()];
        for edge in &self.edges {
            if edge.resolution != Resolution::Resolved {
                continue;
            }
            if let (Some(from), Some(to)) = (edge.from.as_deref(), edge.to.as_deref())
                && let (Some(&f), Some(&t)) = (index_by_id.get(from), index_by_id.get(to))
            {
                adjacency[f].push(t);
            }
        }
        for neighbors in &mut adjacency {
            neighbors.sort_unstable();
            neighbors.dedup();
        }
        adjacency
    }

    /// Reverse of [`Self::resolved_adjacency`], as distinct caller sets
    /// keyed by callee index: who *could be observed* calling each
    /// function. Self-recursion is excluded — a function is not its own
    /// caller for the purpose of "who needs this?" questions — and
    /// callees with no resolved caller are absent rather than present
    /// with an empty set, so `get` returning `None` and an empty set
    /// mean the same thing.
    ///
    /// Only resolved edges contribute, so a caller set is a lower bound:
    /// an ambiguous or unresolved call site is invisible here. Consult
    /// [`Self::module_summary`] for how much that hides.
    pub(crate) fn resolved_callers(&self) -> BTreeMap<usize, BTreeSet<usize>> {
        let index_by_id = self.node_index_by_id();
        let mut callers: BTreeMap<usize, BTreeSet<usize>> = BTreeMap::new();
        for edge in &self.edges {
            if edge.resolution != Resolution::Resolved {
                continue;
            }
            let (Some(&from), Some(&to)) = (
                edge.from.as_deref().and_then(|id| index_by_id.get(id)),
                edge.to.as_deref().and_then(|id| index_by_id.get(id)),
            ) else {
                continue;
            };
            if from != to {
                callers.entry(to).or_default().insert(from);
            }
        }
        callers
    }
}

/// Match a symbol against the graph: an exact node id wins outright
/// (ids are unique — the escape hatch out of any ambiguity); otherwise
/// every node whose `qualified_name` equals the symbol or ends with
/// `::<symbol>` matches. Matching on segment boundaries keeps `foo`
/// from matching `crate::buffoo`. Shared by every analyzer that takes a
/// `--symbol` / `--function` flag so the matching rules never diverge.
pub(crate) fn match_symbol(graph: &CallGraph, symbol: &str) -> Vec<usize> {
    if let Some(idx) = graph.nodes.iter().position(|node| node.id == symbol) {
        return vec![idx];
    }
    let suffix = format!("::{symbol}");
    graph
        .nodes
        .iter()
        .enumerate()
        .filter(|(_, node)| node.qualified_name == symbol || node.qualified_name.ends_with(&suffix))
        .map(|(idx, _)| idx)
        .collect()
}

/// Scans source trees into [`FileGraphInput`]s and assembles the
/// [`CallGraph`]. Shared by `analyze graph` and the analyzer
/// family so test/path filtering semantics stay identical everywhere.
///
/// `Eq`/`Hash` cover the whole configuration because a builder clone
/// paired with its root set is the [`AnalysisIndex`] key under which an
/// assembled graph is shared between analyzers.
#[derive(Debug, Default, Clone, PartialEq, Eq, Hash)]
pub(crate) struct CallGraphBuilder {
    only_tests: bool,
    exclude_tests: bool,
    delegation_facts: bool,
    interface_facts: bool,
    argument_facts: bool,
    value_reference_facts: bool,
    go_callgraph: Option<PathBuf>,
    path_filter: AnalyzePathFilter,
}

/// The plain graph over the files a filter leaves.
impl From<&AnalyzePathFilter> for CallGraphBuilder {
    fn from(filter: &AnalyzePathFilter) -> Self {
        let (only_tests, exclude_tests, exclude) = filter.parts();
        Self::new()
            .with_only_tests(only_tests)
            .with_exclude_tests(exclude_tests)
            .with_exclude_patterns(exclude.to_vec())
    }
}

impl CallGraphBuilder {
    pub(crate) fn new() -> Self {
        Self {
            only_tests: false,
            exclude_tests: false,
            delegation_facts: false,
            interface_facts: false,
            argument_facts: false,
            value_reference_facts: false,
            go_callgraph: None,
            path_filter: AnalyzePathFilter::new(),
        }
    }

    /// Attach [`DelegationFacts`] to every node. Off by default: the
    /// `pass_through` fact runs each language's thin-wrapper detector,
    /// which is one more parse per file than the graph itself needs.
    pub(crate) fn with_delegation_facts(mut self, delegation_facts: bool) -> Self {
        self.delegation_facts = delegation_facts;
        self
    }

    /// Collect [`CallGraph::interfaces`] from the scanned files. Off by
    /// default for the same reason as delegation facts: the extraction
    /// is one more parse per (Go) file, and only the visibility
    /// analyzer reads the result.
    pub(crate) fn with_interface_facts(mut self, interface_facts: bool) -> Self {
        self.interface_facts = interface_facts;
        self
    }

    /// Attach per-call-site [`model::CallSiteFacts`] to every edge. Off
    /// by default: the adapters extract argument shapes during their one
    /// parse either way, but copying them onto edges holds every
    /// argument list of the workspace in the assembled graph, and only
    /// the parameters analyzer reads them.
    pub(crate) fn with_argument_facts(mut self, argument_facts: bool) -> Self {
        self.argument_facts = argument_facts;
        self
    }

    /// Collect [`CallGraph::value_references`] from the scanned files.
    /// Off by default for the same reason as interface facts: the
    /// extraction is one more parse per (Rust) file, and only the
    /// visibility analyzer reads the result.
    pub(crate) fn with_value_reference_facts(mut self, value_reference_facts: bool) -> Self {
        self.value_reference_facts = value_reference_facts;
        self
    }

    /// Resolve Go calls with the `callgraph` output at this path — see
    /// [`go_callgraph`].
    pub(crate) fn with_go_callgraph(mut self, path: Option<PathBuf>) -> Self {
        self.go_callgraph = path;
        self
    }

    pub(crate) fn with_only_tests(mut self, only_tests: bool) -> Self {
        self.only_tests = only_tests;
        self.path_filter = self.path_filter.with_only_tests(only_tests);
        self
    }

    pub(crate) fn with_exclude_tests(mut self, exclude_tests: bool) -> Self {
        self.exclude_tests = exclude_tests;
        self.path_filter = self.path_filter.with_exclude_tests(exclude_tests);
        self
    }

    pub(crate) fn with_exclude_patterns(mut self, exclude: Vec<String>) -> Self {
        self.path_filter = self.path_filter.with_exclude_patterns(exclude);
        self
    }

    /// The filter as configured.
    pub(crate) fn path_filter(&self) -> &AnalyzePathFilter {
        &self.path_filter
    }

    /// File-collection variant of the path filter: with `--only-tests`
    /// the path-level test filter is disabled here so non-test files
    /// containing test functions are still scanned, and the test
    /// restriction is applied per function instead.
    ///
    /// Exposed to the crate so an analyzer that walks the corpus itself
    /// *and* consumes the graph — `search` — can scan exactly the file
    /// set the graph will see, instead of maintaining a second filter
    /// that can drift from this one.
    pub(crate) fn collection_filter(&self) -> AnalyzePathFilter {
        if self.only_tests {
            self.path_filter.clone().with_only_tests(false)
        } else {
            self.path_filter.clone()
        }
    }

    /// Changed line ranges (`git diff -U0`) under `scope` for every
    /// source file the graph would scan, keyed by the display path used
    /// in [`CallGraphNode::file`]. Files with no changes are absent.
    /// Uses the same collection filter as [`Self::build`] so diff-seeded
    /// analyzers see exactly the graph's file set.
    pub(crate) fn changed_line_ranges_by_display_path(
        &self,
        roots: &AnalyzeRoots,
        scope: &DiffScope,
    ) -> Result<BTreeMap<String, Vec<LineRange>>, AnalyzerError> {
        let filter = self.collection_filter().compile(roots.base())?;
        let mut out = BTreeMap::new();
        for source_file in collect_source_files(roots, &filter)? {
            let ranges = changed_line_ranges(&source_file.path, scope);
            if !ranges.is_empty() {
                out.insert(source_file.display_path, ranges);
            }
        }
        Ok(out)
    }

    /// Build the graph, sharing the result through the active
    /// [`AnalysisIndex`] when one is installed: two analyzers with the
    /// same configuration and roots then assemble the graph once. The
    /// per-file extractions inside [`Self::scan_file`] go through the
    /// index too, so even builds that differ only in a fact flag
    /// (delegation, interfaces) re-parse nothing.
    ///
    /// Returned behind an `Arc` so a shared graph is handed out without
    /// cloning its node and edge tables; analyzers only ever read it.
    pub(crate) fn build(&self, roots: &AnalyzeRoots) -> Result<Arc<CallGraph>, AnalyzerError> {
        match AnalysisIndex::active() {
            // Keyed by the builder's whole configuration plus the root
            // set: two analyzers build the same graph exactly when both
            // halves agree.
            Some(index) => {
                index.memoize_typed((self.clone(), roots.clone()), || self.build_uncached(roots))
            }
            None => self.build_uncached(roots).map(Arc::new),
        }
    }

    fn build_uncached(&self, roots: &AnalyzeRoots) -> Result<CallGraph, AnalyzerError> {
        let go_callgraph = self
            .go_callgraph
            .as_deref()
            .map(GoCallgraph::load)
            .transpose()?;
        let filter = self.collection_filter().compile(roots.base())?;
        let sources: Vec<SourceFile> = collect_source_files(roots, &filter)?
            .into_iter()
            .filter(|source_file| graphed_language(&source_file.path))
            .collect();
        // Scanning parses every file, so it fans out across rayon
        // workers; `scan_files_par` keeps input order, so the graph — and
        // the error a bad file produces — match a sequential walk's.
        let crate_cache = Mutex::new(CrateNameCache::new());
        // One resolver for the whole scan: it caches every manifest and
        // tsconfig it reads, and TS/JS imports resolve through it.
        let ts_resolver = sources
            .iter()
            .any(|file| {
                matches!(
                    SourceLang::from_path(&file.path),
                    Some(SourceLang::TypeScript(_))
                )
            })
            .then(|| lens_ts::ModuleResolver::new(roots.base()));
        // A walked file that fails to parse is dropped from the graph
        // with a warning instead of failing the build, so one file of
        // too-new syntax cannot take down every call-graph analyzer.
        let files = scan_files_par(&sources, |source_file| {
            self.scan_file(
                roots.base(),
                source_file,
                filter.is_test_path(&source_file.path),
                &crate_cache,
                ts_resolver.as_ref(),
            )
        })?;
        let files = attach_macro_generated_methods(files, |f, path_is_test| {
            self.includes_function(f, path_is_test)
        });
        let mut files = go_types::bind_go_receiver_calls(files);
        if let Some(go_callgraph) = go_callgraph {
            go_callgraph.attach(&mut files);
        }
        Ok(CallGraph::build(files, self.argument_facts))
    }

    /// Hand every source file the graph would scan to `visit`, as its
    /// display path (the spelling [`CallGraphNode::file`] uses) and its
    /// text.
    ///
    /// The text is read a second time rather than kept from
    /// [`Self::build`]: only the reachability analyzer wants it, and
    /// holding every file of a workspace in memory to spare it one
    /// re-read would be paid for by every other analyzer. Returns the
    /// number of files visited.
    pub(crate) fn visit_source_texts(
        &self,
        roots: &AnalyzeRoots,
        mut visit: impl FnMut(&str, &str),
    ) -> Result<usize, AnalyzerError> {
        let filter = self.collection_filter().compile(roots.base())?;
        let mut visited = 0;
        for source_file in collect_source_files(roots, &filter)? {
            if !graphed_language(&source_file.path) {
                continue;
            }
            // Same policy as the build: a walked file that cannot be read
            // was dropped from the graph, so it has no text to hand over.
            let read = read_source(&source_file.path);
            let Some((_, source)) = skip_file_error_if_walked(&source_file, read)? else {
                continue;
            };
            visit(&source_file.display_path, &source);
            visited += 1;
        }
        Ok(visited)
    }

    fn scan_file(
        &self,
        root: &Path,
        file: &SourceFile,
        path_is_test: bool,
        crate_cache: &Mutex<CrateNameCache>,
        ts_resolver: Option<&lens_ts::ModuleResolver>,
    ) -> Result<FileGraphInput, AnalyzerError> {
        let (lang, source) = read_source(&file.path)?;
        let language =
            lang.graph_language()
                .ok_or_else(|| AnalyzerError::UnsupportedExtension {
                    path: file.path.clone(),
                })?;
        let crate_info = match lang {
            SourceLang::Rust => Some(
                crate_cache
                    .lock()
                    .unwrap_or_else(PoisonError::into_inner)
                    .lookup(&file.path),
            ),
            _ => None,
        };
        let module = module_path::module_path_for(root, file, lang, crate_info.as_ref(), &source);
        // Every fact below sits behind an `Arc` so a fact served from
        // the analysis index is shared, not deep-cloned. The test
        // filter therefore becomes the `included` mask instead of a
        // `retain` on an owned list.
        let functions = extract_function_shapes(lang, &source, &module)?;
        let included = functions
            .iter()
            .map(|f| self.includes_function(f, path_is_test))
            .collect();
        let module_of = |path: &Path| module_path::ts_module_path_for_path(root, path);
        let ts_imports = ts_resolver.map(|resolver| lens_ts::ImportContext {
            file: &file.path,
            resolver,
            module_of: &module_of,
        });
        let origin = ImportOrigin {
            ts: ts_imports.as_ref(),
            python_package_init: matches!(lang, SourceLang::Python)
                && file
                    .path
                    .file_name()
                    .is_some_and(|name| name == "__init__.py"),
        };
        // Go reads the package-level type facts in the same parse as the
        // calls; every other language has none.
        let (calls, go_type_facts) = match lang {
            SourceLang::Go => {
                let shared = extract_go_calls_and_types(&source, &module)?;
                (Arc::clone(&shared.0), Some(Arc::clone(&shared.1)))
            }
            _ => (
                extract_call_shapes(lang, &source, &module, !self.exclude_tests, origin)?,
                None,
            ),
        };
        // Complexity (node weights) and wrapper findings (delegation
        // facts) are the same facts `analyze complexity` and `analyze
        // wrapper` report, so both go through the shared index helpers.
        let complexity = super::index::shared_complexity_units(lang, &source)?;
        let wrappers = self
            .delegation_facts
            .then(|| super::index::shared_wrapper_findings(lang, &source))
            .transpose()?;
        let interfaces = (self.interface_facts && matches!(lang, SourceLang::Go))
            .then(|| extract_interfaces(lang, &source, &module))
            .transpose()?
            .unwrap_or_default();
        let macro_facts = matches!(lang, SourceLang::Rust)
            .then(|| extract_macro_facts(lang, &source, &module))
            .transpose()?;
        let re_exports = match lang {
            SourceLang::TypeScript(_) | SourceLang::Python => {
                extract_re_exports(lang, &source, &module, origin)?
            }
            SourceLang::Rust | SourceLang::Go | SourceLang::Quint => Arc::default(),
        };
        let value_references = (self.value_reference_facts && matches!(lang, SourceLang::Rust))
            .then(|| extract_value_references(lang, &source, &module, !self.exclude_tests))
            .transpose()?
            .unwrap_or_default();

        Ok(FileGraphInput {
            file: file.display_path.clone(),
            language,
            module,
            path_is_test,
            functions,
            included,
            calls,
            complexity,
            wrappers,
            interfaces,
            macro_facts,
            value_references,
            go_type_facts,
            re_exports,
            canonical_path: self
                .go_callgraph
                .as_ref()
                .filter(|_| matches!(lang, SourceLang::Go))
                .and_then(|_| std::fs::canonicalize(&file.path).ok()),
            typed_callees: BTreeMap::new(),
        })
    }

    fn includes_function(&self, f: &FunctionShape, path_is_test: bool) -> bool {
        let is_test = f.is_test || path_is_test;
        if self.only_tests {
            return is_test;
        }
        if self.exclude_tests {
            return !is_test;
        }
        true
    }
}

/// Generate the three path/test filter builders every call-graph
/// analyzer exposes, forwarding to a [`CallGraphBuilder`]-typed field.
/// The per-analyzer copies differed only in their doc comments, which the
/// macro takes as arguments so an analyzer can still explain what the
/// flag means for its particular report:
///
/// ```ignore
/// delegate_call_graph_builders! {
///     builder,
///     /// Test functions are never audited, so this leaves nothing to report.
///     only_tests,
///     exclude_tests,
/// }
/// ```
///
/// Analyzers that also need a flag's value at report time (to phrase
/// the output differently, say) name the field to mirror it into:
/// `only_tests => only_tests`.
macro_rules! delegate_call_graph_builders {
    (
        $field:ident,
        $(#[$only_tests_doc:meta])* only_tests $(=> $only_tests_mirror:ident)?,
        $(#[$exclude_tests_doc:meta])* exclude_tests $(=> $exclude_tests_mirror:ident)?,
    ) => {
        $(#[$only_tests_doc])*
        pub fn with_only_tests(mut self, only_tests: bool) -> Self {
            $(self.$only_tests_mirror = only_tests;)?
            self.$field = self.$field.with_only_tests(only_tests);
            self
        }

        $(#[$exclude_tests_doc])*
        pub fn with_exclude_tests(mut self, exclude_tests: bool) -> Self {
            $(self.$exclude_tests_mirror = exclude_tests;)?
            self.$field = self.$field.with_exclude_tests(exclude_tests);
            self
        }

        pub fn with_exclude_patterns(mut self, exclude: Vec<String>) -> Self {
            self.$field = self.$field.with_exclude_patterns(exclude);
            self
        }

        /// Resolve Go calls with the output of `callgraph` at this path.
        pub fn with_go_callgraph(mut self, path: Option<std::path::PathBuf>) -> Self {
            self.$field = self.$field.with_go_callgraph(path);
            self
        }
    };
}

pub(crate) use delegate_call_graph_builders;

/// Whether the file's extension maps to a language the graph is built
/// from. Other supported extensions exist (the per-file analyzers read
/// them), so this is the graph's own narrower gate.
fn graphed_language(path: &Path) -> bool {
    SourceLang::from_path(path).is_some_and(|lang| lang.graph_language().is_some())
}

fn parse_err<E>(e: E) -> AnalyzerError
where
    E: std::error::Error + Send + Sync + 'static,
{
    AnalyzerError::Parse(Box::new(e))
}

// Each extraction below consults the active [`AnalysisIndex`] before
// parsing, keyed by the source *content*, so any two graph builds — and
// the per-file analyzers that extract the same facts — share one parse
// per file however their configurations differ. Without an active
// index they are plain extractions.

fn extract_function_shapes(
    lang: SourceLang,
    source: &str,
    module: &str,
) -> Result<Arc<Vec<FunctionShape>>, AnalyzerError> {
    match AnalysisIndex::active() {
        Some(index) => index.function_shapes(SourceKey::new(lang, source), module, || {
            extract_function_shapes_uncached(lang, source, module)
        }),
        None => extract_function_shapes_uncached(lang, source, module).map(Arc::new),
    }
}

fn extract_function_shapes_uncached(
    lang: SourceLang,
    source: &str,
    module: &str,
) -> Result<Vec<FunctionShape>, AnalyzerError> {
    super::dispatch_lens!(lang, source, extract_function_shapes_with_module, module)
        .map_err(AnalyzerError::Parse)
}

/// Where a file's imports lead, beyond its module path: the TS/JS
/// resolver context, and whether a Python file is a package's
/// `__init__.py`. Both follow from the file's path, which the module
/// path already names, so neither needs a place in an index key.
#[derive(Clone, Copy)]
struct ImportOrigin<'c> {
    ts: Option<&'c lens_ts::ImportContext<'c>>,
    python_package_init: bool,
}

fn extract_call_shapes(
    lang: SourceLang,
    source: &str,
    module: &str,
    include_cfg_test_blocks: bool,
    origin: ImportOrigin<'_>,
) -> Result<Arc<Vec<CallShape>>, AnalyzerError> {
    let extract =
        || extract_call_shapes_uncached(lang, source, module, include_cfg_test_blocks, origin);
    match AnalysisIndex::active() {
        Some(index) => index.call_shapes(
            SourceKey::new(lang, source),
            module,
            include_cfg_test_blocks,
            extract,
        ),
        None => extract().map(Arc::new),
    }
}

fn extract_call_shapes_uncached(
    lang: SourceLang,
    source: &str,
    module: &str,
    include_cfg_test_blocks: bool,
    origin: ImportOrigin<'_>,
) -> Result<Vec<CallShape>, AnalyzerError> {
    match lang {
        SourceLang::Rust => lens_rust::extract_call_shapes_with_module(
            source,
            CallIndexOptions {
                include_cfg_test_blocks,
            },
            module,
        )
        .map_err(parse_err),
        SourceLang::TypeScript(dialect) => match origin.ts {
            Some(imports) => {
                lens_ts::extract_call_shapes_with_imports(source, dialect, module, imports)
            }
            None => lens_ts::extract_call_shapes_with_module(source, dialect, module),
        }
        .map_err(parse_err),
        SourceLang::Python => {
            lens_py::extract_call_shapes(source, module, origin.python_package_init)
                .map_err(parse_err)
        }
        SourceLang::Go => {
            lens_golang::extract_call_shapes_with_module(source, module).map_err(parse_err)
        }
        // Not a graphed language ([`graphed_language`]): no file reaches here.
        SourceLang::Quint => Ok(Vec::new()),
    }
}

/// Re-exports of one file, for the languages whose modules forward
/// names (TypeScript barrels, Python packages); empty for the others,
/// which [`CallGraphBuilder::scan_file`] does not ask.
fn extract_re_exports(
    lang: SourceLang,
    source: &str,
    module: &str,
    origin: ImportOrigin<'_>,
) -> Result<Arc<Vec<ReExportShape>>, AnalyzerError> {
    let extract = || match lang {
        SourceLang::TypeScript(dialect) => {
            lens_ts::extract_re_exports(source, dialect, module, origin.ts).map_err(parse_err)
        }
        SourceLang::Python => {
            lens_py::extract_re_exports(source, module, origin.python_package_init)
                .map_err(parse_err)
        }
        SourceLang::Rust | SourceLang::Go | SourceLang::Quint => Ok(Vec::new()),
    };
    match AnalysisIndex::active() {
        Some(index) => index.memoize_typed(
            ReExportKey {
                source: SourceKey::new(lang, source),
                module: module.to_owned(),
            },
            extract,
        ),
        None => extract().map(Arc::new),
    }
}

/// [`AnalysisIndex`] key of [`extract_re_exports`]: a type of its own so
/// the typed table is not shared with another fact.
#[derive(PartialEq, Eq, Hash)]
struct ReExportKey {
    source: SourceKey,
    module: String,
}

/// `macro_rules!` templates and `impl`-item macro invocations for one
/// Rust file.
fn extract_macro_facts(
    lang: SourceLang,
    source: &str,
    module: &str,
) -> Result<Arc<lens_rust::MacroFacts>, AnalyzerError> {
    let extract = || lens_rust::extract_macro_facts_with_module(source, module).map_err(parse_err);
    match AnalysisIndex::active() {
        Some(index) => index.macro_facts(SourceKey::new(lang, source), module, extract),
        None => extract().map(Arc::new),
    }
}

/// Give every file the methods its `impl` blocks gain through a macro
/// invocation, so a call to one lands on its own node instead of being
/// handed by name to a same-named method of another type.
///
/// The names come from the invocation's own `fn <name>` tokens and from
/// every workspace `macro_rules!` of the invoked name whose transcriber
/// writes `fn <name>` out (see [`lens_rust::ImplMacroCall`]). Templates
/// are joined by macro name alone, since the graph does not resolve macro
/// paths; two macros sharing a name contribute the union of their
/// methods. A generated name that the file already defines for the same
/// owner is skipped.
fn attach_macro_generated_methods(
    mut files: Vec<FileGraphInput>,
    includes: impl Fn(&FunctionShape, bool) -> bool,
) -> Vec<FileGraphInput> {
    let mut templates: HashMap<&str, Vec<String>> = HashMap::new();
    for facts in files.iter().filter_map(|file| file.macro_facts.as_deref()) {
        for template in &facts.templates {
            templates
                .entry(template.name.as_str())
                .or_default()
                .extend(template.generated_fns.iter().cloned());
        }
    }
    let generated: Vec<Vec<FunctionShape>> = files
        .iter()
        .map(|file| {
            let Some(facts) = file.macro_facts.as_deref() else {
                return Vec::new();
            };
            let defined: HashSet<&str> = file
                .functions
                .iter()
                .filter_map(|f| f.qualified_name.known_value().map(String::as_str))
                .collect();
            facts
                .impl_calls
                .iter()
                .flat_map(|call| {
                    let template_fns = templates
                        .get(call.macro_name.as_str())
                        .map_or(&[][..], Vec::as_slice);
                    call.generated_function_shapes(template_fns)
                })
                .filter(|shape| {
                    shape
                        .qualified_name
                        .known_value()
                        .is_none_or(|name| !defined.contains(name.as_str()))
                })
                .collect()
        })
        .collect();
    for (file, shapes) in files.iter_mut().zip(generated) {
        if shapes.is_empty() {
            continue;
        }
        file.included
            .extend(shapes.iter().map(|f| includes(f, file.path_is_test)));
        let mut functions = file.functions.as_ref().clone();
        functions.extend(shapes);
        file.functions = Arc::new(functions);
    }
    files
}

/// Call shapes and package-level type facts of one Go file, from one
/// parse. The pair keeps a typed table of the active index (no other fact
/// has this value type) instead of the call-shape table.
fn extract_go_calls_and_types(
    source: &str,
    module: &str,
) -> Result<Arc<GoCallsAndTypes>, AnalyzerError> {
    let extract = || {
        lens_golang::extract_call_shapes_and_type_facts_with_module(source, module)
            .map(|(calls, facts)| (Arc::new(calls), Arc::new(facts)))
            .map_err(parse_err)
    };
    let Some(index) = AnalysisIndex::active() else {
        return extract().map(Arc::new);
    };
    index.memoize_typed(
        (SourceKey::new(SourceLang::Go, source), module.to_owned()),
        extract,
    )
}

type GoCallsAndTypes = (Arc<Vec<CallShape>>, Arc<lens_golang::GoTypeFacts>);

/// Interface method sets for one (Go) file. Only collected when the
/// builder was asked for interface facts.
fn extract_interfaces(
    lang: SourceLang,
    source: &str,
    module: &str,
) -> Result<Arc<Vec<InterfaceShape>>, AnalyzerError> {
    match AnalysisIndex::active() {
        Some(index) => index.interface_shapes(SourceKey::new(lang, source), module, || {
            extract_interfaces_uncached(source, module)
        }),
        None => extract_interfaces_uncached(source, module).map(Arc::new),
    }
}

fn extract_interfaces_uncached(
    source: &str,
    module: &str,
) -> Result<Vec<InterfaceShape>, AnalyzerError> {
    lens_golang::extract_interface_shapes_with_module(source, module).map_err(parse_err)
}

/// Value references for one (Rust) file. Only collected when the
/// builder was asked for value-reference facts.
fn extract_value_references(
    lang: SourceLang,
    source: &str,
    module: &str,
    include_cfg_test_blocks: bool,
) -> Result<Arc<Vec<ValueReferenceShape>>, AnalyzerError> {
    let extract = || {
        lens_rust::extract_value_reference_shapes_with_module(
            source,
            CallIndexOptions {
                include_cfg_test_blocks,
            },
            module,
        )
        .map_err(parse_err)
    };
    match AnalysisIndex::active() {
        Some(index) => index.memoize_typed(
            ValueReferenceKey {
                source: SourceKey::new(lang, source),
                module: module.to_owned(),
                include_cfg_test_blocks,
            },
            extract,
        ),
        None => extract().map(Arc::new),
    }
}

/// Index key of one file's value references; its own type so the typed
/// table it names is shared with no other fact.
#[derive(PartialEq, Eq, Hash)]
struct ValueReferenceKey {
    source: SourceKey,
    module: String,
    include_cfg_test_blocks: bool,
}

/// Everything the graph needs from one scanned source file.
///
/// The fact lists sit behind `Arc`s because they may be shared with the
/// [`AnalysisIndex`] (and through it with other builds and analyzers);
/// the graph only reads them. What is build-specific — which functions
/// the test filter admits — lives in the parallel `included` mask.
pub(crate) struct FileGraphInput {
    pub(crate) file: String,
    pub(crate) language: GraphLanguage,
    /// Base module path of the file (functions may live in nested
    /// inline modules below it).
    pub(crate) module: String,
    pub(crate) path_is_test: bool,
    pub(crate) functions: Arc<Vec<FunctionShape>>,
    /// Parallel to `functions`: whether the builder's test filter
    /// admits each one as a graph node.
    pub(crate) included: Vec<bool>,
    pub(crate) calls: Arc<Vec<CallShape>>,
    pub(crate) complexity: Arc<Vec<FunctionComplexity>>,
    /// Thin-wrapper findings for this file, or `None` when delegation
    /// facts were not requested.
    pub(crate) wrappers: Option<Arc<Vec<WrapperFinding>>>,
    /// Interface declarations in this file. Empty unless interface
    /// facts were requested (and the language extracts them).
    pub(crate) interfaces: Arc<Vec<InterfaceShape>>,
    /// `macro_rules!` templates and `impl`-item macro invocations (Rust
    /// only), joined across files by [`attach_macro_generated_methods`].
    pub(crate) macro_facts: Option<Arc<lens_rust::MacroFacts>>,
    /// Paths naming an item without calling it, shaped as calls. Empty
    /// unless value-reference facts were requested (and the language
    /// extracts them).
    pub(crate) value_references: Arc<Vec<ValueReferenceShape>>,
    /// Package-level type declarations (Go only), joined across files by
    /// [`go_types::bind_go_receiver_calls`].
    pub(crate) go_type_facts: Option<Arc<lens_golang::GoTypeFacts>>,
    /// Names this file exposes on behalf of other modules (TypeScript
    /// barrels, Python package imports), followed across files when a
    /// call's binding names no node.
    pub(crate) re_exports: Arc<Vec<ReExportShape>>,
    /// The file as the Go toolchain names it. Only set for a Go file when
    /// a Go callgraph is joined.
    pub(crate) canonical_path: Option<PathBuf>,
    /// What the Go toolchain says each call reaches, filled by
    /// [`GoCallgraph::attach`]. Takes precedence over the resolver.
    pub(crate) typed_callees: BTreeMap<CallPosition, TypedCallees>,
}

impl SourceLang {
    /// The call-graph language of a source language, or `None` for one
    /// the graph is not built from (Quint).
    pub(crate) fn graph_language(self) -> Option<GraphLanguage> {
        match self {
            Self::Rust => Some(GraphLanguage::Rust),
            Self::TypeScript(_) => Some(GraphLanguage::TypeScript),
            Self::Python => Some(GraphLanguage::Python),
            Self::Go => Some(GraphLanguage::Go),
            Self::Quint => None,
        }
    }
}

impl CallGraphNode {
    /// The graph language of this node, from its file extension, or
    /// `None` for a path no language claims — which cannot happen for a
    /// node the graph built.
    pub(crate) fn graph_language(&self) -> Option<GraphLanguage> {
        SourceLang::from_path(Path::new(&self.file)).and_then(SourceLang::graph_language)
    }
}

/// Flatten the per-file interface declarations into one deterministic
/// list, sorted by qualified name (declarations shadowing each other
/// across files stay distinct entries — a method set is a method set).
fn collect_interfaces(files: Vec<FileGraphInput>) -> Vec<InterfaceShape> {
    let mut interfaces: Vec<InterfaceShape> = files
        .into_iter()
        .flat_map(|file| file.interfaces.iter().cloned().collect::<Vec<_>>())
        .collect();
    interfaces.sort_by(|a, b| {
        a.qualified_name
            .known_value()
            .cmp(&b.qualified_name.known_value())
            .then_with(|| a.display_name.cmp(&b.display_name))
    });
    interfaces
}

fn graph_language_label(files: &[FileGraphInput]) -> &'static str {
    let mut langs = files.iter().map(|file| file.language);
    let Some(first) = langs.next() else {
        return "unknown";
    };
    if langs.all(|lang| lang == first) {
        first.label()
    } else {
        "mixed"
    }
}

fn build_nodes(files: &[FileGraphInput]) -> Vec<CallGraphNode> {
    let mut nodes = Vec::new();
    for file in files {
        let complexity = ComplexityIndex::new(&file.complexity);
        let wrappers = file
            .wrappers
            .as_ref()
            .map(|w| WrapperIndex::new(w.as_slice()));
        for (f, &included) in file.functions.iter().zip(&file.included) {
            if !included {
                continue;
            }
            let metrics = complexity.get(f);
            nodes.push(CallGraphNode {
                id: node_id(&file.file, f),
                name: f.display_name.clone(),
                qualified_name: f
                    .qualified_name
                    .known_value()
                    .cloned()
                    .unwrap_or_else(|| f.display_name.clone()),
                file: file.file.clone(),
                module: f.module_path.known_value().cloned().unwrap_or_default(),
                impl_owner: f
                    .owner
                    .known_value()
                    .and_then(|owner| owner.as_ref())
                    .map(|owner| owner.display_name.clone()),
                owner_kind: f
                    .owner
                    .known_value()
                    .and_then(|owner| owner.as_ref())
                    .map(|owner| owner.kind),
                start_line: f.span.start_line,
                end_line: f.span.end_line,
                is_test: f.is_test || file.path_is_test,
                visibility: NodeVisibility::from_shape(&f.visibility),
                param_count: f.signature_shape().map(|s| s.parameter_count()),
                param_names: f.signature_shape().map(|s| {
                    s.params
                        .iter()
                        .map(|p| p.name.known_value().cloned().flatten())
                        .collect()
                }),
                has_receiver: f
                    .signature_shape()
                    .and_then(|s| {
                        s.receiver_shape()
                            .map(|shape| shape != lens_domain::ReceiverShape::None)
                    })
                    .or_else(|| {
                        // The Go adapter records the owner but leaves the
                        // receiver fact unknown: a method owner *is* the
                        // receiver there, and a known absence of an owner
                        // is a known absence of a receiver.
                        f.owner.known_value().map(|owner| {
                            matches!(owner, Some(o) if o.kind == lens_domain::OwnerKind::Receiver)
                        })
                    }),
                attributes: f.attributes.known_value().cloned(),
                weights: NodeWeights {
                    loc: f.line_count(),
                    cyclomatic_complexity: metrics.map(|m| m.cyclomatic),
                    cognitive_complexity: metrics.map(|m| m.cognitive),
                    max_nesting: metrics.map(|m| m.max_nesting),
                    maintainability_index: metrics
                        .and_then(FunctionComplexity::maintainability_index),
                    halstead_volume: metrics.and_then(|m| m.halstead.volume()),
                    ..NodeWeights::default()
                },
                outgoing_calls: ResolutionCallCounts::default(),
                delegation: wrappers
                    .as_ref()
                    .map(|wrappers| delegation_facts(f, wrappers)),
            });
        }
    }
    nodes.sort_by(|a, b| {
        a.file
            .cmp(&b.file)
            .then_with(|| a.start_line.cmp(&b.start_line))
            .then_with(|| a.name.cmp(&b.name))
    });
    nodes
}

struct ComplexityIndex<'a> {
    by_exact: HashMap<(&'a str, usize, usize), &'a FunctionComplexity>,
}

impl<'a> ComplexityIndex<'a> {
    fn new(metrics: &'a [FunctionComplexity]) -> Self {
        let by_exact = metrics
            .iter()
            .map(|m| ((m.name.as_str(), m.start_line, m.end_line), m))
            .collect();
        Self { by_exact }
    }

    fn get(&self, f: &FunctionShape) -> Option<&'a FunctionComplexity> {
        self.by_exact
            .get(&(
                node_local_name(f).as_str(),
                f.span.start_line,
                f.span.end_line,
            ))
            .copied()
    }
}

fn delegation_facts(f: &FunctionShape, wrappers: &WrapperIndex<'_>) -> DelegationFacts {
    DelegationFacts {
        statement_count: body_statement_count(f),
        pass_through: wrappers.contains(f),
        deprecated_doc: f.doc.as_deref().is_some_and(doc_says_deprecated),
    }
}

/// Root labels the adapters give a function body whose children are its
/// statements: Rust, Python, and Go emit `"Block"`, TypeScript emits
/// `"FunctionBody"`.
const BODY_BLOCK_LABELS: [&str; 2] = ["Block", "FunctionBody"];

/// Top-level statements in a body, when the adapter emitted one of the
/// statement blocks in [`BODY_BLOCK_LABELS`]. Anything else is `None` —
/// an unrecognised body shape is "cannot tell", and the delegation
/// analyzer treats that as a reason not to classify.
fn body_statement_count(f: &FunctionShape) -> Option<usize> {
    let body = f.body_tree();
    BODY_BLOCK_LABELS
        .contains(&body.label.as_str())
        .then_some(body.children.len())
}

/// Whether a doc comment announces the function as deprecated. Matching
/// the word anywhere in the doc is deliberately loose: the exemption is
/// there to keep the report off code already on its way out, and a
/// false exemption only costs a finding.
fn doc_says_deprecated(doc: &str) -> bool {
    doc.to_lowercase().contains("deprecated")
}

/// File-local lookup of thin-wrapper findings by the same
/// `Owner::name` spelling node ids use.
///
/// The join is by name plus overlapping lines rather than an exact
/// start line: a [`WrapperFinding`] spans signature-to-body while a
/// [`FunctionShape`] span can start earlier (attributes, doc comments),
/// and the two only have to agree on *which* function they describe.
struct WrapperIndex<'a> {
    by_name: HashMap<&'a str, Vec<&'a WrapperFinding>>,
}

impl<'a> WrapperIndex<'a> {
    fn new(findings: &'a [WrapperFinding]) -> Self {
        let mut by_name: HashMap<&'a str, Vec<&'a WrapperFinding>> = HashMap::new();
        for finding in findings {
            by_name
                .entry(finding.name.as_str())
                .or_default()
                .push(finding);
        }
        Self { by_name }
    }

    fn contains(&self, f: &FunctionShape) -> bool {
        let name = node_local_name(f);
        self.by_name.get(name.as_str()).is_some_and(|findings| {
            findings
                .iter()
                .any(|w| w.start_line <= f.span.end_line && f.span.start_line <= w.end_line)
        })
    }
}

fn build_edges(
    files: &[FileGraphInput],
    nodes: &[CallGraphNode],
    argument_facts: bool,
) -> (Vec<CallGraphEdge>, Vec<ModuleResolutionSummary>) {
    let resolver =
        Resolver::new(nodes).with_re_exports(files.iter().flat_map(|file| file.re_exports.iter()));
    let caller_index = CallerIndex::new(nodes);
    let mut grouped: BTreeMap<EdgeKey, CallGraphEdge> = BTreeMap::new();
    let mut by_module: BTreeMap<String, ResolutionCallCounts> = BTreeMap::new();

    for file in files {
        for site in file.calls.iter() {
            let from = site
                .caller_qualified_name()
                .and_then(|caller| caller_index.resolve_in_file(&file.file, caller, site.line));
            if site.caller_qualified_name().is_some() && from.is_none() {
                continue;
            }
            let typed = site
                .position
                .known_value()
                .and_then(|position| file.typed_callees.get(position));
            let resolved = match typed {
                Some(callees) => callees.resolve(site),
                None => resolver.resolve(site, file.language),
            };
            let module = site
                .caller_module()
                .unwrap_or(file.module.as_str())
                .to_owned();
            by_module
                .entry(module)
                .or_default()
                .record(resolved.resolution, 1);
            let key = EdgeKey {
                from: from.clone(),
                to: resolved.to.clone(),
                callee_name: site.callee_name().map(ToOwned::to_owned),
                resolution: resolved.resolution,
                candidates: resolved.candidates.clone(),
            };
            let entry = grouped.entry(key).or_insert_with(|| CallGraphEdge {
                from,
                to: resolved.to,
                callee_name: site.callee_name().map(ToOwned::to_owned),
                resolution: resolved.resolution,
                candidates: resolved.candidates,
                resolution_method: None,
                call_count: 0,
                call_lines: Vec::new(),
                weights: EdgeWeights::default(),
                call_sites: Vec::new(),
            });
            entry.call_count += 1;
            entry.weights.call_count += 1;
            entry.call_lines.push(site.line);
            let arguments_line_up = typed.is_none_or(TypedCallees::arguments_line_up);
            if argument_facts
                && arguments_line_up
                && let Some(arguments) = site.arguments.known_value()
            {
                entry.call_sites.push(model::CallSiteFacts {
                    line: site.line,
                    has_receiver_expression: site.has_receiver_expression(),
                    arguments: arguments.clone(),
                });
            }
            // Call sites can reach the same aggregation key through
            // different heuristics (`helper()` lexically and
            // `crate::helper()` via path suffix). Keep the most direct
            // strategy — the [`ResolutionMethod`] Ord — so provenance
            // stays deterministic without splitting v1 edges.
            entry.resolution_method = match (entry.resolution_method, resolved.method) {
                (Some(a), Some(b)) => Some(a.min(b)),
                (a, b) => a.or(b),
            };
        }
    }

    let edges = grouped
        .into_values()
        .map(|mut edge| {
            edge.call_lines.sort_unstable();
            edge.call_lines.dedup();
            edge
        })
        .collect();
    let module_summary = by_module
        .into_iter()
        .map(|(module, calls)| ModuleResolutionSummary {
            module,
            total_call_count: calls.total(),
            calls,
        })
        .collect();
    (edges, module_summary)
}

/// Resolve every file's value references with the resolver the edges
/// use, keeping the ones that name a node or a candidate set. A
/// reference written inside a function the build's test filter left out
/// is dropped with it, as that function's calls are.
fn build_value_references(
    files: &[FileGraphInput],
    nodes: &[CallGraphNode],
) -> Vec<ValueReference> {
    if files.iter().all(|file| file.value_references.is_empty()) {
        return Vec::new();
    }
    let resolver =
        Resolver::new(nodes).with_re_exports(files.iter().flat_map(|file| file.re_exports.iter()));
    let caller_index = CallerIndex::new(nodes);
    files
        .iter()
        .flat_map(|file| file.value_references.iter().map(move |site| (file, site)))
        .filter_map(|(file, site)| resolve_value_reference(&resolver, &caller_index, file, site))
        .collect()
}

fn resolve_value_reference(
    resolver: &Resolver,
    caller_index: &CallerIndex,
    file: &FileGraphInput,
    reference: &ValueReferenceShape,
) -> Option<ValueReference> {
    let site = &reference.site;
    let from = match site.caller_qualified_name() {
        Some(caller) => Some(caller_index.resolve_in_file(&file.file, caller, site.line)?),
        None => None,
    };
    let resolved = resolver.resolve(site, file.language);
    matches!(
        resolved.resolution,
        Resolution::Resolved | Resolution::Ambiguous
    )
    .then(|| ValueReference {
        from,
        module: site
            .caller_module()
            .unwrap_or(file.module.as_str())
            .to_owned(),
        to: resolved.to,
        candidates: resolved.candidates,
        re_export: reference.re_export.clone(),
    })
}

#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord)]
struct EdgeKey {
    from: Option<String>,
    to: Option<String>,
    callee_name: Option<String>,
    resolution: Resolution,
    candidates: Vec<String>,
}

fn apply_static_degrees(nodes: &mut [CallGraphNode], edges: &[CallGraphEdge]) {
    let mut by_id: HashMap<String, usize> = HashMap::new();
    let mut fan_in: HashMap<String, HashSet<String>> = HashMap::new();
    let mut fan_out: HashMap<String, HashSet<String>> = HashMap::new();
    for (idx, node) in nodes.iter().enumerate() {
        by_id.insert(node.id.clone(), idx);
    }
    for edge in edges {
        if let Some(from) = edge.from.as_deref()
            && let Some(idx) = by_id.get(from).copied()
        {
            nodes[idx].weights.outgoing_call_count += edge.call_count;
            nodes[idx]
                .outgoing_calls
                .record(edge.resolution, edge.call_count);
        }
        if let Some(to) = edge.to.as_deref()
            && let Some(idx) = by_id.get(to).copied()
        {
            nodes[idx].weights.incoming_call_count += edge.call_count;
        }
        if let (Some(from), Some(to), Resolution::Resolved) =
            (edge.from.as_deref(), edge.to.as_deref(), edge.resolution)
        {
            fan_out
                .entry(from.to_owned())
                .or_default()
                .insert(to.to_owned());
            fan_in
                .entry(to.to_owned())
                .or_default()
                .insert(from.to_owned());
        }
    }
    for node in nodes {
        node.weights.fan_in = fan_in.get(&node.id).map_or(0, HashSet::len);
        node.weights.fan_out = fan_out.get(&node.id).map_or(0, HashSet::len);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::test_support::write_file;
    use lens_domain::graph_algo;
    use model::CallGraphEdge;
    use rstest::rstest;

    /// One language's worth of the receiver-resolution contract: a
    /// receiver call on a name the standard library owns, a receiver
    /// call on a name only the workspace owns, and a typed path call on
    /// the standard-library name. All three name the same workspace
    /// methods, so only the *form* of the call site differs.
    #[derive(Debug, Clone, Copy)]
    struct ReceiverFixture {
        file: &'static str,
        source: &'static str,
        /// Caller of `recv.<ubiquitous>()`, which must not resolve.
        ubiquitous_caller: &'static str,
        ubiquitous_callee: &'static str,
        /// Caller of `recv.<specific>()`, which must resolve.
        specific_caller: &'static str,
        specific_callee: &'static str,
        /// Caller of `W.<ubiquitous>(recv)`, which must resolve: the
        /// path carries the owner the receiver form lacks.
        path_caller: &'static str,
    }

    const RUST_FIXTURE: ReceiverFixture = ReceiverFixture {
        file: "src/lib.rs",
        source: "pub struct W;\n\
                 impl W {\n\
                 pub fn clone(&self) -> W { W }\n\
                 pub fn with_children(&self) -> usize { 0 }\n\
                 }\n\
                 pub fn ubiquitous_receiver(v: &Vec<u8>) -> Vec<u8> { v.clone() }\n\
                 pub fn specific_receiver(w: &W) -> usize { w.with_children() }\n\
                 pub fn path_call(w: &W) -> W { W::clone(w) }\n",
        ubiquitous_caller: "ubiquitous_receiver",
        ubiquitous_callee: "clone",
        specific_caller: "specific_receiver",
        specific_callee: "with_children",
        path_caller: "path_call",
    };

    const TYPESCRIPT_FIXTURE: ReceiverFixture = ReceiverFixture {
        file: "src/lib.ts",
        source: "export class W {\n\
                 static map(w: W): number { return 0; }\n\
                 withChildren(): number { return 1; }\n\
                 }\n\
                 export function ubiquitousReceiver(xs: number[]): number[] { return xs.map(id); }\n\
                 export function specificReceiver(w: W): number { return w.withChildren(); }\n\
                 export function pathCall(w: W): number { return W.map(w); }\n",
        ubiquitous_caller: "ubiquitousReceiver",
        ubiquitous_callee: "map",
        specific_caller: "specificReceiver",
        specific_callee: "withChildren",
        path_caller: "pathCall",
    };

    const PYTHON_FIXTURE: ReceiverFixture = ReceiverFixture {
        file: "src/lib.py",
        source: "class W:\n\
                 \x20   def get(self):\n\
                 \x20       return 0\n\
                 \x20   def with_children(self):\n\
                 \x20       return 1\n\
                 \n\
                 def ubiquitous_receiver(values):\n\
                 \x20   return values.get(\"k\")\n\
                 \n\
                 def specific_receiver(w):\n\
                 \x20   return w.with_children()\n\
                 \n\
                 def path_call(w):\n\
                 \x20   return W.get(w)\n",
        ubiquitous_caller: "ubiquitous_receiver",
        ubiquitous_callee: "get",
        specific_caller: "specific_receiver",
        specific_callee: "with_children",
        path_caller: "path_call",
    };

    const GO_FIXTURE: ReceiverFixture = ReceiverFixture {
        file: "src/lib.go",
        source: "package lib\n\
                 \n\
                 type W struct{}\n\
                 \n\
                 type builder struct{}\n\
                 \n\
                 func (w W) String() string { return \"\" }\n\
                 \n\
                 func (w W) WithChildren() int { return 0 }\n\
                 \n\
                 func UbiquitousReceiver(b builder) string { return b.String() }\n\
                 \n\
                 func SpecificReceiver(w W) int { return w.WithChildren() }\n\
                 \n\
                 func PathCall(w W) string { return W.String(w) }\n",
        ubiquitous_caller: "UbiquitousReceiver",
        ubiquitous_callee: "String",
        specific_caller: "SpecificReceiver",
        specific_callee: "WithChildren",
        path_caller: "PathCall",
    };

    /// The one edge leaving the function named `caller` for a call
    /// named `callee`, as `(resolution, target qualified name)`.
    fn call_outcome<'a>(
        graph: &'a CallGraph,
        caller: &str,
        callee: &str,
    ) -> (Resolution, Option<&'a str>) {
        let by_id: HashMap<&str, &CallGraphNode> =
            graph.nodes.iter().map(|n| (n.id.as_str(), n)).collect();
        let matched: Vec<&CallGraphEdge> = graph
            .edges
            .iter()
            .filter(|edge| {
                edge.callee_name.as_deref() == Some(callee)
                    && edge
                        .from
                        .as_deref()
                        .and_then(|id| by_id.get(id))
                        .is_some_and(|node| node.name == caller)
            })
            .collect();
        assert_eq!(
            matched.len(),
            1,
            "expected exactly one {caller} -> {callee} edge, got {matched:?}"
        );
        let edge = matched[0];
        (
            edge.resolution,
            edge.to
                .as_deref()
                .and_then(|id| by_id.get(id))
                .map(|node| node.qualified_name.as_str()),
        )
    }

    /// Regression for the over-resolution that made every `.clone()` an
    /// edge into a workspace `W::clone`: a receiver call on a
    /// standard-library method name carries no evidence, so it must
    /// stay unresolved — while the same workspace, reached by a
    /// workspace-specific name or by a typed path, still resolves.
    #[rstest]
    #[case::rust(RUST_FIXTURE)]
    #[case::typescript(TYPESCRIPT_FIXTURE)]
    #[case::python(PYTHON_FIXTURE)]
    #[case::go(GO_FIXTURE)]
    fn receiver_calls_on_ubiquitous_names_do_not_become_workspace_edges(
        #[case] fixture: ReceiverFixture,
    ) {
        let dir = tempfile::tempdir().unwrap();
        write_file(dir.path(), fixture.file, fixture.source);
        let graph = CallGraphBuilder::new()
            .build(&AnalyzeRoots::from(dir.path()))
            .unwrap();

        assert_eq!(
            call_outcome(&graph, fixture.ubiquitous_caller, fixture.ubiquitous_callee),
            (Resolution::Unresolved, None),
            "receiver call on the ubiquitous name {}",
            fixture.ubiquitous_callee,
        );

        assert_resolves_to_method(
            call_outcome(&graph, fixture.specific_caller, fixture.specific_callee),
            fixture.specific_callee,
            "receiver call on a workspace-specific name",
        );
        assert_resolves_to_method(
            call_outcome(&graph, fixture.path_caller, fixture.ubiquitous_callee),
            fixture.ubiquitous_callee,
            "typed path call on a ubiquitous name",
        );
    }

    /// One language's take on "a workspace symbol shares a builtin's
    /// name": the builtin is called bare, so it never reaches the
    /// receiver table that guards `.clone()`.
    #[derive(Debug, Clone, Copy)]
    struct BuiltinFixture {
        file: &'static str,
        source: &'static str,
        /// Caller of the bare builtin, which must stay unresolved.
        builtin_caller: &'static str,
        builtin_callee: &'static str,
        /// Caller of a bare workspace call, which must still resolve.
        workspace_caller: &'static str,
        workspace_callee: &'static str,
    }

    const GO_BUILTIN_FIXTURE: BuiltinFixture = BuiltinFixture {
        file: "src/lib.go",
        source: "package lib\n\
                 \n\
                 type buffer struct{ items []int }\n\
                 \n\
                 func (b *buffer) append(v int) { b.items = []int{v} }\n\
                 \n\
                 func Collect(xs []int) []int { return append([]int{}, xs...) }\n\
                 \n\
                 func Specific() int { return helper() }\n\
                 \n\
                 func helper() int { return 0 }\n",
        builtin_caller: "Collect",
        builtin_callee: "append",
        workspace_caller: "Specific",
        workspace_callee: "helper",
    };

    const PYTHON_BUILTIN_FIXTURE: BuiltinFixture = BuiltinFixture {
        file: "src/lib.py",
        source: "class W:\n\
                 \x20   def len(self):\n\
                 \x20       return 0\n\
                 \n\
                 def measure(xs):\n\
                 \x20   return len(xs)\n\
                 \n\
                 def specific():\n\
                 \x20   return helper()\n\
                 \n\
                 def helper():\n\
                 \x20   return 0\n",
        builtin_caller: "measure",
        builtin_callee: "len",
        workspace_caller: "specific",
        workspace_callee: "helper",
    };

    const TYPESCRIPT_BUILTIN_FIXTURE: BuiltinFixture = BuiltinFixture {
        file: "src/lib.ts",
        source: "export class W {\n\
                 static parseInt(s: string): number { return 0; }\n\
                 }\n\
                 export function toNumber(s: string): number { return parseInt(s, 10); }\n\
                 export function specific(): number { return helper(); }\n\
                 export function helper(): number { return 0; }\n",
        builtin_caller: "toNumber",
        builtin_callee: "parseInt",
        workspace_caller: "specific",
        workspace_callee: "helper",
    };

    const RUST_BUILTIN_FIXTURE: BuiltinFixture = BuiltinFixture {
        file: "src/lib.rs",
        source: "pub struct W;\n\
                 impl W {\n\
                 pub fn drop(&self) {}\n\
                 }\n\
                 pub fn release(v: Vec<u8>) { drop(v); }\n\
                 pub fn specific() -> usize { helper() }\n\
                 pub fn helper() -> usize { 0 }\n",
        builtin_caller: "release",
        builtin_callee: "drop",
        workspace_caller: "specific",
        workspace_callee: "helper",
    };

    /// Regression for the plain-call counterpart of the receiver-call
    /// over-resolution: a bare `append(...)` is the language's builtin,
    /// so it must not become an edge into the one workspace symbol that
    /// happens to share the name — while ordinary bare calls into the
    /// workspace keep resolving.
    #[rstest]
    #[case::go(GO_BUILTIN_FIXTURE)]
    #[case::python(PYTHON_BUILTIN_FIXTURE)]
    #[case::typescript(TYPESCRIPT_BUILTIN_FIXTURE)]
    #[case::rust(RUST_BUILTIN_FIXTURE)]
    fn plain_calls_to_builtins_do_not_become_workspace_edges(#[case] fixture: BuiltinFixture) {
        let dir = tempfile::tempdir().unwrap();
        write_file(dir.path(), fixture.file, fixture.source);
        let graph = CallGraphBuilder::new()
            .build(&AnalyzeRoots::from(dir.path()))
            .unwrap();

        assert_eq!(
            call_outcome(&graph, fixture.builtin_caller, fixture.builtin_callee),
            (Resolution::Unresolved, None),
            "plain call to the builtin {}",
            fixture.builtin_callee,
        );

        let (resolution, target) =
            call_outcome(&graph, fixture.workspace_caller, fixture.workspace_callee);
        assert_eq!(
            resolution,
            Resolution::Resolved,
            "plain call to the workspace function {}",
            fixture.workspace_callee,
        );
        assert!(
            target.is_some_and(|t| t.ends_with(fixture.workspace_callee)),
            "expected a target ending in {}, got {target:?}",
            fixture.workspace_callee,
        );
    }

    /// Asserts a [`call_outcome`] landed on `W::<method>` — the target
    /// is checked by suffix because the module prefix differs per
    /// language.
    fn assert_resolves_to_method(outcome: (Resolution, Option<&str>), method: &str, context: &str) {
        let (resolution, target) = outcome;
        assert_eq!(resolution, Resolution::Resolved, "{context}: {method}");
        let expected_suffix = format!("W::{method}");
        assert!(
            target.is_some_and(|t| t.ends_with(&expected_suffix)),
            "{context}: expected a target ending in {expected_suffix}, got {target:?}"
        );
    }

    /// A method an `impl` gains through a macro is a node of its own,
    /// whether the invocation spells the name (`with_setter!`) or the
    /// macro's transcriber does, in another file
    /// (`delegate_filter!`). Without it a call has nowhere to land but
    /// the one same-named method `syn` can see — `Other::with_method`,
    /// in another module — which fabricates a cross-module edge.
    #[test]
    fn macro_generated_methods_become_nodes_and_take_their_calls() {
        let dir = tempfile::tempdir().unwrap();
        write_file(
            dir.path(),
            "src/lib.rs",
            "mod setters;\nmod analyzer;\nmod other;\n",
        );
        write_file(
            dir.path(),
            "src/setters.rs",
            "macro_rules! delegate_filter {\n\
             \x20   ($f:ident) => {\n\
             \x20       pub fn with_only_tests(mut self, on: bool) -> Self { self.$f = on; self }\n\
             \x20   };\n\
             }\n\
             pub(crate) use delegate_filter;\n",
        );
        write_file(
            dir.path(),
            "src/analyzer.rs",
            "pub struct Analyzer { flag: bool, method: u8 }\n\
             macro_rules! with_setter {\n\
             \x20   (fn $name:ident, $field:ident: $ty:ty) => {\n\
             \x20       pub fn $name(mut self, $field: $ty) -> Self { self.$field = $field; self }\n\
             \x20   };\n\
             }\n\
             impl Analyzer {\n\
             \x20   with_setter! { fn with_method, method: u8 }\n\
             \x20   crate::setters::delegate_filter!(flag);\n\
             \x20   pub fn configure(self) -> Self { self.with_method(1) }\n\
             \x20   pub fn tests_only(self) -> Self { self.with_only_tests(true) }\n\
             }\n\
             pub fn chain(a: Analyzer) -> Analyzer { a.with_method(2) }\n",
        );
        write_file(
            dir.path(),
            "src/other.rs",
            "pub struct Other { method: u8 }\n\
             impl Other { pub fn with_method(mut self, m: u8) -> Self { self.method = m; self } }\n",
        );

        let graph = CallGraphBuilder::new()
            .build(&AnalyzeRoots::from(dir.path()))
            .unwrap();

        let generated: Vec<&str> = graph
            .nodes
            .iter()
            .filter(|n| n.file == "src/analyzer.rs" && n.impl_owner.as_deref() == Some("Analyzer"))
            .map(|n| n.name.as_str())
            .collect();
        assert!(generated.contains(&"with_method"), "{generated:?}");
        assert!(generated.contains(&"with_only_tests"), "{generated:?}");

        let (resolution, target) = call_outcome(&graph, "configure", "with_method");
        assert_eq!(resolution, Resolution::Resolved);
        assert!(
            target.is_some_and(|t| t.contains("Analyzer::with_method")),
            "{target:?}"
        );
        let (resolution, target) = call_outcome(&graph, "tests_only", "with_only_tests");
        assert_eq!(resolution, Resolution::Resolved);
        assert!(
            target.is_some_and(|t| t.contains("Analyzer::with_only_tests")),
            "{target:?}"
        );

        // A receiver of unknown type now has two candidates instead of
        // one wrong one.
        let (resolution, target) = call_outcome(&graph, "chain", "with_method");
        assert_eq!((resolution, target), (Resolution::Ambiguous, None));
    }

    /// End-to-end substrate check: build the graph from source, take
    /// the resolved adjacency, and run the traversal algorithms the
    /// analyzer family will use.
    #[test]
    fn call_graph_substrate_supports_traversal_and_condensation() {
        let dir = tempfile::tempdir().unwrap();
        write_file(
            dir.path(),
            "src/lib.rs",
            "fn a() { b(); }\nfn b() { a(); c(); }\nfn c() {}\n",
        );

        let graph = CallGraphBuilder::new()
            .build(&AnalyzeRoots::from(dir.path()))
            .unwrap();
        assert_eq!(graph.language, "rust");
        let index = graph.node_index_by_id();
        let a = index["src/lib.rs:a:1"];
        let b = index["src/lib.rs:b:2"];
        let c = index["src/lib.rs:c:3"];

        let adjacency = graph.resolved_adjacency();
        assert_eq!(adjacency[a], vec![b]);
        assert_eq!(adjacency[b], vec![a, c]);
        assert!(adjacency[c].is_empty());

        let condensation = graph_algo::condense(&adjacency);
        assert_eq!(condensation.components, vec![vec![c], vec![a, b]]);

        let callers_of_c: Vec<usize> = graph_algo::reverse_bfs(&adjacency, &[c])
            .into_iter()
            .map(|v| v.node)
            .collect();
        assert_eq!(callers_of_c, vec![c, b, a]);
    }

    /// Pointed at a file no graph language claims, the builder scans
    /// nothing rather than failing: the path filter admits a named file
    /// whatever its extension, so the language gate is what keeps a
    /// README out of the parser.
    #[test]
    fn a_file_outside_the_graph_languages_contributes_nothing() {
        let dir = tempfile::tempdir().unwrap();
        let readme = write_file(dir.path(), "README.md", "# not source\n");
        write_file(dir.path(), "src/lib.rs", "fn a() {}\n");

        let graph = CallGraphBuilder::new()
            .build(&AnalyzeRoots::from(&readme))
            .unwrap();
        assert!(graph.nodes.is_empty(), "got {:?}", graph.nodes);
        assert_eq!(graph.language, "unknown");

        let mut visited = Vec::new();
        let count = CallGraphBuilder::new()
            .visit_source_texts(&AnalyzeRoots::from(dir.path()), |file, _| {
                visited.push(file.to_owned())
            })
            .unwrap();
        assert_eq!(visited, ["src/lib.rs"], "the markdown file is not source");
        assert_eq!(count, 1);
    }

    /// A walked file that is not valid UTF-8 is dropped from the graph
    /// and from the source-text pass alike (issue #493) — the two must
    /// agree on the file set — while naming it as the target is still a
    /// read error for both.
    #[test]
    fn walked_undecodable_file_is_dropped_from_the_graph_and_the_source_texts() {
        let dir = tempfile::tempdir().unwrap();
        write_file(dir.path(), "src/ok.py", "def ok():\n    return 1\n");
        let latin1 = dir.path().join("src/latin1.py");
        std::fs::write(&latin1, b"def bad():\n    return \"\xff\xfe\"\n").unwrap();

        let roots = AnalyzeRoots::from(dir.path());
        let graph = CallGraphBuilder::new().build(&roots).unwrap();
        let files: BTreeSet<&str> = graph.nodes.iter().map(|n| n.file.as_str()).collect();
        assert_eq!(files, BTreeSet::from(["src/ok.py"]));

        let mut visited = Vec::new();
        let count = CallGraphBuilder::new()
            .visit_source_texts(&roots, |file, _| visited.push(file.to_owned()))
            .unwrap();
        assert_eq!(visited, ["src/ok.py"]);
        assert_eq!(count, 1, "a skipped file is not counted as visited");

        let explicit = AnalyzeRoots::from(&latin1);
        let err = CallGraphBuilder::new().build(&explicit).unwrap_err();
        assert!(matches!(err, AnalyzerError::Io { .. }), "{err:?}");
        let err = CallGraphBuilder::new()
            .visit_source_texts(&explicit, |_, _| {})
            .unwrap_err();
        assert!(matches!(err, AnalyzerError::Io { .. }), "{err:?}");
    }

    /// One unparseable file found by the directory walk is dropped from
    /// the graph with a warning instead of failing the build, so a
    /// single file of too-new syntax cannot take down every call-graph
    /// analyzer (issue #494). An explicitly-named file keeps the hard
    /// error.
    #[test]
    fn walked_unparseable_file_is_dropped_from_the_graph() {
        let dir = tempfile::tempdir().unwrap();
        let broken = write_file(dir.path(), "src/broken.go", "package p\nfunc !!! {");
        write_file(
            dir.path(),
            "src/ok.go",
            "package p\n\nfunc A() { B() }\n\nfunc B() {}\n",
        );

        let graph = CallGraphBuilder::new()
            .build(&AnalyzeRoots::from(dir.path()))
            .unwrap();
        let names: Vec<&str> = graph.nodes.iter().map(|n| n.name.as_str()).collect();
        assert!(names.contains(&"A"), "got {names:?}");
        assert!(names.contains(&"B"), "got {names:?}");
        assert_eq!(graph.edges.len(), 1);

        let err = CallGraphBuilder::new()
            .build(&AnalyzeRoots::from(&broken))
            .unwrap_err();
        assert!(matches!(err, AnalyzerError::Parse(_)), "{err:?}");
    }

    /// The three properties the caller sets carry beyond being the
    /// reverse of the adjacency: self-recursion is not a caller,
    /// duplicate call sites collapse to one caller, and a callee with no
    /// resolved caller is absent rather than empty.
    #[test]
    fn resolved_callers_reverses_the_adjacency_without_self_edges() {
        let dir = tempfile::tempdir().unwrap();
        write_file(
            dir.path(),
            "src/lib.rs",
            "fn a() { c(); c(); }\nfn b() { c(); }\nfn c() { c(); }\n",
        );

        let graph = CallGraphBuilder::new()
            .build(&AnalyzeRoots::from(dir.path()))
            .unwrap();
        let index = graph.node_index_by_id();
        let a = index["src/lib.rs:a:1"];
        let b = index["src/lib.rs:b:2"];
        let c = index["src/lib.rs:c:3"];

        let callers = graph.resolved_callers();
        assert_eq!(
            callers.get(&c).map(|s| s.iter().copied().collect()),
            Some(vec![a, b]),
            "two call sites from `a` count once; `c` calling itself is not a caller",
        );
        assert!(
            !callers.contains_key(&a) && !callers.contains_key(&b),
            "callees with no resolved caller stay absent, got {callers:?}",
        );
    }

    /// Unresolved and ambiguous call sites are not traversable, so they
    /// contribute no caller — the same lower-bound rule
    /// [`CallGraph::resolved_adjacency`] follows.
    #[test]
    fn resolved_callers_ignores_call_sites_that_did_not_resolve() {
        let dir = tempfile::tempdir().unwrap();
        write_file(
            dir.path(),
            "src/lib.rs",
            "mod a { pub fn target() {} }\n\
             mod b { pub fn target() {} }\n\
             fn ambiguous() { target(); }\n\
             fn unresolved() { nowhere(); }\n",
        );

        let graph = CallGraphBuilder::new()
            .build(&AnalyzeRoots::from(dir.path()))
            .unwrap();
        assert!(
            graph
                .edges
                .iter()
                .any(|e| e.resolution != Resolution::Resolved),
            "fixture must produce at least one non-resolved edge",
        );
        assert!(
            graph.resolved_callers().is_empty(),
            "only resolved edges contribute callers",
        );
    }

    /// The call graph's counterpart to the similarity case: a call edge
    /// from one root into another only exists if both roots were scanned
    /// into the same graph.
    #[test]
    fn several_roots_build_one_graph_with_edges_between_them() {
        let dir = tempfile::tempdir().unwrap();
        write_file(dir.path(), "core/src/lib.rs", "pub fn helper() {}\n");
        write_file(dir.path(), "cli/src/main.rs", "fn main() { helper(); }\n");
        // Untouched by the roots below, so its call must stay out.
        write_file(dir.path(), "web/src/lib.rs", "fn other() { helper(); }\n");

        let roots = AnalyzeRoots::new([dir.path().join("core"), dir.path().join("cli")]);
        let graph = CallGraphBuilder::new().build(&roots).unwrap();

        let files: Vec<&str> = graph.nodes.iter().map(|n| n.file.as_str()).collect();
        assert_eq!(
            files,
            ["cli/src/main.rs", "core/src/lib.rs"],
            "got {files:?}"
        );
        let (resolution, target) = call_outcome(&graph, "main", "helper");
        assert_eq!(resolution, Resolution::Resolved);
        assert!(
            target.is_some_and(|t| t.ends_with("helper")),
            "got {target:?}",
        );
    }

    /// `impl Display for V` and `impl Debug for V` both declare
    /// `V::fmt` in one file; each call is attributed to the `fmt` whose
    /// body holds it rather than dropped for want of a unique caller.
    #[test]
    fn same_named_callers_in_one_file_are_told_apart_by_span() {
        let dir = tempfile::tempdir().unwrap();
        write_file(
            dir.path(),
            "src/lib.rs",
            "pub struct V;
             fn pad() {}
             fn digits() {}
             impl std::fmt::Display for V {
                 fn fmt(&self, f: &mut std::fmt::Formatter) -> std::fmt::Result {
                     pad();
                     Ok(())
                 }
             }
             impl std::fmt::Debug for V {
                 fn fmt(&self, f: &mut std::fmt::Formatter) -> std::fmt::Result {
                     digits();
                     Ok(())
                 }
             }
",
        );

        let graph = CallGraphBuilder::new()
            .build(&AnalyzeRoots::from(dir.path()))
            .unwrap();
        let mut edges: Vec<(String, String)> = graph
            .edges
            .iter()
            .filter(|e| e.resolution == Resolution::Resolved)
            .filter_map(|e| Some((e.from.clone()?, e.to.clone()?)))
            .collect();
        edges.sort();
        assert_eq!(
            edges,
            [
                (
                    "src/lib.rs:V::fmt:11".to_owned(),
                    "src/lib.rs:digits:3".to_owned()
                ),
                (
                    "src/lib.rs:V::fmt:5".to_owned(),
                    "src/lib.rs:pad:2".to_owned()
                ),
            ],
            "got {edges:?}"
        );
    }

    #[test]
    fn per_module_summary_counts_call_sites_by_resolution() {
        let dir = tempfile::tempdir().unwrap();
        write_file(
            dir.path(),
            "src/lib.rs",
            "mod a { pub fn known() {} fn caller() { known(); external(); } }\n\
             mod b { fn caller() { crate::a::known(); } }\n",
        );

        let graph = CallGraphBuilder::new()
            .build(&AnalyzeRoots::from(dir.path()))
            .unwrap();
        let summary: Vec<(&str, usize, usize, usize)> = graph
            .module_summary
            .iter()
            .map(|m| {
                (
                    m.module.as_str(),
                    m.calls.resolved_call_count,
                    m.calls.unresolved_call_count,
                    m.total_call_count,
                )
            })
            .collect();
        assert_eq!(
            summary,
            [("crate::a", 1, 1, 2), ("crate::b", 1, 0, 1)],
            "got {summary:?}"
        );
    }
}
