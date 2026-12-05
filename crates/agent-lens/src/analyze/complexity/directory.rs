//! `analyze complexity --rollup`: several metrics per directory, side by
//! side, and their before → after change against a git revision.
//!
//! One complexity figure is easy to move without simplifying anything:
//! extracting helpers lowers the cognitive sum (nesting is what it
//! penalises) while the cyclomatic sum, the function count and the line
//! count go up. Each row therefore carries all of them, plus the worst
//! single function and the clone counts, so a change that improved one
//! figure at the expense of another shows as exactly that.
//!
//! A directory row covers the files directly inside it, not its
//! subdirectories, so the rows partition the corpus and the sums add up
//! to the total. Sums are taken over outermost units (see
//! [`super::rollup`]); `function_count` counts every unit.

use std::collections::{BTreeMap, BTreeSet};
use std::fmt::Write as _;

use serde::Serialize;
use serde::ser::{SerializeMap, Serializer};
use serde_json::Value;

use super::rollup::{FileReport, directory_of, outermost};
use crate::analyze::AnalyzerError;
use crate::analyze::jsonl::JsonlSink;

/// Rows the markdown report lists when `--top` is not given.
pub(super) const DEFAULT_TOP: usize = 10;

/// Where a function sits, for naming the worst one of a row.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Serialize)]
pub(super) struct FunctionRef {
    file: String,
    start_line: usize,
    name: String,
}

/// The figures of one directory, or of the whole analyzed tree.
#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize)]
pub(super) struct Metrics {
    function_count: usize,
    loc_sum: usize,
    cognitive_sum: u32,
    cyclomatic_sum: u32,
    cognitive_max: u32,
    /// The function `cognitive_max` was read from; on a tie, the first
    /// by file and line. Absent when there is no function.
    #[serde(skip_serializing_if = "Option::is_none")]
    cognitive_max_function: Option<FunctionRef>,
    /// Similarity clusters with at least one member here. A cluster
    /// spanning two directories counts in both, so these do not sum to
    /// the total; `clone_members` does. Both absent when clone counting
    /// is off.
    #[serde(skip_serializing_if = "Option::is_none")]
    clone_clusters: Option<usize>,
    #[serde(skip_serializing_if = "Option::is_none")]
    clone_members: Option<usize>,
}

impl Metrics {
    fn of_file(file: &FileReport) -> Self {
        let mut row = Self {
            function_count: file.functions.len(),
            ..Self::default()
        };
        for f in outermost(&file.functions) {
            row.loc_sum += f.loc();
            row.cognitive_sum += f.cognitive;
            row.cyclomatic_sum += f.cyclomatic;
        }
        for f in &file.functions {
            row.offer_max(
                f.cognitive,
                FunctionRef {
                    file: file.file.clone(),
                    start_line: f.start_line,
                    name: f.name.clone(),
                },
            );
        }
        row
    }

    /// Take `function` as the worst one when it scores higher, or ties
    /// and sorts earlier.
    fn offer_max(&mut self, cognitive: u32, function: FunctionRef) {
        let wins = match &self.cognitive_max_function {
            None => true,
            Some(held) => {
                cognitive > self.cognitive_max
                    || (cognitive == self.cognitive_max && function < *held)
            }
        };
        if wins {
            self.cognitive_max = cognitive;
            self.cognitive_max_function = Some(function);
        }
    }

    fn absorb(&mut self, other: &Self) {
        self.function_count += other.function_count;
        self.loc_sum += other.loc_sum;
        self.cognitive_sum += other.cognitive_sum;
        self.cyclomatic_sum += other.cyclomatic_sum;
        if let Some(function) = &other.cognitive_max_function {
            self.offer_max(other.cognitive_max, function.clone());
        }
    }

    fn add_clones(&mut self, clusters: usize, members: usize) {
        self.clone_clusters = Some(self.clone_clusters.unwrap_or(0) + clusters);
        self.clone_members = Some(self.clone_members.unwrap_or(0) + members);
    }
}

/// One metric as the delta report names and reads it.
struct MetricDef {
    name: MetricName,
    read: fn(&Metrics) -> Option<u64>,
}

/// What a metric is called: its JSON key, and the markdown spelling
/// matching the per-function report's.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct MetricName {
    key: &'static str,
    short: &'static str,
}

fn count(n: usize) -> u64 {
    u64::try_from(n).unwrap_or(u64::MAX)
}

/// Every compared metric, in report order.
const METRICS: &[MetricDef] = &[
    MetricDef {
        name: MetricName {
            key: "cognitive_sum",
            short: "cog_sum",
        },
        read: |m| Some(u64::from(m.cognitive_sum)),
    },
    MetricDef {
        name: MetricName {
            key: "cyclomatic_sum",
            short: "cc_sum",
        },
        read: |m| Some(u64::from(m.cyclomatic_sum)),
    },
    MetricDef {
        name: MetricName {
            key: "function_count",
            short: "functions",
        },
        read: |m| Some(count(m.function_count)),
    },
    MetricDef {
        name: MetricName {
            key: "loc_sum",
            short: "loc",
        },
        read: |m| Some(count(m.loc_sum)),
    },
    MetricDef {
        name: MetricName {
            key: "cognitive_max",
            short: "cog_max",
        },
        read: |m| Some(u64::from(m.cognitive_max)),
    },
    MetricDef {
        name: MetricName {
            key: "clone_clusters",
            short: "clone_clusters",
        },
        read: |m| m.clone_clusters.map(count),
    },
    MetricDef {
        name: MetricName {
            key: "clone_members",
            short: "clone_members",
        },
        read: |m| m.clone_members.map(count),
    },
];

