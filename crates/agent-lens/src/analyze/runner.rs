//! Shared scaffolding for per-file analyzers.
//!
//! Cohesion, complexity, and wrapper all expose the same builder surface
//! (`with_diff_only`, `with_only_tests`, `with_exclude_tests`,
//! `with_exclude_patterns`), the same Json/Md format dispatch, and the
//! same per-file walk skeleton. This module factors those bits out so
//! each analyzer keeps only its own per-language extraction and report
//! shape.

use std::marker::PhantomData;
use std::path::Path;
use std::sync::Arc;

use serde::Serialize;
use serde::ser::{SerializeStruct, Serializer};
use serde_json::Value;

use super::call_graph::{CallGraph, CallGraphBuilder};
use super::jsonl::{JsonlSink, UnsupportedFormat};
use super::{
    AnalyzePathFilter, AnalyzeRoots, AnalyzerError, DiffScope, OutputFormat, SourceFile,
    changed_line_ranges, collect_source_files, overlaps_any, scan_files_par,
};

/// Filter knobs every per-file analyzer shares: a diff gate plus the
/// path-filter inputs (only-tests / exclude-tests / glob excludes).
///
/// Holds the path-filter state directly rather than wrapping an
/// [`AnalyzePathFilter`]: the underlying type is a pure value object
/// built from these same flags, so a forwarding wrapper would just
/// rename the same setters one extra time. Helpers that need the
/// `AnalyzePathFilter` shape (`compile()`, the per-file walk) get one
/// on demand from [`Self::path_filter`].
#[derive(Debug, Default, Clone)]
pub(super) struct FilterConfig {
    diff: DiffScope,
    only_tests: bool,
    exclude_tests: bool,
    exclude: Vec<String>,
}

impl From<&AnalyzePathFilter> for FilterConfig {
    fn from(filter: &AnalyzePathFilter) -> Self {
        let (only_tests, exclude_tests, exclude) = filter.parts();
        Self {
            diff: DiffScope::default(),
            only_tests,
            exclude_tests,
            exclude: exclude.to_vec(),
        }
    }
}

impl FilterConfig {
    pub fn with_diff_only(self, diff_only: bool) -> Self {
        self.with_diff_scope(DiffScope::new(diff_only, None))
    }

    pub fn with_diff_scope(mut self, diff: DiffScope) -> Self {
        self.diff = diff;
        self
    }

    pub fn with_only_tests(mut self, only_tests: bool) -> Self {
        self.only_tests = only_tests;
        self
    }

    pub fn with_exclude_tests(mut self, exclude_tests: bool) -> Self {
        self.exclude_tests = exclude_tests;
        self
    }

    pub fn with_exclude_patterns(mut self, exclude: Vec<String>) -> Self {
        self.exclude = exclude;
        self
    }

    pub fn diff_scope(&self) -> &DiffScope {
        &self.diff
    }

    pub fn only_tests(&self) -> bool {
        self.only_tests
    }

    pub fn exclude_tests(&self) -> bool {
        self.exclude_tests
    }

    pub fn exclude(&self) -> &[String] {
        &self.exclude
    }

    /// Build a fresh [`AnalyzePathFilter`] reflecting the current
    /// state. Cheap to call (a few bool copies plus a `Vec` clone) and
    /// kept as a factory rather than a borrowed field so the config
    /// struct stays the single source of truth.
    pub fn path_filter(&self) -> AnalyzePathFilter {
        AnalyzePathFilter::new()
            .with_only_tests(self.only_tests)
            .with_exclude_tests(self.exclude_tests)
            .with_exclude_patterns(self.exclude.clone())
    }

    /// Compile the path filter against `roots` and walk them (single
    /// files or directories, respecting `.gitignore`), returning every
    /// supported source file the analyzer should inspect.
    fn collect_source_files(&self, roots: &AnalyzeRoots) -> Result<Vec<SourceFile>, AnalyzerError> {
        let filter = self.path_filter().compile(roots.base())?;
        collect_source_files(roots, &filter)
    }

