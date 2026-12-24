//! `analyze cohesion` — surface LCOM4 cohesion units.
//!
//! Accepts either a single source file or a directory. When the input is a
//! directory the analyzer walks it recursively (respecting `.gitignore`
//! via the `ignore` crate, the same one used by ripgrep), parses every
//! supported file, and groups findings per file. Output is JSON by default;
//! the markdown mode emits a compact summary tuned for LLM context windows
//! rather than for humans, in line with the project's "agent-friendly lint"
//! ethos.
//!
//! `--by-type` swaps the per-unit report for one row per struct, joined
//! across files ([`by_type`]).

mod by_type;
#[cfg(test)]
mod by_type_tests;
mod seams;
#[cfg(test)]
mod seams_tests;

use std::cmp::Ordering;
use std::fmt::Write as _;

use lens_domain::{CohesionUnit, CohesionUnitKind};
use serde::Serialize;

use super::format::render_overflow_in;
use super::options::analyzer_options;
use super::runner::{
    FilterConfig, PerFileReport, PerFileShape, delegate_filter_builders, per_file_records,
    render_report_jsonl,
};
use super::{
    AnalyzeRoots, AnalyzerError, OutputFormat, SourceFile, SourceLang, format_optional_f64,
    read_source,
};

analyzer_options! {
    /// `analyze cohesion` flags, and the `[profile.<name>.cohesion]` table.
    pub struct CohesionOptions {
        @shared(ranking, diff);
        /// Minimum LCOM4 score included in the markdown ranking. The
        /// markdown default is 2, which hides cohesive LCOM4=1 units;
        /// pass `--min-score 1` to include them.
        #[arg(long)]
        pub min_score: Option<usize>,
        /// Report one row per struct instead of per unit, with its
        /// methods and field uses joined across every file: width, the
        /// functions using each field, fields confined to one file,
        /// groups of fields never used together, type-wide LCOM4, and
        /// fields through which two types hold each other. Reads Go and
        /// Rust. `--min-score` then applies to the type-wide LCOM4 and
        /// has no default floor.
        #[arg(long)]
        pub by_type: bool,
        /// Minimum number of fields a type needs to be listed in the
        /// `--by-type` markdown (default 5). JSON output always carries
        /// every type.
        #[arg(long)]
        pub min_fields: Option<usize>,
        /// Report what it would take to move each file, and each cluster
        /// of files, out of its package: the fields that leave with it
        /// against the functions, values and shared fields it needs of
        /// the rest, and whether a dependency cycle is left. Reads Go
        /// and Rust; for Rust the package is the crate.
        #[arg(long)]
        pub seams: bool,
        /// The same for one cut, in detail: a file, a function or a
        /// type. Repeatable; all names form one cut.
        #[arg(long, value_name = "FILE|NAME")]
        pub extract: Vec<String>,
    }
}

/// Analyzer entry point. Stateless today; kept as a struct so per-run
/// configuration (filters, thresholds) can be added without breaking the
/// CLI surface.
#[derive(Debug, Default, Clone)]
pub struct CohesionAnalyzer {
    filter: FilterConfig,
    top: Option<usize>,
    min_score: Option<usize>,
    by_type: bool,
    min_fields: Option<usize>,
    seams: bool,
    extract: Vec<String>,
}

impl CohesionAnalyzer {
    pub fn new() -> Self {
        Self::default()
    }

    /// Cap the markdown report's ranked unit list to the top-N entries.
    /// JSON output always carries the full list.
    pub fn with_top(mut self, top: Option<usize>) -> Self {
        self.top = top;
        self
    }

    /// Only include cohesion units whose LCOM4 is at least this score in
    /// the markdown ranking. `None` uses the markdown default of hiding
    /// cohesive LCOM4=1 units. JSON output always carries the full list.
    pub fn with_min_score(mut self, min_score: Option<usize>) -> Self {
        self.min_score = min_score;
        self
    }

    /// Report one row per struct, joined across files.
    pub fn with_by_type(mut self, by_type: bool) -> Self {
        self.by_type = by_type;
        self
    }

    /// Only list types with at least this many fields in the by-type
    /// markdown.
    pub fn with_min_fields(mut self, min_fields: Option<usize>) -> Self {
        self.min_fields = min_fields;
        self
    }

    /// Report what each file and cluster of files costs to cut out.
    pub fn with_seams(mut self, seams: bool) -> Self {
        self.seams = seams;
        self
    }

    /// Files, functions and types to measure as one cut.
    pub fn with_extract(mut self, extract: Vec<String>) -> Self {
        self.extract = extract;
        self
    }

    delegate_filter_builders!(filter);

    /// Apply a whole [`CohesionOptions`] group. The CLI flags and the
    /// `[profile.<name>.cohesion]` table are the same type, so this is the
    /// only seam between parsed options and the analyzer.
    pub fn with_options(self, opts: CohesionOptions) -> Self {
        let diff = opts.diff_scope();
        self.with_top(opts.top)
            .with_min_score(opts.min_score)
            .with_diff_scope(diff)
            .with_by_type(opts.by_type)
            .with_min_fields(opts.min_fields)
            .with_seams(opts.seams)
            .with_extract(opts.extract)
    }

