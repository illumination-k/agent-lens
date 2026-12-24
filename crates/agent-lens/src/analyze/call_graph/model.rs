//! Shared data model for the function call graph substrate.
//!
//! These types are the crate-internal currency between the graph
//! builder ([`super::CallGraph`]), the symbol resolver
//! ([`super::resolve::Resolver`]), and every analyzer that consumes
//! the graph. They double as the serialized report shapes for
//! `analyze graph`, so field names and ordering here are
//! part of the JSON schema.

use lens_domain::{
    ArgumentShape, BuiltinFunctionNames, FunctionShape, InertAttributeNames, OwnerKind, SyntaxFact,
    UbiquitousMethodNames, VisibilityShape,
};
use lens_rust::ReExportScope;
use serde::Serialize;

/// One function definition in the call graph.
#[derive(Debug, Clone, Serialize)]
pub(crate) struct CallGraphNode {
    pub(crate) id: String,
    pub(crate) name: String,
    pub(crate) qualified_name: String,
    pub(crate) file: String,
    pub(crate) module: String,
    pub(crate) impl_owner: Option<String>,
    /// What kind of owner `impl_owner` names, where the adapter says.
    /// The distinction reachability analysis needs is trait dispatch: a
    /// method of a trait `impl` (or a trait's own default body) can be
    /// called through the trait without any call site naming it. Kept
    /// out of the serialized graph until an analyzer reports it.
    #[serde(skip)]
    pub(crate) owner_kind: Option<OwnerKind>,
    pub(crate) start_line: usize,
    pub(crate) end_line: usize,
    pub(crate) is_test: bool,
    /// Syntactic visibility. Correct for Rust and Go; `Unknown` for
    /// TypeScript and Python until their adapters extract export
    /// status.
    pub(crate) visibility: NodeVisibility,
    /// Declared parameter slots, when the adapter extracted a
    /// signature (currently Go). Read by the visibility analyzer to
    /// match methods against interface method sets by arity; kept out
    /// of the serialized graph until an analyzer reports it.
    #[serde(skip)]
    pub(crate) param_count: Option<usize>,
    /// Declared parameter names, one entry per slot in position order,
    /// when the adapter extracted a signature. A slot with no single
    /// binding name (an unnamed Go slot, a TS destructuring pattern) is
    /// `None`. Read by the parameters analyzer to line call-site
    /// arguments up against slots; kept out of the serialized graph.
    #[serde(skip)]
    pub(crate) param_names: Option<Vec<Option<String>>>,
    /// Whether the function takes a syntactic receiver (`self`, a Go
    /// method receiver) that is *not* one of its parameter slots.
    /// `None` when the adapter's signature does not say. A path call to
    /// such a function passes the receiver as its first argument, which
    /// the parameters analyzer must skip before lining positions up.
    #[serde(skip)]
    pub(crate) has_receiver: Option<bool>,
    /// Non-doc annotations on the declaration (`no_mangle`,
    /// `tokio::main`, `go:linkname`), or `None` where the adapter does
    /// not extract them — which reachability analysis must read as "an
    /// entry marker may be hiding here". Kept out of the serialized
    /// graph until an analyzer reports it.
    #[serde(skip)]
    pub(crate) attributes: Option<Vec<String>>,
    pub(crate) weights: NodeWeights,
    /// Per-node counts of outgoing call sites by resolution outcome.
    /// Non-resolved edges carry no target endpoint to tag, so this is
    /// the per-node confidence signal: a node with many unresolved
    /// outgoing calls has an undercounted fan-out.
    pub(crate) outgoing_calls: ResolutionCallCounts,
    /// Body facts only the delegation analyzer reads. Absent — and
    /// omitted from JSON — unless the graph was built with
    /// [`super::CallGraphBuilder::with_delegation_facts`].
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) delegation: Option<DelegationFacts>,
}

/// What "this function only forwards" needs beyond the call edges: how
/// much body there is, whether the arguments are the parameters
/// untouched, and whether the doc already says the function is on its
/// way out.
///
/// Attached per node only on request because `pass_through` costs one
/// extra parse per file — every other analyzer would pay it for a fact
/// it never reads.
#[derive(Debug, Clone, Serialize)]
pub(crate) struct DelegationFacts {
    /// Top-level statements in the body. `None` means the adapter's
    /// body tree was not the statement block every adapter emits, i.e.
    /// "could not tell" rather than "no statements".
    pub(crate) statement_count: Option<usize>,
    /// The language's own thin-wrapper detector matched this function:
    /// after peeling trivial adapters the body is one forwarding call
    /// whose arguments are the parameters, passed straight through.
    pub(crate) pass_through: bool,
    /// The doc text says the function is deprecated. No adapter
    /// extracts deprecation *attributes* (`#[deprecated]`,
    /// `@deprecated`, `Deprecated:`), so the doc text is the v1
    /// approximation of that exemption.
    pub(crate) deprecated_doc: bool,
}

