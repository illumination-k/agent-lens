//! Read the type-checked call graph `golang.org/x/tools/cmd/callgraph`
//! prints, and join it onto the call sites of the scanned Go files.
//!
//! The Go adapter reads one file's syntax, so an interface method, a
//! function value, or a receiver whose type no declaration spells out is
//! resolved by name. The Go toolchain knows the types: its `callgraph`
//! command loads a module with `go/packages`, builds SSA, and prints one
//! row per possible callee through a caller-supplied template
//! ([`GO_CALLGRAPH_FORMAT`]). The command is run by the user, not from
//! here: it needs a buildable module and its dependencies.
//!
//! Rows are joined by position. A call site is the position `go/ssa`
//! gives it ([`CallPosition`]); a callee is the function declared at the
//! row's callee position under the row's callee name. The name check is
//! what catches a file edited since the rows were printed. A site no row
//! describes (dead code, a build-tagged file, a test when `-test` was
//! not given) keeps the syntactic resolution it had.

use std::collections::{BTreeMap, HashMap};
use std::path::{Path, PathBuf};
use std::sync::Arc;

use lens_domain::{CallPosition, CallShape, FunctionShape};
use tracing::warn;

use super::model::{GraphLanguage, ResolutionMethod, name_last_segment, node_id};
use super::resolve::ResolvedCall;
use super::{AnalysisIndex, AnalyzerError, FileGraphInput};

/// The `-format` template whose output [`GoCallgraph`] reads: call
/// position, `static` / `dynamic`, callee position, callee name.
pub(crate) const GO_CALLGRAPH_FORMAT: &str = r#"{{.Filename}}:{{.Line}}:{{.Column}}{{"\t"}}{{.Dynamic}}{{"\t"}}{{posn .Callee}}{{"\t"}}{{.Callee.Name}}"#;

/// Callee name → where functions of that name are declared.
type FunctionsByName<'a> = HashMap<&'a str, Vec<DeclaredFunction<'a>>>;

struct DeclaredFunction<'a> {
    file: &'a str,
    shape: &'a FunctionShape,
    included: bool,
}

/// One parsed `callgraph` output.
#[derive(Debug, Default)]
pub(crate) struct GoCallgraph {
    /// Caller file (canonical where it exists) → its call sites.
    sites: HashMap<Arc<Path>, HashMap<CallPosition, Vec<Callee>>>,
}

#[derive(Debug, PartialEq, Eq)]
struct Callee {
    dynamic: bool,
    /// `None` for a function with no source position (`-`).
    declared_at: Option<(Arc<Path>, usize)>,
    /// The bare function name, without type arguments.
    name: String,
}

/// What the toolchain says one call site can reach.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct TypedCallees {
    /// Node ids, sorted and distinct.
    targets: Vec<String>,
    /// The site also reaches something that is no graph node: the
    /// standard library, a closure, a function the test filter dropped.
    outside: bool,
    dynamic: bool,
    /// The site spells some other name than its callee's: it calls
    /// through a value (`f := s.String; f()`).
    through_value: bool,
}

impl TypedCallees {
    /// Whether the site's arguments line up with the callee's parameters.
    /// They need not through a value, which may have bound the receiver
    /// already.
    pub(crate) fn arguments_line_up(&self) -> bool {
        !self.through_value
    }

    /// One callee is a resolved edge; a dispatch with several, or with
    /// some outside the graph, is an ambiguous one over the callees that
    /// are nodes. A site that reaches no node is unresolved, whatever
    /// workspace function shares its name.
    pub(crate) fn resolve(&self, site: &CallShape) -> ResolvedCall {
        let method = if self.dynamic {
            ResolutionMethod::TypeFlow
        } else {
            ResolutionMethod::TypeChecked
        };
        match self.targets.as_slice() {
            [] if site.callee_name().is_none() => ResolvedCall::anonymous(),
            [] => ResolvedCall::unresolved(),
            [only] if !self.outside => ResolvedCall::resolved(only.clone(), method),
            several => ResolvedCall::ambiguous(several.to_vec(), method),
        }
    }
}