    /// Walk `roots`, analyze them, and produce a report in `format`.
    /// Accepts a single path or several — see [`AnalyzeRoots`].
    pub fn analyze(
        &self,
        roots: impl Into<AnalyzeRoots>,
        format: OutputFormat,
    ) -> Result<String, AnalyzerError> {
        let roots = roots.into();
        if self.seams || !self.extract.is_empty() {
            return self.analyze_seams(&roots, format);
        }
        if self.by_type {
            let report = by_type::TypeReport::build(&self.filter, &roots)?;
            return render_report_jsonl(
                &report,
                format,
                || report.render_markdown(self.top, self.min_score, self.min_fields),
                Some(("cohesion", &by_type::records)),
            );
        }
        if self.min_fields.is_some() {
            return Err(AnalyzerError::CohesionByTypeOnly {
                flag: "--min-fields",
            });
        }
        let scan = self
            .filter
            .collect_per_file(&roots, |sf| self.analyze_file(sf))?;
        let report = build_report(&roots, scan.scanned_file_count, &scan.reports);
        render_report_jsonl(
            &report,
            format,
            || format_markdown(&report, self.top, self.min_score),
            Some(("cohesion", &per_file_records::<CohesionShape>("unit"))),
        )
    }

    fn analyze_seams(
        &self,
        roots: &AnalyzeRoots,
        format: OutputFormat,
    ) -> Result<String, AnalyzerError> {
        let refused = [
            (self.by_type, "--by-type"),
            (self.min_score.is_some(), "--min-score"),
            (self.min_fields.is_some(), "--min-fields"),
            (self.filter.diff_scope().is_enabled(), "a diff gate"),
        ];
        if let Some((_, flag)) = refused.into_iter().find(|(set, _)| *set) {
            return Err(AnalyzerError::CohesionSeamOption { flag });
        }
        let report = seams::SeamReport::build(&self.filter, roots, &self.extract)?;
        render_report_jsonl(
            &report,
            format,
            || report.render_markdown(self.top),
            Some(("cohesion", &seams::records)),
        )
    }

    /// Analyze a single file. Returns `None` when the file has no
    /// units (after filtering), so empty entries don't pollute the
    /// directory-mode report.
    fn analyze_file(&self, file: &SourceFile) -> Result<Option<FileReport>, AnalyzerError> {
        let (lang, source) = read_source(&file.path)?;
        let units = super::dispatch_lens!(lang, &source, extract_cohesion_units)
            .map_err(AnalyzerError::Parse)?;
        let units = self
            .filter
            .retain_changed_nonempty(units, &file.path, |u| (u.start_line, u.end_line));
        Ok(units.map(|units| FileReport {
            file: file.display_path.clone(),
            lang,
            units,
        }))
    }
}

/// Per-file slice of the report. Owns the display path so directory mode
/// can attach a path relative to the walk root without storing the original
/// `PathBuf`. The `lang` is kept so each unit can be labelled with the
/// construct it actually is in that language (see [`unit_label`]).
#[derive(Debug)]
struct FileReport {
    file: String,
    lang: SourceLang,
    units: Vec<CohesionUnit>,
}

/// The `<module>` sentinel a language adapter uses as the `type_name` of a
/// file-scope module unit — one that has no name of its own. Kept in sync
/// with the per-adapter `MODULE_UNIT_NAME` constants.
const MODULE_UNIT_NAME: &str = "<module>";

/// Render a cohesion unit's label for agent-facing output.
///
/// [`CohesionUnitKind`] is deliberately language-agnostic, so the same
/// `Inherent` kind covers a Rust `impl`, a Python or TypeScript `class`,
/// and a Go method set on a receiver type. Picking the keyword per
/// language keeps the report honest: an agent reading `class Foo` versus
/// `impl Foo` versus `type Foo` sees the construct that exists in the
/// source instead of a Rust-centric stand-in. Module units render as the
/// bare `module` keyword (file scope) or `module <name>` (a named inline
/// module / namespace).
pub(crate) fn unit_label(lang: SourceLang, kind: &CohesionUnitKind, type_name: &str) -> String {
    match kind {
        CohesionUnitKind::Trait { trait_name } => format!("impl {trait_name} for {type_name}"),
        CohesionUnitKind::Module => {
            if type_name == MODULE_UNIT_NAME {
                "module".to_owned()
            } else {
                format!("module {type_name}")
            }
        }
        CohesionUnitKind::Inherent => {
            let keyword = match lang {
                SourceLang::Rust => "impl",
                SourceLang::Python | SourceLang::TypeScript(_) => "class",
                SourceLang::Go => "type",
                // Quint has no impl/class; its adapter yields no units.
                SourceLang::Quint => "module",
            };
            format!("{keyword} {type_name}")
        }
    }
}