/// Per-directory and whole-tree metrics of one side.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub(super) struct Snapshot {
    total: Metrics,
    directories: BTreeMap<String, Metrics>,
    file_count: usize,
}

impl Snapshot {
    /// Roll `files` up. `clusters` is each clone cluster's member files
    /// (display paths, like the reports'), or `None` to leave the clone
    /// counts out. `file_count` is the number of files scanned, which
    /// `files` — holding only those with functions — cannot say.
    pub(super) fn build(
        files: &[FileReport],
        clusters: Option<&[Vec<String>]>,
        file_count: usize,
    ) -> Self {
        let mut snapshot = Self {
            file_count,
            ..Self::default()
        };
        for file in files {
            let row = Metrics::of_file(file);
            snapshot.total.absorb(&row);
            snapshot
                .directories
                .entry(directory_of(&file.file))
                .or_default()
                .absorb(&row);
        }
        if let Some(clusters) = clusters {
            snapshot.count_clones(clusters);
        }
        snapshot
    }

    fn count_clones(&mut self, clusters: &[Vec<String>]) {
        // Every row gets a count, so "no clone here" reads as 0 rather
        // than as a missing field.
        self.total.add_clones(0, 0);
        for row in self.directories.values_mut() {
            row.add_clones(0, 0);
        }
        for cluster in clusters {
            self.total.add_clones(1, cluster.len());
            let mut members: BTreeMap<String, usize> = BTreeMap::new();
            for file in cluster {
                *members.entry(directory_of(file)).or_default() += 1;
            }
            for (dir, n) in members {
                self.directories.entry(dir).or_default().add_clones(1, n);
            }
        }
    }
}

// ---------------------------------------------------------------------
// Single-side report
// ---------------------------------------------------------------------

#[derive(Debug, Serialize)]
struct Row {
    path: String,
    #[serde(flatten)]
    metrics: Metrics,
}

/// The rollup of one tree.
#[derive(Debug, Serialize)]
pub(super) struct RollupReport {
    root: String,
    file_count: usize,
    directory_count: usize,
    total: Metrics,
    /// Heaviest cognitive sum first, then cyclomatic sum, then path.
    directories: Vec<Row>,
}

impl RollupReport {
    pub(super) fn new(root: String, snapshot: Snapshot) -> Self {
        let mut directories: Vec<Row> = snapshot
            .directories
            .into_iter()
            .map(|(path, metrics)| Row { path, metrics })
            .collect();
        directories.sort_by(|a, b| {
            b.metrics
                .cognitive_sum
                .cmp(&a.metrics.cognitive_sum)
                .then_with(|| b.metrics.cyclomatic_sum.cmp(&a.metrics.cyclomatic_sum))
                .then_with(|| a.path.cmp(&b.path))
        });
        Self {
            root,
            file_count: snapshot.file_count,
            directory_count: directories.len(),
            total: snapshot.total,
            directories,
        }
    }

    pub(super) fn render_markdown(&self, top: usize) -> String {
        let mut out = format!(
            "# Complexity rollup: {} ({} file(s) scanned, {} function(s), {} directory(ies))\n",
            self.root, self.file_count, self.total.function_count, self.directory_count,
        );
        if self.total.function_count == 0 {
            out.push_str("\n_No functions found._\n");
            return out;
        }
        let _ = writeln!(out, "\n## Total\n- {}", metrics_line(&self.total));
        let _ = writeln!(out, "\n## Top {top} directories by cognitive sum");
        for row in self.directories.iter().take(top) {
            let _ = writeln!(out, "- {}: {}", row.path, metrics_line(&row.metrics));
        }
        render_overflow(&mut out, self.directories.len(), top);
        out
    }
}

fn metrics_line(m: &Metrics) -> String {
    let mut line = format!(
        "cog_sum={}, cc_sum={}, functions={}, loc={}, cog_max={}",
        m.cognitive_sum, m.cyclomatic_sum, m.function_count, m.loc_sum, m.cognitive_max,
    );
    if let Some(f) = &m.cognitive_max_function {
        let _ = write!(line, " ({})", function_label(f));
    }
    if let (Some(clusters), Some(members)) = (m.clone_clusters, m.clone_members) {
        let _ = write!(line, ", clone_clusters={clusters}, clone_members={members}");
    }
    line
}

fn function_label(f: &FunctionRef) -> String {
    format!("{}:`{}` L{}", f.file, f.name, f.start_line)
}

fn render_overflow(out: &mut String, total: usize, shown: usize) {
    if total > shown {
        let _ = writeln!(
            out,
            "+{} more directory(ies) not shown (JSON carries every row).",
            total - shown,
        );
    }
}