/// Index key of one parsed file; its own type so the typed table it
/// names is shared with no other fact.
#[derive(PartialEq, Eq, Hash)]
struct GoCallgraphKey(PathBuf);

impl GoCallgraph {
    /// Read `path`, once per run where an index is active.
    pub(crate) fn load(path: &Path) -> Result<Arc<Self>, AnalyzerError> {
        let read = || {
            let text = std::fs::read_to_string(path).map_err(|source| AnalyzerError::Io {
                path: path.to_path_buf(),
                source,
            })?;
            Self::parse(&text).map_err(|line| AnalyzerError::GoCallgraph {
                path: path.to_path_buf(),
                line,
            })
        };
        match AnalysisIndex::active() {
            Some(index) => index.memoize_typed(GoCallgraphKey(path.to_path_buf()), read),
            None => read().map(Arc::new),
        }
    }

    /// `Err` carries the 1-based number of the first malformed row.
    fn parse(text: &str) -> Result<Self, usize> {
        let mut out = Self::default();
        let mut files = CanonicalPaths::default();
        for (index, row) in text.lines().enumerate() {
            if row.is_empty() {
                continue;
            }
            let (site, callee) = parse_row(row, &mut files).ok_or(index + 1)?;
            // A synthetic call (a runtime hook, a package initializer)
            // has no position, so no source call site to describe.
            let Some((file, position)) = site else {
                continue;
            };
            let callees = out
                .sites
                .entry(file)
                .or_default()
                .entry(position)
                .or_default();
            // `-test` loads a package once more for its tests, which
            // prints each of its edges twice.
            if !callees.contains(&callee) {
                callees.push(callee);
            }
        }
        Ok(out)
    }

    /// Give every Go call site the rows describe its [`TypedCallees`].
    pub(crate) fn attach(&self, files: &mut [FileGraphInput]) {
        let joined = self.join(files);
        if let Some(warning) = joined.warning() {
            warn!("{warning}");
        }
        for (file, callees) in files.iter_mut().zip(joined.callees) {
            file.typed_callees = callees;
        }
    }

    fn join(&self, files: &[FileGraphInput]) -> Joined {
        let functions = functions_by_file(files);
        let mut joined = Joined::default();
        for file in files {
            let mut typed = BTreeMap::new();
            if file.language == GraphLanguage::Go {
                joined.go_files += 1;
                let sites = file
                    .canonical_path
                    .as_deref()
                    .and_then(|path| self.sites.get(path));
                for site in file.calls.iter() {
                    let Some(position) = site.position.known_value() else {
                        continue;
                    };
                    let Some(callees) = sites.and_then(|sites| sites.get(position)) else {
                        continue;
                    };
                    match typed_callees(site, callees, &functions) {
                        Some(found) => {
                            joined.matched += 1;
                            typed.insert(*position, found);
                        }
                        None => joined.stale += 1,
                    }
                }
            }
            joined.callees.push(typed);
        }
        joined
    }
}

#[derive(Default)]
struct Joined {
    /// Parallel to the joined files.
    callees: Vec<BTreeMap<CallPosition, TypedCallees>>,
    go_files: usize,
    matched: usize,
    stale: usize,
}

impl Joined {
    /// What the reader has to know about rows that did not join.
    fn warning(&self) -> Option<String> {
        if self.stale > 0 {
            Some(format!(
                "the Go callgraph names functions that are not where it says for {} call \
                 site(s), which are resolved by syntax instead: the sources changed since it \
                 was written",
                self.stale
            ))
        } else if self.go_files > 0 && self.matched == 0 {
            Some(
                "the Go callgraph describes no call site of the analyzed files; run \
                 `callgraph` in this checkout"
                    .to_owned(),
            )
        } else {
            None
        }
    }
}

