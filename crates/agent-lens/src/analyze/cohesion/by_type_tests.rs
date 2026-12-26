use proptest::prelude::*;
use rstest::rstest;
use serde_json::{Value, json};
use tempfile::TempDir;

use crate::analyze::{AnalyzerError, CohesionAnalyzer, OutputFormat};
use crate::test_support::{run_git, write_file};

/// The module of issue #703: three groups of state, one file each, over a
/// shared `load` / `save`.
fn god_type() -> TempDir {
    let dir = tempfile::tempdir().unwrap();
    for (name, body) in [
        (
            "service.go",
            "import \"sync\"\n\ntype Service struct {\n\tmu sync.Mutex\n\tstore map[string]string\n\
             \tprices map[string]int\n\tlimit int\n\tqueue []string\n\tclosed bool\n\
             \tcache map[string]string\n\thits int\n}\n\n\
             func New() *Service { return &Service{store: nil, limit: 3} }\n\
             func WithLimit(n int) func(*Service) { return func(s *Service) { s.limit = n } }\n\
             func (s *Service) load(id string) string { return s.store[id] }\n\
             func (s *Service) save(id, v string) { s.store[id] = v }\n",
        ),
        (
            "billing.go",
            "func (s *Service) Charge(id string) int { s.save(id, \"paid\"); return s.price(id) }\n\
             func (s *Service) price(id string) int { return min(s.prices[id], s.limit) }\n",
        ),
        (
            "queue.go",
            "func (s *Service) Push(id string) { if s.closed { return }; s.queue = append(s.queue, s.load(id)) }\n\
             func (s *Service) Close() { s.closed = true; s.queue = nil }\n",
        ),
        (
            "render.go",
            "func (s *Service) Render(id string) string { s.hits++; s.cache[id] = s.load(id); return s.cache[id] }\n",
        ),
        (
            "service_test.go",
            "import \"testing\"\n\nfunc TestHits(t *testing.T) { s := New(); if s.hits != 0 { t.Fatal() } }\n",
        ),
    ] {
        write_file(dir.path(), name, &format!("package shop\n\n{body}"));
    }
    dir
}

fn by_type() -> CohesionAnalyzer {
    CohesionAnalyzer::new().with_by_type(true)
}

fn json_of(analyzer: &CohesionAnalyzer, dir: &TempDir) -> Value {
    let report = analyzer.analyze(dir.path(), OutputFormat::Json).unwrap();
    serde_json::from_str(&report).unwrap()
}

fn type_named<'a>(report: &'a Value, label: &str) -> &'a Value {
    report["types"]
        .as_array()
        .unwrap()
        .iter()
        .find(|ty| ty["label"] == label)
        .unwrap_or_else(|| panic!("no {label} in {report}"))
}

fn field_named<'a>(ty: &'a Value, name: &str) -> &'a Value {
    let fields = ty["fields"].as_array().unwrap();
    fields.iter().find(|field| field["name"] == name).unwrap()
}

#[test]
fn a_type_is_joined_across_its_files() {
    let report = json_of(&by_type(), &god_type());
    assert_eq!(report["scanned_file_count"], 5);
    assert_eq!(report["unsupported_file_count"], 0);
    assert_eq!(report["type_count"], 1);
    let ty = &report["types"][0];
    for (key, expected) in [
        ("label", json!("type Service")),
        ("file", json!("service.go")),
        ("start_line", json!(5)),
        ("end_line", json!(14)),
        ("field_count", json!(8)),
        ("method_count", json!(7)),
        ("lock_count", json!(1)),
        ("file_count", json!(4)),
        ("lcom4", json!(1)),
        ("unresolved_selector_count", json!(0)),
        ("back_references", json!([])),
    ] {
        assert_eq!(ty[key], expected, "{key}");
    }
    assert_eq!(
        ty["confined"],
        json!([
            {"file": "billing.go", "fields": ["prices", "limit"], "functions": ["price"]},
            {"file": "queue.go", "fields": ["queue", "closed"], "functions": ["Push", "Close"]},
            {"file": "render.go", "fields": ["cache", "hits"], "functions": ["Render"]},
            {"file": "service.go", "fields": ["store"], "functions": ["load", "save"]},
        ])
    );
    let clusters: Vec<&Value> = ty["clusters"]
        .as_array()
        .unwrap()
        .iter()
        .map(|cluster| &cluster["fields"])
        .collect();
    assert_eq!(
        clusters,
        [
            &json!(["cache", "hits"]),
            &json!(["prices", "limit"]),
            &json!(["queue", "closed"]),
            &json!(["store"]),
        ]
    );
    assert_eq!(ty["clusters"][1]["files"], json!(["billing.go"]));
    let by_file: Vec<(&str, u64, u64)> = ty["lcom4_by_file"]
        .as_array()
        .unwrap()
        .iter()
        .map(|row| {
            (
                row["file"].as_str().unwrap(),
                row["method_count"].as_u64().unwrap(),
                row["lcom4"].as_u64().unwrap(),
            )
        })
        .collect();
    assert_eq!(
        by_file,
        [
            ("billing.go", 2, 1),
            ("queue.go", 2, 1),
            ("render.go", 1, 1),
            ("service.go", 2, 1),
        ]
    );
}