/// Language-neutral projection of [`VisibilityShape`] for graph nodes.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub(crate) enum NodeVisibility {
    Public,
    Restricted,
    Private,
    Exported,
    Unexported,
    Unknown,
}

impl NodeVisibility {
    pub(crate) fn from_shape(fact: &SyntaxFact<VisibilityShape>) -> Self {
        match fact {
            SyntaxFact::Known(VisibilityShape::Public) => Self::Public,
            SyntaxFact::Known(VisibilityShape::Restricted(_)) => Self::Restricted,
            SyntaxFact::Known(VisibilityShape::Private) => Self::Private,
            SyntaxFact::Known(VisibilityShape::Exported) => Self::Exported,
            SyntaxFact::Known(VisibilityShape::Unexported) => Self::Unexported,
            SyntaxFact::Unknown => Self::Unknown,
        }
    }
}

#[derive(Debug, Clone, Default, Serialize)]
pub(crate) struct NodeWeights {
    pub(crate) incoming_call_count: usize,
    pub(crate) outgoing_call_count: usize,
    pub(crate) fan_in: usize,
    pub(crate) fan_out: usize,
    pub(crate) loc: usize,
    pub(crate) cyclomatic_complexity: Option<u32>,
    pub(crate) cognitive_complexity: Option<u32>,
    pub(crate) max_nesting: Option<u32>,
    pub(crate) maintainability_index: Option<f64>,
    pub(crate) halstead_volume: Option<f64>,
    pub(crate) total_time_ms: Option<f64>,
    pub(crate) self_time_ms: Option<f64>,
    pub(crate) error_count: Option<u64>,
}

/// One aggregated call edge. Edges group call sites that share the
/// same caller, target (or candidate set), callee name, and
/// resolution.
#[derive(Debug, Clone, Serialize)]
pub(crate) struct CallGraphEdge {
    pub(crate) from: Option<String>,
    pub(crate) to: Option<String>,
    pub(crate) callee_name: Option<String>,
    pub(crate) resolution: Resolution,
    /// Candidate target node ids for ambiguous edges. Empty (and
    /// omitted from JSON) for every other resolution.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub(crate) candidates: Vec<String>,
    /// Which resolver strategy produced `to` (or `candidates`).
    /// Absent for unresolved and anonymous edges. When grouped call
    /// sites reached the target through different strategies, the
    /// most direct one (the [`ResolutionMethod`] ordering) is kept.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) resolution_method: Option<ResolutionMethod>,
    pub(crate) call_count: usize,
    pub(crate) call_lines: Vec<usize>,
    pub(crate) weights: EdgeWeights,
    /// Per-call-site argument facts, one entry per site whose adapter
    /// extracted arguments. Empty — and absent from JSON — unless the
    /// graph was built with
    /// [`super::CallGraphBuilder::with_argument_facts`]; only the
    /// parameters analyzer reads it.
    #[serde(skip)]
    pub(crate) call_sites: Vec<CallSiteFacts>,
}

/// One call site's argument-level facts, kept per site because edge
/// aggregation would otherwise collapse the very thing the parameters
/// analyzer compares across sites.
#[derive(Debug, Clone)]
pub(crate) struct CallSiteFacts {
    pub(crate) line: usize,
    /// The call was written through a receiver expression
    /// (`obj.method(...)`), so the receiver is not in `arguments`.
    pub(crate) has_receiver_expression: bool,
    pub(crate) arguments: Vec<ArgumentShape>,
}

/// One place a function is named by path without being called: passed
/// as a value (`.map(fusion::key)`) or imported (`use fusion::key;`).
///
/// Exactly one of `to` and `candidates` is populated: `to` when the
/// path resolved to one node, `candidates` when the resolver could not
/// decide between several.
#[derive(Debug, Clone)]
pub(crate) struct ValueReference {
    /// Node id of the function the reference is written in. `None` at
    /// module scope, where a `use` declaration sits.
    pub(crate) from: Option<String>,
    /// Lexical module the reference is written in.
    pub(crate) module: String,
    pub(crate) to: Option<String>,
    pub(crate) candidates: Vec<String>,
    /// For a leaf of a `use` declared with a visibility: the scope the
    /// re-export hands the name out to. The named item must be at least
    /// that visible, or the declaration itself does not compile.
    pub(crate) re_export: Option<ReExportScope>,
}