/// Names cohesion's two report fields for the shared per-file report.
#[derive(Debug)]
struct CohesionShape;

impl PerFileShape for CohesionShape {
    const COUNT_FIELD: &'static str = "unit_count";
    const ITEMS_FIELD: &'static str = "units";
}

type Report<'a> = PerFileReport<'a, CohesionShape, UnitView<'a>>;
type FileView<'a> = super::runner::FileView<'a, CohesionShape, UnitView<'a>>;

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
                f.units.iter().map(|u| UnitView::new(u, f.lang)).collect(),
            )
        })
        .collect();
    PerFileReport::new(roots, scanned_file_count, views)
}

#[derive(Debug, Serialize)]
struct UnitView<'a> {
    kind: &'static str,
    /// Agent-facing label naming the construct in language-appropriate
    /// terms — `impl Foo` (Rust), `class Foo` (Python / TypeScript),
    /// `type Foo` (Go), `impl Trait for Foo`, or `module` / `module foo`.
    /// `kind` stays language-agnostic; this is the only field that names
    /// the source construct precisely. See [`unit_label`].
    label: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    trait_name: Option<&'a str>,
    type_name: &'a str,
    start_line: usize,
    end_line: usize,
    method_count: usize,
    lcom4: usize,
    /// Methods excluded from `lcom4` because they are inert (singleton
    /// component, zero fields, zero sibling calls). Omitted from the
    /// JSON payload when zero so the common case stays terse.
    #[serde(skip_serializing_if = "is_zero")]
    inert_method_count: usize,
    /// Henderson-Sellers' LCOM\*. Serialised as JSON `null` when the
    /// metric is undefined for the unit (single method or no fields).
    lcom96: Option<f64>,
    components: Vec<Vec<&'a str>>,
    methods: Vec<MethodView<'a>>,
}

fn is_zero(n: &usize) -> bool {
    *n == 0
}

impl<'a> UnitView<'a> {
    fn new(unit: &'a CohesionUnit, lang: SourceLang) -> Self {
        let (kind, trait_name) = match &unit.kind {
            CohesionUnitKind::Inherent => ("inherent", None),
            CohesionUnitKind::Trait { trait_name } => ("trait", Some(trait_name.as_str())),
            CohesionUnitKind::Module => ("module", None),
        };
        let label = unit_label(lang, &unit.kind, unit.type_name.as_str());
        let components: Vec<Vec<&str>> = unit
            .components
            .iter()
            .map(|c| {
                c.iter()
                    .map(|&i| unit.methods[i].name.as_str())
                    .collect::<Vec<_>>()
            })
            .collect();
        let methods = unit.methods.iter().map(MethodView::from).collect();
        Self {
            kind,
            label,
            trait_name,
            type_name: unit.type_name.as_str(),
            start_line: unit.start_line,
            end_line: unit.end_line,
            method_count: unit.methods.len(),
            lcom4: unit.lcom4,
            inert_method_count: unit.inert_method_count,
            lcom96: unit.lcom96,
            components,
            methods,
        }
    }
}

#[derive(Debug, Serialize)]
struct MethodView<'a> {
    name: &'a str,
    start_line: usize,
    end_line: usize,
    fields: &'a [String],
    calls: &'a [String],
}

impl<'a> From<&'a lens_domain::MethodCohesion> for MethodView<'a> {
    fn from(m: &'a lens_domain::MethodCohesion) -> Self {
        Self {
            name: m.name.as_str(),
            start_line: m.start_line,
            end_line: m.end_line,
            fields: &m.fields,
            calls: &m.calls,
        }
    }
}

const DEFAULT_TOP: usize = 20;
const DEFAULT_MIN_SCORE: usize = 2;

fn format_markdown(report: &Report<'_>, top: Option<usize>, min_score: Option<usize>) -> String {
    // Scanned-file count, not with-findings count: a clean run must
    // read as "files were analyzed, nothing found", not "0 file(s)".
    let mut out = format!(
        "# Cohesion report: {} ({} file(s) scanned, {} unit(s))\n",
        report.root(),
        report.scanned_file_count(),
        report.item_count(),
    );
    if report.item_count() == 0 {
        out.push_str("\n_No cohesion units (no `impl` block / class / module-level functions)._\n");
        return out;
    }
    render_ranked_units(&mut out, report.files(), top, min_score);
    out
}

struct TopUnitRow<'a> {
    file: &'a str,
    unit: &'a UnitView<'a>,
}

