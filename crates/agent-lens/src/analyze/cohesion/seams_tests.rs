use rstest::rstest;
use serde_json::{Value, json};

use super::CohesionAnalyzer;
use crate::analyze::{AnalyzerError, OutputFormat};
use crate::test_support::write_file;

/// One package around `Store`: `bill.go` takes two fields and needs
/// four things back, `audit.go` holds a type only its own field names,
/// `leaf.go` needs nothing.
const PACKAGE: &[(&str, &str)] = &[
    (
        "p/store.go",
        "package p\n\nimport \"sync\"\n\nconst Max = 1\n\n\
         type Store struct {\n\tmu sync.Mutex\n\trows []int\n\ttotal int\n\trate int\n\taudit *Audit\n}\n\n\
         func New() *Store { return &Store{rate: 1} }\n\
         func (s *Store) Save() { s.mu.Lock(); s.rows = nil; charge(s); leaf() }\n\
         func log() {}\n",
    ),
    (
        "p/bill.go",
        "package p\n\nfunc charge(s *Store) {\n\ts.mu.Lock()\n\ts.total = s.rate + Max\n\t_ = s.rows\n\tlog()\n}\n",
    ),
    (
        "p/audit.go",
        "package p\n\ntype Audit struct{ n int }\n\nfunc track(s *Store) { s.audit.n++ }\n",
    ),
    ("p/leaf.go", "package p\n\nfunc leaf() {}\n"),
    (
        "p/bill_test.go",
        "package p\n\nimport \"testing\"\n\nfunc TestCharge(t *testing.T) {\n\ts := New()\n\tcharge(s)\n\ts.total = 2\n\tleaf()\n}\n",
    ),
];

/// `p` needs `q` only where `link` says so. Cutting `p/a.go` together
/// with `q/b.go` joins pieces of both.
fn two_packages(link: &'static str) -> Vec<(&'static str, &'static str)> {
    vec![
        ("go.mod", "module m\n"),
        (
            "p/a.go",
            "package p\n\nimport \"m/q\"\n\nfunc A() { rest(); q.B() }\n",
        ),
        ("p/rest.go", link),
        ("q/b.go", "package q\n\nfunc B() {}\n"),
        ("q/rest.go", "package q\n\nfunc Rest() { B() }\n"),
    ]
}

fn run(
    files: &[(&str, &str)],
    extract: &[&str],
    format: OutputFormat,
) -> Result<String, AnalyzerError> {
    run_with(files, format, |analyzer| {
        analyzer
            .with_seams(extract.is_empty())
            .with_extract(extract.iter().map(|&name| name.to_owned()).collect())
    })
}

fn run_with(
    files: &[(&str, &str)],
    format: OutputFormat,
    configure: impl FnOnce(CohesionAnalyzer) -> CohesionAnalyzer,
) -> Result<String, AnalyzerError> {
    let dir = tempfile::tempdir().unwrap();
    for (name, source) in files {
        write_file(dir.path(), name, source);
    }
    configure(CohesionAnalyzer::new())
        .analyze(dir.path(), format)
        .map(|out| out.replace(&dir.path().display().to_string(), "ROOT"))
}

fn seams(files: &[(&str, &str)], extract: &[&str]) -> Vec<Value> {
    let out = run(files, extract, OutputFormat::Json).unwrap();
    let mut report: Value = serde_json::from_str(&out).unwrap();
    let Value::Array(seams) = report["seams"].take() else {
        panic!("no seams: {out}");
    };
    seams
}

fn one(files: &[(&str, &str)], extract: &[&str]) -> Value {
    let mut seams = seams(files, extract);
    assert_eq!(seams.len(), 1);
    seams.remove(0)
}

#[test]
fn a_cut_lists_what_moves_what_is_shared_and_what_it_needs() {
    assert_eq!(
        one(PACKAGE, &["bill.go"]),
        json!({
            "kind": "selection",
            "cut": ["bill.go"],
            "home": ["p"],
            "function_count": 1,
            "type_count": 0,
            "value_count": 0,
            "fields_out": [
                {
                    "name": "Store.total",
                    "constructors_left": [],
                    "test_function_count": 1,
                    "unresolved_selector_count": 0,
                },
                {
                    "name": "Store.rate",
                    "constructors_left": ["New"],
                    "test_function_count": 0,
                    "unresolved_selector_count": 0,
                },
            ],
            "shared_fields": [
                {
                    "name": "Store.mu",
                    "is_lock": true,
                    "functions_in_cut": 1,
                    "functions_left": 1,
                    "written_in_cut": false,
                    "written_left": false,
                },
                {
                    "name": "Store.rows",
                    "is_lock": false,
                    "functions_in_cut": 1,
                    "functions_left": 1,
                    "written_in_cut": false,
                    "written_left": true,
                },
            ],
            "outbound": {"functions": ["log"], "types": [], "values": ["Max"]},
            "width": 4,
            "inbound": {"functions": ["charge"], "types": [], "values": []},
            "inbound_fields": [],
            "leaves_cycle": true,
            "cycle_through": ["p"],
        })
    );
}

