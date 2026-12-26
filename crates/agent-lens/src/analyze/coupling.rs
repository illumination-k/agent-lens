//! `analyze coupling` — module-level coupling metrics for a Rust crate,
//! a TypeScript / JavaScript module graph, a Go module, or a Python
//! package tree.
//!
//! Builds a language-specific module tree, then reports the metrics
//! derived from the cross-module reference graph: Number of Couplings,
//! Fan-In, Fan-Out, simplified Henry-Kafura Information Flow Complexity,
//! per-pair Inter-module Coupling (distinct shared symbols),
//! Robert C. Martin's Instability `I = Ce / (Ca + Ce)`, Abstractness
//! `A = Na / Nc` and distance from the main sequence `D = |A + I - 1|`
//! (Rust and Go), each module's transitive outgoing closure
//! (`transitive` modules, spanning `files` distinct source files other
//! than its own — the "how many files must I open to reason about this"
//! estimate), and the strongly connected components of the dependency
//! graph (cycles). JSON is the
//! default machine-readable output; `--format md` emits a compact
//! summary tuned for LLM context windows rather than for humans.
//!
//! For Rust the entry point is a `.rs` crate root (or a directory
//! containing `src/lib.rs` / `src/main.rs`); each `mod` declaration
//! becomes a node and `use` / qualified-path references become `Use`
//! edges. For TypeScript / JavaScript the entry point is a single
//! source file (`.ts`, `.tsx`, `.mts`, `.cts`, `.js`, `.jsx`, `.mjs`,
//! `.cjs`, experimentally `.astro`) and the graph is grown by following relative `import` /
//! `export … from` specifiers; one source file is one module. For Go the
//! entry point is a `.go` file or a directory containing `go.mod`, and
//! one package is one module. For Python the entry point is a `.py` file
//! or a package directory, one source file is one module, and `import` /
//! `from … import` statements become the edges. TS/JS frameworks with
//! many implicit entries (Next.js App Router, file-routed Remix / Astro)
//! pass `--entry-glob` repeatedly to merge several entry trees.
//!
//! Module paths are reported in the analyzed language's own spelling —
//! Go packages by `go.mod` import path, TS/JS and Python modules by
//! their path relative to the module tree's source root — while the
//! graph itself keeps one canonical shape. See
//! [`super::module_label`].
//!
//! Limitations carried over from the underlying extractors:
//!
//! * Rust: `#[path = "..."]` attributes on `mod` declarations are not
//!   honoured; cross-crate references are silently dropped (this
//!   analyzer is single-crate by design); macro-generated items are
//!   invisible to `syn` and therefore invisible here; non-standard
//!   crate roots (e.g. `[lib].path` in `Cargo.toml`) are not detected
//!   — pass the root file directly when the layout is unusual.
//! * TypeScript / JavaScript: only relative module specifiers
//!   (`./` and `../`) are followed. Bare specifiers and TypeScript
//!   path aliases are not resolved.
//! * Python: only imports that resolve to a `.py` file under the root
//!   become edges — standard-library and third-party imports are
//!   dropped, matching the single-tree scope of the other backends.
//!   Dynamic imports (`importlib`, `__import__`) are invisible, and
//!   `sys.path` manipulation is not modelled.
//! * Abstractness: Rust counts a module's own `trait`s against its
//!   `struct` / `enum` / `union`s, skipping `#[cfg(test)]` items; Go
//!   counts a package's `interface` types against its other named types,
//!   skipping `_test.go` files. Aliases are not counted, and a module
//!   declaring no types has no abstractness. TypeScript / JavaScript,
//!   Python, and Quint take no census, so their modules carry neither `A` nor `D`.

use std::collections::{BTreeSet, HashMap};
use std::fmt::Write as _;
use std::path::Path;

use lens_domain::{
    CouplingEdge, CouplingReport, DependencyCycle, ModuleContextSpan, ModuleMetrics, ModulePath,
    PairCoupling, TypeCensus, compute_context_spans, compute_report, main_sequence_distance,
};
use serde::Serialize;

use super::format::render_overflow;
use super::module_graph::{
    ModuleFile, build_graph, build_source_file_graph, build_ts_graph_from_entry_globs, module_paths,
};
use super::module_label::ModuleLabeler;
use super::options::analyzer_options;
use super::{AnalyzePathFilter, CouplingAnalyzerError, OutputFormat, format_optional_f64};

analyzer_options! {
    /// `analyze coupling` flags, and the `[profile.<name>.coupling]` table.
    pub struct CouplingOptions {
        @shared(ranking);
        /// Treat `path` as a project root and merge the TS/JS module trees
        /// rooted at every file matching this gitignore-aware glob.
        /// Repeatable: pass `--entry-glob 'app/**/page.tsx' --entry-glob
        /// 'app/**/route.ts'` to cover Next.js App Router entries in one
        /// invocation. Patterns are evaluated relative to `path`.
        #[arg(long = "entry-glob", value_name = "GLOB")]
        pub entry_glob: Vec<String>,
        /// What a row is: one module (`module`), or one source file with
        /// the declarations it uses of the others (`source-file`), which
        /// looks inside a Go package. Go and Rust only.
        #[arg(long, value_enum, default_value_t = CouplingGranularity::Module)]
        pub granularity: CouplingGranularity,
    }
}

/// What a node of the coupling graph is.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, clap::ValueEnum, serde::Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum CouplingGranularity {
    /// The language's own module: a Go package, a Rust `mod`, a file
    /// elsewhere.
    #[default]
    Module,
    SourceFile,
}

/// Modules listed in markdown when `--top` is not given. JSON always
/// carries every module; this only bounds the rendered table, which has
/// one row per module and is therefore the longest report the analyzer
/// family produces on a large package.
const DEFAULT_TOP: usize = 20;

/// Coupled pairs listed in markdown. The pair list is a supporting
/// exhibit rather than the report's ranking, so it keeps its own tighter
/// cap and `--top` can only narrow it further.
const TOP_PAIRS_LIMIT: usize = 10;

/// Modules listed in the markdown main-sequence section. Like the pair
/// list it is a supporting exhibit with its own cap.
const TOP_DISTANCE_LIMIT: usize = 10;

/// Analyzer entry point.
#[derive(Debug, Default, Clone)]
pub struct CouplingAnalyzer {
    path_filter: AnalyzePathFilter,
    entry_globs: Vec<String>,
    granularity: CouplingGranularity,
    top: Option<usize>,
}

impl CouplingAnalyzer {
    pub fn new() -> Self {
        Self::default()
    }

    /// Cap the markdown module table to the top-N rows by IFC, and the
    /// coupled-pair list to at most that many. JSON output always
    /// carries every module. `None` uses the markdown default of 20.
    pub fn with_top(mut self, top: Option<usize>) -> Self {
        self.top = top;
        self
    }

    /// Apply a whole [`CouplingOptions`] group. The CLI flags and the
    /// `[profile.<name>.coupling]` table are the same type, so this is
    /// the only seam between parsed options and the analyzer.
    pub fn with_options(self, opts: CouplingOptions) -> Self {
        self.with_entry_globs(opts.entry_glob)
            .with_granularity(opts.granularity)
            .with_top(opts.top)
    }

    pub fn with_granularity(mut self, granularity: CouplingGranularity) -> Self {
        self.granularity = granularity;
        self
    }

    /// Treat the analyzer's `path` argument as a project root and merge
    /// the TS/JS module trees rooted at every file matching one of
    /// `patterns` (gitignore-aware globs relative to `path`). Empty input
    /// keeps the default single-entry behavior.
    pub fn with_entry_globs(mut self, patterns: Vec<String>) -> Self {
        self.entry_globs = patterns;
        self
    }

    pub fn with_only_tests(mut self, only_tests: bool) -> Self {
        self.path_filter = self.path_filter.with_only_tests(only_tests);
        self
    }

    pub fn with_exclude_tests(mut self, exclude_tests: bool) -> Self {
        self.path_filter = self.path_filter.with_exclude_tests(exclude_tests);
        self
    }

    pub fn with_exclude_patterns(mut self, exclude: Vec<String>) -> Self {
        self.path_filter = self.path_filter.with_exclude_patterns(exclude);
        self
    }

