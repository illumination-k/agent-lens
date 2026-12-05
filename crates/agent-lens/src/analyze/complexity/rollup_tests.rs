//! End-to-end tests of `analyze complexity --rollup` and `--base`,
//! through the analyzer and real git repositories.

use std::path::Path;

use rstest::rstest;
use serde_json::{Value, json};

use super::*;
use crate::analyze::DiffScope;
use crate::test_support::{run_git, write_file};

/// One function holding every branch.
const WHOLE: &str = "\
pub fn run(a: i32, b: i32) -> i32 {
    let mut total = 0;
    for i in 0..a {
        if i % 2 == 0 {
            if b > i {
                total += 1;
            } else {
                total -= 1;
            }
        }
    }
    total
}
";

/// The same branches after extraction: lower nesting, more functions.
const SPLIT: &str = "\
pub fn run(a: i32, b: i32) -> i32 {
    let mut total = 0;
    for i in 0..a {
        total += step(i, b);
    }
    total
}

fn step(i: i32, b: i32) -> i32 {
    if i % 2 != 0 {
        return 0;
    }
    weigh(i, b)
}

fn weigh(i: i32, b: i32) -> i32 {
    if b > i {
        1
    } else {
        -1
    }
}
";

/// Two bodies similarity clusters at its defaults.
const CLONES: &str = "\
fn alpha(x: i32) -> i32 {
    let a = x + 1;
    let b = a * 2;
    let c = b - 3;
    let d = c + 4;
    d
}

fn beta(y: i32) -> i32 {
    let a = y + 1;
    let b = a * 2;
    let c = b - 3;
    let d = c + 4;
    d
}
";

fn repo(files: &[(&str, &str)]) -> tempfile::TempDir {
    let dir = tempfile::tempdir().unwrap();
    run_git(dir.path(), &["init", "-q"]);
    for (name, content) in files {
        write_file(dir.path(), name, content);
    }
    run_git(dir.path(), &["add", "-A"]);
    run_git(dir.path(), &["commit", "-q", "-m", "init"]);
    dir
}

fn rollup() -> ComplexityAnalyzer {
    ComplexityAnalyzer::new().with_rollup(true)
}

fn delta() -> ComplexityAnalyzer {
    ComplexityAnalyzer::new().with_base(Some("HEAD".to_owned()))
}

fn json_of(analyzer: &ComplexityAnalyzer, path: &Path) -> Value {
    serde_json::from_str(&analyzer.analyze(path, OutputFormat::Json).unwrap()).unwrap()
}

fn row<'a>(report: &'a Value, path: &str) -> &'a Value {
    report["directories"]
        .as_array()
        .unwrap()
        .iter()
        .find(|row| row["path"] == path)
        .unwrap_or_else(|| panic!("no row for {path}: {report:#}"))
}

#[test]
fn rollup_reports_every_metric_per_directory_and_in_total() {
    let dir = tempfile::tempdir().unwrap();
    write_file(dir.path(), "pkg/whole.rs", WHOLE);
    write_file(dir.path(), "pkg/clones.rs", CLONES);
    write_file(dir.path(), "top.rs", "fn top() {}\n");

    let report = json_of(&rollup(), dir.path());
    assert_eq!(report["file_count"], 3);
    assert_eq!(report["directory_count"], 2);
    assert_eq!(
        *row(&report, "pkg"),
        json!({
            "path": "pkg",
            "function_count": 3,
            "loc_sum": 27,
            "cognitive_sum": 7,
            "cyclomatic_sum": 6,
            "cognitive_max": 7,
            "cognitive_max_function": {"file": "pkg/whole.rs", "start_line": 1, "name": "run"},
            "clone_clusters": 1,
            "clone_members": 2,
        })
    );
    assert_eq!(row(&report, ".")["clone_clusters"], 0);
    assert_eq!(report["total"]["function_count"], 4);
    assert_eq!(report["total"]["loc_sum"], 28);
    assert_eq!(report["total"]["clone_members"], 2);
    // Heaviest directory first.
    assert_eq!(report["directories"][0]["path"], "pkg");
}