/// `Store` names `Audit` only in the field that leaves with it, and a
/// use by a test holds nothing back.
#[rstest]
#[case::the_naming_field_moves_along(&["audit.go"], false)]
#[case::a_leaf_needs_nothing_back(&["leaf.go"], false)]
#[case::the_type_without_its_user(&["Audit"], false)]
#[case::called_and_calling(&["charge"], true)]
#[case::called_together_with_its_needs(&["charge", "log", "Max", "Store"], true)]
#[case::everything(&["store.go", "bill.go", "audit.go", "leaf.go"], false)]
fn a_cycle_is_left_when_both_sides_need_each_other(#[case] cut: &[&str], #[case] expected: bool) {
    let seam = one(PACKAGE, cut);
    assert_eq!(seam["leaves_cycle"], expected, "{seam}");
}

#[test]
fn a_field_of_a_moved_type_is_inbound_not_out() {
    let seam = one(PACKAGE, &["Audit"]);
    assert_eq!(seam["type_count"], 1);
    assert_eq!(seam["fields_out"], json!([]));
    assert_eq!(seam["inbound_fields"], json!(["Audit.n"]));
}

/// The rest of `q` needs the cut and the cut needs the rest of `p`: a
/// cycle only if what stays of `p` leads to `q`.
#[rstest]
#[case::through_the_other_package(
    "package p\n\nimport \"m/q\"\n\nfunc rest() { q.Rest() }\n",
    json!(["q"])
)]
#[case::only_the_cut_linked_them("package p\n\nfunc rest() {}\n", json!([]))]
fn a_cut_across_packages_follows_what_stays(#[case] link: &'static str, #[case] through: Value) {
    let seam = one(&two_packages(link), &["p/a.go", "q/b.go"]);
    assert_eq!(seam["home"], json!(["p", "q"]));
    assert_eq!(seam["cycle_through"], through, "{seam}");
}

#[test]
fn every_file_that_leaves_something_behind_is_ranked() {
    let seams = seams(PACKAGE, &[]);
    let rows: Vec<(&Value, &str, usize, &Value)> = seams
        .iter()
        .filter(|seam| seam["kind"] == "file")
        .map(|seam| {
            let fields = seam["fields_out"].as_array().unwrap().len();
            (
                &seam["kind"],
                seam["cut"][0].as_str().unwrap(),
                fields,
                &seam["width"],
            )
        })
        .collect();
    let file = json!("file");
    assert_eq!(
        rows,
        [
            (&file, "p/audit.go", 1, &json!(0)),
            (&file, "p/leaf.go", 0, &json!(0)),
            (&file, "p/bill.go", 2, &json!(4)),
            (&file, "p/store.go", 0, &json!(2)),
        ]
    );
}

/// Two groups of files that refer to each other but not across.
#[test]
fn files_that_refer_to_each_other_are_measured_as_one_cut() {
    let seams = seams(
        &[
            ("a1.go", "package p\n\nfunc a1() { a2() }\n"),
            ("a2.go", "package p\n\nfunc a2() { a1() }\n"),
            ("b1.go", "package p\n\nfunc b1() { b2() }\n"),
            ("b2.go", "package p\n\nfunc b2() { b1() }\n"),
        ],
        &[],
    );
    let communities: Vec<&Value> = seams
        .iter()
        .filter(|seam| seam["kind"] == "community")
        .map(|seam| &seam["cut"])
        .collect();
    assert_eq!(
        communities,
        [&json!(["a1.go", "a2.go"]), &json!(["b1.go", "b2.go"])]
    );
}