    /// Walk `roots` and run `analyze_one` on every supported source
    /// file. Files for which `analyze_one` returns `Ok(None)` are
    /// dropped so directory-mode reports stay signal-dense, but they
    /// still count towards `scanned_file_count` — the report must be
    /// able to say "N files were inspected, none had findings" rather
    /// than the misleading "0 file(s)".
    ///
    /// A walked file that cannot be read or parsed is warned about and
    /// skipped rather than failing the run ([`scan_files_par`]), so one
    /// undecodable fixture, or one file using syntax newer than the
    /// bundled grammars, cannot disable the whole report.
    pub fn collect_per_file<R: Send>(
        &self,
        roots: &AnalyzeRoots,
        analyze_one: impl Fn(&SourceFile) -> Result<Option<R>, AnalyzerError> + Sync,
    ) -> Result<PerFileScan<R>, AnalyzerError> {
        let sources = self.collect_source_files(roots)?;
        let reports = scan_files_par(&sources, analyze_one)?
            .into_iter()
            .flatten()
            .collect();
        Ok(PerFileScan {
            reports,
            scanned_file_count: sources.len(),
        })
    }

    /// When a diff gate is set, retain only items whose `[start, end]`
    /// line range overlaps a hunk in `git diff -U0` for `path` — the
    /// unstaged diff, or the configured revision range. No-op otherwise
    /// so callers can call this unconditionally.
    pub fn retain_changed<T>(
        &self,
        items: &mut Vec<T>,
        path: &Path,
        range: impl Fn(&T) -> (usize, usize),
    ) {
        if !self.diff.is_enabled() {
            return;
        }
        let changed = changed_line_ranges(path, &self.diff);
        items.retain(|item| {
            let (s, e) = range(item);
            overlaps_any(s, e, &changed)
        });
    }

    /// [`Self::retain_changed`] on an owned list, then `None` when
    /// nothing survived, so a per-file analyzer can drop an empty file
    /// from its report in one step.
    pub fn retain_changed_nonempty<T>(
        &self,
        mut items: Vec<T>,
        path: &Path,
        range: impl Fn(&T) -> (usize, usize),
    ) -> Option<Vec<T>> {
        self.retain_changed(&mut items, path, range);
        (!items.is_empty()).then_some(items)
    }
}

/// Outcome of a per-file walk: the reports that produced findings plus
/// the number of source files inspected to get them. The two counts
/// diverge whenever a scanned file has no findings, and the report needs
/// both to distinguish "nothing matched the filters" from "files were
/// analyzed but came back clean".
#[derive(Debug)]
pub(super) struct PerFileScan<R> {
    pub reports: Vec<R>,
    pub scanned_file_count: usize,
}

/// Render a serializable report as JSON or markdown, deferring the
/// markdown formatter to a closure so each analyzer keeps its own
/// presentation logic. Centralising the match here means the JSON
/// pretty-printer and the `AnalyzerError::Serialize` mapping live in
/// one place. `--format jsonl` is refused: an analyzer that renders it
/// goes through [`render_report_jsonl`].
pub(super) fn render_report<R: Serialize>(
    report: &R,
    format: OutputFormat,
    md: impl FnOnce() -> String,
) -> Result<String, AnalyzerError> {
    render_report_jsonl(report, format, md, None)
}

/// How an analyzer reads its JSONL records off its JSON report value:
/// the analyzer's CLI name, and the walk pushing one record per finding.
pub(super) type JsonlRecords<'a> = (
    &'static str,
    &'a dyn Fn(&Value, &mut JsonlSink) -> Result<(), AnalyzerError>,
);

/// [`render_report`] for an analyzer with a JSONL shape. `jsonl` is
/// `None` for an analyzer without one, which then refuses the format.
pub(super) fn render_report_jsonl<R: Serialize>(
    report: &R,
    format: OutputFormat,
    md: impl FnOnce() -> String,
    jsonl: Option<JsonlRecords<'_>>,
) -> Result<String, AnalyzerError> {
    match format {
        OutputFormat::Json => {
            serde_json::to_string_pretty(report).map_err(AnalyzerError::Serialize)
        }
        OutputFormat::Md => Ok(md()),
        OutputFormat::Jsonl => {
            let (analyzer, records) = jsonl.ok_or(UnsupportedFormat)?;
            let value = serde_json::to_value(report)?;
            let mut sink = JsonlSink::new(analyzer);
            records(&value, &mut sink)?;
            Ok(sink.finish())
        }
    }
}