#[test]
fn rollup_honors_the_test_and_path_filters() {
    let dir = tempfile::tempdir().unwrap();
    write_file(
        dir.path(),
        "src/lib.rs",
        "fn prod(n: i32) -> i32 { if n > 0 { 1 } else { 0 } }\n\
         #[cfg(test)]\nmod tests {\n    fn helper(n: i32) -> i32 { if n > 0 { 1 } else { 0 } }\n}\n",
    );
    write_file(dir.path(), "tests/it.rs", WHOLE);
    write_file(dir.path(), "gen/out.rs", WHOLE);

    let all = json_of(&rollup(), dir.path());
    assert_eq!(all["directory_count"], 3);
    assert_eq!(all["total"]["function_count"], 4);

    let filtered = rollup()
        .with_exclude_tests(true)
        .with_function_selection(FunctionSelection::ExcludeTests)
        .with_exclude_patterns(vec!["gen/**".to_owned()]);
    let report = json_of(&filtered, dir.path());
    assert_eq!(report["directory_count"], 1);
    assert_eq!(report["total"]["function_count"], 1);
    assert_eq!(report["total"]["cognitive_max_function"]["name"], "prod");
}

#[test]
fn no_clones_leaves_the_clone_fields_out() {
    let dir = tempfile::tempdir().unwrap();
    write_file(dir.path(), "clones.rs", CLONES);
    let report = json_of(&rollup().with_no_clones(true), dir.path());
    assert_eq!(report["total"]["function_count"], 2);
    assert!(report["total"].get("clone_clusters").is_none());
    assert!(row(&report, ".").get("clone_members").is_none());
}

#[test]
fn rollup_markdown_caps_directories_at_top() {
    let dir = tempfile::tempdir().unwrap();
    write_file(dir.path(), "a/x.rs", WHOLE);
    write_file(dir.path(), "b/x.rs", "fn b() {}\n");
    let md = rollup()
        .with_top(Some(1))
        .analyze(dir.path(), OutputFormat::Md)
        .unwrap();
    assert!(
        md.contains("## Top 1 directories by cognitive sum\n- a: cog_sum=7"),
        "{md}"
    );
    assert!(md.contains("+1 more directory(ies) not shown"), "{md}");
    assert!(!md.contains("- b:"), "{md}");
}

#[test]
fn delta_against_an_unchanged_tree_is_zero() {
    let dir = repo(&[
        ("pkg/whole.rs", WHOLE),
        ("pkg/clones.rs", CLONES),
        ("top.rs", "fn t() {}\n"),
    ]);
    let report = json_of(&delta(), dir.path());
    assert_eq!(report["base"], "HEAD");
    assert_eq!(report["changed_directory_count"], 0);
    assert_eq!(
        report["file_count"],
        json!({"before": 3, "after": 3, "delta": 0})
    );
    for side in report["directories"]
        .as_array()
        .unwrap()
        .iter()
        .chain([&report["total"]])
    {
        assert_eq!(side["down"], json!([]));
        assert_eq!(side["up"], json!([]));
        assert_eq!(side["clone_members"]["delta"], 0);
        assert_eq!(
            side["cognitive_max_function"]["before"],
            side["cognitive_max_function"]["after"]
        );
    }
    assert_eq!(report["total"]["clone_clusters"]["after"], 1);
}

#[test]
fn delta_shows_a_split_as_cognitive_down_and_the_rest_up() {
    let dir = repo(&[("pkg/logic.rs", WHOLE), ("other/keep.rs", "fn keep() {}\n")]);
    write_file(dir.path(), "pkg/logic.rs", SPLIT);

    let report = json_of(&delta(), dir.path());
    assert_eq!(report["changed_directory_count"], 1);
    let pkg = row(&report, "pkg");
    assert_eq!(pkg["status"], "changed");
    assert_eq!(
        pkg["cognitive_sum"],
        json!({"before": 7, "after": 4, "delta": -3})
    );
    assert_eq!(
        pkg["cyclomatic_sum"],
        json!({"before": 4, "after": 6, "delta": 2})
    );
    assert_eq!(
        pkg["function_count"],
        json!({"before": 1, "after": 3, "delta": 2})
    );
    assert_eq!(
        pkg["loc_sum"],
        json!({"before": 13, "after": 20, "delta": 7})
    );
    assert_eq!(
        pkg["cognitive_max"],
        json!({"before": 7, "after": 2, "delta": -5})
    );
    assert_eq!(pkg["down"], json!(["cognitive_sum", "cognitive_max"]));
    assert_eq!(
        pkg["up"],
        json!(["cyclomatic_sum", "function_count", "loc_sum"])
    );
    assert_eq!(row(&report, "other")["status"], "unchanged");
    // Changed rows sort ahead of unchanged ones.
    assert_eq!(report["directories"][0]["path"], "pkg");

    let md = delta().analyze(dir.path(), OutputFormat::Md).unwrap();
    assert!(
        md.contains("- cog_sum: 7 → 4 (-3)\n- cc_sum: 5 → 7 (+2)\n- functions: 2 → 4 (+2)\n"),
        "{md}"
    );
    assert!(
        md.contains("- down: cog_sum, cog_max; up: cc_sum, functions, loc\n"),
        "{md}"
    );
    assert!(
        md.contains("- pkg [changed]: cog_sum 7→4 (-3), cc_sum 4→6 (+2), functions 1→3 (+2)"),
        "{md}"
    );
    assert!(!md.contains("- other"), "{md}");
}

