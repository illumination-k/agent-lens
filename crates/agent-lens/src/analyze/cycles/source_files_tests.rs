use rstest::rstest;
use serde_json::{Value, json};

use super::{CyclesAnalyzer, CyclesGranularity};
use crate::analyze::{AnalyzerError, OutputFormat};
use crate::test_support::write_file;

/// Declarations one cut names in the markdown.
const NAMES: usize = 4;

/// Three files around one struct: `store.go` and `bill.go` also call
/// each other, `report.go` only reads fields and is only named by a
/// type.
const PACKAGE: &[(&str, &str)] = &[
    (
        "pkg/store.go",
        "package pkg\n\ntype Store struct {\n\trows []int\n\tbill *Bill\n\treport *Report\n}\n\n\
         func (s *Store) Save() { charge(s) }\n",
    ),
    (
        "pkg/bill.go",
        "package pkg\n\ntype Bill struct{ total int }\n\n\
         func charge(s *Store) { _ = s.rows; s.Save() }\n",
    ),
    (
        "pkg/report.go",
        "package pkg\n\ntype Report struct{ lines int }\n\n\
         func render(s *Store) int { return len(s.rows) + s.report.lines }\n",
    ),
    ("pkg/alone.go", "package pkg\n\nfunc alone() {}\n"),
];

fn analyze(
    files: &[(&str, &str)],
    without: &[&str],
    format: OutputFormat,
) -> Result<String, AnalyzerError> {
    let dir = tempfile::tempdir().unwrap();
    for (name, source) in files {
        write_file(dir.path(), name, source);
    }
    CyclesAnalyzer::new()
        .with_granularity(CyclesGranularity::SourceFile)
        .with_without(without.iter().map(|&cut| cut.to_owned()).collect())
        .analyze(dir.path(), format)
        .map(|out| out.replace(&dir.path().display().to_string(), "ROOT"))
}

fn report(files: &[(&str, &str)], without: &[&str]) -> Value {
    serde_json::from_str(&analyze(files, without, OutputFormat::Json).unwrap()).unwrap()
}

#[test]
fn a_package_is_measured_by_references_and_by_calls() {
    let report = report(PACKAGE, &[]);
    assert_eq!(report["granularity"], "source-file");
    assert_eq!(report["file_count"], 4);
    assert_eq!(
        report["summary"],
        json!({"scc_count": 1, "largest": 3, "call_scc_count": 1, "largest_by_calls": 2})
    );
    assert_eq!(report.get("what_if"), None);
    let tangle = &report["sccs"][0];
    assert_eq!(
        tangle["files"],
        json!(["pkg/bill.go", "pkg/report.go", "pkg/store.go"])
    );
    assert_eq!(
        tangle["call_cycles"],
        json!([["pkg/bill.go", "pkg/store.go"]])
    );
    assert_eq!(tangle["reading"], "control-flow");
    assert_eq!(
        tangle["references"],
        json!({"calls": 2, "fields": 3, "mentions": 2})
    );
    assert_eq!(
        tangle["shared"],
        json!([{
            "name": "Store", "kind": "type", "file": "pkg/store.go", "line": 3, "used_by_files": 2,
        }])
    );
}

/// `n` files that need each other through one struct, the first `calls`
/// of them also calling in a ring.
fn ring(n: usize, calls: usize) -> Vec<(String, String)> {
    let fields: String = (0..n).map(|i| format!("\tf{i} *T{i}\n")).collect();
    (0..n)
        .map(|i| {
            let call = if i < calls {
                format!("g{}(h)", (i + 1) % calls)
            } else {
                String::new()
            };
            let hub = if i == 0 {
                format!("type Hub struct {{\n{fields}}}\n")
            } else {
                String::new()
            };
            let source = format!(
                "package p\n\n{hub}\ntype T{i} struct{{}}\n\nfunc g{i}(h *Hub) {{ _ = h.f{i}; {call} }}\n"
            );
            (format!("f{i}.go"), source)
        })
        .collect()
}

