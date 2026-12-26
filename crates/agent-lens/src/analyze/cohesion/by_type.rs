//! `analyze cohesion --by-type` — one row per struct, joined across every
//! file that declares its methods or touches its fields.
//!
//! The per-unit report scores each file's share of a type on its own, so
//! a wide type spread over files reads as cohesive. This one keeps the
//! relation that ties such a type together: which functions, in which
//! files, use which field.

use std::collections::{BTreeMap, BTreeSet, HashSet};
use std::fmt::Write as _;
use std::path::Path;
use std::sync::{Mutex, PoisonError};

use lens_domain::{CohesionUnit, CohesionUnitKind, FieldRole, MethodCohesion, compute_components};
use serde::Serialize;
use serde_json::Value;

use super::super::call_graph::module_path::module_path_for;
use super::super::cargo_meta::CrateNameCache;
use super::super::format::{render_backticked_list, render_overflow_in};
use super::super::jsonl::JsonlSink;
use super::super::runner::FilterConfig;
use super::super::{
    AnalyzeRoots, AnalyzerError, SourceFile, SourceLang, changed_line_ranges, overlaps_any,
    read_source,
};
use super::type_state::{
    FunctionId, StateFile, StateLang, TypeState, Usage, join, last_segment, method_cohesion,
};

const DEFAULT_TOP: usize = 20;
/// Narrower structs have little to split.
const DEFAULT_MIN_FIELDS: usize = 5;
/// Names listed per markdown line.
const LIST_CAP: usize = 8;

/// The `--by-type` report.
#[derive(Debug, Serialize)]
pub(super) struct TypeReport {
    root: String,
    scanned_file_count: usize,
    /// Scanned files in a language this report does not read.
    unsupported_file_count: usize,
    type_count: usize,
    /// Widest first: fields plus methods.
    types: Vec<TypeView>,
}

#[derive(Debug, Serialize)]
struct TypeView {
    name: String,
    label: String,
    file: String,
    start_line: usize,
    end_line: usize,
    field_count: usize,
    method_count: usize,
    lock_count: usize,
    /// Files declaring the type or one of its methods.
    file_count: usize,
    /// LCOM4 over the methods of every file.
    lcom4: usize,
    lcom4_by_file: Vec<FileCohesion>,
    /// Fields used by one file only, grouped by that file. Empty while
    /// the whole type is used from one file.
    confined: Vec<ConfinedFields>,
    /// Groups of fields no function uses together with another group's.
    /// Locks are left out: every group shares them.
    clusters: Vec<FieldCluster>,
    back_references: Vec<BackReference>,
    fields: Vec<FieldView>,
    /// Selectors named like one of the fields on a value whose type is
    /// unknown: uses the rows above may be missing.
    unresolved_selector_count: usize,
}

#[derive(Debug, Serialize)]
struct FileCohesion {
    file: String,
    method_count: usize,
    lcom4: usize,
}

#[derive(Debug, Serialize)]
struct ConfinedFields {
    file: String,
    fields: Vec<String>,
    functions: Vec<String>,
}

#[derive(Debug, Serialize)]
struct FieldCluster {
    fields: Vec<String>,
    functions: Vec<String>,
    files: Vec<String>,
}

/// A field holding a type that itself holds this one.
#[derive(Debug, Serialize)]
struct BackReference {
    field: String,
    type_name: String,
    /// The other type's fields that hold this one.
    held_by: Vec<String>,
    function_count: usize,
}

#[derive(Debug, Serialize)]
struct FieldView {
    name: String,
    role: &'static str,
    /// Files using the field outside construction.
    files: Vec<String>,
    /// Functions using it outside construction.
    functions: Vec<FieldUse>,
    /// Functions that only build the value with it.
    constructors: Vec<String>,
    /// Test functions touching it, counted apart from the rest.
    test_function_count: usize,
}

#[derive(Debug, Serialize)]
struct FieldUse {
    name: String,
    file: String,
    line: usize,
    reads: bool,
    writes: bool,
}