/// Construction and tests stay visible on the field without widening its
/// use.
#[test]
fn a_field_separates_use_construction_and_tests() {
    let dir = god_type();
    let report = json_of(&by_type(), &dir);
    let ty = &report["types"][0];
    assert_eq!(
        *field_named(ty, "limit"),
        json!({
            "name": "limit", "role": "state", "files": ["billing.go"],
            "functions": [
                {"name": "price", "file": "billing.go", "line": 4, "reads": true, "writes": false}
            ],
            "constructors": ["New", "WithLimit"], "test_function_count": 0,
        })
    );
    let hits = field_named(ty, "hits");
    assert_eq!(hits["test_function_count"], 1);
    assert_eq!(hits["functions"].as_array().unwrap().len(), 1);
    assert_eq!(field_named(ty, "mu")["role"], "lock");
    let cache = &field_named(ty, "cache")["functions"][0];
    assert_eq!(
        (&cache["reads"], &cache["writes"]),
        (&json!(true), &json!(true))
    );

    let excluded = json_of(&by_type().with_exclude_tests(true), &dir);
    let hits = field_named(&excluded["types"][0], "hits");
    assert_eq!(hits["test_function_count"], 0);
    assert_eq!(hits["functions"].as_array().unwrap().len(), 1);
}

#[test]
fn markdown_names_the_extraction_candidates() {
    let md = by_type()
        .analyze(god_type().path(), OutputFormat::Md)
        .unwrap();
    let rows = md.split_once("not counted as use.\n\n").unwrap().1;
    assert_eq!(
        rows,
        "- service.go:type Service (L5-14) — 8 field(s) (1 lock(s)), 7 method(s), 4 file(s), \
         LCOM4 = 1 (per file 1 / 1 / 1 / 1)\n\
         \x20 - confined to billing.go: `prices`, `limit` <- `price`\n\
         \x20 - confined to queue.go: `queue`, `closed` <- `Push`, `Close`\n\
         \x20 - confined to render.go: `cache`, `hits` <- `Render`\n\
         \x20 - confined to service.go: `store` <- `load`, `save`\n\
         \x20 - no use seen outside construction and tests: `mu`\n"
    );
}

#[test]
fn jsonl_carries_one_record_per_type() {
    let out = by_type()
        .analyze(god_type().path(), OutputFormat::Jsonl)
        .unwrap();
    let records: Vec<Value> = out
        .lines()
        .map(|line| serde_json::from_str(line).unwrap())
        .collect();
    assert_eq!(records.len(), 1);
    assert_eq!(records[0]["kind"], "type");
    assert_eq!(records[0]["file"], "service.go");
    assert_eq!(records[0]["line"], 5);
}

/// A Rust type whose `impl` blocks live in several modules, holding and
/// held by another.
fn rust_types() -> TempDir {
    let dir = tempfile::tempdir().unwrap();
    write_file(dir.path(), "Cargo.toml", "[package]\nname = \"demo\"\n");
    write_file(
        dir.path(),
        "src/lib.rs",
        "mod ops;\nmod peer;\n\
         pub struct Hub { a: u32, b: u32, peer: Option<Box<peer::Peer>>, log: Mutex<Vec<u32>>, gate: Mutex<()> }\n\
         impl Hub { pub fn sum(&self) -> u32 { self.a + self.log.lock().len() } }\n\
         pub struct Narrow { a: u32 }\n\
         #[cfg(test)] mod tests { struct Fake { a: u32 } impl super::Hub { fn probe(&self) { self.b; } } }\n",
    );
    write_file(
        dir.path(),
        "src/ops.rs",
        "use crate::Hub;\n\
         impl Hub {\n    pub fn grow(&mut self) { self.a += 1; self.gate.lock(); }\n    \
         pub fn ask(&self) { self.peer.is_some(); }\n}\n\
         pub fn each(hubs: &[Hub]) { for hub in hubs { hub.b; } }\n",
    );
    write_file(
        dir.path(),
        "src/peer.rs",
        "pub struct Peer { hub: std::rc::Rc<crate::Hub>, all: Vec<crate::Hub>, n: u32 }\n",
    );
    write_file(dir.path(), "tool.py", "x = 1\n");
    dir
}

