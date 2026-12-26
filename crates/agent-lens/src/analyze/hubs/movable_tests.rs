use rstest::rstest;
use serde_json::{Value, json};

use super::HubsAnalyzer;
use crate::analyze::{AnalyzerError, OutputFormat};
use crate::test_support::write_file;

/// `low` holds the types, `mid` depends on `low` and on `dep`, `top`
/// on both.
const BASE: &[(&str, &str)] = &[
    (
        "low/low.go",
        "package low\n\ntype T struct{ A, B int }\n\nfunc (t *T) Sum() int { return t.A }\n",
    ),
    (
        "mid/mid.go",
        "package mid\n\nimport (\n\t\"example.com/dep/sub\"\n\t\"m/low\"\n)\n\n\
         type M struct{ t low.T }\n\nfunc Run(m *M) { sub.Go(m.t.A) }\n",
    ),
];

const TOP_IMPORTS: &str = "package top\n\nimport (\n\t\"fmt\"\n\t\"example.com/dep/sub\"\n\t\
                           \"example.com/other\"\n\t\"m/low\"\n\t\"m/mid\"\n)\n\n";

fn run(
    files: &[(&str, &str)],
    allow: &[&str],
    format: OutputFormat,
) -> Result<String, AnalyzerError> {
    let dir = tempfile::tempdir().unwrap();
    for (name, source) in files {
        write_file(dir.path(), name, source);
    }
    HubsAnalyzer::new()
        .with_movable(true)
        .with_allow(allow.iter().map(|&package| package.to_owned()).collect())
        .analyze(dir.path(), format)
        .map(|out| out.replace(&dir.path().display().to_string(), "ROOT"))
}

/// The report over [`BASE`] and one `top` package with this body.
fn top(body: &str, allow: &[&str]) -> Value {
    let source = format!("{TOP_IMPORTS}{body}\n");
    let mut files = BASE.to_vec();
    files.push(("top/top.go", &source));
    serde_json::from_str(&run(&files, allow, OutputFormat::Json).unwrap()).unwrap()
}

/// `f`'s target, or the reason it stays.
fn verdict(report: &Value) -> String {
    let rows = report["movable"].as_array().unwrap();
    if let Some(row) = rows.iter().find(|row| row["name"] == "f") {
        return row["target"].as_str().unwrap().to_owned();
    }
    // `Run` of the base stays for its own type.
    let mut stays = report["stays"].as_object().unwrap().clone();
    let own = stays["uses_own_types"].as_u64().unwrap() - 1;
    stays["uses_own_types"] = json!(own);
    let reason = stays.iter().find(|(_, count)| **count != 0);
    reason.expect("no reason").0.clone()
}

#[rstest]
#[case::over_types_alone("func f(t *low.T) int { return t.A + t.B }", "low")]
#[case::over_a_method("func f(t *low.T) int { return t.Sum() }", "low")]
#[case::the_standard_library_is_free("func f(t *low.T) { fmt.Println(t.A) }", "low")]
#[case::the_module_that_reaches_the_others("func f(m *mid.M, t *low.T) { mid.Run(m) }", "mid")]
#[case::a_package_the_target_uses("func f(m *mid.M) { sub.Go(1) }", "mid")]
#[case::a_package_the_target_lacks("func f(t *low.T) { sub.Go(t.A) }", "external_package")]
#[case::a_builtin_is_no_package("func f(t *low.T) []int { return append(nil, len(\"\")) }", "low")]
#[case::its_own_type("type U struct{}\nfunc f(t *low.T) U { return U{} }", "uses_own_types")]
#[case::through_a_helper(
    "type U struct{}\nfunc g() { _ = U{} }\nfunc f(t *low.T) { g() }",
    "uses_own_types"
)]
#[case::nothing_but_the_standard_library("func f() { fmt.Println() }", "uses_no_other_module")]
fn a_function_moves_where_all_it_needs_already_is(#[case] body: &str, #[case] expected: &str) {
    let report = top(body, &[]);
    assert_eq!(verdict(&report), expected, "{report}");
}

#[rstest]
#[case::the_package("example.com/dep/sub", "low")]
#[case::a_parent("example.com/dep", "low")]
#[case::a_mere_prefix("example.com/de", "external_package")]
#[case::another("example.com/other", "external_package")]
fn an_allowed_package_may_come_along(#[case] allow: &str, #[case] expected: &str) {
    let report = top("func f(t *low.T) { sub.Go(t.A) }", &[allow]);
    assert_eq!(verdict(&report), expected);
}

#[test]
fn a_row_names_what_moves_and_who_uses_it() {
    let report = top(
        "const limit = 1\n\nfunc g(n int) int { return n + limit }\n\n\
         func f(t *low.T) int {\n\treturn g(t.Sum())\n}\n\nfunc h() { f(nil) }",
        &[],
    );
    let row = report["movable"].as_array().unwrap().iter();
    let row = row.clone().find(|row| row["name"] == "f").unwrap();
    assert_eq!(
        row,
        &json!({
            "name": "f",
            "file": "top/top.go",
            "line": 15,
            "loc": 3,
            "module": "top",
            "target": "low",
            "uses": ["T", "T::Sum"],
            "moves_along": ["limit", "g"],
            "used_by": ["top"],
            "unresolved_count": 0,
        })
    );
}

/// Neither of two modules reaches the other.
#[test]
fn two_unrelated_modules_leave_no_single_target() {
    let report = run(
        &[
            ("a/a.go", "package a\n\ntype A struct{}\n"),
            ("b/b.go", "package b\n\ntype B struct{}\n"),
            (
                "c/c.go",
                "package c\n\nimport (\n\t\"m/a\"\n\t\"m/b\"\n)\n\nfunc f(_ a.A, _ b.B) {}\n",
            ),
        ],
        &[],
        OutputFormat::Json,
    );
    let report: Value = serde_json::from_str(&report.unwrap()).unwrap();
    assert_eq!(report["stays"]["no_single_target"], 1);
}