impl TypeReport {
    pub(super) fn build(
        filter: &FilterConfig,
        roots: &AnalyzeRoots,
    ) -> Result<Self, AnalyzerError> {
        let tests = filter.path_filter().compile(roots.base())?;
        let crates = Mutex::new(CrateNameCache::new());
        let scan = filter.collect_per_file(roots, |file| {
            // Under `--only-tests` the test code is the subject, so it is
            // not set apart.
            let path_is_test = tests.is_test_path(&file.path);
            scan_file(filter, roots.base(), file, path_is_test, &crates).map(Some)
        })?;
        let parsed = scan.reports.len();
        let files: Vec<StateFile> = scan.reports.into_iter().flatten().collect();
        let unsupported_file_count = parsed - files.len();
        let joined = join(&files);
        let mut types: Vec<TypeView> = joined
            .iter()
            .filter(|ty| !ty.decl.is_test && !ty.decl.fields.is_empty())
            .filter(|ty| is_changed(ty, &files))
            .map(|ty| TypeView::new(ty, &files, &joined))
            .collect();
        types.sort_by(|a, b| {
            let width = |ty: &TypeView| ty.field_count + ty.method_count;
            width(b)
                .cmp(&width(a))
                .then_with(|| b.field_count.cmp(&a.field_count))
                .then_with(|| a.name.cmp(&b.name))
        });
        Ok(Self {
            root: roots.display(),
            scanned_file_count: scan.scanned_file_count,
            unsupported_file_count,
            type_count: types.len(),
            types,
        })
    }
}

/// Facts of one file, or `None` for a language without them.
fn scan_file(
    filter: &FilterConfig,
    root: &Path,
    file: &SourceFile,
    path_is_test: bool,
    crates: &Mutex<CrateNameCache>,
) -> Result<Option<StateFile>, AnalyzerError> {
    let (lang, source) = read_source(&file.path)?;
    let state_lang = match lang {
        SourceLang::Go => StateLang::Go,
        SourceLang::Rust => StateLang::Rust,
        SourceLang::Python | SourceLang::TypeScript(_) | SourceLang::Quint => return Ok(None),
    };
    let crate_info = (state_lang == StateLang::Rust).then(|| {
        let mut cache = crates.lock().unwrap_or_else(PoisonError::into_inner);
        cache.lookup(&file.path)
    });
    let module = module_path_for(root, file, lang, crate_info.as_ref(), &source);
    let (mut facts, go_facts) = match state_lang {
        StateLang::Go => lens_golang::extract_type_state_with_module(&source, &module)
            .map(|(facts, go)| (facts, Some(go)))
            .map_err(|error| AnalyzerError::Parse(Box::new(error)))?,
        StateLang::Rust => lens_rust::extract_type_state_with_module(&source, &module)
            .map(|facts| (facts, None))
            .map_err(|error| AnalyzerError::Parse(Box::new(error)))?,
    };
    let is_test = |own: bool| !filter.only_tests() && (own || path_is_test);
    for ty in &mut facts.types {
        ty.is_test = is_test(ty.is_test);
    }
    for function in &mut facts.functions {
        function.is_test = is_test(function.is_test);
    }
    if filter.exclude_tests() {
        facts.functions.retain(|function| !function.is_test);
    }
    let gate = filter.diff_scope();
    let ranges = changed_line_ranges(&file.path, gate);
    let changed = |start, end| !gate.is_enabled() || overlaps_any(start, end, &ranges);
    Ok(Some(StateFile {
        display_path: file.display_path.clone(),
        module,
        lang: state_lang,
        types_changed: facts
            .types
            .iter()
            .map(|ty| changed(ty.start_line, ty.end_line))
            .collect(),
        functions_changed: facts
            .functions
            .iter()
            .map(|function| changed(function.start_line, function.end_line))
            .collect(),
        facts,
        go_facts,
    }))
}

