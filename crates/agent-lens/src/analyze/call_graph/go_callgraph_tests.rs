use std::fmt::Write as _;

use rstest::rstest;
use serde_json::Value;

use super::super::CallGraphBuilder;
use super::*;
use crate::analyze::{AnalyzeRoots, GraphAnalyzer, OutputFormat};
use crate::test_support::write_file;

const SHAPES: &str = "\
package shapes

import \"io\"

type Shape interface{ Area() int }

type Square struct{}

func (s Square) Area() int { return 1 }

type Rect struct{}

func (r Rect) Area() int { return 2 }

func Map[T any](xs []T, f func(T) T) []T { f(xs[0]); return xs }

func Total(s Shape) int { return s.Area() }

func Spawn(s Shape) { go s.Area(); defer s.Area() }

func Local(s Square) int { f := s.Area; return f() }

func Write(w io.Writer) { w.Write(nil) }

func Buffer() { Map([]int{1}, nil) }

type Log struct{}

func (l Log) Write(p []byte) (int, error) { return 0, nil }
";

/// 1-based `line:column` of the `nth` (0-based) occurrence of `needle`,
/// moved right by `skip` bytes.
fn at(needle: &str, nth: usize, skip: usize) -> String {
    let (offset, _) = SHAPES.match_indices(needle).nth(nth).unwrap();
    let before = &SHAPES[..offset];
    let line = before.matches('\n').count() + 1;
    let column = offset - before.rfind('\n').map_or(0, |nl| nl + 1) + 1;
    format!("{line}:{}", column + skip)
}

struct Project {
    dir: tempfile::TempDir,
    rows: String,
}

impl Project {
    fn new() -> Self {
        let dir = tempfile::tempdir().unwrap();
        write_file(dir.path(), "go.mod", "module example.com/shapes\n");
        write_file(dir.path(), "shapes.go", SHAPES);
        Self {
            dir,
            rows: String::new(),
        }
    }

    fn row(mut self, site: &str, dispatch: &str, callee: &str, name: &str) -> Self {
        let file = self.dir.path().join("shapes.go");
        let file = file.display();
        let callee = if callee.starts_with('/') || callee == "-" {
            callee.to_owned()
        } else {
            format!("{file}:{callee}")
        };
        writeln!(self.rows, "{file}:{site}\t{dispatch}\t{callee}\t{name}").unwrap();
        self
    }

    fn graph(&self) -> Value {
        write_file(self.dir.path(), "callgraph.tsv", &self.rows);
        let report = GraphAnalyzer::new()
            .with_go_callgraph(Some(self.dir.path().join("callgraph.tsv")))
            .analyze(self.dir.path(), OutputFormat::Json)
            .unwrap();
        serde_json::from_str(&report).unwrap()
    }

    /// `(resolution, method, target or candidates)` of the one edge
    /// `caller` has to a callee spelled `callee`.
    fn edge(&self, caller: &str, callee: &str) -> (String, Option<String>, Vec<String>) {
        let graph = self.graph();
        let edges: Vec<&Value> = graph["edges"]
            .as_array()
            .unwrap()
            .iter()
            .filter(|edge| {
                edge["callee_name"] == callee
                    && edge["from"]
                        .as_str()
                        .is_some_and(|from| from.starts_with(&format!("shapes.go:{caller}:")))
            })
            .collect();
        assert_eq!(edges.len(), 1, "{edges:?}");
        // `shapes.go:Square::Area:9` → `Square::Area`.
        let name = |id: &Value| {
            let (_, rest) = id.as_str().unwrap().split_once(':').unwrap();
            rest.rsplit_once(':').unwrap().0.to_owned()
        };
        let names = match edges[0]["to"].as_str() {
            Some(_) => vec![name(&edges[0]["to"])],
            None => edges[0]["candidates"]
                .as_array()
                .map(|ids| ids.iter().map(name).collect())
                .unwrap_or_default(),
        };
        (
            edges[0]["resolution"].as_str().unwrap().to_owned(),
            edges[0]["resolution_method"].as_str().map(str::to_owned),
            names,
        )
    }
}

