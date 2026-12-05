//! `analyze complexity` — surface per-function complexity metrics.
//!
//! Accepts either a single source file or a directory. When the input is a
//! directory the analyzer walks it recursively (respecting `.gitignore`
//! via the `ignore` crate, the same one used by ripgrep), parses every
//! supported file, and groups findings per file. The top-level `summary`
//! aggregates metrics across the entire corpus; the markdown top-N table
//! likewise ranks across every file. Output is JSON by default; the
//! markdown mode emits a compact summary tuned for LLM context windows
//! rather than for humans, in line with the project's "agent-friendly lint"
//! ethos. The summary also rolls the figures up per file and per directory
//! (see [`rollup`]), so complexity split across many small functions still
//! shows where it concentrates.
//!
//! `--rollup` swaps the per-function report for the per-directory one in
//! [`directory`], and `--base <REV>` turns that into a before → after
//! delta against a git revision ([`base_tree`]).

mod base_tree;
mod directory;
mod rollup;
#[cfg(test)]
mod rollup_tests;

use std::fmt::Write as _;

use lens_domain::FunctionComplexity;
use serde::Serialize;

pub use self::base_tree::parse_base_rev;
use self::directory::{DeltaReport, RollupReport, Snapshot};
use self::rollup::{FileReport, Rollup};
use super::FunctionSelection;
use super::format::render_overflow_in;
use super::options::analyzer_options;
use super::runner::{
    FilterConfig, PerFileReport, PerFileScan, PerFileShape, delegate_filter_builders,
    per_file_records, render_report_jsonl,
};
use super::{
    AnalyzeRoots, AnalyzerError, OutputFormat, SimilarityAnalyzer, SourceFile, format_optional_f64,
    read_source,
};

analyzer_options! {
    /// `analyze complexity` flags, and the `[profile.<name>.complexity]` table.
    pub struct ComplexityOptions {
        @shared(ranking, diff);
        /// Minimum cognitive complexity score included in the markdown
        /// ranking. JSON output always carries the full list.
        #[arg(long)]
        pub min_score: Option<u32>,
        /// Report one row per directory instead of per function:
        /// cognitive sum, cyclomatic sum, function count, LOC sum, the
        /// function with the highest cognitive complexity, and the
        /// clone cluster / member counts `analyze similarity` finds
        /// with its defaults. A row covers the files directly inside
        /// the directory. Not combinable with `--diff-only`,
        /// `--diff-range`, or `--min-score`.
        #[arg(long)]
        pub rollup: bool,
        /// Compare the rollup against the same paths at this git
        /// revision (`HEAD`, `main`, `HEAD~3`): every metric as
        /// before, after and delta, per directory and in total, plus
        /// which metrics went down and which went up. The after side is
        /// the working tree. Implies `--rollup`.
        #[arg(long, value_name = "REV", value_parser = parse_base_rev)]
        pub base: Option<String>,
        /// Leave the clone counts out of the rollup, skipping the
        /// similarity pass that produces them.
        #[arg(long)]
        pub no_clones: bool,
    }
}

/// Analyzer entry point. Stateless today; kept as a struct so per-run
/// configuration (filters, thresholds) can be added without breaking the
/// CLI surface.
#[derive(Debug, Default, Clone)]
pub struct ComplexityAnalyzer {
    filter: FilterConfig,
    selection: FunctionSelection,
    top: Option<usize>,
    min_score: Option<u32>,
    rollup: bool,
    base: Option<String>,
    no_clones: bool,
}

impl ComplexityAnalyzer {
    pub fn new() -> Self {
        Self::default()
    }

    /// Cap the markdown report's function ranking to the top-N entries.
    /// JSON output always carries the full list.
    pub fn with_top(mut self, top: Option<usize>) -> Self {
        self.top = top;
        self
    }

    /// Only include functions whose cognitive complexity is at least this
    /// score in the markdown ranking. JSON output always carries the full
    /// list.
    pub fn with_min_score(mut self, min_score: Option<u32>) -> Self {
        self.min_score = min_score;
        self
    }

    /// Report the per-directory rollup instead of per-function rows.
    pub fn with_rollup(mut self, rollup: bool) -> Self {
        self.rollup = rollup;
        self
    }

    /// Report the rollup as a delta against this git revision. Implies
    /// the rollup report.
    pub fn with_base(mut self, base: Option<String>) -> Self {
        self.base = base;
        self
    }

    /// Leave the clone counts out of the rollup.
    pub fn with_no_clones(mut self, no_clones: bool) -> Self {
        self.no_clones = no_clones;
        self
    }

    delegate_filter_builders!(filter);

    /// Keep or drop language-level test functions inside non-test
    /// files (Rust `#[cfg(test)]` modules, Python `test_*`, …). The
    /// path filter only sees whole files; this is the function-level
    /// half of `--exclude-tests` / `--only-tests`.
    pub fn with_function_selection(mut self, selection: FunctionSelection) -> Self {
        self.selection = selection;
        self
    }

    /// Apply a whole [`ComplexityOptions`] group. The CLI flags and the
    /// `[profile.<name>.complexity]` table are the same type, so this is
    /// the only seam between parsed options and the analyzer.
    pub fn with_options(self, opts: ComplexityOptions) -> Self {
        let diff = opts.diff_scope();
        self.with_top(opts.top)
            .with_min_score(opts.min_score)
            .with_diff_scope(diff)
            .with_rollup(opts.rollup)
            .with_base(opts.base)
            .with_no_clones(opts.no_clones)
    }