// ---------------------------------------------------------------------
// Delta report
// ---------------------------------------------------------------------

/// One metric on both sides.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
pub(super) struct Change {
    before: u64,
    after: u64,
    delta: i64,
}

impl Change {
    fn new(before: u64, after: u64) -> Self {
        let signed = |n: u64| i64::try_from(n).unwrap_or(i64::MAX);
        Self {
            before,
            after,
            delta: signed(after) - signed(before),
        }
    }
}

/// How a directory differs between the two sides.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
enum Status {
    Added,
    Removed,
    Changed,
    Unchanged,
}

impl Status {
    fn as_str(self) -> &'static str {
        match self {
            Self::Added => "added",
            Self::Removed => "removed",
            Self::Changed => "changed",
            Self::Unchanged => "unchanged",
        }
    }
}

/// Every metric of one row as before → after.
///
/// Serializes as a map: each metric key to its [`Change`], the worst
/// function on each side, and `down` / `up` — the metric keys that
/// fell and rose. A row with entries in both lists improved one figure
/// at the expense of another.
#[derive(Debug, Clone, PartialEq, Eq)]
struct MetricsDelta {
    changes: Vec<(MetricName, Change)>,
    max_function_before: Option<FunctionRef>,
    max_function_after: Option<FunctionRef>,
}

impl MetricsDelta {
    fn new(before: &Metrics, after: &Metrics) -> Self {
        // A metric one side could not measure (clone counting skipped)
        // has no change to report.
        let changes = METRICS
            .iter()
            .filter_map(|def| {
                let change = Change::new((def.read)(before)?, (def.read)(after)?);
                Some((def.name, change))
            })
            .collect();
        Self {
            changes,
            max_function_before: before.cognitive_max_function.clone(),
            max_function_after: after.cognitive_max_function.clone(),
        }
    }

    fn change(&self, key: &str) -> Option<Change> {
        self.changes
            .iter()
            .find(|(def, _)| def.key == key)
            .map(|(_, change)| *change)
    }

    fn moved(&self, sign: i64) -> Vec<MetricName> {
        self.changes
            .iter()
            .filter(|(_, change)| change.delta.signum() == sign)
            .map(|(def, _)| *def)
            .collect()
    }

    fn is_unchanged(&self) -> bool {
        self.changes.iter().all(|(_, change)| change.delta == 0)
    }

    /// Largest absolute movement first: cognitive sum, then cyclomatic
    /// sum, then function count.
    fn magnitude(&self) -> [u64; 3] {
        ["cognitive_sum", "cyclomatic_sum", "function_count"]
            .map(|key| self.change(key).map_or(0, |c| c.delta.unsigned_abs()))
    }
}

impl Serialize for MetricsDelta {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        let keys = |defs: Vec<MetricName>| -> Vec<&'static str> {
            defs.into_iter().map(|def| def.key).collect()
        };
        let mut map = serializer.serialize_map(None)?;
        for (def, change) in &self.changes {
            map.serialize_entry(def.key, change)?;
        }
        map.serialize_entry(
            "cognitive_max_function",
            &serde_json::json!({
                "before": self.max_function_before,
                "after": self.max_function_after,
            }),
        )?;
        map.serialize_entry("down", &keys(self.moved(-1)))?;
        map.serialize_entry("up", &keys(self.moved(1)))?;
        map.end()
    }
}

#[derive(Debug, Serialize)]
struct DeltaRow {
    path: String,
    status: Status,
    #[serde(flatten)]
    delta: MetricsDelta,
}

/// The rollup of the analyzed tree against the same tree at a revision.
#[derive(Debug, Serialize)]
pub(super) struct DeltaReport {
    root: String,
    /// The revision the before side was read from; the after side is
    /// the working tree.
    base: String,
    file_count: Change,
    directory_count: usize,
    changed_directory_count: usize,
    total: MetricsDelta,
    /// Changed directories first, largest movement first; then the
    /// unchanged ones by path.
    directories: Vec<DeltaRow>,
}

impl DeltaReport {
    pub(super) fn new(root: String, base: String, before: &Snapshot, after: &Snapshot) -> Self {
        // A directory one side lacks reads as zeros there — including
        // the clone counts, when that side counted clones at all.
        let absent = |side: &Snapshot| {
            let mut empty = Metrics::default();
            if side.total.clone_clusters.is_some() {
                empty.add_clones(0, 0);
            }
            empty
        };
        let (no_before, no_after) = (absent(before), absent(after));
        let paths: BTreeSet<&String> = before
            .directories
            .keys()
            .chain(after.directories.keys())
            .collect();
        let mut directories: Vec<DeltaRow> = paths
            .into_iter()
            .map(|path| {
                let (old, new) = (before.directories.get(path), after.directories.get(path));
                let delta = MetricsDelta::new(old.unwrap_or(&no_before), new.unwrap_or(&no_after));
                let status = match (old, new) {
                    (None, _) => Status::Added,
                    (_, None) => Status::Removed,
                    _ if delta.is_unchanged() => Status::Unchanged,
                    _ => Status::Changed,
                };
                DeltaRow {
                    path: path.clone(),
                    status,
                    delta,
                }
            })
            .collect();
        directories.sort_by(|a, b| {
            (a.status == Status::Unchanged)
                .cmp(&(b.status == Status::Unchanged))
                .then_with(|| b.delta.magnitude().cmp(&a.delta.magnitude()))
                .then_with(|| a.path.cmp(&b.path))
        });
        Self {
            root,
            base,
            file_count: Change::new(count(before.file_count), count(after.file_count)),
            directory_count: directories.len(),
            changed_directory_count: directories
                .iter()
                .filter(|row| row.status != Status::Unchanged)
                .count(),
            total: MetricsDelta::new(&before.total, &after.total),
            directories,
        }
    }