/// Build the call graph over `roots`, derive a report from it, and
/// render that report. The skeleton every call-graph analyzer whose
/// report owns its data shares; each keeps only its own `build` and
/// markdown formatter.
pub(super) fn render_graph_report<R: Serialize>(
    builder: &CallGraphBuilder,
    roots: impl Into<AnalyzeRoots>,
    format: OutputFormat,
    build: impl FnOnce(&AnalyzeRoots, Arc<CallGraph>) -> R,
    md: impl FnOnce(&R) -> String,
) -> Result<String, AnalyzerError> {
    if format == OutputFormat::Jsonl {
        // None of these analyzers has a JSONL shape yet; refuse before
        // the graph build, the expensive part.
        return Err(UnsupportedFormat.into());
    }
    let roots = roots.into();
    let graph = builder.build(&roots)?;
    let report = build(&roots, graph);
    render_report(&report, format, || md(&report))
}

/// The JSONL walk every [`PerFileReport`] shares: one `kind` record per
/// item under `.files[].<S::ITEMS_FIELD>[]`, carrying its file.
pub(super) fn per_file_records<S: PerFileShape>(
    kind: &'static str,
) -> impl Fn(&Value, &mut JsonlSink) -> Result<(), AnalyzerError> {
    move |report, sink| {
        for file in report["files"].as_array().into_iter().flatten() {
            let path = file["file"].as_str();
            sink.push_all(kind, path, &file[S::ITEMS_FIELD], &[])?;
        }
        Ok(())
    }
}

/// Names the two report fields that differ between otherwise-identical
/// per-file analyzers: cohesion counts `unit_count` / `units`,
/// complexity `function_count` / `functions`, wrapper `wrapper_count` /
/// `wrappers`. Implemented by a zero-sized marker per analyzer so
/// [`PerFileReport`] can emit each analyzer's established JSON shape
/// without a bespoke struct per analyzer.
pub(super) trait PerFileShape {
    /// Field name for the item count, at both report and file level.
    const COUNT_FIELD: &'static str;
    /// Field name for the per-file item list.
    const ITEMS_FIELD: &'static str;
}

/// One file's slice of a per-file report: the display path plus that
/// file's item views. The count is derived from `items` on serialisation
/// rather than stored, so the two can never drift apart.
#[derive(Debug)]
pub(super) struct FileView<'a, S, V> {
    file: &'a str,
    items: Vec<V>,
    shape: PhantomData<S>,
}

impl<'a, S, V> FileView<'a, S, V> {
    pub fn new(file: &'a str, items: Vec<V>) -> Self {
        Self {
            file,
            items,
            shape: PhantomData,
        }
    }

    pub fn file(&self) -> &'a str {
        self.file
    }

    pub fn items(&self) -> &[V] {
        &self.items
    }

    pub fn count(&self) -> usize {
        self.items.len()
    }
}

impl<S: PerFileShape, V: Serialize> Serialize for FileView<'_, S, V> {
    fn serialize<Z: Serializer>(&self, serializer: Z) -> Result<Z::Ok, Z::Error> {
        let mut state = serializer.serialize_struct("FileView", 3)?;
        state.serialize_field("file", self.file)?;
        state.serialize_field(S::COUNT_FIELD, &self.items.len())?;
        state.serialize_field(S::ITEMS_FIELD, &self.items)?;
        state.end()
    }
}

/// The report shape every per-file analyzer emits: the walked root, the
/// scanned-file count, a with-findings file count, a total item count,
/// an optional corpus-wide summary, and the per-file breakdown.
///
/// `X` carries the analyzer-specific summary block (only complexity has
/// one today) and defaults to `()`, which is never serialised because
/// summary-less reports leave it `None`.
#[derive(Debug)]
pub(super) struct PerFileReport<'a, S, V, X = ()> {
    root: String,
    scanned_file_count: usize,
    files: Vec<FileView<'a, S, V>>,
    summary: Option<X>,
}