#[derive(Debug, Clone, Default, Serialize)]
pub(crate) struct EdgeWeights {
    pub(crate) call_count: usize,
    pub(crate) total_transition_time_ms: Option<f64>,
    pub(crate) error_count: Option<u64>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Serialize)]
#[serde(rename_all = "snake_case")]
pub(crate) enum Resolution {
    Resolved,
    Unresolved,
    Ambiguous,
    Anonymous,
}

/// Provenance of a resolved or ambiguous edge: which heuristic the
/// resolver used to pick the target (or candidate set).
///
/// Declaration order doubles as the `Ord` ranking, most direct
/// strategy first; edge aggregation keeps the minimum.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Serialize)]
#[serde(rename_all = "snake_case")]
pub(crate) enum ResolutionMethod {
    /// The Go type checker named the callee of a statically dispatched
    /// call — see [`super::go_callgraph`].
    TypeChecked,
    /// The adapter bound the callee's name semantically — to a
    /// declaration in scope or an import it resolved to a file — and
    /// that declaration is a graph node. No name matching involved.
    Binding,
    /// The Go toolchain's flow analysis found every callee a dynamically
    /// dispatched call (an interface method, a function value) can reach
    /// within the program it loaded.
    TypeFlow,
    /// Matched a lexical candidate path (absolute, `self::`/`super::`,
    /// `Self::`, imports/aliases, glob imports) against a qualified name.
    Lexical,
    /// `self.method()` resolved to `Owner::method` in the caller's
    /// module.
    SelfMethod,
    /// Fallback match on the last path segment of the callee name.
    LastSegment,
    /// Last-segment candidates narrowed by a multi-segment callee path
    /// suffix (e.g. `Foo::new` on a type no import in scope names).
    PathSuffix,
    /// Last-segment candidates narrowed to the caller's crate.
    CrateNarrowed,
}

impl ResolutionMethod {
    /// Whether the resolver reached the target through a name fallback
    /// (last segment, path suffix, crate narrowing) rather than a
    /// semantic binding, lexical path, or `self`-method match. Callers
    /// treat these edges' attribution as heuristic.
    pub(crate) fn is_name_fallback(self) -> bool {
        matches!(
            self,
            Self::LastSegment | Self::PathSuffix | Self::CrateNarrowed
        )
    }
}

/// Call-site counts bucketed by resolution outcome. Used per node
/// (outgoing sites) and per module (graph-confidence summary).
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize)]
pub(crate) struct ResolutionCallCounts {
    pub(crate) resolved_call_count: usize,
    pub(crate) unresolved_call_count: usize,
    pub(crate) ambiguous_call_count: usize,
    pub(crate) anonymous_call_count: usize,
}

impl ResolutionCallCounts {
    pub(crate) fn record(&mut self, resolution: Resolution, call_count: usize) {
        match resolution {
            Resolution::Resolved => self.resolved_call_count += call_count,
            Resolution::Unresolved => self.unresolved_call_count += call_count,
            Resolution::Ambiguous => self.ambiguous_call_count += call_count,
            Resolution::Anonymous => self.anonymous_call_count += call_count,
        }
    }

    pub(crate) fn total(&self) -> usize {
        self.resolved_call_count
            + self.unresolved_call_count
            + self.ambiguous_call_count
            + self.anonymous_call_count
    }
}

/// Graph-confidence calibration for one module: how many of its call
/// sites resolved. Downstream reports cite this to bound their claims
/// ("this module's edges are 40% unresolved — treat results as lower
/// bounds").
#[derive(Debug, Clone, Serialize)]
pub(crate) struct ModuleResolutionSummary {
    pub(crate) module: String,
    #[serde(flatten)]
    pub(crate) calls: ResolutionCallCounts,
    pub(crate) total_call_count: usize,
}

/// Stable node id: `file:Owner::name:start_line`.
pub(crate) fn node_id(file: &str, f: &FunctionShape) -> String {
    format!("{}:{}:{}", file, node_local_name(f), f.span.start_line)
}

/// File-local display name used in node ids and complexity matching:
/// `Owner::name` for methods, bare `name` otherwise.
pub(crate) fn node_local_name(f: &FunctionShape) -> String {
    f.owner
        .known_value()
        .and_then(|owner| owner.as_ref())
        .map_or_else(
            || f.display_name.clone(),
            |owner| format!("{}::{}", owner.display_name, f.display_name),
        )
}