#[test]
fn delta_reads_the_named_revision_and_the_working_tree() {
    let dir = repo(&[("a.rs", WHOLE)]);
    write_file(dir.path(), "a.rs", SPLIT);
    run_git(dir.path(), &["commit", "-q", "-am", "split"]);
    // Uncommitted work is the after side.
    write_file(dir.path(), "a.rs", "fn only() {}\n");

    let against = |rev: &str| {
        let analyzer = ComplexityAnalyzer::new().with_base(Some(rev.to_owned()));
        json_of(&analyzer, dir.path())["total"]["function_count"].clone()
    };
    assert_eq!(
        against("HEAD~1"),
        json!({"before": 1, "after": 1, "delta": 0})
    );
    assert_eq!(
        against("HEAD"),
        json!({"before": 3, "after": 1, "delta": -2})
    );
}

#[test]
fn delta_marks_added_and_removed_directories() {
    let dir = repo(&[("old/a.rs", CLONES), ("stay/s.rs", "fn s() {}\n")]);
    std::fs::remove_dir_all(dir.path().join("old")).unwrap();
    write_file(dir.path(), "new/b.rs", WHOLE);

    let report = json_of(&delta(), dir.path());
    let old = row(&report, "old");
    assert_eq!(old["status"], "removed");
    assert_eq!(
        old["function_count"],
        json!({"before": 2, "after": 0, "delta": -2})
    );
    assert_eq!(
        old["clone_members"],
        json!({"before": 2, "after": 0, "delta": -2})
    );
    assert_eq!(old["cognitive_max_function"]["after"], Value::Null);
    let new = row(&report, "new");
    assert_eq!(new["status"], "added");
    // Untracked files are part of the working tree.
    assert_eq!(
        new["cognitive_sum"],
        json!({"before": 0, "after": 7, "delta": 7})
    );
    assert_eq!(
        new["clone_clusters"],
        json!({"before": 0, "after": 0, "delta": 0})
    );
    assert_eq!(
        report["total"]["clone_clusters"],
        json!({"before": 1, "after": 0, "delta": -1})
    );
}

#[test]
fn delta_applies_the_same_filters_to_both_sides() {
    let dir = repo(&[
        ("src/lib.rs", WHOLE),
        ("tests/it.rs", WHOLE),
        ("gen/out.rs", WHOLE),
        // Tracked, yet ignored: the working-tree walk skips it, so the
        // before side has to as well or it reads as a removal.
        ("vendor/v.rs", WHOLE),
    ]);
    write_file(dir.path(), ".gitignore", "vendor/\n");
    run_git(dir.path(), &["add", ".gitignore"]);
    run_git(dir.path(), &["commit", "-q", "-m", "ignore vendor"]);

    let analyzer = delta()
        .with_exclude_tests(true)
        .with_function_selection(FunctionSelection::ExcludeTests)
        .with_exclude_patterns(vec!["gen/**".to_owned()]);
    let report = json_of(&analyzer, dir.path());
    assert_eq!(report["directory_count"], 1, "{report:#}");
    assert_eq!(report["changed_directory_count"], 0);
    assert_eq!(
        report["file_count"],
        json!({"before": 1, "after": 1, "delta": 0})
    );
}

#[test]
fn delta_of_a_subdirectory_keys_rows_the_same_on_both_sides() {
    let dir = repo(&[
        ("crates/x/src/a.rs", WHOLE),
        ("crates/y/src/b.rs", "fn keep() {}\n"),
    ]);
    write_file(dir.path(), "crates/x/src/a.rs", SPLIT);

    let report = json_of(&delta(), &dir.path().join("crates/x"));
    assert_eq!(report["directory_count"], 1);
    assert_eq!(row(&report, "src")["function_count"]["delta"], 2);

    // Several roots are described against their common ancestor.
    let roots = AnalyzeRoots::new([dir.path().join("crates/x"), dir.path().join("crates/y")]);
    let report: Value =
        serde_json::from_str(&delta().analyze(roots, OutputFormat::Json).unwrap()).unwrap();
    assert_eq!(row(&report, "x/src")["status"], "changed");
    assert_eq!(row(&report, "y/src")["status"], "unchanged");
}