impl<'a, S, V, X> PerFileReport<'a, S, V, X> {
    /// Build a report with no corpus summary. `scanned_file_count` is
    /// the number of source files the walk inspected, which is at least
    /// `files.len()` — files without findings are scanned but produce
    /// no [`FileView`].
    pub fn new(
        roots: &AnalyzeRoots,
        scanned_file_count: usize,
        files: Vec<FileView<'a, S, V>>,
    ) -> Self {
        Self {
            root: roots.display(),
            scanned_file_count,
            files,
            summary: None,
        }
    }

    /// Attach a corpus-wide summary block, serialised between the item
    /// count and the per-file breakdown.
    pub fn with_summary(mut self, summary: X) -> Self {
        self.summary = Some(summary);
        self
    }

    pub fn root(&self) -> &str {
        &self.root
    }

    /// Number of source files the walk inspected, including files that
    /// produced no findings and therefore have no entry in `files`.
    /// The with-findings count is `files().len()`, serialised as
    /// `file_count`.
    pub fn scanned_file_count(&self) -> usize {
        self.scanned_file_count
    }

    /// Total items across every file — the value serialised under the
    /// shape's count field.
    pub fn item_count(&self) -> usize {
        self.files.iter().map(FileView::count).sum()
    }

    pub fn files(&self) -> &[FileView<'a, S, V>] {
        &self.files
    }

    pub fn summary(&self) -> Option<&X> {
        self.summary.as_ref()
    }

    /// Number of fields [`Serialize`] will emit: the five fixed ones
    /// plus `summary` when present.
    ///
    /// Split out and excluded from cargo-mutants (`.cargo/mutants.toml`)
    /// because `serialize_struct`'s length argument is a capacity hint
    /// for length-prefixed formats. Reports are only ever rendered as
    /// JSON, and `serde_json` ignores the hint entirely, so an off-by-one
    /// here produces byte-identical output — an equivalent mutant, not a
    /// test gap.
    fn field_count(&self) -> usize {
        5 + usize::from(self.summary.is_some())
    }
}

impl<S: PerFileShape, V: Serialize, X: Serialize> Serialize for PerFileReport<'_, S, V, X> {
    fn serialize<Z: Serializer>(&self, serializer: Z) -> Result<Z::Ok, Z::Error> {
        let mut state = serializer.serialize_struct("Report", self.field_count())?;
        state.serialize_field("root", &self.root)?;
        state.serialize_field("scanned_file_count", &self.scanned_file_count)?;
        state.serialize_field("file_count", &self.files.len())?;
        state.serialize_field(S::COUNT_FIELD, &self.item_count())?;
        if let Some(summary) = &self.summary {
            state.serialize_field("summary", summary)?;
        }
        state.serialize_field("files", &self.files)?;
        state.end()
    }
}

/// Generate the standard filter-builder methods on an analyzer struct,
/// forwarding to a [`FilterConfig`]-typed field. Keeps each analyzer's
/// public builder API exactly as it was while removing the
/// per-analyzer boilerplate.
macro_rules! delegate_filter_builders {
    ($field:ident) => {
        pub fn with_diff_only(mut self, diff_only: bool) -> Self {
            self.$field = self.$field.with_diff_only(diff_only);
            self
        }

        pub fn with_diff_scope(mut self, diff: $crate::analyze::DiffScope) -> Self {
            self.$field = self.$field.with_diff_scope(diff);
            self
        }

        pub fn with_only_tests(mut self, only_tests: bool) -> Self {
            self.$field = self.$field.with_only_tests(only_tests);
            self
        }

        pub fn with_exclude_tests(mut self, exclude_tests: bool) -> Self {
            self.$field = self.$field.with_exclude_tests(exclude_tests);
            self
        }

        pub fn with_exclude_patterns(mut self, exclude: Vec<String>) -> Self {
            self.$field = self.$field.with_exclude_patterns(exclude);
            self
        }
    };
}

pub(super) use delegate_filter_builders;

#[cfg(test)]
mod tests {
    use super::*;
    use crate::test_support::{run_git, write_file};
    use rstest::rstest;
    use std::path::PathBuf;