#[test]
fn rust_impls_in_other_modules_join_their_type() {
    let report = json_of(&by_type(), &rust_types());
    assert_eq!(report["scanned_file_count"], 4);
    assert_eq!(report["unsupported_file_count"], 1);
    // The test module's struct is not a production type.
    assert_eq!(report["type_count"], 3);
    let hub = type_named(&report, "struct Hub");
    assert_eq!(hub["name"], "demo::Hub");
    assert_eq!(
        (&hub["method_count"], &hub["file_count"]),
        (&json!(3), &json!(2))
    );
    assert_eq!(hub["lock_count"], 2);
    assert_eq!(hub["lcom4"], 3 - 1);
    assert_eq!(field_named(hub, "log")["role"], "locked-state");
    assert_eq!(field_named(hub, "gate")["role"], "lock");
    assert_eq!(field_named(hub, "b")["test_function_count"], 1);
    assert_eq!(hub["unresolved_selector_count"], 1);
    // Two files are enough for a field to be confined to one of them.
    assert_eq!(
        hub["confined"],
        json!([
            {"file": "src/lib.rs", "fields": ["log"], "functions": ["sum"]},
            {"file": "src/ops.rs", "fields": ["peer"], "functions": ["ask"]},
        ])
    );
    assert_eq!(
        hub["back_references"],
        json!([{
            "field": "peer", "type_name": "demo::peer::Peer",
            "held_by": ["hub", "all"], "function_count": 1,
        }])
    );
}

#[test]
fn markdown_reports_shared_fields_clusters_and_caveats() {
    let md = by_type()
        .analyze(rust_types().path(), OutputFormat::Md)
        .unwrap();
    assert!(
        md.contains("1 file(s) not read: `--by-type` covers Go and Rust."),
        "{md}"
    );
    assert!(
        md.contains("  - cluster: `a`, `log` <- `sum`, `grow`\n"),
        "{md}"
    );
    assert!(md.contains("  - shared: `a` (2 fn, 2 files)\n"), "{md}");
    assert!(
        md.contains("  - back-reference: `peer` holds demo::peer::Peer, which holds this type in `hub`, `all` (1 function(s) go through it)\n"),
        "{md}"
    );
    assert!(
        md.contains("  - no use seen outside construction and tests: `b`\n"),
        "{md}"
    );
    assert!(
        md.contains("  - 1 selector(s) with these field names"),
        "{md}"
    );
    assert!(!md.contains("Narrow"), "below the field floor: {md}");
}

/// A type used from one file has no confinement to report, only clusters.
#[test]
fn a_single_file_type_reports_clusters_only() {
    let dir = tempfile::tempdir().unwrap();
    write_file(
        dir.path(),
        "lib.rs",
        "struct S { a: u32, b: u32 }\nimpl S { fn x(&self) { self.a; } fn y(&self) { self.b; } }\n",
    );
    let report = json_of(&by_type(), &dir);
    let ty = &report["types"][0];
    assert_eq!(ty["confined"], json!([]));
    assert_eq!(ty["clusters"].as_array().unwrap().len(), 2);
    let md = by_type()
        .with_min_fields(Some(2))
        .analyze(dir.path(), OutputFormat::Md)
        .unwrap();
    assert!(!md.contains("per file"), "{md}");
    assert!(!md.contains("shared"), "{md}");
    assert!(!md.contains("not read"), "{md}");
    assert!(!md.contains("no use seen"), "{md}");
    assert!(!md.contains("unknown type"), "{md}");
    assert!(
        md.contains("  - cluster: `a` <- `x`\n  - cluster: `b` <- `y`\n"),
        "{md}"
    );
}

#[rstest]
#[case::field_floor_met(None, Some(2), true)]
#[case::field_floor_missed(None, Some(3), false)]
#[case::default_field_floor(None, None, false)]
#[case::score_met(Some(2), Some(1), true)]
#[case::score_missed(Some(3), Some(1), false)]
fn markdown_floors(
    #[case] min_score: Option<usize>,
    #[case] min_fields: Option<usize>,
    #[case] listed: bool,
) {
    let dir = tempfile::tempdir().unwrap();
    write_file(
        dir.path(),
        "lib.rs",
        "struct S { a: u32, b: u32 }\nimpl S { fn x(&self) { self.a; } fn y(&self) { self.b; } }\n",
    );
    let md = by_type()
        .with_min_score(min_score)
        .with_min_fields(min_fields)
        .analyze(dir.path(), OutputFormat::Md)
        .unwrap();
    assert_eq!(md.contains("struct S"), listed, "{md}");
    assert_eq!(md.contains("_No types at or above the floor._"), !listed);
}