/// Whether the diff gate touches the declaration, a method, or any
/// function using a field.
fn is_changed(ty: &TypeState<'_>, files: &[StateFile]) -> bool {
    let file = &files[ty.file];
    let declared = file
        .facts
        .types
        .iter()
        .zip(&file.types_changed)
        .any(|(decl, changed)| std::ptr::eq(decl, ty.decl) && *changed);
    let users = ty.usage.iter().flat_map(BTreeMap::keys);
    declared
        || ty
            .methods
            .iter()
            .chain(users)
            .any(|&(file, function)| files[file].functions_changed[function])
}

impl TypeView {
    fn new(ty: &TypeState<'_>, files: &[StateFile], all: &[TypeState<'_>]) -> Self {
        let names = Names { ty, files };
        let decl_file = &files[ty.file];
        let methods: Vec<FunctionId> = ty
            .methods
            .iter()
            .copied()
            .filter(|&(file, function)| !files[file].facts.functions[function].is_test)
            .collect();
        let mut type_files: BTreeSet<usize> = methods.iter().map(|id| id.0).collect();
        type_files.insert(ty.file);
        let short = last_segment(&ty.decl.qualified_name);
        let keyword = match decl_file.lang {
            StateLang::Go => "type",
            StateLang::Rust => "struct",
        };
        let fields: Vec<FieldView> = (0..ty.decl.fields.len())
            .map(|field| names.field_view(field))
            .collect();
        let lock_count = ty
            .decl
            .fields
            .iter()
            .filter(|field| field.role != FieldRole::State)
            .count();
        let (lcom4, lcom4_by_file) = names.lcom4(&methods);
        Self {
            name: ty.decl.qualified_name.clone(),
            label: format!("{keyword} {short}"),
            file: decl_file.display_path.clone(),
            start_line: ty.decl.start_line,
            end_line: ty.decl.end_line,
            field_count: fields.len(),
            method_count: methods.len(),
            lock_count,
            file_count: type_files.len(),
            lcom4,
            lcom4_by_file,
            confined: names.confined(),
            clusters: names.clusters(),
            back_references: names.back_references(all),
            fields,
            unresolved_selector_count: ty.unresolved_selectors,
        }
    }
}

/// Reads one type's usage as names and paths.
struct Names<'a> {
    ty: &'a TypeState<'a>,
    files: &'a [StateFile],
}