    pub(super) fn render_markdown(&self, top: usize) -> String {
        let mut out = format!(
            "# Complexity rollup delta: {} ({} → working tree, {} of {} directory(ies) changed)\n",
            self.root, self.base, self.changed_directory_count, self.directory_count,
        );
        out.push_str("\n## Total\n");
        for (def, change) in &self.total.changes {
            let _ = write!(out, "- {}: {}", def.short, change_text(change, " → "));
            if def.key == "cognitive_max" {
                let name = |f: &Option<FunctionRef>| {
                    f.as_ref().map_or_else(|| "-".to_owned(), function_label)
                };
                let _ = write!(
                    out,
                    "; {} → {}",
                    name(&self.total.max_function_before),
                    name(&self.total.max_function_after),
                );
            }
            out.push('\n');
        }
        let _ = writeln!(out, "- {}", moved_text(&self.total));
        if self.changed_directory_count == 0 {
            out.push_str("\n_No directory changed._\n");
            return out;
        }
        let _ = writeln!(out, "\n## Top {top} changed directories by |cog_sum delta|");
        let changed = || {
            self.directories
                .iter()
                .filter(|row| row.status != Status::Unchanged)
        };
        for row in changed().take(top) {
            let metrics: Vec<String> = row
                .delta
                .changes
                .iter()
                .map(|(def, change)| format!("{} {}", def.short, change_text(change, "→")))
                .collect();
            let _ = writeln!(
                out,
                "- {} [{}]: {}; {}",
                row.path,
                row.status.as_str(),
                metrics.join(", "),
                moved_text(&row.delta),
            );
        }
        render_overflow(&mut out, self.changed_directory_count, top);
        out
    }
}

fn change_text(change: &Change, arrow: &str) -> String {
    format!(
        "{}{arrow}{} ({:+})",
        change.before, change.after, change.delta
    )
}

/// `down: a, b; up: c` — which metrics fell and which rose, as names.
fn moved_text(delta: &MetricsDelta) -> String {
    let names = |defs: Vec<MetricName>| {
        if defs.is_empty() {
            "-".to_owned()
        } else {
            defs.iter().map(|d| d.short).collect::<Vec<_>>().join(", ")
        }
    };
    format!(
        "down: {}; up: {}",
        names(delta.moved(-1)),
        names(delta.moved(1))
    )
}