    /// Walk `roots`, analyze them, and produce a report in `format`.
    /// Accepts a single path or several — see [`AnalyzeRoots`].
    pub fn analyze(
        &self,
        roots: impl Into<AnalyzeRoots>,
        format: OutputFormat,
    ) -> Result<String, AnalyzerError> {
        let roots = roots.into();
        if self.rollup || self.base.is_some() {
            return self.analyze_rollup(&roots, format);
        }
        if self.no_clones {
            return Err(AnalyzerError::ComplexityRollupOnly {
                flag: "--no-clones",
            });
        }
        let scan = self.scan(&roots)?;
        let report = build_report(&roots, scan.scanned_file_count, &scan.reports);
        render_report_jsonl(
            &report,
            format,
            || format_markdown(&report, self.top, self.min_score),
            Some((
                "complexity",
                &per_file_records::<ComplexityShape>("function"),
            )),
        )
    }

    /// Every file under `roots` with the functions the filters keep.
    fn scan(&self, roots: &AnalyzeRoots) -> Result<PerFileScan<FileReport>, AnalyzerError> {
        // `--only-tests` also keeps test functions inside non-test files,
        // so the walk cannot drop those files up front: a unit is kept
        // when its file or the function itself is a test — the rule
        // similarity applies.
        let filter = if self.selection == FunctionSelection::OnlyTests {
            self.filter.clone().with_only_tests(false)
        } else {
            self.filter.clone()
        };
        let tests = filter.path_filter().compile(roots.base())?;
        filter.collect_per_file(roots, |sf| {
            self.analyze_file(sf, tests.is_test_path(&sf.path))
        })
    }

    /// The `--rollup` report: one row per directory, or with `--base`
    /// each row's change since that revision.
    fn analyze_rollup(
        &self,
        roots: &AnalyzeRoots,
        format: OutputFormat,
    ) -> Result<String, AnalyzerError> {
        // A rollup is a whole-tree figure. Gating it to changed lines
        // or to a score floor would sum an arbitrary subset under the
        // same name, so those are refused rather than half-applied.
        let refused = [
            (
                self.filter.diff_scope().is_enabled(),
                "--diff-only / --diff-range",
            ),
            (self.min_score.is_some(), "--min-score"),
        ];
        if let Some((_, flag)) = refused.into_iter().find(|(set, _)| *set) {
            return Err(AnalyzerError::ComplexityRollupOption { flag });
        }
        let top = self.top.unwrap_or(directory::DEFAULT_TOP);
        let jsonl = Some(("complexity", &directory::records as _));
        let after = self.snapshot(roots, None)?;
        let Some(base) = &self.base else {
            let report = RollupReport::new(roots.display(), after);
            return render_report_jsonl(&report, format, || report.render_markdown(top), jsonl);
        };
        let tree = base_tree::materialize(roots, base)?;
        // A single file root is displayed as the caller spelled it, and
        // the materialized copy is spelled differently: name the before
        // side after the working-tree file so the two land in one row.
        let rename = roots
            .single()
            .filter(|root| !root.is_dir())
            .map(|root| roots.display_path(root));
        let before = self.snapshot(tree.roots(), rename.as_deref())?;
        let report = DeltaReport::new(roots.display(), base.clone(), &before, &after);
        render_report_jsonl(&report, format, || report.render_markdown(top), jsonl)
    }

    /// Roll one side up. `rename` replaces every file's display path —
    /// see the single-file case in [`Self::analyze_rollup`].
    fn snapshot(
        &self,
        roots: &AnalyzeRoots,
        rename: Option<&str>,
    ) -> Result<Snapshot, AnalyzerError> {
        let mut scan = self.scan(roots)?;
        let mut clusters = self.clone_clusters(roots)?;
        if let Some(name) = rename {
            let files = scan.reports.iter_mut().map(|report| &mut report.file);
            let members = clusters.iter_mut().flatten().flatten();
            for file in files.chain(members) {
                name.clone_into(file);
            }
        }
        Ok(Snapshot::build(
            &scan.reports,
            clusters.as_deref(),
            scan.scanned_file_count,
        ))
    }

    /// Member files of each clone cluster `analyze similarity` reports
    /// under the same path and test filters, or `None` when the counts
    /// are off or the corpus is past similarity's candidate limit — the
    /// rollup's other columns do not depend on it.
    fn clone_clusters(
        &self,
        roots: &AnalyzeRoots,
    ) -> Result<Option<Vec<Vec<String>>>, AnalyzerError> {
        if self.no_clones {
            return Ok(None);
        }
        let similarity = SimilarityAnalyzer::new()
            .with_only_tests(self.filter.only_tests())
            .with_exclude_tests(self.filter.exclude_tests())
            .with_exclude_patterns(self.filter.exclude().to_vec())
            .with_function_selection(self.selection);
        match similarity.cluster_member_files(roots) {
            Ok(clusters) => Ok(Some(clusters)),
            Err(err @ AnalyzerError::SimilarityScopeTooBroad { .. }) => {
                tracing::warn!(error = %err, "complexity rollup: clone counts left out");
                Ok(None)
            }
            Err(err) => Err(err),
        }
    }

    /// Analyze a single file. Returns `None` when the file has no
    /// functions (after filtering), so empty entries don't pollute the
    /// directory-mode report.
    fn analyze_file(
        &self,
        file: &SourceFile,
        path_is_test: bool,
    ) -> Result<Option<FileReport>, AnalyzerError> {
        let (lang, source) = read_source(&file.path)?;
        // Through the shared analysis index: under an active
        // `AnalysisIndexScope` this is the same fact a call-graph build
        // attaches as node weights, so a profile run parses once.
        let mut functions = super::index::indexed_complexity_units(lang, &source)?;
        functions.retain(|f| self.selection.includes(path_is_test || f.is_test));
        let functions = self
            .filter
            .retain_changed_nonempty(functions, &file.path, |f| (f.start_line, f.end_line));
        Ok(functions.map(|functions| FileReport {
            file: file.display_path.clone(),
            functions,
        }))
    }
}

/// Names complexity's two report fields for the shared per-file report.
#[derive(Debug)]
struct ComplexityShape;

impl PerFileShape for ComplexityShape {
    const COUNT_FIELD: &'static str = "function_count";
    const ITEMS_FIELD: &'static str = "functions";
}