impl Names<'_> {
    fn path(&self, id: FunctionId) -> &str {
        &self.files[id.0].display_path
    }

    /// The function's name as read next to this type: a method of the
    /// type by its bare name, anything else with its owner.
    fn function(&self, id: FunctionId) -> String {
        let function = &self.files[id.0].facts.functions[id.1];
        let qualified = function.qualified_name.as_str();
        let own = qualified
            .strip_prefix(self.ty.decl.qualified_name.as_str())
            .and_then(|rest| rest.strip_prefix("::"));
        own.or_else(|| {
            qualified
                .strip_prefix(self.files[id.0].module.as_str())
                .and_then(|rest| rest.strip_prefix("::"))
        })
        .unwrap_or(qualified)
        .to_owned()
    }

    fn is_test(&self, id: FunctionId) -> bool {
        self.files[id.0].facts.functions[id.1].is_test
    }

    /// Production functions using `field` beyond construction.
    fn users(&self, field: usize) -> impl Iterator<Item = (FunctionId, Usage)> + '_ {
        self.ty.usage[field]
            .iter()
            .map(|(id, usage)| (*id, *usage))
            .filter(|(id, usage)| usage.uses_state() && !self.is_test(*id))
    }

    /// Fields that carry state, by index: all but bare locks.
    fn state_fields(&self) -> impl Iterator<Item = usize> + '_ {
        let fields = self.ty.decl.fields.iter().enumerate();
        fields
            .filter(|(_, field)| field.role != FieldRole::Lock)
            .map(|(index, _)| index)
    }

    fn field_name(&self, field: usize) -> String {
        self.ty.decl.fields[field].name.clone()
    }

    fn field_view(&self, field: usize) -> FieldView {
        let functions: Vec<FieldUse> = self
            .users(field)
            .map(|(id, usage)| FieldUse {
                name: self.function(id),
                file: self.path(id).to_owned(),
                line: self.files[id.0].facts.functions[id.1].start_line,
                reads: usage.reads,
                writes: usage.writes,
            })
            .collect();
        let touching = &self.ty.usage[field];
        FieldView {
            name: self.field_name(field),
            role: match self.ty.decl.fields[field].role {
                FieldRole::State => "state",
                FieldRole::Lock => "lock",
                FieldRole::LockedState => "locked-state",
            },
            files: sorted(functions.iter().map(|function| function.file.clone())),
            functions,
            constructors: touching
                .iter()
                .filter(|(id, usage)| !usage.uses_state() && !self.is_test(**id))
                .map(|(id, _)| self.function(*id))
                .collect(),
            test_function_count: touching.keys().filter(|id| self.is_test(**id)).count(),
        }
    }

    /// Type-wide LCOM4, then the same methods scored file by file.
    fn lcom4(&self, methods: &[FunctionId]) -> (usize, Vec<FileCohesion>) {
        let score = |ids: &[FunctionId]| {
            let functions = |id: &FunctionId| &self.files[id.0].facts.functions[id.1];
            let siblings: HashSet<String> = ids
                .iter()
                .map(|id| last_segment(&functions(id).qualified_name).to_owned())
                .collect();
            let entries = ids
                .iter()
                .map(|id| method_cohesion(self.ty, *id, functions(id), &siblings))
                .collect();
            CohesionUnit::build(CohesionUnitKind::Inherent, "", 0, 0, entries).lcom4
        };
        let mut by_file: BTreeMap<usize, Vec<FunctionId>> = BTreeMap::new();
        for id in methods {
            by_file.entry(id.0).or_default().push(*id);
        }
        let by_file = by_file
            .into_iter()
            .map(|(file, ids)| FileCohesion {
                file: self.files[file].display_path.clone(),
                method_count: ids.len(),
                lcom4: score(&ids),
            })
            .collect();
        (score(methods), by_file)
    }

    fn confined(&self) -> Vec<ConfinedFields> {
        let mut by_file: BTreeMap<usize, (Vec<usize>, BTreeSet<FunctionId>)> = BTreeMap::new();
        let mut using_files = BTreeSet::new();
        for field in self.state_fields() {
            let users: BTreeSet<FunctionId> = self.users(field).map(|(id, _)| id).collect();
            let files: BTreeSet<usize> = users.iter().map(|id| id.0).collect();
            if let (Some(&file), 1) = (files.first(), files.len()) {
                let entry = by_file.entry(file).or_default();
                entry.0.push(field);
                entry.1.extend(users);
            }
            using_files.extend(files);
        }
        if using_files.len() < 2 {
            return Vec::new();
        }
        by_file
            .into_iter()
            .map(|(file, (fields, users))| ConfinedFields {
                file: self.files[file].display_path.clone(),
                fields: fields.into_iter().map(|f| self.field_name(f)).collect(),
                functions: users.into_iter().map(|id| self.function(id)).collect(),
            })
            .collect()
    }

    /// Connected components of functions sharing a state field, calls
    /// left out: a shared helper method does not make two groups of state
    /// one.
    fn clusters(&self) -> Vec<FieldCluster> {
        let mut by_function: BTreeMap<FunctionId, Vec<usize>> = BTreeMap::new();
        for field in self.state_fields() {
            for (id, _) in self.users(field) {
                by_function.entry(id).or_default().push(field);
            }
        }
        let users: Vec<(FunctionId, Vec<usize>)> = by_function.into_iter().collect();
        let entries: Vec<MethodCohesion> = users
            .iter()
            .map(|(_, fields)| {
                let fields = fields.iter().map(|f| self.field_name(*f)).collect();
                MethodCohesion::new("", 0, 0, fields, Vec::new())
            })
            .collect();
        let mut clusters: Vec<FieldCluster> = compute_components(&entries)
            .into_iter()
            .map(|component| {
                let members = component.iter().map(|&index| &users[index]);
                let fields: BTreeSet<usize> = members
                    .clone()
                    .flat_map(|(_, fields)| fields.iter().copied())
                    .collect();
                FieldCluster {
                    fields: fields.into_iter().map(|f| self.field_name(f)).collect(),
                    functions: members.clone().map(|(id, _)| self.function(*id)).collect(),
                    files: sorted(members.map(|(id, _)| self.path(*id).to_owned())),
                }
            })
            .collect();
        clusters.sort_by(|a, b| {
            let by_size = b.fields.len().cmp(&a.fields.len());
            by_size.then_with(|| a.fields.cmp(&b.fields))
        });
        clusters
    }

    fn back_references(&self, all: &[TypeState<'_>]) -> Vec<BackReference> {
        let is_self = |index: usize| std::ptr::eq(all[index].decl, self.ty.decl);
        let mut out = Vec::new();
        for (field, held) in self.ty.holds.iter().enumerate() {
            for other in held.iter().copied().filter(|&index| !is_self(index)) {
                let other = &all[other];
                let held_by: Vec<String> = other
                    .decl
                    .fields
                    .iter()
                    .zip(&other.holds)
                    .filter(|(_, held)| held.iter().any(|&index| is_self(index)))
                    .map(|(field, _)| field.name.clone())
                    .collect();
                if !held_by.is_empty() {
                    out.push(BackReference {
                        field: self.field_name(field),
                        type_name: other.decl.qualified_name.clone(),
                        held_by,
                        function_count: self.users(field).count(),
                    });
                }
            }
        }
        out
    }
}