/// JSONL records of either report: one `total` record, then one
/// `directory` record per row, its `file` carrying the directory path.
pub(super) fn records(report: &Value, sink: &mut JsonlSink) -> Result<(), AnalyzerError> {
    sink.push("total", report["root"].as_str(), &report["total"], &[])?;
    for row in report["directories"].as_array().into_iter().flatten() {
        sink.push("directory", row["path"].as_str(), row, &[])?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use lens_domain::FunctionComplexity;
    use proptest::prelude::*;
    use rstest::rstest;

    fn unit(
        name: &str,
        start: usize,
        loc: usize,
        cognitive: u32,
        cyclomatic: u32,
    ) -> FunctionComplexity {
        FunctionComplexity {
            name: name.to_owned(),
            start_line: start,
            end_line: start + loc - 1,
            cyclomatic,
            cognitive,
            max_nesting: 0,
            halstead: Default::default(),
            is_test: false,
        }
    }

    fn file(path: &str, functions: Vec<FunctionComplexity>) -> FileReport {
        FileReport {
            file: path.to_owned(),
            functions,
        }
    }

    fn clusters(members: &[&[&str]]) -> Vec<Vec<String>> {
        members
            .iter()
            .map(|cluster| cluster.iter().map(|f| (*f).to_owned()).collect())
            .collect()
    }

    fn sample() -> Vec<FileReport> {
        vec![
            file(
                "src/a.rs",
                vec![unit("a1", 1, 10, 4, 3), unit("a2", 20, 5, 7, 2)],
            ),
            file("src/b.rs", vec![unit("b1", 1, 8, 7, 6)]),
            file("src/deep/c.rs", vec![unit("c1", 3, 4, 1, 1)]),
            file("top.rs", vec![unit("t1", 1, 2, 0, 1)]),
        ]
    }

    #[test]
    fn rows_partition_files_by_parent_directory() {
        let snapshot = Snapshot::build(&sample(), None, 6);
        assert_eq!(
            snapshot.directories.keys().collect::<Vec<_>>(),
            [".", "src", "src/deep"]
        );
        let src = &snapshot.directories["src"];
        assert_eq!(
            (
                src.function_count,
                src.loc_sum,
                src.cognitive_sum,
                src.cyclomatic_sum,
                src.cognitive_max
            ),
            (3, 23, 18, 11, 7)
        );
        // Two functions tie at 7: the earlier file wins.
        assert_eq!(
            src.cognitive_max_function,
            Some(FunctionRef {
                file: "src/a.rs".to_owned(),
                start_line: 20,
                name: "a2".to_owned(),
            })
        );
        assert_eq!(src.clone_clusters, None);
        assert_eq!(snapshot.total.function_count, 5);
        assert_eq!(snapshot.total.loc_sum, 29);
        assert_eq!(snapshot.file_count, 6);
    }

    #[test]
    fn nested_units_count_as_functions_but_not_twice_in_sums() {
        let snapshot = Snapshot::build(
            &[file(
                "a.ts",
                vec![
                    unit("outer", 1, 10, 4, 3),
                    unit("outer::closure#1", 2, 3, 9, 2),
                ],
            )],
            None,
            1,
        );
        let total = &snapshot.total;
        assert_eq!(
            (
                total.function_count,
                total.loc_sum,
                total.cognitive_sum,
                total.cyclomatic_sum
            ),
            (2, 10, 4, 3)
        );
        // The maximum is read from every unit, nested ones included.
        assert_eq!(total.cognitive_max, 9);
    }

    /// The tie-break is by file and line, not by the order files
    /// arrive in — a walk order change must not rename the maximum.
    #[rstest]
    #[case::later_file_offered_first(&["b.rs", "a.rs"])]
    #[case::earlier_file_offered_first(&["a.rs", "b.rs"])]
    fn a_tied_maximum_names_the_earliest_function_whatever_the_order(#[case] order: &[&str]) {
        let files: Vec<FileReport> = order
            .iter()
            .map(|path| {
                file(
                    path,
                    vec![unit("low", 1, 2, 3, 1), unit("tied", 9, 2, 5, 1)],
                )
            })
            .collect();
        let snapshot = Snapshot::build(&files, None, 2);
        let max = snapshot.total.cognitive_max_function.as_ref().unwrap();
        assert_eq!((max.file.as_str(), max.start_line), ("a.rs", 9));
    }

    #[test]
    fn a_zero_scoring_function_is_still_named_as_the_maximum() {
        let snapshot = Snapshot::build(&[file("a.rs", vec![unit("flat", 4, 1, 0, 1)])], None, 1);
        let max = snapshot.total.cognitive_max_function.as_ref().unwrap();
        assert_eq!((max.name.as_str(), max.start_line), ("flat", 4));
    }

    #[test]
    fn clone_counts_attribute_members_and_clusters_per_directory() {
        let clusters = clusters(&[
            &["src/a.rs", "src/b.rs", "src/deep/c.rs"],
            &["src/a.rs", "src/a.rs"],
            &["gen/x.rs", "gen/y.rs"],
        ]);
        let snapshot = Snapshot::build(&sample(), Some(&clusters), 4);
        let counts = |dir: &str| {
            let row = &snapshot.directories[dir];
            (row.clone_clusters, row.clone_members)
        };
        assert_eq!(counts("src"), (Some(2), Some(4)));
        assert_eq!(counts("src/deep"), (Some(1), Some(1)));
        assert_eq!(counts("."), (Some(0), Some(0)));
        // A directory only the clone scan saw still gets a row.
        assert_eq!(counts("gen"), (Some(1), Some(2)));
        assert_eq!(
            (snapshot.total.clone_clusters, snapshot.total.clone_members),
            (Some(3), Some(7))
        );
    }

    #[test]
    fn report_ranks_by_cognitive_sum_then_cyclomatic_then_path() {
        let files = [
            file("b/x.rs", vec![unit("x", 1, 1, 5, 2)]),
            file("a/x.rs", vec![unit("x", 1, 1, 5, 2)]),
            file("c/x.rs", vec![unit("x", 1, 1, 5, 9)]),
            file("d/x.rs", vec![unit("x", 1, 1, 6, 1)]),
        ];
        let report = RollupReport::new("r".to_owned(), Snapshot::build(&files, None, 4));
        let order: Vec<&str> = report.directories.iter().map(|r| r.path.as_str()).collect();
        assert_eq!(order, ["d", "c", "a", "b"]);
    }

    #[test]
    fn markdown_lists_every_metric_and_caps_at_top() {
        let clusters = clusters(&[&["src/a.rs", "src/b.rs"]]);
        let report = RollupReport::new(
            "proj".to_owned(),
            Snapshot::build(&sample(), Some(&clusters), 4),
        );
        let md = report.render_markdown(2);
        assert_eq!(
            md,
            "# Complexity rollup: proj (4 file(s) scanned, 5 function(s), 3 directory(ies))\n\
             \n## Total\n\
             - cog_sum=19, cc_sum=13, functions=5, loc=29, cog_max=7 (src/a.rs:`a2` L20), clone_clusters=1, clone_members=2\n\
             \n## Top 2 directories by cognitive sum\n\
             - src: cog_sum=18, cc_sum=11, functions=3, loc=23, cog_max=7 (src/a.rs:`a2` L20), clone_clusters=1, clone_members=2\n\
             - src/deep: cog_sum=1, cc_sum=1, functions=1, loc=4, cog_max=1 (src/deep/c.rs:`c1` L3), clone_clusters=0, clone_members=0\n\
             +1 more directory(ies) not shown (JSON carries every row).\n"
        );
    }

    #[rstest]
    #[case::fewer_than_rows(2, true)]
    #[case::exactly_the_rows(3, false)]
    #[case::more_than_rows(4, false)]
    fn overflow_note_appears_only_when_rows_were_cut(#[case] top: usize, #[case] cut: bool) {
        let report = RollupReport::new("proj".to_owned(), Snapshot::build(&sample(), None, 4));
        let md = report.render_markdown(top);
        assert_eq!(md.contains("not shown"), cut, "{md}");
    }

    #[test]
    fn markdown_of_an_empty_tree_says_so() {
        let report = RollupReport::new("proj".to_owned(), Snapshot::build(&[], None, 2));
        assert_eq!(
            report.render_markdown(5),
            "# Complexity rollup: proj (2 file(s) scanned, 0 function(s), 0 directory(ies))\n\
             \n_No functions found._\n"
        );
    }

    /// The motivating shape: one function split into helpers. Cognitive
    /// sum and maximum fall while cyclomatic sum, function count and
    /// lines rise, and the report names both directions.
    fn split_delta() -> DeltaReport {
        let before = Snapshot::build(
            &[
                file("pkg/a.go", vec![unit("run", 1, 40, 20, 9)]),
                file("same/s.go", vec![unit("s", 1, 3, 2, 2)]),
                file("gone/g.go", vec![unit("g", 1, 3, 1, 1)]),
            ],
            Some(&clusters(&[&["pkg/a.go", "same/s.go"]])),
            3,
        );
        let after = Snapshot::build(
            &[
                file(
                    "pkg/a.go",
                    vec![
                        unit("run", 1, 14, 6, 4),
                        unit("stepOne", 16, 15, 5, 4),
                        unit("stepTwo", 32, 15, 4, 4),
                    ],
                ),
                file("same/s.go", vec![unit("s", 1, 3, 2, 2)]),
                file("fresh/f.go", vec![unit("f", 1, 5, 3, 2)]),
            ],
            Some(&clusters(&[&["pkg/a.go", "same/s.go"]])),
            3,
        );
        DeltaReport::new("proj".to_owned(), "HEAD~1".to_owned(), &before, &after)
    }

    #[test]
    fn delta_shows_a_one_sided_improvement_as_down_and_up() {
        let report = split_delta();
        let pkg = report
            .directories
            .iter()
            .find(|row| row.path == "pkg")
            .unwrap();
        assert_eq!(pkg.status, Status::Changed);
        let value = serde_json::to_value(pkg).unwrap();
        assert_eq!(
            value["cognitive_sum"],
            serde_json::json!({"before": 20, "after": 15, "delta": -5})
        );
        assert_eq!(
            value["cyclomatic_sum"],
            serde_json::json!({"before": 9, "after": 12, "delta": 3})
        );
        assert_eq!(value["function_count"]["delta"], 2);
        assert_eq!(value["loc_sum"]["delta"], 4);
        assert_eq!(value["cognitive_max"]["delta"], -14);
        assert_eq!(value["clone_members"]["delta"], 0);
        assert_eq!(
            value["down"],
            serde_json::json!(["cognitive_sum", "cognitive_max"])
        );
        assert_eq!(
            value["up"],
            serde_json::json!(["cyclomatic_sum", "function_count", "loc_sum"])
        );
        assert_eq!(value["cognitive_max_function"]["before"]["name"], "run");
        assert_eq!(value["cognitive_max_function"]["after"]["name"], "run");
    }

    #[test]
    fn delta_orders_changed_rows_by_movement_and_marks_added_and_removed() {
        let report = split_delta();
        let rows: Vec<(&str, Status)> = report
            .directories
            .iter()
            .map(|row| (row.path.as_str(), row.status))
            .collect();
        assert_eq!(
            rows,
            [
                ("pkg", Status::Changed),
                ("fresh", Status::Added),
                ("gone", Status::Removed),
                ("same", Status::Unchanged),
            ]
        );
        assert_eq!(report.changed_directory_count, 3);
        assert_eq!(report.directory_count, 4);
        assert_eq!(report.file_count, Change::new(3, 3));
    }

    #[test]
    fn delta_markdown_prints_before_after_for_every_metric() {
        let md = split_delta().render_markdown(2);
        assert_eq!(
            md,
            "# Complexity rollup delta: proj (HEAD~1 → working tree, 3 of 4 directory(ies) changed)\n\
             \n## Total\n\
             - cog_sum: 23 → 20 (-3)\n\
             - cc_sum: 12 → 16 (+4)\n\
             - functions: 3 → 5 (+2)\n\
             - loc: 46 → 52 (+6)\n\
             - cog_max: 20 → 6 (-14); pkg/a.go:`run` L1 → pkg/a.go:`run` L1\n\
             - clone_clusters: 1 → 1 (+0)\n\
             - clone_members: 2 → 2 (+0)\n\
             - down: cog_sum, cog_max; up: cc_sum, functions, loc\n\
             \n## Top 2 changed directories by |cog_sum delta|\n\
             - pkg [changed]: cog_sum 20→15 (-5), cc_sum 9→12 (+3), functions 1→3 (+2), loc 40→44 (+4), cog_max 20→6 (-14), clone_clusters 1→1 (+0), clone_members 1→1 (+0); down: cog_sum, cog_max; up: cc_sum, functions, loc\n\
             - fresh [added]: cog_sum 0→3 (+3), cc_sum 0→2 (+2), functions 0→1 (+1), loc 0→5 (+5), cog_max 0→3 (+3), clone_clusters 0→0 (+0), clone_members 0→0 (+0); down: -; up: cog_sum, cc_sum, functions, loc, cog_max\n\
             +1 more directory(ies) not shown (JSON carries every row).\n"
        );
    }

    #[test]
    fn delta_of_one_snapshot_against_itself_says_nothing_changed() {
        let snapshot = Snapshot::build(&sample(), None, 4);
        let report = DeltaReport::new("proj".to_owned(), "HEAD".to_owned(), &snapshot, &snapshot);
        let md = report.render_markdown(5);
        assert!(
            md.ends_with("- down: -; up: -\n\n_No directory changed._\n"),
            "{md}"
        );
        assert!(md.contains("- cog_max: 7 → 7 (+0); src/a.rs:`a2` L20 → src/a.rs:`a2` L20\n"));
    }

    #[test]
    fn a_metric_measured_on_one_side_only_has_no_change() {
        let with = Snapshot::build(&sample(), Some(&[]), 4);
        let without = Snapshot::build(&sample(), None, 4);
        let delta = MetricsDelta::new(&without.total, &with.total);
        assert_eq!(delta.change("clone_clusters"), None);
        assert!(delta.change("cognitive_sum").is_some());
    }

    #[rstest]
    #[case::rise(3, 10, 7)]
    #[case::fall(10, 3, -7)]
    #[case::flat(4, 4, 0)]
    fn change_delta_is_after_minus_before(
        #[case] before: u64,
        #[case] after: u64,
        #[case] delta: i64,
    ) {
        assert_eq!(Change::new(before, after).delta, delta);
    }

    #[test]
    fn jsonl_emits_a_total_then_one_record_per_directory() {
        let report = serde_json::to_value(split_delta()).unwrap();
        let mut sink = JsonlSink::new("complexity");
        records(&report, &mut sink).unwrap();
        let lines: Vec<Value> = sink
            .finish()
            .lines()
            .map(|line| serde_json::from_str(line).unwrap())
            .collect();
        assert_eq!(lines.len(), 5);
        assert_eq!(lines[0]["kind"], "total");
        assert_eq!(lines[0]["file"], "proj");
        assert_eq!(lines[1]["kind"], "directory");
        assert_eq!(lines[1]["file"], "pkg");
        assert_eq!(lines[1]["status"], "changed");
        assert_eq!(lines[1]["cognitive_sum"]["delta"], -5);
    }

    // -----------------------------------------------------------------
    // Properties
    // -----------------------------------------------------------------

    /// Files spread over a few directories, each with flat (un-nested)
    /// functions on disjoint line spans.
    fn arb_files() -> impl Strategy<Value = Vec<FileReport>> {
        let function = (1usize..40, 0u32..30, 1u32..20);
        let functions = prop::collection::vec(function, 0..6);
        let dir = prop::sample::select(vec!["", "a", "a/b", "c", "c/d/e"]);
        prop::collection::btree_map((dir, 0u8..4), functions, 0..10).prop_map(|files| {
            files
                .into_iter()
                .map(|((dir, n), functions)| {
                    let path = if dir.is_empty() {
                        format!("f{n}.rs")
                    } else {
                        format!("{dir}/f{n}.rs")
                    };
                    let mut line = 1;
                    let functions = functions
                        .into_iter()
                        .enumerate()
                        .map(|(i, (loc, cognitive, cyclomatic))| {
                            let f = unit(&format!("fn{i}"), line, loc, cognitive, cyclomatic);
                            line += loc + 1;
                            f
                        })
                        .collect();
                    file(&path, functions)
                })
                .collect()
        })
    }

    fn arb_clusters(files: &[FileReport]) -> impl Strategy<Value = Vec<Vec<String>>> + use<> {
        let names: Vec<String> = files.iter().map(|f| f.file.clone()).collect();
        if names.is_empty() {
            return Just(Vec::new()).boxed();
        }
        prop::collection::vec(
            prop::collection::vec(prop::sample::select(names), 2..5),
            0..4,
        )
        .boxed()
    }

    fn arb_corpus() -> impl Strategy<Value = (Vec<FileReport>, Vec<Vec<String>>)> {
        arb_files().prop_flat_map(|files| {
            let clusters = arb_clusters(&files);
            // `FileReport` is not `Clone`; carry it through as a constant.
            let files: Vec<(String, Vec<FunctionComplexity>)> =
                files.into_iter().map(|f| (f.file, f.functions)).collect();
            (Just(files), clusters).prop_map(|(files, clusters)| {
                let files = files
                    .into_iter()
                    .map(|(file, functions)| FileReport { file, functions })
                    .collect();
                (files, clusters)
            })
        })
    }

    proptest! {
        /// Directory rows partition the corpus: each additive metric
        /// summed over the rows equals the total, and both equal the
        /// sum over the per-function rows.
        #[test]
        fn directory_sums_equal_the_sum_of_function_rows((files, clusters) in arb_corpus()) {
            let snapshot = Snapshot::build(&files, Some(&clusters), files.len());
            let functions = || files.iter().flat_map(|f| f.functions.iter());
            let rows = || snapshot.directories.values();

            let expected = (
                functions().count(),
                functions().map(FunctionComplexity::loc).sum::<usize>(),
                functions().map(|f| f.cognitive).sum::<u32>(),
                functions().map(|f| f.cyclomatic).sum::<u32>(),
            );
            let total = &snapshot.total;
            prop_assert_eq!(
                (total.function_count, total.loc_sum, total.cognitive_sum, total.cyclomatic_sum),
                expected
            );
            prop_assert_eq!(
                (
                    rows().map(|r| r.function_count).sum::<usize>(),
                    rows().map(|r| r.loc_sum).sum::<usize>(),
                    rows().map(|r| r.cognitive_sum).sum::<u32>(),
                    rows().map(|r| r.cyclomatic_sum).sum::<u32>(),
                ),
                expected
            );
            prop_assert_eq!(
                total.cognitive_max,
                functions().map(|f| f.cognitive).max().unwrap_or(0)
            );
            prop_assert_eq!(
                total.cognitive_max,
                rows().map(|r| r.cognitive_max).max().unwrap_or(0)
            );
            // Members partition like functions do; clusters do not (one
            // spanning two directories counts in both), so they bound.
            let members: usize = clusters.iter().map(Vec::len).sum();
            prop_assert_eq!(total.clone_members, Some(members));
            prop_assert_eq!(rows().map(|r| r.clone_members.unwrap_or(0)).sum::<usize>(), members);
            prop_assert_eq!(total.clone_clusters, Some(clusters.len()));
            prop_assert!(
                rows().map(|r| r.clone_clusters.unwrap_or(0)).sum::<usize>() >= clusters.len()
            );
        }

        /// The named worst function really has the row's maximum score.
        #[test]
        fn the_named_maximum_scores_the_maximum((files, _clusters) in arb_corpus()) {
            let snapshot = Snapshot::build(&files, None, files.len());
            for row in snapshot.directories.values().chain([&snapshot.total]) {
                let Some(named) = &row.cognitive_max_function else {
                    prop_assert_eq!(row.function_count, 0);
                    continue;
                };
                let score = files
                    .iter()
                    .filter(|f| f.file == named.file)
                    .flat_map(|f| f.functions.iter())
                    .find(|f| f.name == named.name && f.start_line == named.start_line)
                    .map(|f| f.cognitive);
                prop_assert_eq!(score, Some(row.cognitive_max));
            }
        }

        /// Identical trees have a zero delta everywhere.
        #[test]
        fn delta_of_identical_trees_is_zero((files, clusters) in arb_corpus()) {
            let snapshot = Snapshot::build(&files, Some(&clusters), files.len());
            let report = DeltaReport::new("r".to_owned(), "HEAD".to_owned(), &snapshot, &snapshot);
            prop_assert_eq!(report.changed_directory_count, 0);
            prop_assert_eq!(report.file_count.delta, 0);
            for delta in report.directories.iter().map(|r| &r.delta).chain([&report.total]) {
                prop_assert!(delta.is_unchanged());
                prop_assert!(delta.moved(-1).is_empty() && delta.moved(1).is_empty());
                prop_assert_eq!(&delta.max_function_before, &delta.max_function_after);
            }
            prop_assert!(report.directories.iter().all(|r| r.status == Status::Unchanged));
        }

        /// A delta is antisymmetric: swapping the sides negates every
        /// change and swaps `down` with `up`.
        #[test]
        fn swapping_sides_negates_the_delta(
            (a_files, a_clusters) in arb_corpus(),
            (b_files, b_clusters) in arb_corpus(),
        ) {
            let a = Snapshot::build(&a_files, Some(&a_clusters), a_files.len());
            let b = Snapshot::build(&b_files, Some(&b_clusters), b_files.len());
            let forward = MetricsDelta::new(&a.total, &b.total);
            let backward = MetricsDelta::new(&b.total, &a.total);
            for ((def, f), (_, r)) in forward.changes.iter().zip(&backward.changes) {
                prop_assert_eq!(f.delta, -r.delta, "{}", def.key);
                prop_assert_eq!(i128::from(f.after) - i128::from(f.before), i128::from(f.delta));
            }
            prop_assert_eq!(forward.moved(-1), backward.moved(1));
        }
    }
}