fn square_area() -> String {
    at("Area() int { return 1", 0, 0)
}

fn rect_area() -> String {
    at("Area() int { return 2", 0, 0)
}

fn standard_library() -> String {
    "/usr/local/go/src/bytes/buffer.go:180:18".to_owned()
}

fn nowhere() -> String {
    "-".to_owned()
}

fn inside_total() -> String {
    at("func Total", 0, 5)
}

type Position = fn() -> String;
type Row = (&'static str, Position, &'static str);

#[rstest]
#[case::one_callee(&[("dynamic", square_area as Position, "Area")], "resolved", Some("type_flow"), &["Square::Area"])]
#[case::static_callee(&[("static", square_area as Position, "Area")], "resolved", Some("type_checked"), &["Square::Area"])]
#[case::several_callees(
    &[("dynamic", rect_area as Position, "Area"), ("dynamic", square_area as Position, "Area"), ("dynamic", square_area as Position, "Area")],
    "ambiguous", Some("type_flow"), &["Rect::Area", "Square::Area"]
)]
#[case::one_of_them_outside(
    &[("dynamic", square_area as Position, "Area"), ("dynamic", standard_library as Position, "Area")],
    "ambiguous", Some("type_flow"), &["Square::Area"]
)]
#[case::only_outside(&[("dynamic", standard_library as Position, "Area")], "unresolved", None, &[])]
#[case::no_position(&[("dynamic", nowhere as Position, "Area")], "unresolved", None, &[])]
#[case::closure(&[("dynamic", inside_total as Position, "Total$1")], "unresolved", None, &[])]
fn a_site_takes_the_callees_its_rows_name(
    #[case] rows: &[Row],
    #[case] resolution: &str,
    #[case] method: Option<&str>,
    #[case] targets: &[&str],
) {
    let site = at("return s.Area()", 0, "return s.Area".len());
    let project = rows
        .iter()
        .fold(Project::new(), |project, (dispatch, callee, name)| {
            project.row(&site, dispatch, &callee(), name)
        });
    let (got_resolution, got_method, got_targets) = project.edge("Total", "Area");
    assert_eq!(got_resolution, resolution);
    assert_eq!(got_method.as_deref(), method);
    assert_eq!(got_targets, targets);
}

/// `go/ssa` puts these calls at their statement's keyword, not at `(`.
#[test]
fn go_and_defer_calls_join_at_their_keyword() {
    let project = Project::new()
        .row(&at("go s.Area", 0, 0), "dynamic", &square_area(), "Area")
        .row(&at("defer s.Area", 0, 0), "dynamic", &square_area(), "Area");
    let (resolution, method, targets) = project.edge("Spawn", "Area");
    assert_eq!(resolution, "resolved");
    assert_eq!(method.as_deref(), Some("type_flow"));
    assert_eq!(targets, ["Square::Area"]);
}

#[test]
fn a_generic_instance_is_its_declaration() {
    let project = Project::new().row(
        &at("Map([]int", 0, 3),
        "static",
        &at("Map[T", 0, 0),
        "Map[int]",
    );
    let (resolution, method, targets) = project.edge("Buffer", "Map");
    assert_eq!(resolution, "resolved");
    assert_eq!(method.as_deref(), Some("type_checked"));
    assert_eq!(targets, ["Map"]);
}

#[test]
fn a_call_through_a_value_reaches_the_method_it_holds() {
    let site = at("return f()", 0, "return f".len());
    let project = Project::new().row(&site, "static", &square_area(), "Area");
    let (resolution, method, targets) = project.edge("Local", "f");
    assert_eq!(resolution, "resolved");
    assert_eq!(method.as_deref(), Some("type_checked"));
    assert_eq!(targets, ["Square::Area"]);
}

/// A row whose callee is not declared at its line was printed from an
/// older version of the file; a site without a row was not analyzed.
/// Both keep what the syntax says.
#[test]
fn a_stale_or_missing_row_leaves_the_syntactic_resolution() {
    let bare = Project::new().edge("Total", "Area");
    let site = at("return s.Area()", 0, "return s.Area".len());
    let stale = Project::new().row(&site, "static", &at("type Rect", 0, 0), "Area");
    assert_eq!(stale.edge("Total", "Area"), bare);
    assert_ne!(bare.1.as_deref(), Some("type_checked"));
}