/// Methods stay with their type, entry points with their package, and
/// tests are no candidates.
#[test]
fn only_free_production_functions_are_judged() {
    let report = top(
        "type U struct{}\nfunc (U) f(t *low.T) {}\nfunc init() { _ = low.T{} }\n\
         func main() { _ = low.T{} }",
        &[],
    );
    // `Run` of the base.
    assert_eq!(report["candidate_count"], 1);
    let files = [
        BASE[0],
        (
            "top/a_test.go",
            "package top\n\nimport \"m/low\"\n\nfunc TestF(t *low.T) {}\n",
        ),
    ];
    let report: Value =
        serde_json::from_str(&run(&files, &[], OutputFormat::Json).unwrap()).unwrap();
    assert_eq!(report["candidate_count"], 0);
}

/// Whichever is written first, and though the unresolved one uses more.
#[rstest]
#[case::written_first(true)]
#[case::written_last(false)]
fn what_is_unresolved_ranks_last(#[case] first: bool) {
    let unresolved = "func f(t *low.T, xs map[int]any) {\n\tfor _, x := range xs {\n\t\tx.y()\n\t}\n\
                      \t_ = t.Sum()\n}\n";
    let resolved = "func g(t *low.T) {}\n";
    let report = if first {
        top(&format!("{unresolved}{resolved}"), &[])
    } else {
        top(&format!("{resolved}{unresolved}"), &[])
    };
    let rows: Vec<(&Value, &Value)> = report["movable"]
        .as_array()
        .unwrap()
        .iter()
        .map(|row| (&row["name"], &row["unresolved_count"]))
        .collect();
    assert_eq!(rows, [(&json!("g"), &json!(0)), (&json!("f"), &json!(1))]);
}

/// Rust modules may need each other; a function does not move into one
/// that needs its own.
#[rstest]
#[case::one_way("pub struct T { pub a: u32 }", "demo::low")]
#[case::both_ways(
    "pub struct T { pub a: u32 }\npub fn back() { crate::top::other(); }",
    "target_depends_on_it"
)]
fn rust_functions_move_between_modules(#[case] low: &str, #[case] expected: &str) {
    let report = run(
        &[
            ("Cargo.toml", "[package]\nname = \"demo\"\n"),
            ("src/lib.rs", "mod low;\nmod top;\n"),
            ("src/low.rs", low),
            (
                "src/top.rs",
                "use crate::low::T;\n\
                 pub fn f(t: &T) -> Vec<u32> { std::iter::once(t.a.max(u32::MIN)).collect() }\n\
                 pub fn g(t: &T) { serde_json::to_string(&t.a); }\npub fn other() {}\n",
            ),
        ],
        &[],
        OutputFormat::Json,
    );
    let report: Value = serde_json::from_str(&report.unwrap()).unwrap();
    let row = report["movable"]
        .as_array()
        .unwrap()
        .iter()
        .find(|r| r["name"] == "f");
    match row {
        Some(row) => {
            assert_eq!(row["target"], expected);
            assert_eq!(report["stays"]["external_package"], 1);
        }
        None => assert_eq!(report["stays"][expected], 3, "{report}"),
    }
}

#[test]
fn the_markdown_ranks_rows_and_says_why_the_rest_stays() {
    let source =
        format!("{TOP_IMPORTS}func f(t *low.T) int {{ return t.A }}\nfunc g(t *low.T) {{}}\n");
    let files = [
        BASE[0],
        ("top/top.go", source.as_str()),
        ("x.py", "x = 1\n"),
    ];
    let dir = tempfile::tempdir().unwrap();
    for (name, source) in files {
        write_file(dir.path(), name, source);
    }
    let out = HubsAnalyzer::new()
        .with_movable(true)
        .with_top(Some(1))
        .analyze(dir.path(), OutputFormat::Md)
        .unwrap();
    assert_eq!(out.replace(&dir.path().display().to_string(), "ROOT"), "# Movable functions: ROOT (2 of 2 judged)

1 file(s) not read: `--movable` covers Go and Rust.

Everything these functions refer to is in the target module or in what it already depends on, so moving them there adds no dependency. Candidates, not verdicts.

Left where they are: 0 need a type of their own module, 0 refer to no other module, 0 have no single target, 0 would close a cycle, 0 need an external package the target does not (`--allow <PACKAGE>`).

| function | loc | target | uses there | moves along | used by | unresolved |
| --- | ---: | --- | --- | --- | ---: | ---: |
| `f` (top/top.go:11) | 1 | `low` | `T` |  | 0 module(s) | 0 |

+1 more function(s) not shown. Re-run with `--top 2` for every row (JSON carries every row).
");
}

#[test]
fn a_report_without_rows_has_no_table() {
    let out = run(
        &[("a.go", "package a\n\nfunc f() {}\n")],
        &[],
        OutputFormat::Md,
    )
    .unwrap();
    assert!(
        out.contains("0 of 1 judged") && !out.contains("| function"),
        "{out}"
    );
    assert!(!out.contains("not read"), "{out}");
}

#[test]
fn unsupported_combinations_are_refused() {
    let err = run(BASE, &[], OutputFormat::Jsonl).unwrap_err();
    assert!(matches!(err, AnalyzerError::UnsupportedFormat(_)), "{err}");
    let err = HubsAnalyzer::new()
        .with_allow(vec!["x".to_owned()])
        .analyze(std::path::Path::new("."), OutputFormat::Json)
        .unwrap_err();
    assert!(matches!(err, AnalyzerError::HubsAllowOnly), "{err}");
}