#[rstest]
#[case::no_calls(4, 0, "shared-state", 0)]
#[case::half(4, 2, "mixed", 2)]
#[case::more_than_half(4, 3, "control-flow", 3)]
fn the_reading_compares_the_two_sizes(
    #[case] files: usize,
    #[case] calls: usize,
    #[case] reading: &str,
    #[case] by_calls: usize,
) {
    let files_owned = ring(files, calls);
    let files_ref: Vec<(&str, &str)> = files_owned
        .iter()
        .map(|(name, source)| (name.as_str(), source.as_str()))
        .collect();
    let report = report(&files_ref, &[]);
    let tangle = &report["sccs"][0];
    assert_eq!(tangle["size"], files);
    assert_eq!(tangle["reading"], reading);
    assert_eq!(tangle["largest_by_calls"], by_calls);
}

#[rstest]
#[case::file(&["store.go"], 0, 0, 8)]
#[case::file_path(&["pkg/report.go"], 2, 2, 4)]
#[case::declaration(&["Store"], 2, 2, 6)]
#[case::method(&["Store::Save"], 3, 0, 3)]
#[case::edge(&["bill.go -> store.go"], 2, 0, 2)]
#[case::edge_the_other_way(&["store.go->bill.go"], 2, 0, 2)]
#[case::edge_to_a_declaration(&["store.go->charge"], 3, 0, 1)]
#[case::two(&["store.go->charge", "Store->Report"], 2, 0, 2)]
fn without_measures_what_a_cut_leaves(
    #[case] without: &[&str],
    #[case] largest: usize,
    #[case] by_calls: usize,
    #[case] removed: usize,
) {
    let report = report(PACKAGE, without);
    let what_if = &report["what_if"];
    assert_eq!(what_if["without"], json!(without));
    assert_eq!(what_if["summary"]["largest"], largest, "{what_if}");
    assert_eq!(
        what_if["summary"]["largest_by_calls"], by_calls,
        "{what_if}"
    );
    assert_eq!(what_if["removed_references"], removed);
    // The tangles themselves stay as they are now.
    assert_eq!(report["summary"]["largest"], 3);
}

#[rstest]
#[case::unknown("nothing.go")]
#[case::partial_name("ore.go")]
#[case::empty_side("store.go->")]
#[case::empty("")]
fn a_cut_that_names_nothing_is_an_error(#[case] without: &str) {
    let err = analyze(PACKAGE, &[without], OutputFormat::Json).unwrap_err();
    assert!(
        matches!(err, AnalyzerError::CyclesWithoutNoMatch { .. }),
        "{err}"
    );
}

#[test]
fn without_needs_the_file_granularity() {
    let dir = tempfile::tempdir().unwrap();
    let err = CyclesAnalyzer::new()
        .with_without(vec!["a.go".to_owned()])
        .analyze(dir.path(), OutputFormat::Json)
        .unwrap_err();
    assert!(matches!(err, AnalyzerError::CyclesWithoutOnly), "{err}");
}

#[test]
fn jsonl_is_refused() {
    let err = analyze(PACKAGE, &[], OutputFormat::Jsonl).unwrap_err();
    assert!(matches!(err, AnalyzerError::UnsupportedFormat(_)), "{err}");
}

#[test]
fn markdown_states_both_sizes_and_the_cut() {
    let md = analyze(PACKAGE, &["store.go->charge"], OutputFormat::Md).unwrap();
    assert_eq!(
        md,
        "# File cycles: ROOT (4 file(s), 1 tangle(s), largest 3; by calls alone 1, largest 2)

## Without `store.go->charge`

- references removed: 1
- largest: 3 -> 3, by calls alone: 2 -> 0
- tangle sizes left: 3

## 3 file(s), 2 by calls alone: calls go round most of it

- files: pkg/bill.go, pkg/report.go, pkg/store.go
- call cycle: pkg/bill.go, pkg/store.go
- references: 2 call(s), 3 field use(s), 2 other

Most shared (candidates to move, or to split by field):
- `Store` (type, pkg/store.go:3): used by 2 other file(s)

Break suggestions (advisory, cheapest first; all 2 together leave no cycle):
- pkg/store.go -> pkg/report.go: 1 reference(s) to Report
- pkg/store.go -> pkg/bill.go: 2 reference(s) to Bill, charge
"
    );
}