/// A function literal called where it is written has no name to report as
/// unresolved.
#[test]
fn a_nameless_call_that_reaches_no_node_stays_anonymous() {
    let dir = tempfile::tempdir().unwrap();
    write_file(
        dir.path(),
        "a.go",
        "package p\n\nfunc Run() { func() {}() }\n",
    );
    let file = dir.path().join("a.go");
    let file = file.display();
    let rows = format!("{file}:3:23\tstatic\t{file}:3:14\tRun$1\n");
    write_file(dir.path(), "callgraph.tsv", &rows);
    let report = GraphAnalyzer::new()
        .with_go_callgraph(Some(dir.path().join("callgraph.tsv")))
        .analyze(dir.path(), OutputFormat::Json)
        .unwrap();
    let report: Value = serde_json::from_str(&report).unwrap();
    assert_eq!(report["edges"][0]["resolution"], "anonymous");
}

/// The callee exists but is no node of this graph, so no other function
/// of its name may stand in for it.
#[test]
fn a_callee_the_test_filter_dropped_is_outside_the_graph() {
    let dir = tempfile::tempdir().unwrap();
    write_file(dir.path(), "a.go", "package p\n\nfunc Run() { check() }\n");
    write_file(dir.path(), "a_test.go", "package p\n\nfunc check() {}\n");
    let root = dir.path().display();
    let rows = format!("{root}/a.go:3:19\tstatic\t{root}/a_test.go:3:6\tcheck\n");
    write_file(dir.path(), "callgraph.tsv", &rows);
    let report = GraphAnalyzer::new()
        .with_exclude_tests(true)
        .with_go_callgraph(Some(dir.path().join("callgraph.tsv")))
        .analyze(dir.path(), OutputFormat::Json)
        .unwrap();
    let report: Value = serde_json::from_str(&report).unwrap();
    assert_eq!(report["edges"][0]["resolution"], "unresolved");
}

#[rstest]
#[case::default_format("a.main\t--static-3:4-->\ta.run")]
#[case::missing_field("a.go:1:2\tstatic\tb.go:3:4")]
#[case::extra_field("a.go:1:2\tstatic\tb.go:3:4\trun\tx")]
#[case::unknown_dispatch("a.go:1:2\tmaybe\tb.go:3:4\trun")]
#[case::site_without_column("a.go:1\tstatic\tb.go:3:4\trun")]
#[case::callee_without_position("a.go:1:2\tstatic\tb.go\trun")]
fn a_malformed_row_is_reported_by_line(#[case] row: &str) {
    let text = format!("a.go:1:2\tstatic\tb.go:3:4\trun\n\n{row}\n");
    assert_eq!(GoCallgraph::parse(&text).unwrap_err(), 3);
}

#[test]
fn an_unreadable_or_malformed_file_fails_the_run() {
    let project = Project::new();
    let run = |name: &str| {
        GraphAnalyzer::new()
            .with_go_callgraph(Some(project.dir.path().join(name)))
            .analyze(project.dir.path(), OutputFormat::Json)
            .unwrap_err()
    };
    assert!(matches!(run("absent.tsv"), AnalyzerError::Io { .. }));
    write_file(project.dir.path(), "bad.tsv", "nonsense\n");
    let message = run("bad.tsv").to_string();
    assert!(message.contains("line 1"), "{message}");
    assert!(message.contains(GO_CALLGRAPH_FORMAT), "{message}");
}