fn sorted(names: impl Iterator<Item = String>) -> Vec<String> {
    names.collect::<BTreeSet<_>>().into_iter().collect()
}

/// One `type` JSONL record per struct.
pub(super) fn records(report: &Value, sink: &mut JsonlSink) -> Result<(), AnalyzerError> {
    sink.push_all("type", None, &report["types"], &[])
}

impl TypeReport {
    pub(super) fn render_markdown(
        &self,
        top: Option<usize>,
        min_score: Option<usize>,
        min_fields: Option<usize>,
    ) -> String {
        let limit = top.unwrap_or(DEFAULT_TOP);
        let min_score = min_score.unwrap_or(0);
        let min_fields = min_fields.unwrap_or(DEFAULT_MIN_FIELDS);
        let mut out = format!(
            "# Type state report: {} ({} file(s) scanned, {} type(s))\n",
            self.root, self.scanned_file_count, self.type_count
        );
        if self.unsupported_file_count > 0 {
            let _ = writeln!(
                out,
                "\n{} file(s) not read: `--by-type` covers Go and Rust.",
                self.unsupported_file_count
            );
        }
        let rows: Vec<&TypeView> = self
            .types
            .iter()
            .filter(|ty| ty.field_count >= min_fields && ty.lcom4 >= min_score)
            .collect();
        let _ = writeln!(out, "\n## Top {limit} by width (fields >= {min_fields})");
        if rows.is_empty() {
            out.push_str("\n_No types at or above the floor._\n");
            return out;
        }
        out.push_str(
            "\nConfined fields and separate clusters are extraction candidates, not verdicts. \
             Construction and tests are not counted as use.\n\n",
        );
        let shown = rows.len().min(limit);
        for row in &rows[..shown] {
            row.render(&mut out);
        }
        render_overflow_in(
            &mut out,
            rows.len(),
            shown,
            "type(s)",
            rows[shown..].iter().map(|row| row.file.as_str()),
        );
        out
    }
}