#[test]
fn markdown_caps_the_lists_but_not_the_members() {
    let owned = ring(12, 0);
    let files: Vec<(&str, &str)> = owned
        .iter()
        .map(|(name, source)| (name.as_str(), source.as_str()))
        .collect();
    let md = analyze(&files, &[], OutputFormat::Md).unwrap();
    assert!(md.contains("f9.go\n") || md.contains("f9.go,"), "{md}");
    assert!(
        md.contains("held by shared declarations, no call cycle"),
        "{md}"
    );
    assert!(md.contains("- +3 more in the JSON report"), "{md}");
}

/// Nine files take exactly the eight cuts the list has room for.
#[test]
fn a_list_that_just_fits_has_no_rest() {
    let owned = ring(9, 0);
    let files: Vec<(&str, &str)> = owned
        .iter()
        .map(|(name, source)| (name.as_str(), source.as_str()))
        .collect();
    let md = analyze(&files, &[], OutputFormat::Md).unwrap();
    assert!(md.contains("all 8 together"), "{md}");
    assert!(!md.contains("more in the JSON report"), "{md}");
}

#[rstest]
#[case::fits(NAMES, "")]
#[case::one_over(NAMES + 1, ", +1")]
fn a_cut_names_a_few_declarations(#[case] count: usize, #[case] rest: &str) {
    let calls: String = (0..count).map(|i| format!("b{i}(); ")).collect();
    let bodies: String = (0..count)
        .map(|i| format!("func b{i}() {{ {} }}\n", "a(); ".repeat(9)))
        .collect();
    let a = format!("package p\n\nfunc a() {{ {calls} }}\n");
    let b = format!("package p\n\n{bodies}");
    let md = analyze(&[("a.go", &a), ("b.go", &b)], &[], OutputFormat::Md).unwrap();
    let named: Vec<String> = (0..NAMES).map(|i| format!("b{i}")).collect();
    let line = format!("{count} reference(s) to {}{rest}\n", named.join(", "));
    assert!(md.contains(&line), "{md}");
}

#[test]
fn an_excluded_file_is_in_no_cycle() {
    let dir = tempfile::tempdir().unwrap();
    for (name, source) in PACKAGE {
        write_file(dir.path(), name, source);
    }
    let out = CyclesAnalyzer::new()
        .with_granularity(CyclesGranularity::SourceFile)
        .with_exclude_patterns(vec!["**/bill.go".to_owned()])
        .analyze(dir.path(), OutputFormat::Json)
        .unwrap();
    let report: Value = serde_json::from_str(&out).unwrap();
    assert_eq!(report["file_count"], 3);
    assert_eq!(report["summary"]["largest_by_calls"], 0);
}

#[test]
fn markdown_without_cycles_says_so_and_names_the_blind_spots() {
    let md = analyze(
        &[
            (
                "a.go",
                "package a\n\nfunc f(xs []T) { for _, x := range xs { _ = x.a } }\n",
            ),
            ("b.py", "x = 1\n"),
        ],
        &[],
        OutputFormat::Md,
    )
    .unwrap();
    assert_eq!(
        md,
        "# File cycles: ROOT (1 file(s), 0 tangle(s), largest 0; by calls alone 0, largest 0)

Not counted as references: 1 file(s) not Go or Rust, 1 selector(s) on values of unknown type.

_No cycles between files._
"
    );
}