type Report<'a> = PerFileReport<'a, ComplexityShape, FunctionView<'a>, Summary>;
type FileView<'a> = super::runner::FileView<'a, ComplexityShape, FunctionView<'a>>;

fn build_report<'a>(
    roots: &AnalyzeRoots,
    scanned_file_count: usize,
    files: &'a [FileReport],
) -> Report<'a> {
    let views = files
        .iter()
        .map(|f| {
            FileView::new(
                f.file.as_str(),
                f.functions.iter().map(FunctionView::from).collect(),
            )
        })
        .collect();
    PerFileReport::new(roots, scanned_file_count, views).with_summary(Summary::from_files(files))
}

#[derive(Debug, Serialize)]
struct Summary {
    cyclomatic_max: u32,
    cyclomatic_p95: u32,
    cyclomatic_median: u32,
    cognitive_max: u32,
    cognitive_p95: u32,
    cognitive_median: u32,
    max_nesting_max: u32,
    loc_total: usize,
    /// Corpus totals over the outermost units (see [`rollup`]): unlike
    /// the maxima they do not fall when a function is split into helpers.
    cognitive_sum: u32,
    cyclomatic_sum: u32,
    /// Lowest MI seen across the corpus, or `null` when no function has
    /// a defined MI (empty input or all-undefined Halstead).
    #[serde(skip_serializing_if = "Option::is_none")]
    maintainability_index_min: Option<f64>,
    /// Every file and every directory (files directly inside it), heaviest
    /// cognitive sum first.
    file_rollups: Vec<Rollup>,
    directory_rollups: Vec<Rollup>,
}

impl Summary {
    fn from_files(files: &[FileReport]) -> Self {
        let total: usize = files.iter().map(|f| f.functions.len()).sum();
        if total == 0 {
            return Self {
                cyclomatic_max: 0,
                cyclomatic_p95: 0,
                cyclomatic_median: 0,
                cognitive_max: 0,
                cognitive_p95: 0,
                cognitive_median: 0,
                max_nesting_max: 0,
                loc_total: 0,
                cognitive_sum: 0,
                cyclomatic_sum: 0,
                maintainability_index_min: None,
                file_rollups: Vec::new(),
                directory_rollups: Vec::new(),
            };
        }
        let all = || files.iter().flat_map(|f| f.functions.iter());
        let mut cc: Vec<u32> = all().map(|f| f.cyclomatic).collect();
        let mut cog: Vec<u32> = all().map(|f| f.cognitive).collect();
        cc.sort_unstable();
        cog.sort_unstable();
        let nesting_max = all().map(|f| f.max_nesting).max().unwrap_or(0);
        let loc_total = all().map(FunctionComplexity::loc).sum();
        let mi_min = all()
            .filter_map(FunctionComplexity::maintainability_index)
            .fold(None::<f64>, |acc, x| Some(acc.map_or(x, |a| a.min(x))));
        let file_rollups = rollup::by_file(files);
        let directory_rollups = rollup::by_directory(&file_rollups);

        Self {
            cyclomatic_max: percentile(&cc, 100),
            cyclomatic_p95: percentile(&cc, 95),
            cyclomatic_median: percentile(&cc, 50),
            cognitive_max: percentile(&cog, 100),
            cognitive_p95: percentile(&cog, 95),
            cognitive_median: percentile(&cog, 50),
            max_nesting_max: nesting_max,
            loc_total,
            cognitive_sum: file_rollups.iter().map(|r| r.cognitive_sum).sum(),
            cyclomatic_sum: file_rollups.iter().map(|r| r.cyclomatic_sum).sum(),
            maintainability_index_min: mi_min,
            file_rollups,
            directory_rollups,
        }
    }
}

/// Percentile lookup over a pre-sorted slice. `p` is in `[0, 100]`.
///
/// Uses nearest-rank: index = ceil(p/100 * n) - 1, clamped to `[0, n-1]`.
/// Returns `0` for an empty slice (callers guard against this above).
fn percentile(sorted: &[u32], p: u32) -> u32 {
    if sorted.is_empty() {
        return 0;
    }
    let p = p.min(100);
    let n = sorted.len();
    let idx = ((p as usize * n).div_ceil(100)).saturating_sub(1);
    sorted[idx]
}

#[derive(Debug, Serialize)]
struct FunctionView<'a> {
    name: &'a str,
    start_line: usize,
    end_line: usize,
    loc: usize,
    cyclomatic: u32,
    cognitive: u32,
    max_nesting: u32,
    halstead_volume: Option<f64>,
    maintainability_index: Option<f64>,
}

impl<'a> From<&'a FunctionComplexity> for FunctionView<'a> {
    fn from(f: &'a FunctionComplexity) -> Self {
        Self {
            name: f.name.as_str(),
            start_line: f.start_line,
            end_line: f.end_line,
            loc: f.loc(),
            cyclomatic: f.cyclomatic,
            cognitive: f.cognitive,
            max_nesting: f.max_nesting,
            halstead_volume: f.halstead.volume(),
            maintainability_index: f.maintainability_index(),
        }
    }
}

const DEFAULT_TOP: usize = 5;

fn format_markdown(report: &Report<'_>, top: Option<usize>, min_score: Option<u32>) -> String {
    // Scanned-file count, not with-findings count: a clean run must
    // read as "files were analyzed, nothing found", not "0 file(s)".
    let mut out = format!(
        "# Complexity report: {} ({} file(s) scanned, {} function(s))\n",
        report.root(),
        report.scanned_file_count(),
        report.item_count(),
    );
    if report.item_count() == 0 {
        out.push_str("\n_No functions found._\n");
        return out;
    }
    if let Some(summary) = report.summary() {
        render_summary(&mut out, summary);
    }
    render_top_functions(&mut out, report.files(), top, min_score);
    if let Some(summary) = report.summary() {
        let limit = top.unwrap_or(DEFAULT_TOP);
        render_rollups(&mut out, "files", &summary.file_rollups, limit);
        render_rollups(&mut out, "directories", &summary.directory_rollups, limit);
    }
    out
}