    #[test]
    fn collect_per_file_drops_none_results_but_counts_them_as_scanned() {
        let dir = tempfile::tempdir().unwrap();
        write_file(dir.path(), "keep.rs", "fn a() {}\n");
        write_file(dir.path(), "drop.rs", "fn b() {}\n");

        let cfg = FilterConfig::default();
        let scan: PerFileScan<String> = cfg
            .collect_per_file(&AnalyzeRoots::from(dir.path()), |sf| {
                if sf.display_path.ends_with("drop.rs") {
                    Ok(None)
                } else {
                    Ok(Some(sf.display_path.clone()))
                }
            })
            .unwrap();
        assert_eq!(scan.reports, vec!["keep.rs".to_owned()]);
        assert_eq!(scan.scanned_file_count, 2);
    }

    /// The walk fans out across rayon workers; reports must still come
    /// back in walk order, and the first failing file in that order is
    /// the error reported, as in a sequential walk.
    #[test]
    fn collect_per_file_keeps_walk_order_and_reports_the_first_error() {
        let dir = tempfile::tempdir().unwrap();
        let names: Vec<String> = (0..64).map(|i| format!("f{i:02}.rs")).collect();
        for name in &names {
            write_file(dir.path(), name, "fn a() {}\n");
        }
        let roots = AnalyzeRoots::from(dir.path());
        let cfg = FilterConfig::default();

        let scan = cfg
            .collect_per_file(&roots, |sf| Ok(Some(sf.display_path.clone())))
            .unwrap();
        assert_eq!(scan.reports, names);

        let err = cfg
            .collect_per_file::<()>(&roots, |sf| {
                if sf.display_path.as_str() >= "f40.rs" {
                    Err(AnalyzerError::UnsupportedExtension {
                        path: sf.path.clone(),
                    })
                } else {
                    Ok(None)
                }
            })
            .unwrap_err();
        assert!(
            matches!(&err, AnalyzerError::UnsupportedExtension { path } if path.ends_with("f40.rs")),
            "{err:?}"
        );
    }

    #[test]
    fn collect_per_file_propagates_errors() {
        let dir = tempfile::tempdir().unwrap();
        write_file(dir.path(), "a.rs", "fn a() {}\n");

        let cfg = FilterConfig::default();
        let err = cfg
            .collect_per_file::<()>(&AnalyzeRoots::from(dir.path()), |_| {
                Err(AnalyzerError::UnsupportedExtension {
                    path: PathBuf::from("synthetic"),
                })
            })
            .unwrap_err();
        assert!(matches!(err, AnalyzerError::UnsupportedExtension { .. }));
    }

    #[test]
    fn retain_changed_no_op_when_diff_only_off() {
        // With diff_only off, the helper should not even consult git;
        // any input list is preserved unchanged.
        let cfg = FilterConfig::default();
        let mut items = vec![(1usize, 5usize), (10, 12)];
        cfg.retain_changed(&mut items, Path::new("/does/not/matter.rs"), |&(s, e)| {
            (s, e)
        });
        assert_eq!(items, vec![(1, 5), (10, 12)]);
    }

    #[rstest]
    #[case::kept_items_are_returned(vec![(1, 5), (10, 12)], Some(vec![(1, 5), (10, 12)]))]
    #[case::empty_list_is_none(vec![], None)]
    fn retain_changed_nonempty_drops_an_empty_result(
        #[case] items: Vec<(usize, usize)>,
        #[case] expected: Option<Vec<(usize, usize)>>,
    ) {
        let cfg = FilterConfig::default();
        let kept = cfg.retain_changed_nonempty(items, Path::new("/does/not/matter.rs"), |&r| r);
        assert_eq!(kept, expected);
    }

    #[test]
    fn retain_changed_filters_to_overlapping_ranges() {
        let dir = tempfile::tempdir().unwrap();
        let file = write_file(
            dir.path(),
            "lib.rs",
            "fn alpha() {}\nfn beta() {}\nfn gamma() {}\n",
        );
        run_git(dir.path(), &["init", "-q", "-b", "main"]);
        run_git(dir.path(), &["config", "user.email", "test@example.com"]);
        run_git(dir.path(), &["config", "user.name", "Test"]);
        run_git(dir.path(), &["add", "lib.rs"]);
        run_git(dir.path(), &["commit", "-q", "-m", "initial"]);

        // Mutate only line 2 (beta).
        write_file(
            dir.path(),
            "lib.rs",
            "fn alpha() {}\nfn beta() -> i32 { 1 }\nfn gamma() {}\n",
        );
        let cfg = FilterConfig::default().with_diff_only(true);
        let mut items = vec![("alpha", 1, 1), ("beta", 2, 2), ("gamma", 3, 3)];
        cfg.retain_changed(&mut items, &file, |&(_, s, e)| (s, e));
        let names: Vec<&str> = items.iter().map(|(n, _, _)| *n).collect();
        assert_eq!(names, vec!["beta"]);
    }