    /// Resolve `path`, build the language-specific module tree, and
    /// produce a report in `format`. Rust resolves the crate root from
    /// a `.rs` file or a directory; TypeScript / JavaScript starts at
    /// the entry source file and follows relative imports; Go and Python
    /// walk a directory for packages and `.py` files respectively.
    pub fn analyze(
        &self,
        path: impl AsRef<Path>,
        format: OutputFormat,
    ) -> Result<String, CouplingAnalyzerError> {
        let path = path.as_ref();
        let mut graph = match (self.granularity, self.entry_globs.is_empty()) {
            (CouplingGranularity::Module, true) => build_graph(path, &self.path_filter)?,
            (CouplingGranularity::Module, false) => {
                build_ts_graph_from_entry_globs(path, &self.entry_globs)?
            }
            (CouplingGranularity::SourceFile, true) => {
                build_source_file_graph(path, &self.path_filter)?
            }
            (CouplingGranularity::SourceFile, false) => {
                return Err(CouplingAnalyzerError::EntryGlobSourceFile);
            }
        };
        let filter = self.path_filter.compile(&graph.root)?;
        graph.modules.retain(|m| filter.includes_path(&m.file));
        let kept: std::collections::HashSet<&ModulePath> =
            graph.modules.iter().map(|m| &m.path).collect();
        graph
            .edges
            .retain(|e| kept.contains(&e.from) && kept.contains(&e.to));
        let census: HashMap<ModulePath, TypeCensus> = graph
            .modules
            .iter()
            .filter_map(|m| m.types.map(|t| (m.path.clone(), t)))
            .collect();
        let paths = module_paths(&graph);
        let report = compute_report(&paths, graph.edges);
        // `compute_report` deduplicates and drops self-loops; the closure
        // walk reuses its cleaned edge list.
        let spans = compute_context_spans(&paths, &report.edges);
        let spans = SpanIndex::new(&spans.modules, &graph.modules);
        let view = ReportView::new(&graph.root, &graph.labeler, &report, &spans, &census);
        match format {
            OutputFormat::Json => {
                serde_json::to_string_pretty(&view).map_err(CouplingAnalyzerError::Serialize)
            }
            OutputFormat::Md => Ok(format_markdown(&view, self.top)),
            OutputFormat::Jsonl => Err(super::jsonl::UnsupportedFormat.into()),
        }
    }
}

/// A [`CouplingReport`] paired with the spelling its module paths should
/// be rendered in. The report itself stays in the canonical `crate::a::b`
/// shape; the labeler knows how the analyzed language writes that.
pub(crate) struct LabeledReport {
    pub(crate) report: CouplingReport,
    pub(crate) labeler: ModuleLabeler,
}

/// Dispatch on language and compute the raw [`CouplingReport`] for `path`,
/// or return `None` when `path` is not anchored at a supported root
/// (e.g. a directory holding no Rust crate, Go module, or Python files).
///
/// This is the language-agnostic entry point the SessionStart summary
/// hook needs: it wants the metrics, not the analyzer's JSON/markdown
/// rendering, and it must not be pinned to a single language the way a
/// direct `lens_rust::build_module_tree` call would be. `UnsupportedRoot`
/// is folded into `None` because "this directory isn't the kind of root
/// we analyze" is not an error worth surfacing at session start.
pub(crate) fn report_for_path(path: &Path) -> Result<Option<LabeledReport>, CouplingAnalyzerError> {
    let graph = match build_graph(path, &AnalyzePathFilter::new()) {
        Ok(graph) => graph,
        Err(CouplingAnalyzerError::UnsupportedRoot { .. }) => return Ok(None),
        Err(e) => return Err(e),
    };
    let labeler = graph.labeler.clone();
    Ok(Some(LabeledReport {
        report: compute_report(&module_paths(&graph), graph.edges),
        labeler,
    }))
}

#[derive(Debug, Serialize)]
struct ReportView<'a> {
    crate_root: String,
    module_count: usize,
    edge_count: usize,
    cycle_count: usize,
    modules: Vec<ModuleView>,
    edges: Vec<EdgeView<'a>>,
    pairs: Vec<PairView>,
    cycles: Vec<CycleView>,
}

impl<'a> ReportView<'a> {
    fn new(
        root: &Path,
        labeler: &ModuleLabeler,
        report: &'a CouplingReport,
        spans: &SpanIndex<'_>,
        census: &HashMap<ModulePath, TypeCensus>,
    ) -> Self {
        Self {
            crate_root: root.display().to_string(),
            module_count: report.modules.len(),
            edge_count: report.number_of_couplings,
            cycle_count: report.cycles.len(),
            modules: report
                .modules
                .iter()
                .map(|m| {
                    ModuleView::new(m, labeler, spans.get(&m.path), census.get(&m.path).copied())
                })
                .collect(),
            edges: report
                .edges
                .iter()
                .map(|e| EdgeView::new(e, labeler))
                .collect(),
            pairs: report
                .pairs
                .iter()
                .map(|p| PairView::new(p, labeler))
                .collect(),
            cycles: report
                .cycles
                .iter()
                .map(|c| CycleView::new(c, labeler))
                .collect(),
        }
    }
}

#[derive(Debug, Serialize)]
struct ModuleView {
    path: String,
    fan_in: usize,
    fan_out: usize,
    ifc: u64,
    /// Robert C. Martin's instability `I = Ce / (Ca + Ce)`. Omitted from
    /// JSON when the module has no edges (so the ratio is undefined).
    #[serde(skip_serializing_if = "Option::is_none")]
    instability: Option<f64>,
    /// Modules reachable through one or more outgoing edges, excluding
    /// the module itself.
    transitive: usize,
    /// Distinct source files those reachable modules live in, excluding
    /// the module's own file: inline modules sharing a file count once.
    files: usize,
    /// Abstract and concrete type declarations counted for the module.
    /// Omitted where the language takes no census (TS/JS, Python, Quint).
    #[serde(skip_serializing_if = "Option::is_none")]
    abstract_types: Option<usize>,
    #[serde(skip_serializing_if = "Option::is_none")]
    concrete_types: Option<usize>,
    /// Martin's abstractness `A = Na / Nc`. Omitted when the module
    /// declares no types or the language takes no census.
    #[serde(skip_serializing_if = "Option::is_none")]
    abstractness: Option<f64>,
    /// Distance from the main sequence `D = |A + I - 1|`. Omitted unless
    /// both `abstractness` and `instability` are defined.
    #[serde(skip_serializing_if = "Option::is_none")]
    distance: Option<f64>,
}

impl ModuleView {
    fn new(
        m: &ModuleMetrics,
        labeler: &ModuleLabeler,
        span: Span,
        census: Option<TypeCensus>,
    ) -> Self {
        let abstractness = census.and_then(TypeCensus::abstractness);
        let distance = abstractness
            .zip(m.instability)
            .map(|(a, i)| main_sequence_distance(a, i));
        Self {
            path: labeler.label(&m.path),
            fan_in: m.fan_in,
            fan_out: m.fan_out,
            ifc: m.ifc,
            instability: m.instability,
            transitive: span.transitive,
            files: span.files,
            abstract_types: census.map(|c| c.abstract_types),
            concrete_types: census.map(|c| c.concrete_types),
            abstractness,
            distance,
        }
    }
}

/// A module's transitive closure, reduced to the two counts the report
/// carries.
#[derive(Debug, Clone, Copy, Default)]
struct Span {
    transitive: usize,
    files: usize,
}

/// Each module's [`Span`], keyed by its canonical path.
struct SpanIndex<'a> {
    by_path: HashMap<&'a ModulePath, Span>,
}

impl<'a> SpanIndex<'a> {
    fn new(spans: &'a [ModuleContextSpan], modules: &[ModuleFile]) -> Self {
        let file_of: HashMap<&ModulePath, &Path> = modules
            .iter()
            .map(|m| (&m.path, m.file.as_path()))
            .collect();
        let by_path = spans
            .iter()
            .map(|s| {
                let home = file_of.get(&s.path).copied();
                let files: BTreeSet<&Path> = s
                    .reachable
                    .iter()
                    .filter_map(|p| file_of.get(p).copied())
                    .filter(|f| Some(*f) != home)
                    .collect();
                let span = Span {
                    transitive: s.transitive,
                    files: files.len(),
                };
                (&s.path, span)
            })
            .collect();
        Self { by_path }
    }

    fn get(&self, path: &ModulePath) -> Span {
        self.by_path.get(path).copied().unwrap_or_default()
    }
}

#[derive(Debug, Serialize)]
struct CycleView {
    size: usize,
    members: Vec<String>,
}

impl CycleView {
    fn new(c: &DependencyCycle, labeler: &ModuleLabeler) -> Self {
        Self {
            size: c.members.len(),
            members: c.members.iter().map(|m| labeler.label(m)).collect(),
        }
    }
}

#[derive(Debug, Serialize)]
struct EdgeView<'a> {
    from: String,
    to: String,
    symbol: &'a str,
    kind: &'static str,
}

impl<'a> EdgeView<'a> {
    fn new(e: &'a CouplingEdge, labeler: &ModuleLabeler) -> Self {
        Self {
            from: labeler.label(&e.from),
            to: labeler.label(&e.to),
            symbol: e.symbol.as_str(),
            kind: e.kind.as_str(),
        }
    }
}

#[derive(Debug, Serialize)]
struct PairView {
    a: String,
    b: String,
    shared_symbols: usize,
}

impl PairView {
    fn new(p: &PairCoupling, labeler: &ModuleLabeler) -> Self {
        Self {
            a: labeler.label(&p.a),
            b: labeler.label(&p.b),
            shared_symbols: p.shared_symbols,
        }
    }
}