impl TypeView {
    fn render(&self, out: &mut String) {
        let locks = match self.lock_count {
            0 => String::new(),
            count => format!(" ({count} lock(s))"),
        };
        let _ = write!(
            out,
            "- {}:{} (L{}-{}) — {} field(s){locks}, {} method(s), {} file(s), LCOM4 = {}",
            self.file,
            self.label,
            self.start_line,
            self.end_line,
            self.field_count,
            self.method_count,
            self.file_count,
            self.lcom4,
        );
        if self.lcom4_by_file.len() > 1 {
            let scores: Vec<String> = self
                .lcom4_by_file
                .iter()
                .take(LIST_CAP)
                .map(|file| file.lcom4.to_string())
                .collect();
            let _ = write!(out, " (per file {})", scores.join(" / "));
        }
        out.push('\n');
        let mut confined: Vec<&ConfinedFields> = self.confined.iter().collect();
        confined.sort_by_key(|group| std::cmp::Reverse(group.fields.len()));
        render_groups(out, "confined group(s)", &confined, |group| {
            let label = format!("confined to {}", group.file);
            (label, &group.fields, &group.functions)
        });
        self.render_clusters(out);
        self.render_shared(out);
        for back in &self.back_references {
            let _ = writeln!(
                out,
                "  - back-reference: `{}` holds {}, which holds this type in {} ({} function(s) go through it)",
                back.field,
                back.type_name,
                render_backticked_list(&back.held_by, LIST_CAP),
                back.function_count,
            );
        }
        self.render_caveats(out);
    }

    /// Clusters, unless there is only one or the confined rows already
    /// show the same fields.
    fn render_clusters(&self, out: &mut String) {
        if self.clusters.len() < 2 {
            return;
        }
        let confined = |cluster: &FieldCluster| {
            self.confined
                .iter()
                .any(|group| group.fields == cluster.fields)
        };
        let clusters: Vec<&FieldCluster> = self
            .clusters
            .iter()
            .filter(|cluster| !confined(cluster))
            .collect();
        render_groups(out, "cluster(s)", &clusters, |cluster| {
            ("cluster".to_owned(), &cluster.fields, &cluster.functions)
        });
    }

    /// The fields several files use: what a split has to share.
    fn render_shared(&self, out: &mut String) {
        let mut shared: Vec<&FieldView> = self
            .fields
            .iter()
            .filter(|field| field.files.len() > 1)
            .collect();
        shared.sort_by_key(|field| std::cmp::Reverse(field.functions.len()));
        if shared.is_empty() {
            return;
        }
        let listed: Vec<String> = shared
            .iter()
            .take(LIST_CAP)
            .map(|field| {
                format!(
                    "`{}` ({} fn, {} files)",
                    field.name,
                    field.functions.len(),
                    field.files.len()
                )
            })
            .collect();
        let _ = write!(out, "  - shared: {}", listed.join(", "));
        if shared.len() > LIST_CAP {
            let _ = write!(out, " +{} more", shared.len() - LIST_CAP);
        }
        out.push('\n');
    }

    fn render_caveats(&self, out: &mut String) {
        let unused: Vec<String> = self
            .fields
            .iter()
            .filter(|field| field.functions.is_empty())
            .map(|field| field.name.clone())
            .collect();
        if !unused.is_empty() {
            let _ = writeln!(
                out,
                "  - no use seen outside construction and tests: {}",
                render_backticked_list(&unused, LIST_CAP),
            );
        }
        if self.unresolved_selector_count > 0 {
            let _ = writeln!(
                out,
                "  - {} selector(s) with these field names on values of unknown type",
                self.unresolved_selector_count,
            );
        }
    }
}

/// One `<label>: <fields> <- <functions>` line per group, capped.
fn render_groups<T>(
    out: &mut String,
    unit: &str,
    groups: &[&T],
    parts: impl Fn(&T) -> (String, &Vec<String>, &Vec<String>),
) {
    for group in groups.iter().take(LIST_CAP) {
        let (label, fields, functions) = parts(group);
        let _ = writeln!(
            out,
            "  - {label}: {} <- {}",
            render_backticked_list(fields, LIST_CAP),
            render_backticked_list(functions, LIST_CAP),
        );
    }
    if groups.len() > LIST_CAP {
        let _ = writeln!(out, "  - +{} more {unit}", groups.len() - LIST_CAP);
    }
}