    #[test]
    fn diff_accessors_reflect_builder_state() {
        // `diff_scope()` is read by similarity to short-circuit its
        // pair-level diff filter; the other path-filter knobs flow into
        // `path_filter()` and are exercised end-to-end by the analyzer
        // test suites. Pin the diff accessors directly so they can't
        // silently invert.
        assert_eq!(
            FilterConfig::default().with_diff_only(true).diff_scope(),
            &DiffScope::WorkingTree,
        );
        assert_eq!(FilterConfig::default().diff_scope(), &DiffScope::Disabled);
        assert_eq!(
            FilterConfig::default().with_diff_only(false).diff_scope(),
            &DiffScope::Disabled,
        );

        let ranged =
            FilterConfig::default().with_diff_scope(DiffScope::Range("HEAD~1..HEAD".to_owned()));
        assert!(ranged.diff_scope().is_enabled());
        assert_eq!(
            ranged.diff_scope(),
            &DiffScope::Range("HEAD~1..HEAD".to_owned()),
        );
    }

    /// The range flows all the way to the git invocation: an item is
    /// kept because a *committed* hunk touches it, while the unstaged
    /// edit that `--diff-only` would see falls outside it.
    #[test]
    fn retain_changed_reads_the_configured_revision_range() {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("lib.rs");
        let write = |body: &str| std::fs::write(&file, body).unwrap();

        write("fn alpha() {}\nfn beta() {}\n");
        run_git(dir.path(), &["init", "-q", "-b", "main"]);
        run_git(dir.path(), &["config", "user.email", "test@example.com"]);
        run_git(dir.path(), &["config", "user.name", "Test"]);
        run_git(dir.path(), &["add", "lib.rs"]);
        run_git(dir.path(), &["commit", "-q", "-m", "initial"]);

        // Committed: line 1. Unstaged: line 2.
        write("fn alpha() -> i32 { 1 }\nfn beta() {}\n");
        run_git(dir.path(), &["add", "lib.rs"]);
        run_git(dir.path(), &["commit", "-q", "-m", "edit alpha"]);
        write("fn alpha() -> i32 { 1 }\nfn beta() -> i32 { 2 }\n");

        let cfg =
            FilterConfig::default().with_diff_scope(DiffScope::Range("HEAD~1..HEAD".to_owned()));
        let mut items = vec![("alpha", 1, 1), ("beta", 2, 2)];
        cfg.retain_changed(&mut items, &file, |&(_, s, e)| (s, e));
        let names: Vec<&str> = items.iter().map(|(n, _, _)| *n).collect();
        assert_eq!(names, vec!["alpha"]);
    }

    #[test]
    fn render_report_json_serializes_pretty() {
        #[derive(serde::Serialize)]
        struct Sample {
            n: i32,
        }
        let s = render_report(&Sample { n: 7 }, OutputFormat::Json, || {
            "should not be called".to_owned()
        })
        .unwrap();
        assert!(s.contains("\"n\": 7"));
    }

    #[test]
    fn render_report_md_invokes_closure() {
        #[derive(serde::Serialize)]
        struct Sample;
        let s = render_report(&Sample, OutputFormat::Md, || "hello md".to_owned()).unwrap();
        assert_eq!(s, "hello md");
    }

    /// Stand-in for a real analyzer's shape marker. The names differ
    /// from every production shape so a test asserting on them can't
    /// pass by accident against the wrong constant.
    struct TestShape;

    impl PerFileShape for TestShape {
        const COUNT_FIELD: &'static str = "widget_count";
        const ITEMS_FIELD: &'static str = "widgets";
    }

    type TestReport<'a, X = ()> = PerFileReport<'a, TestShape, &'static str, X>;