fn format_markdown(view: &ReportView<'_>, top: Option<usize>) -> String {
    let limit = top.unwrap_or(DEFAULT_TOP);
    let mut out = format!(
        "# Coupling report: {} ({} module(s), {} edge(s), {} cycle(s))\n",
        view.crate_root, view.module_count, view.edge_count, view.cycle_count,
    );
    if view.modules.is_empty() {
        out.push_str("\n_No modules discovered._\n");
        return out;
    }
    render_modules_table(&mut out, &view.modules, limit);
    // Cycles are deliberately uncapped: a truncated cycle list reads as
    // "these are the cycles" while hiding the rest, and the list is
    // short whenever the news is good.
    render_cycles(&mut out, &view.cycles);
    render_distance(&mut out, &view.modules, limit.min(TOP_DISTANCE_LIMIT));
    render_pairs(&mut out, &view.pairs, limit.min(TOP_PAIRS_LIMIT));
    out
}

fn render_modules_table(out: &mut String, modules: &[ModuleView], limit: usize) {
    // writeln! into a String cannot fail; the result is swallowed
    // deliberately rather than unwrapped to satisfy the workspace's
    // `unwrap_used` lint.
    let _ = writeln!(out, "\n## Modules (by IFC desc, top {limit})\n");
    let _ = writeln!(
        out,
        "| module | fan_in | fan_out | ifc | instability | transitive | files |"
    );
    let _ = writeln!(out, "| --- | ---: | ---: | ---: | ---: | ---: | ---: |");
    let mut sorted: Vec<&ModuleView> = modules.iter().collect();
    sorted.sort_by(|a, b| {
        b.ifc
            .cmp(&a.ifc)
            .then_with(|| b.fan_in.cmp(&a.fan_in))
            .then_with(|| b.fan_out.cmp(&a.fan_out))
            .then_with(|| a.path.cmp(&b.path))
    });
    for m in sorted.iter().take(limit) {
        let _ = writeln!(
            out,
            "| {} | {} | {} | {} | {} | {} | {} |",
            m.path,
            m.fan_in,
            m.fan_out,
            m.ifc,
            format_optional_f64(m.instability, 2),
            m.transitive,
            m.files,
        );
    }
    render_overflow(
        out,
        sorted.len(),
        sorted.len().min(limit),
        "lower-IFC module(s)",
    );
}

fn render_cycles(out: &mut String, cycles: &[CycleView]) {
    if cycles.is_empty() {
        return;
    }
    let _ = writeln!(out, "\n## Dependency cycles\n");
    for c in cycles {
        let _ = writeln!(out, "- {} module(s): {}", c.size, c.members.join(" → "));
    }
}

/// Modules furthest from the main sequence, with the side of the line
/// they fall on: below it (`A + I < 1`) is stable and concrete, the
/// zone of pain, where dependents pin a module that offers no
/// abstraction to extend; above it is unstable and abstract, the zone of
/// uselessness. Modules on the line (`D = 0`) are not listed.
fn render_distance(out: &mut String, modules: &[ModuleView], limit: usize) {
    let mut ranked: Vec<(&ModuleView, f64, f64, f64)> = modules
        .iter()
        .filter_map(|m| Some((m, m.abstractness?, m.instability?, m.distance?)))
        .filter(|&(_, _, _, d)| d > 0.0)
        .collect();
    if ranked.is_empty() {
        return;
    }
    ranked.sort_by(|a, b| {
        b.3.total_cmp(&a.3)
            .then_with(|| b.0.fan_in.cmp(&a.0.fan_in))
            .then_with(|| a.0.path.cmp(&b.0.path))
    });
    let _ = writeln!(
        out,
        "\n## Main-sequence distance (D = |A + I - 1| desc, top {limit})\n"
    );
    let _ = writeln!(
        out,
        "| module | fan_in | A | I | D | types (abstract/concrete) | side |"
    );
    let _ = writeln!(out, "| --- | ---: | ---: | ---: | ---: | ---: | --- |");
    for &(m, a, i, d) in ranked.iter().take(limit) {
        let side = if a + i < 1.0 {
            "stable+concrete"
        } else {
            "unstable+abstract"
        };
        let _ = writeln!(
            out,
            "| {} | {} | {a:.2} | {i:.2} | {d:.2} | {}/{} | {side} |",
            m.path,
            m.fan_in,
            m.abstract_types.unwrap_or(0),
            m.concrete_types.unwrap_or(0),
        );
    }
    let _ = writeln!(
        out,
        "\n_stable+concrete costs only where the module changes: value-type modules sit there \
         harmlessly; cross-check churn with `analyze hotspot`._"
    );
    let omitted = ranked.len().saturating_sub(limit);
    if omitted > 0 {
        let _ = writeln!(
            out,
            "_{omitted} module(s) closer to the main sequence not shown; use --format json._",
        );
    }
}