/// However much two packages refer to each other's files, a cut comes
/// out of one of them. Each has files to spare, or a cluster across both
/// would be dropped for leaving nothing behind.
#[test]
fn a_cluster_stays_inside_one_package() {
    let seams = seams(
        &[
            ("go.mod", "module m\n"),
            (
                "p/a.go",
                "package p\n\nimport \"m/q\"\n\nfunc A() { q.B(); q.B(); q.B() }\n",
            ),
            ("p/rest.go", "package p\n\nfunc rest() {}\n"),
            ("p/more.go", "package p\n\nfunc more() {}\n"),
            ("q/b.go", "package q\n\nfunc B() {}\n"),
            ("q/rest.go", "package q\n\nfunc rest() {}\n"),
            ("q/more.go", "package q\n\nfunc more() {}\n"),
        ],
        &[],
    );
    assert!(seams.iter().all(|seam| seam["kind"] == "file"), "{seams:?}");
}

/// Everything the rest uses of a cut is one number in the table: three
/// functions, a type, a value and a field.
#[test]
fn the_table_adds_up_what_the_rest_uses() {
    let files = [
        (
            "a.go",
            "package p\n\ntype T struct{ n int }\n\nconst K = 1\n\n\
             func f1() {}\nfunc f2() {}\nfunc f3() {}\n",
        ),
        (
            "b.go",
            "package p\n\ntype U struct{ t T }\n\n\
             func use(t *T) { f1(); f2(); f3(); t.n = K }\n",
        ),
    ];
    let md = run(&files, &[], OutputFormat::Md).unwrap();
    assert!(
        md.contains("| `a.go` | 3 | 0 | 0 | 0 | 0 | 0 | 0 | 6 | no |"),
        "{md}"
    );
}

#[rstest]
#[case::needs_nothing("leaf.go", false, true)]
#[case::neither("track", false, false)]
#[case::both("charge", true, true)]
#[case::one_type_and_one_field("Audit", false, true)]
fn the_extract_markdown_skips_empty_sides(
    #[case] cut: &str,
    #[case] needs: bool,
    #[case] used: bool,
) {
    let md = run(PACKAGE, &[cut], OutputFormat::Md).unwrap();
    assert_eq!(md.contains("Needs of the rest:"), needs, "{md}");
    assert_eq!(md.contains("Used by the rest:"), used, "{md}");
}

#[test]
fn naming_a_declaration_twice_is_one_cut() {
    let seam = one(PACKAGE, &["bill.go", "charge"]);
    assert_eq!(seam["function_count"], 1);
}

#[test]
fn a_file_alone_in_its_package_is_no_candidate() {
    assert_eq!(
        seams(&[("a.go", "package a\n\nfunc f() {}\n")], &[]),
        [] as [Value; 0]
    );
}

#[test]
fn rust_modules_of_one_crate_may_need_each_other_until_cut_out() {
    let files = [
        ("Cargo.toml", "[package]\nname = \"demo\"\n"),
        (
            "src/lib.rs",
            "mod ops;\npub struct S { a: u32, b: u32 }\n\
             impl S { pub fn go(&mut self) { self.b = ops::run(self); } }\npub fn help() {}\n",
        ),
        (
            "src/ops.rs",
            "use crate::S;\npub fn run(s: &S) -> u32 { crate::help(); s.a }\n",
        ),
    ];
    let seam = one(&files, &["ops.rs"]);
    assert_eq!(seam["home"], json!(["demo"]));
    assert_eq!(seam["fields_out"][0]["name"], "S.a");
    assert_eq!(seam["cycle_through"], json!(["demo"]));
}

#[test]
fn the_extract_markdown_reads_a_cut_in_full() {
    assert_eq!(
        run(PACKAGE, &["bill.go"], OutputFormat::Md).unwrap(),
        "# Seams: ROOT (5 file(s), 1 cut(s) measured)

## Extract `bill.go` from `p`

- takes 1 function(s), 0 type(s), 0 value(s), 2 field(s)
- width 4: what it needs passed in
- leaves a dependency cycle through `p`

Fields only the cut uses:
- `Store.total`: touched by 1 test(s)
- `Store.rate`: set when built by `New`

Fields both sides use:
- `Store.mu` (lock): 1 function(s) in the cut, 1 left; neither writes
- `Store.rows`: 1 function(s) in the cut, 1 left; only the rest writes

Needs of the rest:
- functions (1): `log`
- values (1): `Max`

Used by the rest:
- functions (1): `charge`
"
    );
}