fn render_summary(out: &mut String, s: &Summary) {
    // writeln! into a String cannot fail; the result is swallowed
    // deliberately rather than unwrapped to satisfy the workspace's
    // `unwrap_used` lint.
    let _ = writeln!(
        out,
        "\n## Summary\n\
         - cyclomatic: median={}, p95={}, max={}, sum={}\n\
         - cognitive: median={}, p95={}, max={}, sum={}\n\
         - max_nesting: {}\n\
         - loc_total: {}\n\
         - maintainability_index_min: {}",
        s.cyclomatic_median,
        s.cyclomatic_p95,
        s.cyclomatic_max,
        s.cyclomatic_sum,
        s.cognitive_median,
        s.cognitive_p95,
        s.cognitive_max,
        s.cognitive_sum,
        s.max_nesting_max,
        s.loc_total,
        format_optional_f64(s.maintainability_index_min, 1),
    );
}

/// One row of the top-N table. The view holds borrows into the per-file
/// reports plus the file the function came from, so directory-mode output
/// stays unambiguous.
struct TopRow<'a> {
    file: &'a str,
    func: &'a FunctionView<'a>,
}

fn render_top_functions(
    out: &mut String,
    files: &[FileView<'_>],
    top: Option<usize>,
    min_score: Option<u32>,
) {
    // Rank by cognitive first, then cyclomatic, then earliest line.
    //
    // Cyclomatic is dominated by `match` arms, so an exhaustive enum
    // dispatch (CC=30, cog=1) would otherwise drown out genuinely complex
    // logic (CC=8, cog=12). Cognitive penalises nesting and short-circuit
    // chains the way a human reader does, which is closer to the signal
    // the agent actually wants when picking what to read or refactor
    // first. Cyclomatic stays as the tiebreaker so ranking is still
    // deterministic when cognitive ties.
    let mut rows: Vec<TopRow<'_>> = files
        .iter()
        .flat_map(|fv| {
            fv.items().iter().map(|func| TopRow {
                file: fv.file(),
                func,
            })
        })
        .collect();
    if let Some(min_score) = min_score {
        rows.retain(|row| row.func.cognitive >= min_score);
    }
    rows.sort_by(|a, b| {
        b.func
            .cognitive
            .cmp(&a.func.cognitive)
            .then_with(|| b.func.cyclomatic.cmp(&a.func.cyclomatic))
            .then_with(|| a.func.start_line.cmp(&b.func.start_line))
            .then_with(|| a.file.cmp(b.file))
    });

    let limit = top.unwrap_or(DEFAULT_TOP);
    let suffix = min_score.map_or_else(String::new, |s| format!(", cognitive >= {s}"));
    let _ = writeln!(
        out,
        "\n## Top {limit} by complexity (cognitive, then cyclomatic{suffix})"
    );
    if rows.is_empty() {
        out.push_str("\n_No functions matched the complexity score filter._\n");
        return;
    }
    for row in rows.iter().take(limit) {
        let f = row.func;
        let _ = writeln!(
            out,
            "- {}:`{}` (L{}-{}): cc={}, cog={}, nest={}, loc={}, mi={}",
            row.file,
            f.name,
            f.start_line,
            f.end_line,
            f.cyclomatic,
            f.cognitive,
            f.max_nesting,
            f.loc,
            format_optional_f64(f.maintainability_index, 0),
        );
    }
    let shown = rows.len().min(limit);
    render_overflow_in(
        out,
        rows.len(),
        shown,
        "function(s)",
        rows[shown..].iter().map(|row| row.file),
    );
}

/// Top-N rollup rows. Skipped when there is only one row: a lone file or
/// directory restates the summary.
fn render_rollups(out: &mut String, label: &str, rows: &[Rollup], limit: usize) {
    if rows.len() < 2 {
        return;
    }
    let _ = writeln!(out, "\n## Top {limit} {label} by cognitive sum");
    for r in rows.iter().take(limit) {
        let _ = writeln!(
            out,
            "- {}: cog_sum={}, cog_max={}, cc_sum={}, functions={}",
            r.path, r.cognitive_sum, r.cognitive_max, r.cyclomatic_sum, r.function_count,
        );
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::test_support::{run_git, write_file};
    use std::path::Path;

    #[test]
    fn json_report_includes_function_metrics_and_summary() {
        let dir = tempfile::tempdir().unwrap();
        let src = r#"
fn simple() {}
fn branchy(n: i32) -> i32 {
    if n > 0 { 1 } else if n < 0 { -1 } else { 0 }
}
"#;
        let file = write_file(dir.path(), "lib.rs", src);
        let json = ComplexityAnalyzer::new()
            .analyze(&file, OutputFormat::Json)
            .unwrap();
        let parsed: serde_json::Value = serde_json::from_str(&json).unwrap();
        assert_eq!(parsed["function_count"], 2);
        assert_eq!(parsed["file_count"], 1);
        // The branchy function has CC = 3 (1 + if + else if).
        let cc_max = parsed["summary"]["cyclomatic_max"].as_u64().unwrap();
        assert_eq!(cc_max, 3);
        let funcs = parsed["files"][0]["functions"].as_array().unwrap();
        assert_eq!(funcs.len(), 2);
    }

    #[test]
    fn go_files_are_analyzed() {
        let dir = tempfile::tempdir().unwrap();
        let src = r#"
package p

func branchy(n int) int {
    if n > 0 {
        if n > 10 {
            return 1
        }
    }
    return 0
}
"#;
        let file = write_file(dir.path(), "main.go", src);
        let json = ComplexityAnalyzer::new()
            .analyze(&file, OutputFormat::Json)
            .unwrap();
        let parsed: serde_json::Value = serde_json::from_str(&json).unwrap();
        assert_eq!(parsed["function_count"], 1);
        let func = &parsed["files"][0]["functions"][0];
        assert_eq!(func["name"], "branchy");
        assert!(
            func["cognitive"].as_u64().unwrap() > 0,
            "expected Go cognitive complexity, got {func:?}",
        );
    }

    #[test]
    fn markdown_report_lists_top_functions_and_summary() {
        let dir = tempfile::tempdir().unwrap();
        // `branchy` nests an if/else (cc=2, cog=2). `dispatch` is a flat
        // exhaustive match (cc=4, cog=1). Cyclomatic-first ordering would
        // surface `dispatch` even though it is humanly trivial, while
        // cognitive-first ordering correctly puts `branchy` ahead.
        let src = r#"
fn quiet() {}
fn branchy(n: i32) -> i32 { if n > 0 { 1 } else { 0 } }
fn dispatch(n: i32) -> i32 {
    match n { 0 => 0, 1 => 1, 2 => 2, _ => 3 }
}
"#;
        let file = write_file(dir.path(), "lib.rs", src);
        let md = ComplexityAnalyzer::new()
            .analyze(&file, OutputFormat::Md)
            .unwrap();
        assert!(md.contains("Complexity report"));
        assert!(md.contains("Summary"));
        assert!(md.contains("Top 5 by complexity (cognitive, then cyclomatic)"));
        // Cognitive-first: `branchy` (cog=2) outranks `dispatch` (cog=1)
        // even though `dispatch` has the higher cyclomatic.
        let pos_branchy = md.find("`branchy`").unwrap();
        let pos_dispatch = md.find("`dispatch`").unwrap();
        assert!(
            pos_branchy < pos_dispatch,
            "expected highest-cognitive function listed first",
        );
    }

    #[test]
    fn markdown_top_and_min_score_filter_the_ranking() {
        let dir = tempfile::tempdir().unwrap();
        let src = r#"
fn quiet() {}
fn branchy(n: i32) -> i32 { if n > 0 { 1 } else { 0 } }
fn dispatch(n: i32) -> i32 {
    match n { 0 => 0, 1 => 1, 2 => 2, _ => 3 }
}
"#;
        let file = write_file(dir.path(), "lib.rs", src);
        let md = ComplexityAnalyzer::new()
            .with_top(Some(1))
            .with_min_score(Some(2))
            .analyze(&file, OutputFormat::Md)
            .unwrap();
        assert!(md.contains("Top 1 by complexity"));
        assert!(md.contains("cognitive >= 2"));
        assert!(md.contains("`branchy`"));
        assert!(!md.contains("`dispatch`"), "got: {md}");
        assert!(!md.contains("`quiet`"), "got: {md}");
    }

    /// A cut ranking ends with the omitted count, the directory most of
    /// the cut rows sit in, and the `--top` that shows them all.
    #[test]
    fn markdown_truncation_steers_to_the_densest_omitted_directory() {
        let dir = tempfile::tempdir().unwrap();
        write_file(
            dir.path(),
            "hot/lib.rs",
            "fn top(n: i32) -> i32 { if n > 0 { if n > 1 { 2 } else { 1 } } else { 0 } }\n",
        );
        write_file(dir.path(), "cold/a.rs", "fn a() {}\nfn b() {}\n");
        write_file(dir.path(), "warm/c.rs", "fn c() {}\n");
        let md = ComplexityAnalyzer::new()
            .with_top(Some(1))
            .analyze(dir.path(), OutputFormat::Md)
            .unwrap();
        assert!(md.contains("`top`"), "got: {md}");
        assert!(
            md.contains(
                "+3 more function(s) not shown; 2 of them under `cold`. Re-run on that path to see them"
            ),
            "got: {md}",
        );
    }

    #[test]
    fn markdown_without_truncation_has_no_overflow_note() {
        let dir = tempfile::tempdir().unwrap();
        let file = write_file(dir.path(), "lib.rs", "fn a() {}\nfn b() {}\n");
        let md = ComplexityAnalyzer::new()
            .analyze(&file, OutputFormat::Md)
            .unwrap();
        assert!(!md.contains("not shown"), "got: {md}");
    }

    #[test]
    fn jsonl_puts_the_file_on_every_function() {
        let dir = tempfile::tempdir().unwrap();
        write_file(dir.path(), "a.rs", "fn a() {}\n");
        write_file(dir.path(), "sub/b.rs", "fn b() {}\nfn c() {}\n");
        let out = ComplexityAnalyzer::new()
            .analyze(dir.path(), OutputFormat::Jsonl)
            .unwrap();
        let mut located: Vec<(String, String)> = out
            .lines()
            .map(|line| {
                let record: serde_json::Value = serde_json::from_str(line).unwrap();
                assert_eq!(record["analyzer"], "complexity");
                assert_eq!(record["kind"], "function");
                (
                    record["file"].as_str().unwrap().to_owned(),
                    record["name"].as_str().unwrap().to_owned(),
                )
            })
            .collect();
        located.sort();
        assert_eq!(
            located,
            [("a.rs", "a"), ("sub/b.rs", "b"), ("sub/b.rs", "c")]
                .map(|(f, n)| (f.to_owned(), n.to_owned())),
        );
    }

    #[test]
    fn empty_file_produces_no_function_report() {
        let dir = tempfile::tempdir().unwrap();
        let file = write_file(dir.path(), "lib.rs", "// nothing here\n");
        let md = ComplexityAnalyzer::new()
            .analyze(&file, OutputFormat::Md)
            .unwrap();
        assert!(md.contains("No functions found"));
        assert!(md.contains("1 file(s) scanned"), "got: {md}");
    }

    #[test]
    fn unknown_extension_errors() {
        let dir = tempfile::tempdir().unwrap();
        let file = write_file(dir.path(), "notes.txt", "hello");
        let err = ComplexityAnalyzer::new()
            .analyze(&file, OutputFormat::Json)
            .unwrap_err();
        assert!(matches!(err, AnalyzerError::UnsupportedExtension { .. }));
    }

    /// A path that does not exist has no extension to reject, and
    /// saying so is what tells the reader to check the path rather
    /// than the language support.
    #[test]
    fn missing_path_errors_as_not_found() {
        let dir = tempfile::tempdir().unwrap();
        let err = ComplexityAnalyzer::new()
            .analyze(dir.path().join("nope"), OutputFormat::Json)
            .unwrap_err();
        assert!(matches!(err, AnalyzerError::PathNotFound { .. }), "{err:?}");
    }

    #[test]
    fn python_function_metrics_are_reported() {
        // `simple` returns a literal rather than `pass`-only so that
        // the lens-py stub filter (Protocol / abstract / `pass`-only)
        // doesn't drop it before complexity is measured. A `pass` body
        // would now read as a stub.
        let dir = tempfile::tempdir().unwrap();
        let src = "
def simple():
    return 0

def branchy(n):
    if n > 0:
        return 1
    elif n < 0:
        return -1
    else:
        return 0
";
        let file = write_file(dir.path(), "lib.py", src);
        let json = ComplexityAnalyzer::new()
            .analyze(&file, OutputFormat::Json)
            .unwrap();
        let parsed: serde_json::Value = serde_json::from_str(&json).unwrap();
        assert_eq!(parsed["function_count"], 2);
        // base 1 + if + elif = 3
        assert_eq!(parsed["summary"]["cyclomatic_max"], 3);
    }

    #[test]
    fn missing_file_surfaces_not_found_error() {
        let err = ComplexityAnalyzer::new()
            .analyze(
                Path::new("/definitely/does/not/exist.rs"),
                OutputFormat::Json,
            )
            .unwrap_err();
        assert!(matches!(err, AnalyzerError::PathNotFound { .. }), "{err:?}");
    }

    #[test]
    fn invalid_rust_surfaces_parse_error() {
        let dir = tempfile::tempdir().unwrap();
        let file = write_file(dir.path(), "broken.rs", "fn ??? {");
        let err = ComplexityAnalyzer::new()
            .analyze(&file, OutputFormat::Json)
            .unwrap_err();
        assert!(matches!(err, AnalyzerError::Parse(_)));
    }

    /// One unparseable file found by the directory walk is skipped with
    /// a warning — source using syntax newer than the bundled grammars
    /// must not disable analysis of everything around it (issue #494).
    /// Only the explicit single-file spelling above keeps the hard
    /// error.
    #[test]
    fn walked_unparseable_file_is_skipped_not_fatal() {
        let dir = tempfile::tempdir().unwrap();
        write_file(dir.path(), "broken.go", "package p\nfunc !!! {");
        write_file(
            dir.path(),
            "ok.go",
            "package p\nfunc Ok(x int) int {\n\tif x > 0 {\n\t\treturn x\n\t}\n\treturn -x\n}\n",
        );
        let json = ComplexityAnalyzer::new()
            .analyze(dir.path(), OutputFormat::Json)
            .unwrap();
        let parsed: serde_json::Value = serde_json::from_str(&json).unwrap();
        assert_eq!(parsed["scanned_file_count"], 2);
        assert_eq!(parsed["file_count"], 1);
        assert_eq!(parsed["files"][0]["file"], "ok.go");
    }

    /// A walked file that is not valid UTF-8 — the vendored encoding
    /// fixture of issue #493 — is skipped the same way; naming it as
    /// the target is still a read error.
    #[test]
    fn walked_undecodable_file_is_skipped_but_an_explicit_target_errors() {
        let dir = tempfile::tempdir().unwrap();
        write_file(dir.path(), "a.py", "def a(x):\n    return x\n");
        let latin1 = dir.path().join("vendor/bad_encoding.py");
        std::fs::create_dir_all(dir.path().join("vendor")).unwrap();
        std::fs::write(&latin1, b"def bad():\n    return \"\xff\xfe\"\n").unwrap();

        let json = ComplexityAnalyzer::new()
            .analyze(dir.path(), OutputFormat::Json)
            .unwrap();
        let parsed: serde_json::Value = serde_json::from_str(&json).unwrap();
        assert_eq!(parsed["scanned_file_count"], 2);
        assert_eq!(parsed["file_count"], 1);
        assert_eq!(parsed["files"][0]["file"], "a.py");

        let err = ComplexityAnalyzer::new()
            .analyze(&latin1, OutputFormat::Json)
            .unwrap_err();
        assert!(
            matches!(&err, AnalyzerError::Io { path, .. } if *path == latin1),
            "{err:?}",
        );
    }

    #[test]
    fn diff_only_filters_to_changed_functions() {
        let dir = tempfile::tempdir().unwrap();
        let file = write_file(
            dir.path(),
            "lib.rs",
            r#"
fn alpha() -> i32 { 1 }
fn beta() -> i32 { 2 }
"#,
        );
        run_git(dir.path(), &["init", "-q", "-b", "main"]);
        run_git(dir.path(), &["config", "user.email", "test@example.com"]);
        run_git(dir.path(), &["config", "user.name", "Test"]);
        run_git(dir.path(), &["add", "lib.rs"]);
        run_git(dir.path(), &["commit", "-q", "-m", "initial"]);

        write_file(
            dir.path(),
            "lib.rs",
            r#"
fn alpha() -> i32 { if true { 1 } else { 0 } }
fn beta() -> i32 { 2 }
"#,
        );
        let json = ComplexityAnalyzer::new()
            .with_diff_only(true)
            .analyze(&file, OutputFormat::Json)
            .unwrap();
        let parsed: serde_json::Value = serde_json::from_str(&json).unwrap();
        assert_eq!(parsed["function_count"], 1);
        assert_eq!(parsed["files"][0]["functions"][0]["name"], "alpha");
    }

    #[test]
    fn directory_mode_aggregates_summary_across_files() {
        // Two files with one function each: the corpus-wide summary
        // should reflect the higher of the two complexities, and the
        // top-N markdown should rank across both files.
        let dir = tempfile::tempdir().unwrap();
        write_file(dir.path(), "a.rs", "fn a() {}\n");
        write_file(
            dir.path(),
            "nested/b.rs",
            r#"
fn b(n: i32) -> i32 {
    if n > 0 { 1 } else if n < 0 { -1 } else { 0 }
}
"#,
        );

        let json = ComplexityAnalyzer::new()
            .analyze(dir.path(), OutputFormat::Json)
            .unwrap();
        let parsed: serde_json::Value = serde_json::from_str(&json).unwrap();
        assert_eq!(parsed["file_count"], 2);
        assert_eq!(parsed["function_count"], 2);
        // b: 1 + if + else if = 3
        assert_eq!(parsed["summary"]["cyclomatic_max"], 3);

        let md = ComplexityAnalyzer::new()
            .analyze(dir.path(), OutputFormat::Md)
            .unwrap();
        // Top-N row carries the file path so cross-file ranking is
        // unambiguous.
        assert!(md.contains("nested/b.rs:`b`"));
    }

    #[test]
    fn directory_mode_rolls_up_per_file_and_per_directory() {
        let dir = tempfile::tempdir().unwrap();
        write_file(dir.path(), "a.rs", "fn a() {}\n");
        write_file(
            dir.path(),
            "nested/b.rs",
            "fn b(n: i32) -> i32 { if n > 0 { 1 } else { 0 } }\nfn c() {}\n",
        );
        // The closure is reported on its own (cog 1) and folded into
        // `outer` one level deeper (cog 2); the sums count it once.
        write_file(
            dir.path(),
            "nested/c.ts",
            "function outer(xs: number[]) {\n  return xs.map((x) => { if (x) { return 1; } return 0; });\n}\n",
        );

        let json = ComplexityAnalyzer::new()
            .analyze(dir.path(), OutputFormat::Json)
            .unwrap();
        let parsed: serde_json::Value = serde_json::from_str(&json).unwrap();
        let summary = &parsed["summary"];
        assert_eq!(summary["cognitive_sum"], 4);
        assert_eq!(summary["cyclomatic_sum"], 6);
        let rows = |key: &str| -> Vec<(String, u64)> {
            summary[key]
                .as_array()
                .unwrap()
                .iter()
                .map(|r| {
                    (
                        r["path"].as_str().unwrap().to_owned(),
                        r["cognitive_sum"].as_u64().unwrap(),
                    )
                })
                .collect()
        };
        assert_eq!(
            rows("file_rollups"),
            [
                ("nested/b.rs".to_owned(), 2),
                ("nested/c.ts".to_owned(), 2),
                ("a.rs".to_owned(), 0),
            ]
        );
        assert_eq!(
            rows("directory_rollups"),
            [("nested".to_owned(), 4), (".".to_owned(), 0)]
        );

        let md = ComplexityAnalyzer::new()
            .analyze(dir.path(), OutputFormat::Md)
            .unwrap();
        assert!(
            md.contains("cognitive: median=1, p95=2, max=2, sum=4"),
            "{md}"
        );
        assert!(md.contains("## Top 5 files by cognitive sum"), "{md}");
        assert!(
            md.contains("- nested: cog_sum=4, cog_max=2, cc_sum=5, functions=4"),
            "{md}"
        );
    }

    #[rstest::rstest]
    #[case::all(FunctionSelection::All, &["prod", "helper"], 4)]
    #[case::exclude_tests(FunctionSelection::ExcludeTests, &["prod"], 2)]
    #[case::only_tests(FunctionSelection::OnlyTests, &["helper"], 2)]
    fn function_selection_filters_test_functions_out_of_rows_and_sums(
        #[case] selection: FunctionSelection,
        #[case] expected: &[&str],
        #[case] cognitive_sum: u64,
    ) {
        let dir = tempfile::tempdir().unwrap();
        let file = write_file(
            dir.path(),
            "lib.rs",
            "fn prod(n: i32) -> i32 { if n > 0 { 1 } else { 0 } }\n\
             #[cfg(test)]\n\
             mod tests {\n    fn helper(n: i32) -> i32 { if n > 0 { 1 } else { 0 } }\n}\n",
        );
        let json = ComplexityAnalyzer::new()
            .with_function_selection(selection)
            .analyze(&file, OutputFormat::Json)
            .unwrap();
        let parsed: serde_json::Value = serde_json::from_str(&json).unwrap();
        let names: Vec<&str> = parsed["files"][0]["functions"]
            .as_array()
            .unwrap()
            .iter()
            .map(|f| f["name"].as_str().unwrap())
            .collect();
        assert_eq!(names, expected);
        assert_eq!(parsed["summary"]["cognitive_sum"], cognitive_sum);
    }

    #[test]
    fn only_tests_keeps_test_files_and_in_file_tests_but_not_production() {
        let dir = tempfile::tempdir().unwrap();
        write_file(
            dir.path(),
            "src/lib.rs",
            "fn prod() {}\n#[cfg(test)]\nmod tests {\n    fn helper() {}\n}\n",
        );
        write_file(dir.path(), "tests/it.rs", "fn it_works() {}\n");
        let json = ComplexityAnalyzer::new()
            .with_only_tests(true)
            .with_function_selection(FunctionSelection::OnlyTests)
            .analyze(dir.path(), OutputFormat::Json)
            .unwrap();
        let parsed: serde_json::Value = serde_json::from_str(&json).unwrap();
        let mut names: Vec<&str> = parsed["files"]
            .as_array()
            .unwrap()
            .iter()
            .flat_map(|f| f["functions"].as_array().unwrap())
            .map(|f| f["name"].as_str().unwrap())
            .collect();
        names.sort_unstable();
        assert_eq!(names, ["helper", "it_works"]);
    }

    #[test]
    fn single_file_report_skips_rollup_sections() {
        let dir = tempfile::tempdir().unwrap();
        let file = write_file(dir.path(), "lib.rs", "fn a() {}\n");
        let md = ComplexityAnalyzer::new()
            .analyze(&file, OutputFormat::Md)
            .unwrap();
        assert!(!md.contains("by cognitive sum"), "{md}");
    }

    #[test]
    fn directory_mode_skips_unsupported_extensions_and_gitignored_files() {
        // `.gitignore` should be honoured (the `ignore` walker is
        // gitignore-aware out of the box), and unsupported extensions
        // should be silently skipped.
        let dir = tempfile::tempdir().unwrap();
        write_file(dir.path(), "a.rs", "fn a() {}\n");
        write_file(dir.path(), "ignored.rs", "fn b() {}\n");
        write_file(dir.path(), "notes.txt", "not a source file");
        write_file(dir.path(), ".gitignore", "ignored.rs\n");

        // The `ignore` crate honours .gitignore only inside a git repo
        // by default; bootstrap one so the test exercises the gitignore
        // path rather than just the extension filter.
        let status = std::process::Command::new("git")
            .args(["init", "-q", "-b", "main"])
            .current_dir(dir.path())
            .status()
            .unwrap();
        assert!(status.success());

        let json = ComplexityAnalyzer::new()
            .analyze(dir.path(), OutputFormat::Json)
            .unwrap();
        let parsed: serde_json::Value = serde_json::from_str(&json).unwrap();
        assert_eq!(parsed["file_count"], 1, "got {parsed}");
        assert_eq!(parsed["files"][0]["file"], "a.rs");
    }

    #[test]
    fn directory_mode_drops_files_without_functions() {
        // Two files: one with a function, one with only a comment. The
        // comment-only file should be dropped to keep the report
        // signal-dense.
        let dir = tempfile::tempdir().unwrap();
        write_file(dir.path(), "with_fn.rs", "fn a() {}\n");
        write_file(dir.path(), "empty.rs", "// nothing\n");

        let json = ComplexityAnalyzer::new()
            .analyze(dir.path(), OutputFormat::Json)
            .unwrap();
        let parsed: serde_json::Value = serde_json::from_str(&json).unwrap();
        assert_eq!(parsed["file_count"], 1);
        // Dropped from `files`, but still counted as scanned so an
        // empty report can't be mistaken for "no files considered".
        assert_eq!(parsed["scanned_file_count"], 2);
        assert_eq!(parsed["files"][0]["file"], "with_fn.rs");
    }

    #[test]
    fn path_filters_apply_to_directory_walks() {
        let dir = tempfile::tempdir().unwrap();
        write_file(dir.path(), "src/lib.rs", "fn prod() {}\n");
        write_file(dir.path(), "tests/lib_test.rs", "fn test_case() {}\n");
        write_file(dir.path(), "src/generated.rs", "fn generated() {}\n");

        let only_tests = ComplexityAnalyzer::new()
            .with_only_tests(true)
            .analyze(dir.path(), OutputFormat::Json)
            .unwrap();
        let parsed: serde_json::Value = serde_json::from_str(&only_tests).unwrap();
        assert_eq!(parsed["file_count"], 1);
        assert_eq!(parsed["files"][0]["file"], "tests/lib_test.rs");

        let exclude_tests = ComplexityAnalyzer::new()
            .with_exclude_tests(true)
            .analyze(dir.path(), OutputFormat::Json)
            .unwrap();
        let parsed: serde_json::Value = serde_json::from_str(&exclude_tests).unwrap();
        let files: Vec<&str> = parsed["files"]
            .as_array()
            .unwrap()
            .iter()
            .map(|f| f["file"].as_str().unwrap())
            .collect();
        assert!(files.contains(&"src/lib.rs"));
        assert!(files.contains(&"src/generated.rs"));
        assert!(!files.contains(&"tests/lib_test.rs"));

        let exclude_generated = ComplexityAnalyzer::new()
            .with_exclude_patterns(vec!["generated.rs".to_owned()])
            .analyze(dir.path(), OutputFormat::Json)
            .unwrap();
        let parsed: serde_json::Value = serde_json::from_str(&exclude_generated).unwrap();
        let files: Vec<&str> = parsed["files"]
            .as_array()
            .unwrap()
            .iter()
            .map(|f| f["file"].as_str().unwrap())
            .collect();
        assert!(!files.contains(&"src/generated.rs"));
    }

    #[test]
    fn percentile_picks_nearest_rank() {
        let sorted = [1, 2, 3, 4, 5];
        assert_eq!(percentile(&sorted, 100), 5);
        assert_eq!(percentile(&sorted, 95), 5);
        assert_eq!(percentile(&sorted, 50), 3);
        assert_eq!(percentile(&sorted, 25), 2);
        assert_eq!(percentile(&sorted, 0), 1);
    }

    #[test]
    fn percentile_on_empty_slice_returns_zero() {
        assert_eq!(percentile(&[], 50), 0);
    }

    #[test]
    fn percentile_clamps_out_of_range_p_to_last() {
        // p > 100 should not panic and should saturate at the last element.
        let sorted = [1, 2, 3, 4, 5];
        assert_eq!(percentile(&sorted, 150), 5);
    }

    #[test]
    fn format_optional_f64_renders_some_with_precision() {
        assert_eq!(format_optional_f64(Some(1.234), 1), "1.2");
        assert_eq!(format_optional_f64(Some(1.234), 0), "1");
        assert_eq!(format_optional_f64(Some(1.0), 2), "1.00");
    }

    #[test]
    fn format_optional_f64_renders_none_as_n_a() {
        assert_eq!(format_optional_f64(None, 0), "n/a");
        assert_eq!(format_optional_f64(None, 3), "n/a");
    }
}