fn render_pairs(out: &mut String, pairs: &[PairView], limit: usize) {
    if pairs.is_empty() {
        return;
    }
    let _ = writeln!(out, "\n## Top coupled pairs\n");
    for p in pairs.iter().take(limit) {
        let _ = writeln!(out, "- {} ↔ {} ({} symbol(s))", p.a, p.b, p.shared_symbols);
    }
    render_overflow(out, pairs.len(), pairs.len().min(limit), "pair(s)");
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::test_support::write_file;
    use std::path::PathBuf;

    fn small_crate(dir: &Path) -> PathBuf {
        // Layout:
        //   lib.rs declares mod a; mod b;
        //   a.rs declares pub fn helper() and pub struct Foo
        //   b.rs uses crate::a::Foo and calls crate::a::helper()
        let lib = write_file(dir, "lib.rs", "pub mod a;\npub mod b;\n");
        write_file(dir, "a.rs", "pub fn helper() {}\npub struct Foo;\n");
        write_file(
            dir,
            "b.rs",
            r#"
            use crate::a::Foo;
            fn _x(_f: Foo) { crate::a::helper(); }
            "#,
        );
        lib
    }

    #[test]
    fn json_report_includes_top_level_counts() {
        let dir = tempfile::tempdir().unwrap();
        let lib = small_crate(dir.path());
        let json = CouplingAnalyzer::new()
            .analyze(&lib, OutputFormat::Json)
            .unwrap();
        let parsed: serde_json::Value = serde_json::from_str(&json).unwrap();
        // 3 modules: crate, crate::a, crate::b.
        assert_eq!(parsed["module_count"], 3);
        assert!(parsed["edge_count"].as_u64().unwrap() >= 2);
    }

    #[test]
    fn json_report_records_fan_in_fan_out_and_ifc() {
        let dir = tempfile::tempdir().unwrap();
        let lib = small_crate(dir.path());
        let json = CouplingAnalyzer::new()
            .analyze(&lib, OutputFormat::Json)
            .unwrap();
        let parsed: serde_json::Value = serde_json::from_str(&json).unwrap();
        let modules = parsed["modules"].as_array().unwrap();
        let a = modules
            .iter()
            .find(|m| m["path"] == "crate::a")
            .expect("crate::a present");
        let b = modules
            .iter()
            .find(|m| m["path"] == "crate::b")
            .expect("crate::b present");
        // a is depended on by b → fan_in >= 1, fan_out = 0.
        assert!(a["fan_in"].as_u64().unwrap() >= 1);
        assert_eq!(a["fan_out"], 0);
        assert_eq!(a["ifc"], 0);
        // b depends on a → fan_out >= 1, fan_in = 0.
        assert!(b["fan_out"].as_u64().unwrap() >= 1);
        assert_eq!(b["fan_in"], 0);
        assert_eq!(b["ifc"], 0);
    }

    #[test]
    fn json_report_lists_pair_coupling() {
        let dir = tempfile::tempdir().unwrap();
        let lib = small_crate(dir.path());
        let json = CouplingAnalyzer::new()
            .analyze(&lib, OutputFormat::Json)
            .unwrap();
        let parsed: serde_json::Value = serde_json::from_str(&json).unwrap();
        let pairs = parsed["pairs"].as_array().unwrap();
        let a_b = pairs
            .iter()
            .find(|p| {
                (p["a"] == "crate::a" && p["b"] == "crate::b")
                    || (p["a"] == "crate::b" && p["b"] == "crate::a")
            })
            .expect("a-b pair present");
        // {Foo (use), Foo (type), helper (call)} — at least 2 distinct
        // symbols cross the boundary (Foo and helper).
        assert!(a_b["shared_symbols"].as_u64().unwrap() >= 2);
    }

    #[test]
    fn markdown_report_contains_module_table_and_pair_section() {
        let dir = tempfile::tempdir().unwrap();
        let lib = small_crate(dir.path());
        let md = CouplingAnalyzer::new()
            .analyze(&lib, OutputFormat::Md)
            .unwrap();
        assert!(md.contains("# Coupling report:"));
        assert!(md.contains("## Modules"));
        assert!(md.contains("| module |"));
        assert!(md.contains("crate::a"));
        assert!(md.contains("crate::b"));
        assert!(md.contains("Top coupled pairs"));
    }

    /// The module table is the report's longest section — one row per
    /// module — so `--top` has to bound it, and the rows it dropped have
    /// to be counted rather than silently missing.
    #[test]
    fn markdown_module_table_is_capped_by_top_and_reports_what_it_dropped() {
        let dir = tempfile::tempdir().unwrap();
        let lib = small_crate(dir.path());
        let md = CouplingAnalyzer::new()
            .with_top(Some(1))
            .analyze(&lib, OutputFormat::Md)
            .unwrap();
        assert!(md.contains("(by IFC desc, top 1)"), "got: {md}");
        let table = |md: &str| md.split("## Main-sequence").next().unwrap().to_owned();
        // Three modules exist (crate, crate::a, crate::b); one row of
        // the table survives and the other two are accounted for.
        assert_eq!(table(&md).matches("| crate").count(), 1, "got: {md}");
        assert!(
            md.contains("+2 more lower-IFC module(s) not shown. Narrow the path or filters"),
            "got: {md}",
        );

        // Above the module count the note disappears entirely.
        let md = CouplingAnalyzer::new()
            .with_top(Some(50))
            .analyze(&lib, OutputFormat::Md)
            .unwrap();
        assert!(!md.contains("not shown"), "got: {md}");
        assert_eq!(table(&md).matches("| crate").count(), 3, "got: {md}");
    }

    /// JSON is the machine-readable half and must stay complete: `--top`
    /// is a markdown-rendering cap, not a filter on the analysis.
    #[test]
    fn top_does_not_touch_the_json_report() {
        let dir = tempfile::tempdir().unwrap();
        let lib = small_crate(dir.path());
        let json = CouplingAnalyzer::new()
            .with_top(Some(1))
            .analyze(&lib, OutputFormat::Json)
            .unwrap();
        let parsed: serde_json::Value = serde_json::from_str(&json).unwrap();
        assert_eq!(parsed["module_count"], 3);
        assert_eq!(parsed["modules"].as_array().map(Vec::len), Some(3));
    }

    #[test]
    fn path_filters_apply_to_module_tree() {
        let dir = tempfile::tempdir().unwrap();
        let lib = write_file(
            dir.path(),
            "lib.rs",
            "pub mod prod;\npub mod foo_test;\npub mod generated;\n",
        );
        write_file(dir.path(), "prod.rs", "pub fn prod() {}\n");
        write_file(dir.path(), "foo_test.rs", "pub fn test_case() {}\n");
        write_file(dir.path(), "generated.rs", "pub fn generated() {}\n");

        let only_tests = CouplingAnalyzer::new()
            .with_only_tests(true)
            .analyze(&lib, OutputFormat::Json)
            .unwrap();
        let parsed: serde_json::Value = serde_json::from_str(&only_tests).unwrap();
        assert_eq!(parsed["module_count"], 1);
        assert_eq!(parsed["modules"][0]["path"], "crate::foo_test");

        let exclude_tests = CouplingAnalyzer::new()
            .with_exclude_tests(true)
            .analyze(&lib, OutputFormat::Json)
            .unwrap();
        let parsed: serde_json::Value = serde_json::from_str(&exclude_tests).unwrap();
        let modules: Vec<&str> = parsed["modules"]
            .as_array()
            .unwrap()
            .iter()
            .map(|m| m["path"].as_str().unwrap())
            .collect();
        assert!(modules.contains(&"crate"));
        assert!(modules.contains(&"crate::prod"));
        assert!(!modules.contains(&"crate::foo_test"));

        let exclude_generated = CouplingAnalyzer::new()
            .with_exclude_patterns(vec!["generated.rs".to_owned()])
            .analyze(&lib, OutputFormat::Json)
            .unwrap();
        let parsed: serde_json::Value = serde_json::from_str(&exclude_generated).unwrap();
        let modules: Vec<&str> = parsed["modules"]
            .as_array()
            .unwrap()
            .iter()
            .map(|m| m["path"].as_str().unwrap())
            .collect();
        assert!(!modules.contains(&"crate::generated"));
    }

    #[test]
    fn directory_root_detects_src_lib_rs() {
        let dir = tempfile::tempdir().unwrap();
        // Layout matches `cargo new --lib`.
        write_file(dir.path(), "src/lib.rs", "pub fn solo() {}\n");
        let json = CouplingAnalyzer::new()
            .analyze(dir.path(), OutputFormat::Json)
            .unwrap();
        let parsed: serde_json::Value = serde_json::from_str(&json).unwrap();
        assert_eq!(parsed["module_count"], 1);
    }

    #[test]
    fn directory_root_falls_back_to_src_main_rs() {
        let dir = tempfile::tempdir().unwrap();
        write_file(dir.path(), "src/main.rs", "fn main() {}\n");
        let json = CouplingAnalyzer::new()
            .analyze(dir.path(), OutputFormat::Json)
            .unwrap();
        let parsed: serde_json::Value = serde_json::from_str(&json).unwrap();
        assert_eq!(parsed["module_count"], 1);
    }

    #[test]
    fn unsupported_extension_is_an_error() {
        let dir = tempfile::tempdir().unwrap();
        let f = write_file(dir.path(), "notes.txt", "hello");
        let err = CouplingAnalyzer::new()
            .analyze(&f, OutputFormat::Json)
            .unwrap_err();
        assert!(matches!(err, CouplingAnalyzerError::UnsupportedRoot { .. }));
    }

    #[test]
    fn missing_path_surfaces_io_error() {
        let err = CouplingAnalyzer::new()
            .analyze(
                Path::new("/definitely/does/not/exist.rs"),
                OutputFormat::Json,
            )
            .unwrap_err();
        assert!(matches!(err, CouplingAnalyzerError::Io { .. }));
    }

    #[test]
    fn missing_mod_file_surfaces_missing_mod_error() {
        let dir = tempfile::tempdir().unwrap();
        let lib = write_file(dir.path(), "lib.rs", "mod ghost;\n");
        let err = CouplingAnalyzer::new()
            .analyze(&lib, OutputFormat::Json)
            .unwrap_err();
        assert!(matches!(err, CouplingAnalyzerError::MissingMod { .. }));
    }

    #[test]
    fn invalid_rust_surfaces_parse_error() {
        let dir = tempfile::tempdir().unwrap();
        let lib = write_file(dir.path(), "lib.rs", "fn ??? {");
        let err = CouplingAnalyzer::new()
            .analyze(&lib, OutputFormat::Json)
            .unwrap_err();
        assert!(matches!(err, CouplingAnalyzerError::Parse { .. }));
    }

    /// One unparseable file inside the walked Go module must not poison
    /// the module-wide profile: its package keeps its parseable files'
    /// edges and the report still covers the whole module (issue #494).
    #[test]
    fn go_module_with_one_unparseable_file_still_reports() {
        let dir = tempfile::tempdir().unwrap();
        write_file(dir.path(), "go.mod", "module example.com/p\n");
        write_file(
            dir.path(),
            "a/a.go",
            "package a\n\nimport \"example.com/p/b\"\n\nfunc A() { b.B() }\n",
        );
        write_file(dir.path(), "b/b.go", "package b\n\nfunc B() {}\n");
        write_file(dir.path(), "b/broken.go", "package b\nfunc !!! {");
        let json = CouplingAnalyzer::new()
            .analyze(dir.path(), OutputFormat::Json)
            .unwrap();
        let parsed: serde_json::Value = serde_json::from_str(&json).unwrap();
        let paths: Vec<&str> = parsed["modules"]
            .as_array()
            .unwrap()
            .iter()
            .map(|m| m["path"].as_str().unwrap())
            .collect();
        assert!(paths.contains(&"example.com/p/a"), "got {paths:?}");
        assert!(paths.contains(&"example.com/p/b"), "got {paths:?}");
        let a = parsed["modules"]
            .as_array()
            .unwrap()
            .iter()
            .find(|m| m["path"] == "example.com/p/a")
            .unwrap();
        assert_eq!(a["fan_out"], 1, "the a -> b edge survives the bad file");
    }

    #[test]
    fn json_report_records_instability_for_directional_modules() {
        let dir = tempfile::tempdir().unwrap();
        let lib = small_crate(dir.path());
        let json = CouplingAnalyzer::new()
            .analyze(&lib, OutputFormat::Json)
            .unwrap();
        let parsed: serde_json::Value = serde_json::from_str(&json).unwrap();
        let modules = parsed["modules"].as_array().unwrap();
        let a = modules.iter().find(|m| m["path"] == "crate::a").unwrap();
        let b = modules.iter().find(|m| m["path"] == "crate::b").unwrap();
        // a is only depended on (Ce=0, Ca>0), so I = 0.
        assert_eq!(a["instability"].as_f64().unwrap(), 0.0);
        // b only depends on others (Ca=0, Ce>0), so I = 1.
        assert_eq!(b["instability"].as_f64().unwrap(), 1.0);
    }

    /// `a` is depended on (I = 0) and declares one struct and no trait
    /// (A = 0): the corner of the zone of pain. `b` declares no types,
    /// so it carries a census but no abstractness, and no distance.
    #[test]
    fn json_report_records_abstractness_and_main_sequence_distance() {
        let dir = tempfile::tempdir().unwrap();
        let lib = small_crate(dir.path());
        let json = CouplingAnalyzer::new()
            .analyze(&lib, OutputFormat::Json)
            .unwrap();
        let parsed: serde_json::Value = serde_json::from_str(&json).unwrap();
        let a = module(&parsed, "crate::a");
        assert_eq!(a["abstract_types"], 0);
        assert_eq!(a["concrete_types"], 1);
        assert_eq!(a["abstractness"].as_f64(), Some(0.0));
        assert_eq!(a["distance"].as_f64(), Some(1.0));
        let b = module(&parsed, "crate::b");
        assert_eq!(b["concrete_types"], 0);
        assert!(b.get("abstractness").is_none(), "got {b}");
        assert!(b.get("distance").is_none(), "got {b}");
    }

    /// A stable module of traits sits on the main sequence (A = 1,
    /// I = 0), so it gets a distance of zero and no markdown row. The
    /// stable concrete one is listed on the stable+concrete side, and a
    /// half-stable module of traits (A = 1, I = 0.5) on the other side —
    /// a case where `A + I` and `A * I` disagree about the side.
    #[test]
    fn markdown_distance_section_lists_off_sequence_modules_only() {
        let dir = tempfile::tempdir().unwrap();
        let lib = write_file(
            dir.path(),
            "lib.rs",
            "pub mod port;\npub mod model;\npub mod plug;\npub mod app;\n",
        );
        write_file(dir.path(), "port.rs", "pub trait Store {}\n");
        write_file(dir.path(), "model.rs", "pub struct Row;\n");
        write_file(
            dir.path(),
            "plug.rs",
            "use crate::model::Row;\npub trait Plug { fn f(&self, r: Row); }\n",
        );
        write_file(
            dir.path(),
            "app.rs",
            "use crate::port::Store;\nuse crate::model::Row;\nuse crate::plug::Plug;\nfn _f(_s: &dyn Store, _r: Row, _p: &dyn Plug) {}\n",
        );
        let json = CouplingAnalyzer::new()
            .analyze(&lib, OutputFormat::Json)
            .unwrap();
        let parsed: serde_json::Value = serde_json::from_str(&json).unwrap();
        assert_eq!(
            module(&parsed, "crate::port")["distance"].as_f64(),
            Some(0.0)
        );

        let md = CouplingAnalyzer::new()
            .analyze(&lib, OutputFormat::Md)
            .unwrap();
        let section = md
            .split("## Main-sequence distance")
            .nth(1)
            .and_then(|rest| rest.split("\n## ").next())
            .expect("distance section");
        assert!(
            section.contains("| crate::model | 2 | 0.00 | 0.00 | 1.00 | 0/1 | stable+concrete |"),
            "got: {md}"
        );
        assert!(
            section.contains("| crate::plug | 1 | 1.00 | 0.50 | 0.50 | 1/0 | unstable+abstract |"),
            "got: {md}"
        );
        assert!(!section.contains("crate::port"), "got: {md}");
        assert!(!section.contains("not shown"), "got: {md}");

        // `--top 1` keeps the furthest module and counts the other.
        let md = CouplingAnalyzer::new()
            .with_top(Some(1))
            .analyze(&lib, OutputFormat::Md)
            .unwrap();
        assert!(
            md.contains("_1 module(s) closer to the main sequence not shown"),
            "got: {md}"
        );
    }

    #[test]
    fn typescript_modules_carry_no_abstractness() {
        let dir = tempfile::tempdir().unwrap();
        let main = write_file(
            dir.path(),
            "main.ts",
            "import { Row } from './model'; export const r: Row = { id: 1 };\n",
        );
        write_file(
            dir.path(),
            "model.ts",
            "export interface Row { id: number }\n",
        );
        let json = CouplingAnalyzer::new()
            .analyze(&main, OutputFormat::Json)
            .unwrap();
        let parsed: serde_json::Value = serde_json::from_str(&json).unwrap();
        let model = module(&parsed, "model");
        for key in [
            "abstract_types",
            "concrete_types",
            "abstractness",
            "distance",
        ] {
            assert!(model.get(key).is_none(), "{key} in {model}");
        }
    }

    #[test]
    fn go_package_abstractness_counts_interfaces() {
        let dir = tempfile::tempdir().unwrap();
        write_file(dir.path(), "go.mod", "module example.com/p\n");
        write_file(
            dir.path(),
            "app/app.go",
            "package app\n\nimport \"example.com/p/store\"\n\nfunc Run(s store.Store) {}\n",
        );
        write_file(
            dir.path(),
            "store/store.go",
            "package store\n\ntype Store interface{ Get() }\n\ntype Mem struct{}\n",
        );
        let json = CouplingAnalyzer::new()
            .analyze(dir.path(), OutputFormat::Json)
            .unwrap();
        let parsed: serde_json::Value = serde_json::from_str(&json).unwrap();
        let store = module(&parsed, "example.com/p/store");
        assert_eq!(store["abstractness"].as_f64(), Some(0.5));
        assert_eq!(store["instability"].as_f64(), Some(0.0));
        assert_eq!(store["distance"].as_f64(), Some(0.5));
    }

    #[test]
    fn json_report_lists_cycles_when_modules_form_an_scc() {
        let dir = tempfile::tempdir().unwrap();
        // a → b via Foo, b → a via Bar — a two-node cycle.
        write_file(dir.path(), "lib.rs", "pub mod a;\npub mod b;\n");
        write_file(
            dir.path(),
            "a.rs",
            "use crate::b::Bar;\npub struct Foo;\nfn _x(_b: Bar) {}\n",
        );
        write_file(
            dir.path(),
            "b.rs",
            "use crate::a::Foo;\npub struct Bar;\nfn _y(_f: Foo) {}\n",
        );
        let json = CouplingAnalyzer::new()
            .analyze(dir.path().join("lib.rs"), OutputFormat::Json)
            .unwrap();
        let parsed: serde_json::Value = serde_json::from_str(&json).unwrap();
        assert_eq!(parsed["cycle_count"], 1);
        let cycles = parsed["cycles"].as_array().unwrap();
        assert_eq!(cycles.len(), 1);
        let members = cycles[0]["members"].as_array().unwrap();
        let names: Vec<&str> = members.iter().map(|m| m.as_str().unwrap()).collect();
        assert!(names.contains(&"crate::a"));
        assert!(names.contains(&"crate::b"));
    }

    #[test]
    fn coupling_error_io_display_includes_path_and_source() {
        let err = CouplingAnalyzerError::Io {
            path: PathBuf::from("/tmp/missing.rs"),
            source: std::io::Error::new(std::io::ErrorKind::NotFound, "missing"),
        };
        let msg = err.to_string();
        assert!(msg.contains("/tmp/missing.rs"), "got {msg}");
        assert!(msg.contains("missing"), "got {msg}");
        assert!(msg.starts_with("failed to read"), "got {msg}");
    }

    #[test]
    fn coupling_error_parse_display_includes_path_and_source() {
        let err = CouplingAnalyzerError::Parse {
            path: PathBuf::from("/tmp/bad.rs"),
            source: Box::<dyn std::error::Error + Send + Sync>::from("syntax".to_owned()),
        };
        let msg = err.to_string();
        assert!(msg.contains("/tmp/bad.rs"), "got {msg}");
        assert!(msg.contains("syntax"), "got {msg}");
        assert!(msg.starts_with("failed to parse"), "got {msg}");
    }

    #[test]
    fn coupling_error_unsupported_root_display_includes_path() {
        let err = CouplingAnalyzerError::UnsupportedRoot {
            path: PathBuf::from("/tmp/odd"),
        };
        let msg = err.to_string();
        assert!(msg.contains("/tmp/odd"), "got {msg}");
        assert!(msg.contains("unsupported analysis root"), "got {msg}");
        // Every backend the dispatch can reach is named, so the message
        // does not read as a Rust-only failure.
        for hint in ["Rust", "TS/JS", "Python", "Go"] {
            assert!(msg.contains(hint), "{hint} missing from {msg}");
        }
    }

    #[test]
    fn coupling_error_missing_mod_display_includes_parent_name_and_path() {
        let err = CouplingAnalyzerError::MissingMod {
            parent: "crate".to_owned(),
            name: "ghost".to_owned(),
            near: PathBuf::from("/tmp/proj"),
        };
        let msg = err.to_string();
        assert!(msg.contains("crate"), "got {msg}");
        assert!(msg.contains("ghost"), "got {msg}");
        assert!(msg.contains("/tmp/proj"), "got {msg}");
    }

    #[test]
    fn coupling_error_serialize_display_includes_inner() {
        let serde_err = serde_json::from_str::<serde_json::Value>("{bad").unwrap_err();
        let err = CouplingAnalyzerError::Serialize(serde_err);
        let msg = err.to_string();
        assert!(msg.contains("serialize"), "got {msg}");
    }

    #[test]
    fn coupling_error_io_source_is_present() {
        use std::error::Error as _;
        let err = CouplingAnalyzerError::Io {
            path: PathBuf::from("/tmp/x"),
            source: std::io::Error::other("denied"),
        };
        assert!(err.source().is_some());
    }

    #[test]
    fn coupling_error_parse_source_is_present() {
        use std::error::Error as _;
        let err = CouplingAnalyzerError::Parse {
            path: PathBuf::from("/tmp/x"),
            source: Box::<dyn std::error::Error + Send + Sync>::from("boom".to_owned()),
        };
        assert!(err.source().is_some());
    }

    #[test]
    fn coupling_error_serialize_source_is_present() {
        use std::error::Error as _;
        let serde_err = serde_json::from_str::<serde_json::Value>("{bad").unwrap_err();
        let err = CouplingAnalyzerError::Serialize(serde_err);
        assert!(err.source().is_some());
    }

    #[test]
    fn coupling_error_variants_without_source_return_none() {
        use std::error::Error as _;
        let err = CouplingAnalyzerError::UnsupportedRoot {
            path: PathBuf::from("/tmp/x"),
        };
        assert!(err.source().is_none());
        let err = CouplingAnalyzerError::MissingMod {
            parent: "crate".into(),
            name: "ghost".into(),
            near: PathBuf::from("/tmp"),
        };
        assert!(err.source().is_none());
    }

    #[test]
    fn typescript_entry_file_reports_fan_in_fan_out_and_pairs() {
        let dir = tempfile::tempdir().unwrap();
        let src = dir.path().join("src");
        std::fs::create_dir_all(&src).unwrap();
        let main = write_file(
            &src,
            "main.ts",
            "import { add } from './util'; export const r = add(1, 2);\n",
        );
        write_file(
            &src,
            "util.ts",
            "export function add(a: number, b: number) { return a + b; }\n",
        );

        let json = CouplingAnalyzer::new()
            .analyze(&main, OutputFormat::Json)
            .unwrap();
        let parsed: serde_json::Value = serde_json::from_str(&json).unwrap();
        assert_eq!(parsed["module_count"], 2);
        assert!(parsed["edge_count"].as_u64().unwrap() >= 1);
        let modules = parsed["modules"].as_array().unwrap();
        // TS modules are files, so they are labelled with their path
        // relative to the module tree's source root — not `crate::…`.
        let main_m = modules.iter().find(|m| m["path"] == "main").expect("main");
        let util_m = modules.iter().find(|m| m["path"] == "util").expect("util");
        assert!(main_m["fan_out"].as_u64().unwrap() >= 1);
        assert_eq!(main_m["fan_in"], 0);
        // util is depended on, so I = 0 (fully stable).
        assert_eq!(util_m["instability"].as_f64().unwrap(), 0.0);
        // main only depends on others, so I = 1 (fully unstable).
        assert_eq!(main_m["instability"].as_f64().unwrap(), 1.0);

        let pairs = parsed["pairs"].as_array().unwrap();
        assert!(pairs.iter().any(|p| {
            (p["a"] == "main" && p["b"] == "util") || (p["a"] == "util" && p["b"] == "main")
        }));
    }

    #[test]
    fn typescript_circular_imports_become_a_cycle() {
        // a → b via Bar, b → a via Foo: a two-node SCC across files.
        let dir = tempfile::tempdir().unwrap();
        let src = dir.path().join("src");
        std::fs::create_dir_all(&src).unwrap();
        let entry = write_file(
            &src,
            "a.ts",
            "import { Bar } from './b'; export class Foo { b?: Bar }\n",
        );
        write_file(
            &src,
            "b.ts",
            "import { Foo } from './a'; export class Bar { a?: Foo }\n",
        );

        let json = CouplingAnalyzer::new()
            .analyze(&entry, OutputFormat::Json)
            .unwrap();
        let parsed: serde_json::Value = serde_json::from_str(&json).unwrap();
        assert_eq!(parsed["cycle_count"], 1);
        let cycles = parsed["cycles"].as_array().unwrap();
        let members: Vec<&str> = cycles[0]["members"]
            .as_array()
            .unwrap()
            .iter()
            .map(|m| m.as_str().unwrap())
            .collect();
        assert!(members.contains(&"a"));
        assert!(members.contains(&"b"));
    }

    #[test]
    fn typescript_markdown_report_contains_module_table() {
        let dir = tempfile::tempdir().unwrap();
        let src = dir.path().join("src");
        std::fs::create_dir_all(&src).unwrap();
        let main = write_file(
            &src,
            "main.ts",
            "import { add } from './util'; export const r = add(1, 2);\n",
        );
        write_file(
            &src,
            "util.ts",
            "export function add(a: number, b: number) { return a + b; }\n",
        );

        let md = CouplingAnalyzer::new()
            .analyze(&main, OutputFormat::Md)
            .unwrap();
        assert!(md.contains("# Coupling report:"));
        assert!(md.contains("## Modules"));
        assert!(md.contains("| main |"));
        assert!(md.contains("| util |"));
        assert!(
            !md.contains("crate::"),
            "TS rows must not be Rust-spelled: {md}"
        );
        assert!(md.contains("Top coupled pairs"));
    }

    #[test]
    fn typescript_path_exclude_drops_modules_and_their_edges() {
        let dir = tempfile::tempdir().unwrap();
        let src = dir.path().join("src");
        std::fs::create_dir_all(&src).unwrap();
        let main = write_file(
            &src,
            "main.ts",
            "import { add } from './generated'; export const r = add(1, 2);\n",
        );
        write_file(
            &src,
            "generated.ts",
            "export function add(a: number, b: number) { return a + b; }\n",
        );

        let json = CouplingAnalyzer::new()
            .with_exclude_patterns(vec!["generated.ts".to_owned()])
            .analyze(&main, OutputFormat::Json)
            .unwrap();
        let parsed: serde_json::Value = serde_json::from_str(&json).unwrap();
        let modules: Vec<&str> = parsed["modules"]
            .as_array()
            .unwrap()
            .iter()
            .map(|m| m["path"].as_str().unwrap())
            .collect();
        assert!(modules.contains(&"main"));
        assert!(!modules.contains(&"generated"));
        // No edges should reference the dropped module.
        for e in parsed["edges"].as_array().unwrap() {
            assert_ne!(e["from"], "generated");
            assert_ne!(e["to"], "generated");
        }
    }

    /// A Go exclude glob is matched against the package's files, not its
    /// directory.
    ///
    /// A Go module is the one place where a module's `file` is a
    /// directory, so filtering the finished module list compared a
    /// directory path against a glob written for files: `vendor/dep/**`
    /// needs a component after `dep/`, so the package survived an
    /// exclusion that every file in it matched. Filtering during the walk
    /// asks about the files, which is what the pattern was written for.
    #[test]
    fn go_exclude_pattern_matching_only_a_packages_files_still_drops_it() {
        let dir = tempfile::tempdir().unwrap();
        write_file(dir.path(), "go.mod", "module github.com/x/proj\n");
        write_file(dir.path(), "main.go", "package main\n\nfunc main() {}\n");
        write_file(dir.path(), "vendor/dep/dep.go", "package dep\n");

        let json = CouplingAnalyzer::new()
            .with_exclude_patterns(vec!["vendor/dep/**".to_owned()])
            .analyze(dir.path(), OutputFormat::Json)
            .unwrap();
        let parsed: serde_json::Value = serde_json::from_str(&json).unwrap();
        let modules: Vec<&str> = parsed["modules"]
            .as_array()
            .unwrap()
            .iter()
            .map(|m| m["path"].as_str().unwrap())
            .collect();
        assert!(modules.contains(&"github.com/x/proj"), "got {modules:?}");
        assert!(
            !modules.contains(&"github.com/x/proj/vendor/dep"),
            "got {modules:?}",
        );
    }

    /// `--exclude-tests` reaches Go test files, which it did not before.
    ///
    /// Filtering the finished module list could only ask whether a
    /// *package directory* looked like a test, so `foo_test.go` sitting
    /// beside production code was always parsed and its imports always
    /// counted — a package's fan-out included dependencies only its tests
    /// had. The walk asks per file, which is the granularity Go puts
    /// tests at.
    #[test]
    fn go_exclude_tests_drops_test_files_beside_production_code() {
        let dir = tempfile::tempdir().unwrap();
        write_file(dir.path(), "go.mod", "module github.com/x/proj\n");
        write_file(dir.path(), "pkg/impl.go", "package pkg\n\nfunc Run() {}\n");
        write_file(
            dir.path(),
            "pkg/impl_test.go",
            concat!(
                "package pkg\n\n",
                "import \"github.com/x/proj/testutil\"\n\n",
                "func TestRun(t *testing.T) { testutil.Helper() }\n",
            ),
        );
        write_file(
            dir.path(),
            "testutil/util.go",
            "package testutil\n\nfunc Helper() {}\n",
        );

        let edges = |analyzer: CouplingAnalyzer| {
            let json = analyzer.analyze(dir.path(), OutputFormat::Json).unwrap();
            let parsed: serde_json::Value = serde_json::from_str(&json).unwrap();
            parsed["edge_count"].as_u64().unwrap()
        };
        assert_eq!(
            edges(CouplingAnalyzer::new()),
            1,
            "the test file's import is an edge"
        );
        assert_eq!(
            edges(CouplingAnalyzer::new().with_exclude_tests(true)),
            0,
            "excluding tests must drop the edge only a test file created",
        );
    }

    /// Two exclusions of the same root must not share one cached graph.
    ///
    /// Before the filter reached the walk, the graph was filter-independent
    /// and the [`AnalysisIndex`] key did not need to carry it. It does now:
    /// without that, whichever analyzer in a profile ran first would decide
    /// what every later one could see.
    ///
    /// [`AnalysisIndex`]: super::index::AnalysisIndex
    #[test]
    fn differently_excluded_runs_do_not_share_a_cached_graph() {
        let dir = tempfile::tempdir().unwrap();
        write_file(dir.path(), "go.mod", "module github.com/x/proj\n");
        write_file(dir.path(), "main.go", "package main\n\nfunc main() {}\n");
        write_file(dir.path(), "vendor/dep/dep.go", "package dep\n");

        let _scope = crate::analyze::index::AnalysisIndexScope::activate();
        let count = |analyzer: CouplingAnalyzer| {
            let json = analyzer.analyze(dir.path(), OutputFormat::Json).unwrap();
            let parsed: serde_json::Value = serde_json::from_str(&json).unwrap();
            parsed["module_count"].as_u64().unwrap()
        };
        let excluded =
            count(CouplingAnalyzer::new().with_exclude_patterns(vec!["vendor/**".to_owned()]));
        let everything = count(CouplingAnalyzer::new());
        assert!(
            everything > excluded,
            "the second run reused the first run's exclusion: {everything} vs {excluded}",
        );
    }

    #[test]
    fn go_module_directory_reports_local_import_edges() {
        let dir = tempfile::tempdir().unwrap();
        write_file(dir.path(), "go.mod", "module github.com/x/proj\n");
        write_file(
            dir.path(),
            "main.go",
            concat!(
                "package main\n\n",
                "import \"github.com/x/proj/pkg/util\"\n\n",
                "func main() { util.Run() }\n",
            ),
        );
        write_file(
            dir.path(),
            "pkg/util/util.go",
            "package util\n\nfunc Run() {}\n",
        );

        let json = CouplingAnalyzer::new()
            .analyze(dir.path(), OutputFormat::Json)
            .unwrap();
        let parsed: serde_json::Value = serde_json::from_str(&json).unwrap();
        let modules: Vec<&str> = parsed["modules"]
            .as_array()
            .unwrap()
            .iter()
            .map(|m| m["path"].as_str().unwrap())
            .collect();
        // Go packages are named by import path, taken from `go.mod`.
        assert!(modules.contains(&"github.com/x/proj"), "got {modules:?}");
        assert!(
            modules.contains(&"github.com/x/proj/pkg/util"),
            "got {modules:?}",
        );
        assert!(parsed["edge_count"].as_u64().unwrap() >= 1);
        let util = parsed["modules"]
            .as_array()
            .unwrap()
            .iter()
            .find(|m| m["path"] == "github.com/x/proj/pkg/util")
            .expect("util module");
        // util is depended on by main, so I = 0 (fully stable).
        assert_eq!(util["instability"].as_f64().unwrap(), 0.0);
    }

    #[test]
    fn go_external_imports_do_not_create_edges() {
        let dir = tempfile::tempdir().unwrap();
        write_file(dir.path(), "go.mod", "module github.com/x/proj\n");
        write_file(
            dir.path(),
            "main.go",
            concat!(
                "package main\n\n",
                "import (\n    \"fmt\"\n    \"github.com/foo/bar\"\n)\n\n",
                "func main() { fmt.Println(bar.Stuff) }\n",
            ),
        );

        let json = CouplingAnalyzer::new()
            .analyze(dir.path(), OutputFormat::Json)
            .unwrap();
        let parsed: serde_json::Value = serde_json::from_str(&json).unwrap();
        assert_eq!(parsed["edge_count"], 0);
    }

    #[test]
    fn python_package_directory_reports_in_tree_import_edges() {
        let dir = tempfile::tempdir().unwrap();
        write_file(dir.path(), "__init__.py", "");
        write_file(
            dir.path(),
            "app.py",
            concat!(
                "import os\n",
                "from util.text import slugify\n\n",
                "def main():\n    return slugify(os.getcwd())\n",
            ),
        );
        write_file(dir.path(), "util/__init__.py", "");
        write_file(
            dir.path(),
            "util/text.py",
            "def slugify(value):\n    return value.lower()\n",
        );

        let json = CouplingAnalyzer::new()
            .analyze(dir.path(), OutputFormat::Json)
            .unwrap();
        let parsed: serde_json::Value = serde_json::from_str(&json).unwrap();
        let modules: Vec<&str> = parsed["modules"]
            .as_array()
            .unwrap()
            .iter()
            .map(|m| m["path"].as_str().unwrap())
            .collect();
        // Python modules are spelled with dots, relative to the root.
        assert!(modules.contains(&"app"), "got {modules:?}");
        assert!(modules.contains(&"util.text"), "got {modules:?}");
        // `import os` is stdlib and resolves to nothing in-tree, so the
        // only edge is app -> util.text.
        assert_eq!(parsed["edge_count"], 1);
        assert_eq!(parsed["edges"][0]["from"], "app");
        assert_eq!(parsed["edges"][0]["to"], "util.text");
    }

    #[test]
    fn python_file_root_is_a_single_module() {
        let dir = tempfile::tempdir().unwrap();
        let file = write_file(dir.path(), "solo.py", "def f():\n    return 1\n");
        let json = CouplingAnalyzer::new()
            .analyze(&file, OutputFormat::Json)
            .unwrap();
        let parsed: serde_json::Value = serde_json::from_str(&json).unwrap();
        assert_eq!(parsed["module_count"], 1);
        assert_eq!(parsed["edge_count"], 0);
    }

    #[test]
    fn markdown_report_renders_cycles_when_present() {
        let dir = tempfile::tempdir().unwrap();
        write_file(dir.path(), "lib.rs", "pub mod a;\npub mod b;\n");
        write_file(
            dir.path(),
            "a.rs",
            "use crate::b::Bar;\npub struct Foo;\nfn _x(_b: Bar) {}\n",
        );
        write_file(
            dir.path(),
            "b.rs",
            "use crate::a::Foo;\npub struct Bar;\nfn _y(_f: Foo) {}\n",
        );
        let md = CouplingAnalyzer::new()
            .analyze(dir.path().join("lib.rs"), OutputFormat::Md)
            .unwrap();
        assert!(md.contains("Dependency cycles"));
        assert!(md.contains("instability"));
    }

    fn module<'v>(parsed: &'v serde_json::Value, path: &str) -> &'v serde_json::Value {
        parsed["modules"]
            .as_array()
            .unwrap()
            .iter()
            .find(|m| m["path"] == path)
            .unwrap_or_else(|| panic!("{path} present in {parsed}"))
    }

    /// `crate::a → crate::b → crate::c`: a's closure is the whole chain,
    /// c is a leaf. The closure counts modules and the files they span.
    #[rstest::rstest]
    #[case("crate::a", 2, 2)]
    #[case("crate::b", 1, 1)]
    #[case("crate::c", 0, 0)]
    fn json_report_records_transitive_span_and_files(
        #[case] path: &str,
        #[case] transitive: u64,
        #[case] files: u64,
    ) {
        let dir = tempfile::tempdir().unwrap();
        let lib = write_file(dir.path(), "lib.rs", "pub mod a;\npub mod b;\npub mod c;\n");
        write_file(
            dir.path(),
            "a.rs",
            "use crate::b::Bar;\npub fn _x(_b: Bar) {}\n",
        );
        write_file(
            dir.path(),
            "b.rs",
            "use crate::c::Quux;\npub struct Bar;\npub fn _y(_q: Quux) {}\n",
        );
        write_file(dir.path(), "c.rs", "pub struct Quux;\n");
        let json = CouplingAnalyzer::new()
            .analyze(&lib, OutputFormat::Json)
            .unwrap();
        let parsed: serde_json::Value = serde_json::from_str(&json).unwrap();
        let m = module(&parsed, path);
        assert_eq!(m["transitive"], transitive);
        assert_eq!(m["files"], files);
    }

    #[test]
    fn markdown_module_table_carries_the_span_columns() {
        let dir = tempfile::tempdir().unwrap();
        let lib = small_crate(dir.path());
        let md = CouplingAnalyzer::new()
            .analyze(&lib, OutputFormat::Md)
            .unwrap();
        assert!(md.contains("| transitive | files |"), "got: {md}");
        // crate::b reaches crate::a, one module in one other file.
        assert!(
            md.contains("| crate::b | 0 | 1 | 0 | 1.00 | 1 | 1 |"),
            "got: {md}"
        );
    }

    /// A module in a cycle never counts itself in its own closure.
    #[test]
    fn cycle_does_not_count_a_module_in_its_own_span() {
        let dir = tempfile::tempdir().unwrap();
        write_file(dir.path(), "lib.rs", "pub mod a;\npub mod b;\n");
        write_file(
            dir.path(),
            "a.rs",
            "use crate::b::Bar;\npub struct Foo;\nfn _x(_b: Bar) {}\n",
        );
        write_file(
            dir.path(),
            "b.rs",
            "use crate::a::Foo;\npub struct Bar;\nfn _y(_f: Foo) {}\n",
        );
        let json = CouplingAnalyzer::new()
            .analyze(dir.path().join("lib.rs"), OutputFormat::Json)
            .unwrap();
        let parsed: serde_json::Value = serde_json::from_str(&json).unwrap();
        assert_eq!(module(&parsed, "crate::a")["transitive"], 1);
        assert_eq!(module(&parsed, "crate::a")["files"], 1);
    }

    /// Inline modules share their parent's file, so reaching a sibling
    /// inline module adds a module to the closure but no file.
    #[test]
    fn inline_modules_share_a_file_so_files_dedupe() {
        let dir = tempfile::tempdir().unwrap();
        let lib = write_file(
            dir.path(),
            "lib.rs",
            r#"
            pub mod leaf;
            pub mod host {
                use crate::leaf::Leaf;
                pub fn _x(_l: Leaf) {}
                pub fn _y() { crate::sibling::ping(); }
            }
            pub mod sibling {
                pub fn ping() {}
            }
            "#,
        );
        write_file(dir.path(), "leaf.rs", "pub struct Leaf;\n");
        let json = CouplingAnalyzer::new()
            .analyze(&lib, OutputFormat::Json)
            .unwrap();
        let parsed: serde_json::Value = serde_json::from_str(&json).unwrap();
        let host = module(&parsed, "crate::host");
        assert_eq!(host["transitive"], 2);
        assert_eq!(host["files"], 1);
    }

    /// An excluded module is out of the closure too, not just out of the
    /// table: its file is not one the agent has to read.
    #[test]
    fn excluded_modules_leave_the_transitive_span() {
        let dir = tempfile::tempdir().unwrap();
        let lib = write_file(dir.path(), "lib.rs", "pub mod a;\npub mod b;\npub mod c;\n");
        write_file(
            dir.path(),
            "a.rs",
            "use crate::b::Bar;\npub fn _x(_b: Bar) {}\n",
        );
        write_file(
            dir.path(),
            "b.rs",
            "use crate::c::Quux;\npub struct Bar;\npub fn _y(_q: Quux) {}\n",
        );
        write_file(dir.path(), "c.rs", "pub struct Quux;\n");
        let json = CouplingAnalyzer::new()
            .with_exclude_patterns(vec!["c.rs".to_owned()])
            .analyze(&lib, OutputFormat::Json)
            .unwrap();
        let parsed: serde_json::Value = serde_json::from_str(&json).unwrap();
        assert_eq!(module(&parsed, "crate::a")["transitive"], 1);
    }

    /// Two TS entries sharing a transitively-imported file: the shared
    /// file collapses to one module in the merged graph.
    #[test]
    fn entry_globs_merge_trees_and_dedupe_shared_imports() {
        let dir = tempfile::tempdir().unwrap();
        write_file(
            dir.path(),
            "app/page.tsx",
            "import { sharedUtil } from '../lib/util';\nexport default function Page() { return sharedUtil(); }\n",
        );
        write_file(
            dir.path(),
            "app/route.ts",
            "import { sharedUtil } from '../lib/util';\nexport function GET() { return sharedUtil(); }\n",
        );
        write_file(
            dir.path(),
            "lib/util.ts",
            "export const sharedUtil = () => 'ok';\n",
        );
        let json = CouplingAnalyzer::new()
            .with_entry_globs(vec![
                "app/**/page.tsx".to_owned(),
                "app/**/route.ts".to_owned(),
            ])
            .analyze(dir.path(), OutputFormat::Json)
            .unwrap();
        let parsed: serde_json::Value = serde_json::from_str(&json).unwrap();
        let paths: Vec<&str> = parsed["modules"]
            .as_array()
            .unwrap()
            .iter()
            .map(|m| m["path"].as_str().unwrap())
            .collect();
        assert_eq!(parsed["module_count"], 3, "got {paths:?}");
        assert!(paths.iter().any(|p| p.ends_with("util")), "got {paths:?}");
        let util = paths.iter().find(|p| p.ends_with("util")).unwrap();
        assert_eq!(module(&parsed, util)["fan_in"], 2);
    }

    /// A glob that incidentally catches a non-TS sibling skips it rather
    /// than failing the run.
    #[test]
    fn entry_globs_skip_non_ts_matches() {
        let dir = tempfile::tempdir().unwrap();
        write_file(
            dir.path(),
            "app/page.tsx",
            "import { x } from './data';\nexport default function P() { return x; }\n",
        );
        write_file(dir.path(), "app/data.ts", "export const x = 1;\n");
        write_file(dir.path(), "app/data.json", "{\"x\": 1}\n");
        let json = CouplingAnalyzer::new()
            .with_entry_globs(vec!["app/*".to_owned()])
            .analyze(dir.path(), OutputFormat::Json)
            .unwrap();
        let parsed: serde_json::Value = serde_json::from_str(&json).unwrap();
        assert_eq!(parsed["module_count"], 2, "got {parsed}");
    }

    #[rstest::rstest]
    #[case::no_matches(&["app/**/page.tsx"], false)]
    #[case::invalid_pattern(&["["], false)]
    #[case::file_base(&["**/*.ts"], true)]
    fn entry_globs_reject_unusable_input(#[case] patterns: &[&str], #[case] file_base: bool) {
        let dir = tempfile::tempdir().unwrap();
        let entry = write_file(dir.path(), "src/main.ts", "export const x = 1;\n");
        let base = if file_base {
            entry
        } else {
            dir.path().to_path_buf()
        };
        let err = CouplingAnalyzer::new()
            .with_entry_globs(patterns.iter().map(|p| (*p).to_owned()).collect())
            .analyze(&base, OutputFormat::Json)
            .unwrap_err();
        let expected = match patterns[0] {
            "[" => matches!(err, CouplingAnalyzerError::InvalidEntryGlob { .. }),
            _ if file_base => matches!(err, CouplingAnalyzerError::EntryGlobBaseNotDir { .. }),
            _ => matches!(err, CouplingAnalyzerError::EntryGlobNoMatches { .. }),
        };
        assert!(expected, "got {err:?}");
    }

    fn source_file_report(
        entry_globs: &[&str],
    ) -> Result<serde_json::Value, CouplingAnalyzerError> {
        let dir = tempfile::tempdir().unwrap();
        write_file(dir.path(), "go.mod", "module example.com/m\n");
        write_file(
            dir.path(),
            "pkg/s.go",
            "package pkg\n\ntype S struct{ a, b int }\n\nconst Max = 1\n",
        );
        write_file(
            dir.path(),
            "pkg/m.go",
            "package pkg\n\nfunc (s *S) M() int { return s.a + s.b + Max }\n\nfunc go1() {}\n",
        );
        write_file(
            dir.path(),
            "main.go",
            "package main\n\nimport \"example.com/m/pkg\"\n\nfunc main() { var s pkg.S; s.M() }\n",
        );
        CouplingAnalyzer::new()
            .with_granularity(CouplingGranularity::SourceFile)
            .with_entry_globs(entry_globs.iter().map(|&g| g.to_owned()).collect())
            .analyze(dir.path(), OutputFormat::Json)
            .map(|json| serde_json::from_str(&json).unwrap())
    }

    #[test]
    fn source_file_granularity_looks_inside_a_go_package() {
        let report = source_file_report(&[]).unwrap();
        let edges: Vec<(&str, &str, &str, &str)> = report["edges"]
            .as_array()
            .unwrap()
            .iter()
            .map(|e| {
                let text = |key: &str| e[key].as_str().unwrap();
                (text("from"), text("to"), text("symbol"), text("kind"))
            })
            .collect();
        assert_eq!(
            edges,
            [
                ("main.go", "pkg/m.go", "S::M", "call"),
                ("main.go", "pkg/s.go", "S", "type"),
                ("pkg/m.go", "pkg/s.go", "Max", "use"),
                ("pkg/m.go", "pkg/s.go", "S", "field"),
            ]
        );
    }

    #[test]
    fn source_file_granularity_refuses_entry_globs() {
        let err = source_file_report(&["*.go"]).unwrap_err();
        assert!(matches!(err, CouplingAnalyzerError::EntryGlobSourceFile));
    }
}