#[test]
fn delta_of_a_single_file_lands_in_one_row() {
    let dir = repo(&[("src/a.rs", WHOLE)]);
    let file = write_file(dir.path(), "src/a.rs", SPLIT);

    let report = json_of(&delta(), &file);
    assert_eq!(report["directory_count"], 1);
    let only = &report["directories"][0];
    assert_eq!(only["path"], dir.path().join("src").display().to_string());
    assert_eq!(only["status"], "changed");
    assert_eq!(
        only["function_count"],
        json!({"before": 1, "after": 3, "delta": 2})
    );
    assert_eq!(
        only["cognitive_max_function"]["before"]["file"],
        only["cognitive_max_function"]["after"]["file"]
    );
}

#[test]
fn delta_of_a_file_new_since_the_revision_counts_from_zero() {
    let dir = repo(&[("a.rs", "fn a() {}\n")]);
    let file = write_file(dir.path(), "fresh.rs", SPLIT);
    let report = json_of(&delta(), &file);
    assert_eq!(
        report["total"]["function_count"],
        json!({"before": 0, "after": 3, "delta": 3})
    );
    assert_eq!(report["directories"][0]["status"], "added");
}

#[test]
fn base_implies_the_rollup_report() {
    let dir = repo(&[("a.rs", WHOLE)]);
    let report = json_of(&delta(), dir.path());
    assert!(report.get("directories").is_some());
    assert!(report.get("files").is_none());
}

#[test]
fn jsonl_emits_total_and_directory_records() {
    let dir = tempfile::tempdir().unwrap();
    write_file(dir.path(), "pkg/whole.rs", WHOLE);
    let out = rollup().analyze(dir.path(), OutputFormat::Jsonl).unwrap();
    let records: Vec<Value> = out
        .lines()
        .map(|l| serde_json::from_str(l).unwrap())
        .collect();
    let kinds: Vec<&str> = records
        .iter()
        .map(|r| r["kind"].as_str().unwrap())
        .collect();
    assert_eq!(kinds, ["total", "directory"]);
    assert_eq!(records[1]["analyzer"], "complexity");
    assert_eq!(records[1]["file"], "pkg");
    assert_eq!(records[1]["cognitive_sum"], 7);
}

#[rstest]
#[case::diff_only(rollup().with_diff_only(true), "--diff-only / --diff-range")]
#[case::diff_range(
    rollup().with_diff_scope(DiffScope::new(false, Some("HEAD~1..HEAD".to_owned()))),
    "--diff-only / --diff-range"
)]
#[case::min_score(rollup().with_min_score(Some(3)), "--min-score")]
#[case::base_with_diff_only(delta().with_diff_only(true), "--diff-only / --diff-range")]
fn rollup_refuses_options_that_would_sum_a_subset(
    #[case] analyzer: ComplexityAnalyzer,
    #[case] flag: &str,
) {
    let dir = repo(&[("a.rs", WHOLE)]);
    let err = analyzer
        .analyze(dir.path(), OutputFormat::Json)
        .unwrap_err();
    assert!(
        matches!(err, AnalyzerError::ComplexityRollupOption { flag: named } if named == flag),
        "{err:?}"
    );
}

#[test]
fn no_clones_without_rollup_is_refused() {
    let dir = tempfile::tempdir().unwrap();
    write_file(dir.path(), "a.rs", WHOLE);
    let err = ComplexityAnalyzer::new()
        .with_no_clones(true)
        .analyze(dir.path(), OutputFormat::Json)
        .unwrap_err();
    assert!(
        matches!(
            err,
            AnalyzerError::ComplexityRollupOnly {
                flag: "--no-clones"
            }
        ),
        "{err:?}"
    );
}

#[test]
fn an_unknown_base_revision_is_an_error() {
    let dir = repo(&[("a.rs", WHOLE)]);
    let err = ComplexityAnalyzer::new()
        .with_base(Some("no-such-rev".to_owned()))
        .analyze(dir.path(), OutputFormat::Json)
        .unwrap_err();
    assert!(
        err.to_string()
            .starts_with("cannot read base revision `no-such-rev`"),
        "{err}"
    );
}