    fn sample_files<'a>() -> Vec<FileView<'a, TestShape, &'static str>> {
        vec![
            FileView::new("a.rs", vec!["one", "two"]),
            FileView::new("b.rs", vec!["three"]),
        ]
    }

    fn to_json<S: Serialize>(value: &S) -> serde_json::Value {
        serde_json::to_value(value).unwrap()
    }

    #[test]
    fn per_file_report_serializes_under_the_shape_field_names() {
        let report: TestReport<'_> =
            TestReport::new(&AnalyzeRoots::from(Path::new("/src")), 3, sample_files());
        let json = to_json(&report);

        assert_eq!(json["root"], "/src");
        assert_eq!(json["scanned_file_count"], 3);
        assert_eq!(json["file_count"], 2);
        assert_eq!(json["widget_count"], 3);
        assert_eq!(json["files"][0]["file"], "a.rs");
        assert_eq!(json["files"][0]["widget_count"], 2);
        assert_eq!(
            json["files"][0]["widgets"],
            serde_json::json!(["one", "two"])
        );
        assert_eq!(json["files"][1]["widget_count"], 1);
    }

    #[test]
    fn per_file_report_omits_summary_when_absent() {
        let report: TestReport<'_> =
            TestReport::new(&AnalyzeRoots::from(Path::new("/src")), 3, sample_files());
        let json = to_json(&report);
        assert!(report.summary().is_none());
        assert!(
            json.get("summary").is_none(),
            "summary-less report must not emit the key: {json}"
        );
    }

    #[test]
    fn per_file_report_emits_attached_summary() {
        let report = TestReport::new(&AnalyzeRoots::from(Path::new("/src")), 3, sample_files())
            .with_summary("corpus-wide");
        let json = to_json(&report);
        assert_eq!(report.summary().copied(), Some("corpus-wide"));
        assert_eq!(json["summary"], "corpus-wide");
        // The summary sits between the count and the per-file
        // breakdown, so both neighbours must survive its insertion.
        assert_eq!(json["widget_count"], 3);
        assert_eq!(json["files"].as_array().map(Vec::len), Some(2));
    }

    #[test]
    fn per_file_report_counts_are_derived_from_the_files() {
        let report: TestReport<'_> =
            TestReport::new(&AnalyzeRoots::from(Path::new("/src")), 3, sample_files());
        assert_eq!(report.scanned_file_count(), 3);
        assert_eq!(report.item_count(), 3);
        assert_eq!(report.root(), "/src");
        assert_eq!(report.files().len(), 2);
    }

    #[test]
    fn empty_report_counts_zero() {
        let report: TestReport<'_> =
            TestReport::new(&AnalyzeRoots::from(Path::new("/src")), 0, Vec::new());
        let json = to_json(&report);
        assert_eq!(report.item_count(), 0);
        assert_eq!(json["scanned_file_count"], 0);
        assert_eq!(json["file_count"], 0);
        assert_eq!(json["widget_count"], 0);
        assert_eq!(json["files"], serde_json::json!([]));
    }

    #[test]
    fn file_view_accessors_expose_path_and_items() {
        let view: FileView<'_, TestShape, &'static str> = FileView::new("a.rs", vec!["one", "two"]);
        assert_eq!(view.file(), "a.rs");
        assert_eq!(view.items(), ["one", "two"]);
        assert_eq!(view.count(), 2);
    }

    #[test]
    fn render_report_refuses_jsonl_without_a_record_shape() {
        let err =
            render_report(&serde_json::json!({}), OutputFormat::Jsonl, String::new).unwrap_err();
        assert!(
            matches!(err, AnalyzerError::UnsupportedFormat(_)),
            "got: {err}"
        );
    }

    #[test]
    fn render_report_jsonl_runs_the_record_walk_over_the_json_value() {
        let report = serde_json::json!({"rows": [{"name": "a", "file": "x.rs", "line": 1}]});
        let walk =
            |value: &Value, sink: &mut JsonlSink| sink.push_all("row", None, &value["rows"], &[]);
        let out = render_report_jsonl(
            &report,
            OutputFormat::Jsonl,
            String::new,
            Some(("t", &walk)),
        )
        .unwrap();
        assert_eq!(
            out,
            "{\"analyzer\":\"t\",\"kind\":\"row\",\"file\":\"x.rs\",\"line\":1,\"name\":\"a\"}\n",
        );
    }
}