/// Through a value the method already holds its receiver, so the site's
/// arguments are not reported against the callee's parameters.
#[test]
fn only_a_call_by_name_carries_its_arguments() {
    let project = Project::new()
        .row(
            &at("return f()", 0, "return f".len()),
            "static",
            &square_area(),
            "Area",
        )
        .row(
            &at("Map([]int", 0, 3),
            "static",
            &at("Map[T", 0, 0),
            "Map[int]",
        );
    write_file(project.dir.path(), "callgraph.tsv", &project.rows);
    let graph = CallGraphBuilder::new()
        .with_argument_facts(true)
        .with_go_callgraph(Some(project.dir.path().join("callgraph.tsv")))
        .build(&AnalyzeRoots::new(vec![project.dir.path().to_path_buf()]))
        .unwrap();
    let sites = |callee: &str| {
        let edge = graph
            .edges
            .iter()
            .find(|e| {
                e.callee_name.as_deref() == Some(callee)
                    && e.resolution_method == Some(ResolutionMethod::TypeChecked)
            })
            .unwrap();
        edge.call_sites.len()
    };
    assert_eq!(sites("f"), 0);
    assert_eq!(sites("Map"), 1);
}

#[rstest]
#[case::joined(1, 3, 0, None)]
#[case::no_go_files(0, 0, 0, None)]
#[case::other_checkout(1, 0, 0, Some("no call site"))]
#[case::edited(1, 3, 2, Some("2 call site(s)"))]
#[case::edited_everywhere(1, 0, 2, Some("2 call site(s)"))]
fn rows_that_do_not_join_are_reported(
    #[case] go_files: usize,
    #[case] matched: usize,
    #[case] stale: usize,
    #[case] expected: Option<&str>,
) {
    let joined = Joined {
        go_files,
        matched,
        stale,
        ..Joined::default()
    };
    let warning = joined.warning();
    assert_eq!(warning.is_some(), expected.is_some());
    assert!(warning.unwrap_or_default().contains(expected.unwrap_or("")));
}

#[test]
fn joined_and_stale_sites_are_counted() {
    let site = at("return s.Area()", 0, "return s.Area".len());
    let map = at("Map([]int", 0, 3);
    let count = |rows: &str, project: &Project| {
        let go_callgraph = GoCallgraph::parse(rows).unwrap();
        let file = project.dir.path().join("shapes.go");
        let shapes = lens_golang::extract_function_shapes_with_module(SHAPES, "shapes").unwrap();
        let calls = lens_golang::extract_call_shapes_with_module(SHAPES, "shapes").unwrap();
        let input = |canonical_path, language| FileGraphInput {
            file: "shapes.go".to_owned(),
            language,
            module: "shapes".to_owned(),
            path_is_test: false,
            included: vec![true; shapes.len()],
            functions: Arc::new(shapes.clone()),
            calls: Arc::new(calls.clone()),
            complexity: Arc::default(),
            wrappers: None,
            interfaces: Arc::default(),
            macro_facts: None,
            value_references: Arc::default(),
            go_type_facts: None,
            re_exports: Arc::default(),
            canonical_path,
            typed_callees: BTreeMap::new(),
        };
        let path = std::fs::canonicalize(file).unwrap();
        let joined = go_callgraph.join(&[
            input(Some(path), GraphLanguage::Go),
            input(None, GraphLanguage::Python),
        ]);
        (joined.go_files, joined.matched, joined.stale)
    };
    let project = Project::new()
        .row(&site, "static", &square_area(), "Area")
        .row(&map, "static", &at("Map[T", 0, 0), "Map[int]");
    assert_eq!(count(&project.rows, &project), (1, 2, 0));
    let project = Project::new()
        .row(&site, "static", &at("type Rect", 0, 0), "Area")
        .row(&map, "static", &square_area(), "Map[int]");
    assert_eq!(count(&project.rows, &project), (1, 0, 2));
}

#[test]
fn a_row_without_a_call_position_is_skipped() {
    let graph = GoCallgraph::parse(":0:0\tstatic\t-\tinit\n").unwrap();
    assert!(graph.sites.is_empty());
}

#[test]
fn positions_split_from_the_right() {
    assert_eq!(parse_position("C:\\x.go:3:4"), Some(("C:\\x.go", 3, 4)));
    assert_eq!(parse_position(":0:0"), Some(("", 0, 0)));
    assert_eq!(parse_position("x.go"), None);
}