pub(crate) fn name_last_segment(name: &str) -> &str {
    name.rsplit_once("::").map_or(name, |(_, last)| last)
}

/// Source language of one graph input file. Selects the per-language
/// conventions the shared pipeline cannot infer from the shapes alone.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum GraphLanguage {
    Rust,
    TypeScript,
    Python,
    Go,
}

impl GraphLanguage {
    pub(crate) fn label(self) -> &'static str {
        match self {
            Self::Rust => "rust",
            Self::TypeScript => "typescript",
            Self::Python => "python",
            Self::Go => "go",
        }
    }

    /// Method names whose presence in the workspace is no evidence that
    /// a receiver call targets them, owned by each language adapter so
    /// the conventions stay next to the grammar that produced them. See
    /// [`super::resolve::Resolver::resolve`] for where this gates
    /// resolution.
    pub(crate) fn ubiquitous_method_names(self) -> UbiquitousMethodNames {
        match self {
            Self::Rust => lens_rust::UBIQUITOUS_METHOD_NAMES,
            Self::TypeScript => lens_ts::UBIQUITOUS_METHOD_NAMES,
            Self::Python => lens_py::UBIQUITOUS_METHOD_NAMES,
            Self::Go => lens_golang::UBIQUITOUS_METHOD_NAMES,
        }
    }

    /// Whether a call's syntactic shape alone decides if it can reach a
    /// method or only a free function; `qualified_path` is whether a
    /// non-receiver call was written as a multi-segment path. In Go a
    /// bare `f()` never names a method (there is no implicit receiver)
    /// and `v.f()` on a value that is no import alias never names a
    /// package-level function, so the name fallback drops the other
    /// kind. Rust is the same except for paths: `rng.u8(..)` is never
    /// the free `fn u8` and a bare `u8(..)` never `Rng::u8`, but
    /// `Rng::u8` and `m::u8` share a shape. Python's module objects,
    /// TypeScript's object-literal members and namespaces keep the other
    /// languages out: there the same shape can reach either kind.
    pub(crate) fn call_shape_decides_owner(self, qualified_path: bool) -> bool {
        match self {
            Self::Go => true,
            Self::Rust => !qualified_path,
            Self::TypeScript | Self::Python => false,
        }
    }

    /// Names the language defines as bare-callable functions, owned by
    /// each adapter for the same reason as
    /// [`Self::ubiquitous_method_names`]. Consulted on the plain-call
    /// path, which the receiver table never reaches.
    pub(crate) fn builtin_function_names(self) -> BuiltinFunctionNames {
        match self {
            Self::Rust => lens_rust::BUILTIN_FUNCTION_NAMES,
            Self::TypeScript => lens_ts::BUILTIN_FUNCTION_NAMES,
            Self::Python => lens_py::BUILTIN_FUNCTION_NAMES,
            Self::Go => lens_golang::BUILTIN_FUNCTION_NAMES,
        }
    }

    /// Annotations that cannot make a definition reachable, owned by
    /// each adapter for the same reason as the two name tables above.
    /// Consulted by reachability analysis, which treats every other
    /// annotation as a caller it cannot see.
    pub(crate) fn inert_attribute_names(self) -> InertAttributeNames {
        match self {
            Self::Rust => lens_rust::INERT_ATTRIBUTE_NAMES,
            Self::TypeScript => lens_ts::INERT_ATTRIBUTE_NAMES,
            Self::Python => lens_py::INERT_ATTRIBUTE_NAMES,
            Self::Go => lens_golang::INERT_ATTRIBUTE_NAMES,
        }
    }
}

#[cfg(test)]
mod tests {
    use rstest::rstest;

    use super::ResolutionMethod;

    #[rstest]
    #[case::type_checked(ResolutionMethod::TypeChecked, false)]
    #[case::binding(ResolutionMethod::Binding, false)]
    #[case::type_flow(ResolutionMethod::TypeFlow, false)]
    #[case::lexical(ResolutionMethod::Lexical, false)]
    #[case::self_method(ResolutionMethod::SelfMethod, false)]
    #[case::last_segment(ResolutionMethod::LastSegment, true)]
    #[case::path_suffix(ResolutionMethod::PathSuffix, true)]
    #[case::crate_narrowed(ResolutionMethod::CrateNarrowed, true)]
    fn name_fallback_covers_the_name_matching_heuristics(
        #[case] method: ResolutionMethod,
        #[case] expected: bool,
    ) {
        assert_eq!(method.is_name_fallback(), expected);
    }
}