/// Widest first by fields plus methods, then by fields, then by name.
#[test]
fn types_rank_by_width_and_top_caps_them() {
    let dir = tempfile::tempdir().unwrap();
    write_file(
        dir.path(),
        "lib.rs",
        "struct D { a: u32 }\nstruct C { a: u32 }\n\
         struct B { a: u32, b: u32 }\nstruct A { a: u32 }\n\
         impl A { fn x(&self) {} }\nstruct Wide { a: u32 }\n\
         impl Wide { fn x(&self) {} fn y(&self) {} }\n",
    );
    let report = json_of(&by_type(), &dir);
    let labels: Vec<&str> = report["types"]
        .as_array()
        .unwrap()
        .iter()
        .map(|ty| ty["label"].as_str().unwrap())
        .collect();
    assert_eq!(
        labels,
        [
            "struct Wide",
            "struct B",
            "struct A",
            "struct C",
            "struct D"
        ]
    );
    let md = by_type()
        .with_top(Some(2))
        .with_min_fields(Some(1))
        .analyze(dir.path(), OutputFormat::Md)
        .unwrap();
    assert!(md.contains("struct B") && !md.contains("struct A"), "{md}");
    assert!(md.contains("+3 more type(s)"), "{md}");
}

/// With test code as the subject its types and uses are the report.
#[test]
fn only_tests_reports_test_types() {
    let dir = tempfile::tempdir().unwrap();
    write_file(
        dir.path(),
        "tests/a.rs",
        "struct Fake { a: u32 }\nimpl Fake { fn x(&self) { self.a; } }\n",
    );
    let report = json_of(&by_type(), &dir);
    assert_eq!(report["type_count"], 0);
    let report = json_of(&by_type().with_only_tests(true), &dir);
    assert_eq!(report["types"][0]["method_count"], 1);
    assert_eq!(
        field_named(&report["types"][0], "a")["test_function_count"],
        0
    );
}

/// The diff gate keeps a type whose declaration, method or outside user
/// changed.
#[rstest]
#[case::declaration("struct S { a: u32 }", "struct S { a: u64 }", &["struct S"])]
#[case::method("impl T { fn m(&self) { 1; } }", "impl T { fn m(&self) { 2; } }", &["struct T"])]
#[case::outside_user("fn u(s: &S) { s.a; }", "fn u(s: &S) { s.a + 1; }", &["struct S"])]
#[case::unrelated("fn z() {}", "fn z() { 1; }", &[])]
fn diff_only_keeps_touched_types(
    #[case] before: &str,
    #[case] after: &str,
    #[case] expected: &[&str],
) {
    let source = "struct S { a: u32 }\nstruct T { b: u32 }\n\
                  impl T { fn m(&self) { 1; } }\nfn u(s: &S) { s.a; }\nfn z() {}\n";
    let dir = tempfile::tempdir().unwrap();
    write_file(dir.path(), "lib.rs", source);
    run_git(dir.path(), &["init", "-q"]);
    run_git(dir.path(), &["add", "."]);
    run_git(
        dir.path(),
        &[
            "-c",
            "user.name=t",
            "-c",
            "user.email=t@t",
            "commit",
            "-qm",
            "x",
        ],
    );
    write_file(dir.path(), "lib.rs", &source.replace(before, after));
    let report = json_of(&by_type().with_diff_only(true), &dir);
    let labels: Vec<&str> = report["types"]
        .as_array()
        .unwrap()
        .iter()
        .map(|ty| ty["label"].as_str().unwrap())
        .collect();
    assert_eq!(labels, expected);
}

#[test]
fn min_fields_needs_by_type() {
    let dir = tempfile::tempdir().unwrap();
    let err = CohesionAnalyzer::new()
        .with_min_fields(Some(3))
        .analyze(dir.path(), OutputFormat::Json)
        .unwrap_err();
    assert!(
        matches!(err, AnalyzerError::CohesionByTypeOnly { .. }),
        "{err}"
    );
}