fn functions_by_file(files: &[FileGraphInput]) -> HashMap<&Path, FunctionsByName<'_>> {
    let mut out: HashMap<&Path, FunctionsByName<'_>> = HashMap::new();
    for file in files {
        let Some(path) = file.canonical_path.as_deref() else {
            continue;
        };
        let by_name = out.entry(path).or_default();
        for (shape, &included) in file.functions.iter().zip(&file.included) {
            by_name
                .entry(shape.display_name.as_str())
                .or_default()
                .push(DeclaredFunction {
                    file: &file.file,
                    shape,
                    included,
                });
        }
    }
    out
}

/// Map a site's callees onto nodes; `None` when one of them is not
/// declared where its row says.
fn typed_callees(
    site: &CallShape,
    callees: &[Callee],
    functions: &HashMap<&Path, FunctionsByName<'_>>,
) -> Option<TypedCallees> {
    let mut targets = Vec::new();
    let mut outside = false;
    for callee in callees {
        let declared = callee
            .declared_at
            .as_ref()
            // A closure (`Run$1`) is no node of its own.
            .filter(|_| !callee.name.contains('$'))
            .and_then(|(path, line)| Some((functions.get(path.as_ref())?, *line)));
        let Some((by_name, line)) = declared else {
            outside = true;
            continue;
        };
        let function = by_name
            .get(callee.name.as_str())?
            .iter()
            .find(|f| f.shape.span.start_line <= line && line <= f.shape.span.end_line)?;
        if function.included {
            targets.push(node_id(function.file, function.shape));
        } else {
            outside = true;
        }
    }
    targets.sort_unstable();
    targets.dedup();
    Some(TypedCallees {
        targets,
        outside,
        dynamic: callees.iter().any(|callee| callee.dynamic),
        through_value: callees
            .iter()
            .any(|callee| site.callee_name().map(name_last_segment) != Some(callee.name.as_str())),
    })
}

type Site = Option<(Arc<Path>, CallPosition)>;

fn parse_row(row: &str, files: &mut CanonicalPaths) -> Option<(Site, Callee)> {
    let mut fields = row.split('\t');
    let (site, dispatch, declared_at, name) = (
        fields.next()?,
        fields.next()?,
        fields.next()?,
        fields.next()?,
    );
    if fields.next().is_some() {
        return None;
    }
    let dynamic = match dispatch {
        "static" => false,
        "dynamic" => true,
        _ => return None,
    };
    let (file, line, column) = parse_position(site)?;
    let site = (!file.is_empty()).then(|| (files.canonical(file), CallPosition { line, column }));
    let declared_at = match declared_at {
        "-" => None,
        position => {
            let (file, line, _) = parse_position(position)?;
            Some((files.canonical(file), line))
        }
    };
    // A generic instance prints its type arguments: `Map[int]`.
    let name = name.split('[').next().unwrap_or(name).to_owned();
    Some((
        site,
        Callee {
            dynamic,
            declared_at,
            name,
        },
    ))
}

/// `file:line:column`, split from the right: a file name may hold `:`.
fn parse_position(text: &str) -> Option<(&str, usize, usize)> {
    let mut parts = text.rsplitn(3, ':');
    let column = parts.next()?.parse().ok()?;
    let line = parts.next()?.parse().ok()?;
    Some((parts.next()?, line, column))
}

/// Each distinct file name's canonical path, looked up once: the rows
/// repeat a few thousand names over hundreds of thousands of lines.
#[derive(Default)]
struct CanonicalPaths(HashMap<String, Arc<Path>>);

impl CanonicalPaths {
    fn canonical(&mut self, file: &str) -> Arc<Path> {
        if let Some(path) = self.0.get(file) {
            return Arc::clone(path);
        }
        let path: Arc<Path> = std::fs::canonicalize(file)
            .unwrap_or_else(|_| PathBuf::from(file))
            .into();
        self.0.insert(file.to_owned(), Arc::clone(&path));
        path
    }
}

#[cfg(test)]
#[path = "go_callgraph_tests.rs"]
mod tests;