#[test]
fn the_seams_markdown_ranks_candidates() {
    assert_eq!(run(PACKAGE, &[], OutputFormat::Md).unwrap(), "# Seams: ROOT (5 file(s), 4 cut(s) measured)

Candidates, not verdicts. Width counts what the cut needs of the package it leaves: functions, values and fields both sides use. Read one with `--extract <FILE>`.

## Cuts that take fields out (2)

| cut | functions taken | fields out | width | functions | values | shared fields | types named | used by rest | cycle |
| --- | ---: | ---: | ---: | ---: | ---: | ---: | ---: | ---: | --- |
| `p/audit.go` | 1 | 1 | 0 | 0 | 0 | 0 | 0 | 0 | no |
| `p/bill.go` | 1 | 2 | 4 | 1 | 1 | 2 | 0 | 1 | yes |

## Cuts that take no field but leave no cycle (1)

| cut | functions taken | fields out | width | functions | values | shared fields | types named | used by rest | cycle |
| --- | ---: | ---: | ---: | ---: | ---: | ---: | ---: | ---: | --- |
| `p/leaf.go` | 1 | 0 | 0 | 0 | 0 | 0 | 0 | 1 | no |
");
}

#[test]
fn the_markdown_caps_each_table_and_counts_unread_files() {
    let mut files = PACKAGE.to_vec();
    files.push(("x.py", "x = 1\n"));
    let out = run_with(&files, OutputFormat::Md, |a| {
        a.with_seams(true).with_top(Some(1))
    })
    .unwrap();
    assert!(out.contains("1 file(s) not read"), "{out}");
    assert!(
        out.contains("`p/audit.go`") && !out.contains("| `p/bill.go`"),
        "{out}"
    );
    assert!(out.contains("+1 more cut(s) not shown"), "{out}");
}

#[test]
fn jsonl_carries_one_record_per_cut() {
    let out = run(PACKAGE, &["bill.go"], OutputFormat::Jsonl).unwrap();
    let records: Vec<Value> = out
        .lines()
        .map(|l| serde_json::from_str(l).unwrap())
        .collect();
    assert!(
        records
            .iter()
            .any(|record| record["kind"] == "seam" && record["width"] == 4),
        "{out}"
    );
}

#[rstest]
#[case::by_type(|a: CohesionAnalyzer| a.with_by_type(true), "--by-type")]
#[case::min_score(|a: CohesionAnalyzer| a.with_min_score(Some(2)), "--min-score")]
#[case::min_fields(|a: CohesionAnalyzer| a.with_min_fields(Some(2)), "--min-fields")]
#[case::diff(|a: CohesionAnalyzer| a.with_diff_only(true), "a diff gate")]
fn options_of_the_other_reports_are_refused(
    #[case] set: fn(CohesionAnalyzer) -> CohesionAnalyzer,
    #[case] name: &str,
) {
    let result = run_with(PACKAGE, OutputFormat::Json, |a| set(a.with_seams(true)));
    let err = result.unwrap_err();
    assert!(
        matches!(err, AnalyzerError::CohesionSeamOption { flag } if flag == name),
        "{err}"
    );
}

#[test]
fn a_name_that_picks_nothing_is_refused() {
    let err = run(PACKAGE, &["bill.go", "nope.go"], OutputFormat::Json).unwrap_err();
    assert_eq!(
        err.to_string(),
        "--extract \"nope.go\" names no file and no declaration in the analyzed paths"
    );
}

/// A method that is only handed on is still used by the rest, a field
/// used through a value of unknown type may be.
#[test]
fn a_method_value_and_an_untyped_selector_are_not_lost() {
    let files = [
        (
            "a.go",
            "package p\n\ntype S struct {\n\trun func()\n\tn int\n}\n\n\
                 func pick(s *S) { s.run = s.fast }\n\
                 func all(xs map[int]any) { for _, x := range xs { x.n() } }\n",
        ),
        ("b.go", "package p\n\nfunc (s *S) fast() { s.n++ }\n"),
    ];
    let seam = one(&files, &["b.go"]);
    assert_eq!(seam["inbound"]["functions"], json!(["S::fast"]));
    assert_eq!(seam["fields_out"][0]["name"], "S.n");
    assert_eq!(seam["fields_out"][0]["unresolved_selector_count"], 1);
    let md = run(&files, &["b.go"], OutputFormat::Md).unwrap();
    assert!(
        md.contains("- `S.n`: 1 use(s) of that name on unknown types\n"),
        "{md}"
    );
}