/// One group is the whole type, so naming it says nothing.
#[rstest]
#[case::one("self.a; self.b; self.c;", "", 0)]
#[case::three("self.a;", "fn y(&self) { self.b; } fn z(&self) { self.c; }", 3)]
fn clusters_are_listed_from_two(#[case] x: &str, #[case] rest: &str, #[case] listed: usize) {
    let dir = tempfile::tempdir().unwrap();
    let source = format!(
        "struct S {{ a: u32, b: u32, c: u32 }}\nimpl S {{ fn x(&self) {{ {x} }} {rest} }}\n"
    );
    write_file(dir.path(), "lib.rs", &source);
    let md = by_type()
        .with_min_fields(Some(3))
        .analyze(dir.path(), OutputFormat::Md)
        .unwrap();
    assert!(md.contains("struct S"), "{md}");
    assert_eq!(md.matches("cluster: ").count(), listed, "{md}");
}

/// A type wide enough to overflow every capped list still reads short,
/// and one that just fits announces nothing more.
#[rstest]
#[case::at_the_cap(8, false)]
#[case::over_the_cap(9, true)]
fn long_lists_are_capped(#[case] width: usize, #[case] overflows: bool) {
    let dir = tempfile::tempdir().unwrap();
    let names: Vec<String> = (0..width).map(|i| format!("f{i}")).collect();
    let fields: String = names.iter().map(|n| format!("{n}: u32, ")).collect();
    write_file(
        dir.path(),
        "lib.rs",
        &format!("pub struct S {{ {fields} }}\n"),
    );
    for name in &names {
        let source = format!("impl crate::S {{ fn a_{name}(&self) {{ self.{name}; }} }}\n");
        write_file(dir.path(), &format!("{name}.rs"), &source);
    }
    let md = by_type().analyze(dir.path(), OutputFormat::Md).unwrap();
    assert_eq!(md.matches("confined to").count(), 8, "{md}");
    assert_eq!(
        md.contains("  - +1 more confined group(s)\n"),
        overflows,
        "{md}"
    );
    assert_eq!(md.contains(" more"), overflows, "{md}");
    assert!(
        !md.contains("cluster:"),
        "confined rows already say it: {md}"
    );

    let all: String = names.iter().map(|n| format!("self.{n}; ")).collect();
    write_file(
        dir.path(),
        "all.rs",
        &format!("impl crate::S {{ fn all(&self) {{ {all} }} }}\n"),
    );
    let md = by_type().analyze(dir.path(), OutputFormat::Md).unwrap();
    assert_eq!(md.matches("(2 fn, 2 files)").count(), 8, "{md}");
    assert_eq!(md.contains(" +1 more\n"), overflows, "{md}");
    assert_eq!(md.contains(" more"), overflows, "{md}");
}

/// Type-wide figures of a struct whose method `i` uses the fields in
/// `uses[i]` and lives in file `files[i]`.
fn type_wide(uses: &[Vec<usize>], files: &[usize]) -> (Value, Value, Vec<Value>) {
    let dir = tempfile::tempdir().unwrap();
    write_file(
        dir.path(),
        "lib.rs",
        "pub struct S { f0: u32, f1: u32, f2: u32, f3: u32, f4: u32 }\n",
    );
    let mut sources = std::collections::BTreeMap::<usize, String>::new();
    for (index, (fields, file)) in uses.iter().zip(files).enumerate() {
        let body: String = fields.iter().map(|f| format!("self.f{f}; ")).collect();
        *sources.entry(*file).or_default() +=
            &format!("impl crate::S {{ fn m{index}(&self) {{ {body} }} }}\n");
    }
    for (file, source) in sources {
        write_file(dir.path(), &format!("part{file}.rs"), &source);
    }
    let report = json_of(&by_type(), &dir);
    let ty = &report["types"][0];
    let mut clusters: Vec<Value> = ty["clusters"]
        .as_array()
        .unwrap()
        .iter()
        .map(|cluster| cluster["fields"].clone())
        .collect();
    clusters.sort_by_key(Value::to_string);
    (ty["lcom4"].clone(), ty["method_count"].clone(), clusters)
}

proptest! {
    #![proptest_config(ProptestConfig::with_cases(48))]

    /// Moving methods between files changes no type-wide figure: that is
    /// what the per-file score gets wrong.
    #[test]
    fn spreading_methods_over_files_changes_nothing_type_wide(
        methods in prop::collection::vec(
            (prop::collection::vec(0usize..5, 0..4), 0usize..4),
            1..8,
        )
    ) {
        let (uses, files): (Vec<_>, Vec<_>) = methods.into_iter().unzip();
        let together = vec![0; files.len()];
        prop_assert_eq!(type_wide(&uses, &files), type_wide(&uses, &together));
    }
}