fn render_ranked_units(
    out: &mut String,
    files: &[FileView<'_>],
    top: Option<usize>,
    min_score: Option<usize>,
) {
    let min_score = min_score.unwrap_or(DEFAULT_MIN_SCORE);
    let limit = top.unwrap_or(DEFAULT_TOP);
    let mut rows: Vec<TopUnitRow<'_>> = files
        .iter()
        .flat_map(|file| {
            file.items().iter().map(|unit| TopUnitRow {
                file: file.file(),
                unit,
            })
        })
        .filter(|row| row.unit.lcom4 >= min_score)
        .collect();
    rows.sort_by(|a, b| {
        compare_lcom96_desc(a.unit.lcom96, b.unit.lcom96)
            .then_with(|| b.unit.lcom4.cmp(&a.unit.lcom4))
            .then_with(|| b.unit.method_count.cmp(&a.unit.method_count))
            .then_with(|| a.unit.start_line.cmp(&b.unit.start_line))
            .then_with(|| a.file.cmp(b.file))
    });

    let _ = writeln!(
        out,
        "\n## Top {limit} by cohesion risk (LCOM4 >= {min_score})"
    );
    if rows.is_empty() {
        let _ = writeln!(out, "\n_No cohesion units at or above LCOM4 {min_score}._");
        return;
    }
    for row in rows.iter().take(limit) {
        render_unit(out, row.file, row.unit);
    }
    let shown = rows.len().min(limit);
    render_overflow_in(
        out,
        rows.len(),
        shown,
        "unit(s)",
        rows[shown..].iter().map(|row| row.file),
    );
}

/// Descending compare on `Option<f64>` LCOM96 scores, with `None`
/// pinned to the top end of the range as a synthetic `1.0`. The metric
/// is undefined when no fields are referenced (typical for module
/// units of free functions, or tiny utility impls), and that case is
/// the *most* split a unit can be: there is no shared state to anchor
/// cohesion at all. Treating `None` as the worst-case score keeps such
/// units visible in the ranking instead of sinking them below
/// half-cohesive impls that happen to expose a field.
fn compare_lcom96_desc(a: Option<f64>, b: Option<f64>) -> Ordering {
    let av = a.unwrap_or(1.0);
    let bv = b.unwrap_or(1.0);
    bv.total_cmp(&av)
}

fn render_unit(out: &mut String, file: &str, unit: &UnitView<'_>) {
    let lcom96 = format_optional_f64(unit.lcom96, 2);
    let inert = if unit.inert_method_count > 0 {
        format!(" (+{} inert)", unit.inert_method_count)
    } else {
        String::new()
    };
    // writeln! into a String cannot fail; the result is swallowed
    // deliberately rather than unwrapped to satisfy the workspace's
    // `unwrap_used` lint.
    let _ = writeln!(
        out,
        "- {file}:{} (L{}-{}) — LCOM4 = {}{inert}, LCOM96 = {}, {} method(s)",
        unit.label, unit.start_line, unit.end_line, unit.lcom4, lcom96, unit.method_count,
    );
    for component in &unit.components {
        let _ = writeln!(out, "  - {{{}}}", component.join(", "));
    }
}

#[cfg(test)]
mod tests {
    use rstest::rstest;
    use std::path::Path;

    use super::*;
    use crate::test_support::{run_git, write_file};

    #[rstest]
    #[case(SourceLang::Rust, CohesionUnitKind::Inherent, "Foo", "impl Foo")]
    #[case(SourceLang::Python, CohesionUnitKind::Inherent, "Foo", "class Foo")]
    #[case(
        SourceLang::TypeScript(lens_ts::Dialect::Ts),
        CohesionUnitKind::Inherent,
        "Foo",
        "class Foo"
    )]
    #[case(SourceLang::Go, CohesionUnitKind::Inherent, "Foo", "type Foo")]
    #[case(SourceLang::Rust, CohesionUnitKind::Module, "<module>", "module")]
    #[case(SourceLang::Rust, CohesionUnitKind::Module, "inner", "module inner")]
    #[case(
        SourceLang::Rust,
        CohesionUnitKind::Trait { trait_name: "Bag".to_owned() },
        "Foo",
        "impl Bag for Foo"
    )]
    fn unit_label_names_the_construct_per_language(
        #[case] lang: SourceLang,
        #[case] kind: CohesionUnitKind,
        #[case] type_name: &str,
        #[case] expected: &str,
    ) {
        assert_eq!(unit_label(lang, &kind, type_name), expected);
    }

    #[test]
    fn json_report_includes_components_lcom4_and_lcom96() {
        let dir = tempfile::tempdir().unwrap();
        let src = r#"
struct Thing { a: i32, b: i32 }
impl Thing {
    fn ga(&self) -> i32 { self.a }
    fn gb(&self) -> i32 { self.b }
}
"#;
        let file = write_file(dir.path(), "lib.rs", src);
        let json = CohesionAnalyzer::new()
            .analyze(&file, OutputFormat::Json)
            .unwrap();
        let parsed: serde_json::Value = serde_json::from_str(&json).unwrap();
        assert_eq!(parsed["unit_count"], 1);
        assert_eq!(parsed["file_count"], 1);
        let units = parsed["files"][0]["units"].as_array().unwrap();
        assert_eq!(units[0]["lcom4"], 2);
        assert_eq!(units[0]["type_name"], "Thing");
        assert_eq!(units[0]["kind"], "inherent");
        assert_eq!(units[0]["label"], "impl Thing");
        // Two methods, two disjoint fields → LCOM96 = 1.0.
        let lcom96 = units[0]["lcom96"].as_f64().unwrap();
        assert!((lcom96 - 1.0).abs() < 1e-9, "got {lcom96}");
    }

    #[test]
    fn json_report_emits_null_lcom96_when_undefined() {
        let dir = tempfile::tempdir().unwrap();
        // Single instance method → LCOM96 is undefined.
        let src = r#"
struct Foo { n: i32 }
impl Foo {
    fn get(&self) -> i32 { self.n }
}
"#;
        let file = write_file(dir.path(), "lib.rs", src);
        let json = CohesionAnalyzer::new()
            .analyze(&file, OutputFormat::Json)
            .unwrap();
        let parsed: serde_json::Value = serde_json::from_str(&json).unwrap();
        assert!(parsed["files"][0]["units"][0]["lcom96"].is_null());
    }

    #[test]
    fn markdown_report_lists_each_component_with_both_scores() {
        let dir = tempfile::tempdir().unwrap();
        let src = r#"
struct Thing { a: i32, b: i32 }
impl Thing {
    fn ga(&self) -> i32 { self.a }
    fn sa(&mut self, v: i32) { self.a = v; }
    fn gb(&self) -> i32 { self.b }
}
"#;
        let file = write_file(dir.path(), "lib.rs", src);
        let md = CohesionAnalyzer::new()
            .analyze(&file, OutputFormat::Md)
            .unwrap();
        assert!(md.contains("impl Thing"));
        assert!(md.contains("LCOM4 = 2"));
        assert!(md.contains("LCOM96 = "));
        assert!(md.contains("ga"));
        assert!(md.contains("gb"));
    }

    #[test]
    fn markdown_report_shows_na_when_lcom96_undefined() {
        let dir = tempfile::tempdir().unwrap();
        let src = r#"
struct Foo { n: i32 }
impl Foo {
    fn get(&self) -> i32 { self.n }
}
"#;
        let file = write_file(dir.path(), "lib.rs", src);
        let md = CohesionAnalyzer::new()
            .with_min_score(Some(1))
            .analyze(&file, OutputFormat::Md)
            .unwrap();
        assert!(md.contains("LCOM96 = n/a"));
    }

    #[test]
    fn markdown_hides_cohesive_lcom4_one_units_by_default() {
        let dir = tempfile::tempdir().unwrap();
        let src = r#"
struct Foo { n: i32 }
impl Foo {
    fn get(&self) -> i32 { self.n }
}
"#;
        let file = write_file(dir.path(), "lib.rs", src);
        let md = CohesionAnalyzer::new()
            .analyze(&file, OutputFormat::Md)
            .unwrap();
        assert!(md.contains("LCOM4 2"), "got: {md}");
        assert!(!md.contains("impl Foo"), "got: {md}");
    }

    #[test]
    fn markdown_top_and_min_score_rank_units_by_lcom96_then_lcom4() {
        // Both impls have LCOM96 = 1.0 (every method touches a disjoint
        // field), so the primary key ties and the secondary LCOM4 key
        // decides: `High` (LCOM4=3) ranks above `Low` (LCOM4=2).
        let dir = tempfile::tempdir().unwrap();
        let src = r#"
struct High { a: i32, b: i32, c: i32 }
impl High {
    fn ga(&self) -> i32 { self.a }
    fn gb(&self) -> i32 { self.b }
    fn gc(&self) -> i32 { self.c }
}

struct Low { a: i32, b: i32 }
impl Low {
    fn ga(&self) -> i32 { self.a }
    fn gb(&self) -> i32 { self.b }
}
"#;
        let file = write_file(dir.path(), "lib.rs", src);
        let md = CohesionAnalyzer::new()
            .with_top(Some(1))
            .with_min_score(Some(2))
            .analyze(&file, OutputFormat::Md)
            .unwrap();
        assert!(md.contains("Top 1 by cohesion risk"));
        assert!(md.contains("impl High"), "got: {md}");
        assert!(!md.contains("impl Low"), "got: {md}");
    }

    #[test]
    fn markdown_ranks_higher_lcom96_above_higher_lcom4() {
        // `Strict` has LCOM4=2 but LCOM96=1.0 (perfectly disjoint
        // fields). `Mixed` has a higher LCOM4=3 but LCOM96≈0.83 because
        // four of its methods share the same field. Old sort (LCOM4
        // primary) would rank `Mixed` first; the LCOM96-primary sort
        // surfaces `Strict` instead — every method really is doing
        // something disjoint, while `Mixed` is mostly cohesive with a
        // few outliers.
        let dir = tempfile::tempdir().unwrap();
        let src = r#"
struct Strict { a: i32, b: i32 }
impl Strict {
    fn ga(&self) -> i32 { self.a }
    fn gb(&self) -> i32 { self.b }
}

struct Mixed { hot: i32, x: i32, y: i32 }
impl Mixed {
    fn h1(&self) -> i32 { self.hot }
    fn h2(&self) -> i32 { self.hot }
    fn h3(&self) -> i32 { self.hot }
    fn h4(&self) -> i32 { self.hot }
    fn gx(&self) -> i32 { self.x }
    fn gy(&self) -> i32 { self.y }
}
"#;
        let file = write_file(dir.path(), "lib.rs", src);
        let md = CohesionAnalyzer::new()
            .with_min_score(Some(2))
            .analyze(&file, OutputFormat::Md)
            .unwrap();
        let strict_pos = md.find("impl Strict").expect("Strict listed");
        let mixed_pos = md.find("impl Mixed").expect("Mixed listed");
        assert!(
            strict_pos < mixed_pos,
            "Strict (LCOM96=1.0) should rank above Mixed (LCOM96<1.0); got:\n{md}"
        );
    }

    #[test]
    fn markdown_pins_undefined_lcom96_to_the_top_of_its_lcom4_band() {
        // The module unit has three sibling-call components and no
        // module-level fields, so LCOM96 is undefined. Treating `None`
        // as the worst-case score keeps it above `Hub`, an impl that
        // also has LCOM4=3 but with a defined, lower LCOM96 (≈0.83
        // because four methods share the same `hot` field).
        let dir = tempfile::tempdir().unwrap();
        let src = r#"
fn alpha() -> i32 { beta() + gamma() }
fn beta() -> i32 { 1 }
fn gamma() -> i32 { 2 }
fn delta() -> i32 { epsilon() }
fn epsilon() -> i32 { 3 }
fn zeta() -> i32 { eta() }
fn eta() -> i32 { 4 }

struct Hub { hot: i32, x: i32, y: i32 }
impl Hub {
    fn h1(&self) -> i32 { self.hot }
    fn h2(&self) -> i32 { self.hot }
    fn h3(&self) -> i32 { self.hot }
    fn gx(&self) -> i32 { self.x }
    fn gy(&self) -> i32 { self.y }
}
"#;
        let file = write_file(dir.path(), "lib.rs", src);
        let md = CohesionAnalyzer::new()
            .with_min_score(Some(2))
            .analyze(&file, OutputFormat::Md)
            .unwrap();
        let module_pos = md.find("lib.rs:module (L").expect("module unit listed");
        let hub_pos = md.find("impl Hub").expect("Hub listed");
        assert!(
            module_pos < hub_pos,
            "module unit (LCOM96=n/a) should rank above defined-but-low LCOM96 impl; got:\n{md}"
        );
    }

    #[test]
    fn unknown_extension_errors() {
        let dir = tempfile::tempdir().unwrap();
        let file = write_file(dir.path(), "notes.txt", "hello");
        let err = CohesionAnalyzer::new()
            .analyze(&file, OutputFormat::Json)
            .unwrap_err();
        assert!(matches!(err, AnalyzerError::UnsupportedExtension { .. }));
    }

    #[test]
    fn python_class_is_picked_up() {
        let dir = tempfile::tempdir().unwrap();
        let src = "
class Counter:
    def inc(self):
        self.n += 1
    def get(self):
        return self.n
";
        let file = write_file(dir.path(), "lib.py", src);
        let json = CohesionAnalyzer::new()
            .analyze(&file, OutputFormat::Json)
            .unwrap();
        let parsed: serde_json::Value = serde_json::from_str(&json).unwrap();
        assert_eq!(parsed["unit_count"], 1);
        assert_eq!(parsed["files"][0]["units"][0]["type_name"], "Counter");
        assert_eq!(parsed["files"][0]["units"][0]["lcom4"], 1);
        // A Python class must be labelled `class`, not the Rust-only
        // `impl` keyword that `kind: "inherent"` would suggest.
        assert_eq!(parsed["files"][0]["units"][0]["label"], "class Counter");
    }

    #[test]
    fn python_module_unit_is_emitted_alongside_classes() {
        // A file with both a class and module-level functions should
        // produce two units: the class and the module. Without
        // module-level cohesion the agent would only see the class
        // and miss e.g. split-personality file scope.
        let dir = tempfile::tempdir().unwrap();
        let src = "
counter = 0

def bump():
    global counter
    counter += 1

def get():
    return counter

class Other:
    def m(self):
        return self.x
";
        let file = write_file(dir.path(), "lib.py", src);
        let json = CohesionAnalyzer::new()
            .analyze(&file, OutputFormat::Json)
            .unwrap();
        let parsed: serde_json::Value = serde_json::from_str(&json).unwrap();
        assert_eq!(parsed["file_count"], 1);
        assert_eq!(parsed["unit_count"], 2);
        let kinds: Vec<String> = parsed["files"][0]["units"]
            .as_array()
            .unwrap()
            .iter()
            .map(|u| u["kind"].as_str().unwrap().to_owned())
            .collect();
        assert!(kinds.contains(&"inherent".to_owned()));
        assert!(kinds.contains(&"module".to_owned()));
    }

    #[test]
    fn typescript_module_unit_is_emitted() {
        let dir = tempfile::tempdir().unwrap();
        let src = r#"
let counter = 0;

export function bump(): void { counter += 1; }
export function get(): number { return counter; }
"#;
        let file = write_file(dir.path(), "lib.ts", src);
        let json = CohesionAnalyzer::new()
            .analyze(&file, OutputFormat::Json)
            .unwrap();
        let parsed: serde_json::Value = serde_json::from_str(&json).unwrap();
        assert_eq!(parsed["unit_count"], 1);
        assert_eq!(parsed["files"][0]["units"][0]["kind"], "module");
        assert_eq!(parsed["files"][0]["units"][0]["lcom4"], 1);
    }

    #[test]
    fn markdown_renders_module_units_with_module_prefix() {
        let dir = tempfile::tempdir().unwrap();
        let src = r#"
let a = 0;
let b = 0;

export function ga(): number { return a; }
export function gb(): number { return b; }
"#;
        let file = write_file(dir.path(), "lib.ts", src);
        let md = CohesionAnalyzer::new()
            .analyze(&file, OutputFormat::Md)
            .unwrap();
        // Module units render with the `module` keyword (rather than
        // `impl <name>`) so the agent can tell the granularity apart.
        // The file-scope unit has no name, so the sentinel is dropped.
        assert!(md.contains("lib.ts:module (L"), "got: {md}");
        assert!(!md.contains("<module>"), "got: {md}");
        assert!(md.contains("LCOM4 = 2"));
    }

    #[test]
    fn markdown_renders_trait_impl_units_with_trait_name() {
        let dir = tempfile::tempdir().unwrap();
        let src = r#"
trait Port {
    fn ga(&self) -> i32;
    fn gb(&self) -> i32;
}

struct Adapter { a: i32, b: i32 }
impl Port for Adapter {
    fn ga(&self) -> i32 { self.a }
    fn gb(&self) -> i32 { self.b }
}
"#;
        let file = write_file(dir.path(), "lib.rs", src);
        let md = CohesionAnalyzer::new()
            .analyze(&file, OutputFormat::Md)
            .unwrap();
        assert!(md.contains("impl Port for Adapter"), "got: {md}");
        assert!(md.contains("LCOM4 = 2"), "got: {md}");
    }

    #[test]
    fn missing_file_surfaces_not_found_error() {
        let err = CohesionAnalyzer::new()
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
        let err = CohesionAnalyzer::new()
            .analyze(&file, OutputFormat::Json)
            .unwrap_err();
        assert!(matches!(err, AnalyzerError::Parse(_)));
    }

    #[test]
    fn empty_report_for_files_without_impls() {
        // A file with no `impl` block, no class, and no top-level
        // function produces an empty cohesion report.
        let dir = tempfile::tempdir().unwrap();
        let file = write_file(dir.path(), "lib.rs", "const X: i32 = 1;\n");
        let md = CohesionAnalyzer::new()
            .analyze(&file, OutputFormat::Md)
            .unwrap();
        assert!(md.contains("No cohesion units"));
        assert!(md.contains("1 file(s) scanned"), "got: {md}");
    }

    #[test]
    fn diff_only_filters_to_changed_impl_block() {
        let dir = tempfile::tempdir().unwrap();
        let file = write_file(
            dir.path(),
            "lib.rs",
            r#"
struct A { x: i32 }
impl A { fn get(&self) -> i32 { self.x } }
struct B { y: i32 }
impl B { fn get(&self) -> i32 { self.y } }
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
struct A { x: i32 }
impl A { fn get(&self) -> i32 { self.x + 1 } }
struct B { y: i32 }
impl B { fn get(&self) -> i32 { self.y } }
"#,
        );
        let json = CohesionAnalyzer::new()
            .with_diff_only(true)
            .analyze(&file, OutputFormat::Json)
            .unwrap();
        let parsed: serde_json::Value = serde_json::from_str(&json).unwrap();
        assert_eq!(parsed["unit_count"], 1);
        assert_eq!(parsed["files"][0]["units"][0]["type_name"], "A");
    }

    #[test]
    fn directory_mode_groups_units_per_file() {
        // Two files with one `impl` each — the analyzer should walk the
        // directory and surface both, grouped per file.
        let dir = tempfile::tempdir().unwrap();
        write_file(
            dir.path(),
            "a.rs",
            r#"
struct A { x: i32, y: i32 }
impl A {
    fn gx(&self) -> i32 { self.x }
    fn gy(&self) -> i32 { self.y }
}
"#,
        );
        write_file(
            dir.path(),
            "nested/b.rs",
            r#"
struct B { z: i32 }
impl B { fn gz(&self) -> i32 { self.z } }
"#,
        );

        let json = CohesionAnalyzer::new()
            .analyze(dir.path(), OutputFormat::Json)
            .unwrap();
        let parsed: serde_json::Value = serde_json::from_str(&json).unwrap();
        assert_eq!(parsed["file_count"], 2);
        assert_eq!(parsed["unit_count"], 2);
        let files = parsed["files"].as_array().unwrap();
        let names: Vec<&str> = files.iter().map(|f| f["file"].as_str().unwrap()).collect();
        assert!(names.contains(&"a.rs"));
        assert!(names.contains(&"nested/b.rs"));
    }

    #[test]
    fn directory_mode_skips_unsupported_extensions_and_gitignored_files() {
        // `.gitignore` should be honoured (the `ignore` walker is
        // gitignore-aware out of the box), and unsupported extensions
        // should be silently skipped.
        let dir = tempfile::tempdir().unwrap();
        write_file(
            dir.path(),
            "a.rs",
            r#"
struct A { x: i32 }
impl A { fn gx(&self) -> i32 { self.x } }
"#,
        );
        write_file(
            dir.path(),
            "ignored.rs",
            r#"
struct B { y: i32 }
impl B { fn gy(&self) -> i32 { self.y } }
"#,
        );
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

        let json = CohesionAnalyzer::new()
            .analyze(dir.path(), OutputFormat::Json)
            .unwrap();
        let parsed: serde_json::Value = serde_json::from_str(&json).unwrap();
        assert_eq!(parsed["file_count"], 1, "got {parsed}");
        assert_eq!(parsed["files"][0]["file"], "a.rs");
    }

    #[test]
    fn directory_mode_drops_files_without_units() {
        // Two files: one with an `impl`, one with only a `const` and no
        // functions of any kind. The latter should be dropped to keep
        // the report signal-dense.
        let dir = tempfile::tempdir().unwrap();
        write_file(
            dir.path(),
            "with_impl.rs",
            r#"
struct A { x: i32 }
impl A { fn gx(&self) -> i32 { self.x } }
"#,
        );
        write_file(dir.path(), "no_units.rs", "const X: i32 = 1;\n");

        let json = CohesionAnalyzer::new()
            .analyze(dir.path(), OutputFormat::Json)
            .unwrap();
        let parsed: serde_json::Value = serde_json::from_str(&json).unwrap();
        assert_eq!(parsed["file_count"], 1);
        // Dropped from `files`, but still counted as scanned so an
        // empty report can't be mistaken for "no files considered".
        assert_eq!(parsed["scanned_file_count"], 2);
        assert_eq!(parsed["files"][0]["file"], "with_impl.rs");
    }

    #[test]
    fn path_filters_apply_to_directory_walks() {
        let dir = tempfile::tempdir().unwrap();
        let unit = "struct A { x: i32 }\nimpl A { fn gx(&self) -> i32 { self.x } }\n";
        write_file(dir.path(), "src/lib.rs", unit);
        write_file(dir.path(), "tests/lib_test.rs", unit);
        write_file(dir.path(), "src/generated.rs", unit);

        let only_tests = CohesionAnalyzer::new()
            .with_only_tests(true)
            .analyze(dir.path(), OutputFormat::Json)
            .unwrap();
        let parsed: serde_json::Value = serde_json::from_str(&only_tests).unwrap();
        assert_eq!(parsed["file_count"], 1);
        assert_eq!(parsed["files"][0]["file"], "tests/lib_test.rs");

        let exclude_tests = CohesionAnalyzer::new()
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
        assert!(!files.contains(&"tests/lib_test.rs"));

        let exclude_generated = CohesionAnalyzer::new()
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
    fn markdown_labels_python_class_as_class_not_impl() {
        // A Python `class` must not be mislabelled `impl` — that keyword
        // is Rust-only. Two disjoint field clusters push LCOM4 to 2 so
        // the unit clears the default markdown floor.
        let dir = tempfile::tempdir().unwrap();
        let src = "
class Widget:
    def ga(self):
        return self.a
    def gb(self):
        return self.b
";
        let file = write_file(dir.path(), "lib.py", src);
        let md = CohesionAnalyzer::new()
            .analyze(&file, OutputFormat::Md)
            .unwrap();
        assert!(md.contains("class Widget"), "got: {md}");
        assert!(!md.contains("impl Widget"), "got: {md}");
    }

    #[test]
    fn go_method_set_is_labelled_with_type_keyword() {
        // Go has neither classes nor `impl` blocks: methods attach to a
        // receiver type. The label must use Go's `type` keyword.
        let dir = tempfile::tempdir().unwrap();
        let src = r#"
package main

type Widget struct {
    a int
    b int
}

func (w Widget) GetA() int { return w.a }
func (w Widget) GetB() int { return w.b }
"#;
        let file = write_file(dir.path(), "lib.go", src);
        let json = CohesionAnalyzer::new()
            .analyze(&file, OutputFormat::Json)
            .unwrap();
        let parsed: serde_json::Value = serde_json::from_str(&json).unwrap();
        assert_eq!(parsed["files"][0]["units"][0]["label"], "type Widget");
    }
}
