//! On-demand analyzers that emit LLM-friendly context.
//!
//! Each submodule is one analyzer (cohesion, complexity, coupling,
//! communities, similarity, wrapper, hotspot, risk, co-change,
//! change-entropy, …) and is wired to a clap subcommand so typos surface
//! at parse time. Output is always written to stdout as JSON
//! by default; analyzers can opt in to a `--format md` mode for a more
//! compact human-readable summary.

pub(crate) mod call_graph;
mod cargo_meta;
pub mod cohesion;
pub mod communities;
pub mod complexity;
mod composite;
pub mod coupling;
mod crate_root;
pub mod cycles;
mod decl_graph;
pub mod delegation;
mod diff;
mod export_lang;
pub mod footprint;
mod format;
pub mod forwarding;
pub(crate) mod function_delta;
pub mod function_graph;
pub mod graph;
pub mod graph_query;
pub mod history;
pub mod hotspot;
pub mod hubs;
pub mod impact;
mod inbound_edges;
pub mod index;
pub mod jsonl;
pub mod layers;
mod module_graph;
pub(crate) mod module_label;
pub mod narrowable;
mod options;
pub mod parameters;
mod path_filter;
mod raw_references;
pub mod reach;
pub mod risk;
mod roots;
mod runner;
pub mod search;
mod signature_owner;
pub mod similarity;
pub mod single_impl;
pub mod single_use;
mod source_files;
mod span_references;
pub mod test_only;
pub mod test_redundancy;
mod type_state;
pub mod unreachable;
pub mod untested;
pub mod visibility;
pub mod wrapper;

use std::path::{Path, PathBuf};

use lens_domain::LanguageParser;

pub use cohesion::CohesionAnalyzer;
pub use communities::{CommunitiesAnalyzer, Granularity};
pub use complexity::ComplexityAnalyzer;
pub use coupling::{CouplingAnalyzer, CouplingGranularity};
pub use cycles::{CyclesAnalyzer, CyclesGranularity};
pub use delegation::DelegationAnalyzer;
pub use footprint::{DEFAULT_FOOTPRINT_DEPTH, FootprintAnalyzer, FootprintError};
pub use format::ConfidenceDeduper;
pub use forwarding::{ForwardingAnalyzer, ForwardingSection};
pub use function_graph::FunctionGraphAnalyzer;
pub use graph::{GraphAnalyzer, GraphOptions};
pub use graph_query::{
    DEFAULT_GRAPH_QUERY_DEPTH, DEFAULT_GRAPH_QUERY_LIMIT, GraphDirection, GraphQueryAnalyzer,
    GraphQueryKind,
};
pub use history::change_entropy::{ChangeEntropyAnalyzer, ChangeEntropyError, Period};
pub use history::co_change::{CoChangeAnalyzer, CoChangeError};
pub use history::hidden_coupling::{HiddenCouplingAnalyzer, HiddenCouplingError};
pub use history::ownership::{OwnershipAnalyzer, OwnershipError};
pub use hotspot::{HotspotAnalyzer, HotspotError};
pub use hubs::HubsAnalyzer;
pub use impact::{DEFAULT_IMPACT_DEPTH, ImpactAnalyzer};
pub use index::{AnalysisIndex, AnalysisIndexScope};
pub use layers::LayersAnalyzer;
pub use narrowable::{NarrowableAnalyzer, NarrowableSection};
pub use parameters::ParametersAnalyzer;
pub use reach::{ReachAnalyzer, ReachSection};
pub use risk::{RiskAnalyzer, RiskError};
pub use search::{DEFAULT_SEARCH_LIMIT, FuzzyMode, RankMode, SearchAnalyzer};

/// Backward-compatible alias for the unified [`CrateAnalyzerError`].
pub type CouplingAnalyzerError = CrateAnalyzerError;
pub use similarity::{
    DEFAULT_DRIFT_FLOOR as DEFAULT_SIMILARITY_DRIFT_FLOOR,
    DEFAULT_MIN_LINES as DEFAULT_SIMILARITY_MIN_LINES,
    DEFAULT_THRESHOLD as DEFAULT_SIMILARITY_THRESHOLD,
    DEFAULT_TYPE_MIN_LINES as DEFAULT_SIMILARITY_TYPE_MIN_LINES, PairKey, SimilarityAnalyzer,
    SimilarityMethod, SimilarityTarget,
};
pub use single_impl::SingleImplAnalyzer;
pub use single_use::SingleUseAnalyzer;
pub use test_only::TestOnlyAnalyzer;
pub use test_redundancy::TestRedundancyAnalyzer;
pub use unreachable::{Tier as UnreachableTier, UnreachableAnalyzer};
pub use untested::UntestedAnalyzer;
pub use visibility::VisibilityAnalyzer;
pub use wrapper::WrapperAnalyzer;

pub(crate) use composite::BundleSection;
pub use crate_root::resolve_crate_root;
pub(crate) use diff::overlaps_any;
pub use diff::{
    ChangedLines, DiffScope, LineRange, changed_line_ranges, parse_diff_range, validate_diff_range,
};
pub(crate) use format::format_optional_f64;
pub use path_filter::{AnalyzePathFilter, CompiledPathFilter, PathFilterError};
pub use roots::AnalyzeRoots;
pub use source_files::{FunctionSelection, read_source};
pub(crate) use source_files::{
    SourceFile, collect_source_files, scan_files_par, skip_file_error_if_walked,
};

/// Output format shared across analyzers.
///
/// Lives at the module root so every analyzer's `--format` flag
/// resolves to the same enum, both in clap and in the public API. The
/// `Deserialize` impl lets `agent-lens.toml` profiles name a format with
/// the same `json` / `md` spelling clap accepts.
#[derive(Debug, Clone, Copy, PartialEq, Eq, clap::ValueEnum, serde::Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum OutputFormat {
    /// One JSON report, carrying every metric.
    Json,
    /// A compact markdown summary, capped by `--top`.
    Md,
    /// One self-contained JSON object per finding, each opening with
    /// `analyzer`, `kind`, `file`, `line`, and `name`. Supported by
    /// the analyzers [`jsonl::SUPPORTED`] lists.
    Jsonl,
}

/// Source languages the analyzers know how to handle.
///
/// Centralising the extension → language mapping keeps every analyzer in
/// sync when a new language gets wired up; analyzers only need to add a
/// `match` arm for the new variant. The TypeScript variant carries a
/// [`lens_ts::Dialect`] so the same dispatch covers `.ts` / `.tsx` /
/// `.jsx` / `.js` / `.mjs` / `.cjs` / `.astro` without re-deriving it at every call
/// site.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum SourceLang {
    Rust,
    TypeScript(lens_ts::Dialect),
    Python,
    Go,
    Quint,
}

impl SourceLang {
    pub fn from_extension(ext: &str) -> Option<Self> {
        if ext == "rs" {
            return Some(Self::Rust);
        }
        if ext == "py" {
            return Some(Self::Python);
        }
        if ext == "go" {
            return Some(Self::Go);
        }
        if ext == "qnt" {
            return Some(Self::Quint);
        }
        lens_ts::Dialect::from_extension(ext).map(Self::TypeScript)
    }

    pub fn from_path(path: &Path) -> Option<Self> {
        path.extension()
            .and_then(|e| e.to_str())
            .and_then(Self::from_extension)
    }

    pub(crate) fn create_language_parser(&self) -> Box<dyn LanguageParser> {
        match self {
            Self::Rust => Box::new(lens_rust::RustParser::new()),
            Self::TypeScript(dialect) => {
                Box::new(lens_ts::TypeScriptParser::with_dialect(*dialect))
            }
            Self::Python => Box::new(lens_py::PythonParser::new()),
            Self::Go => Box::new(lens_golang::GoParser::new()),
            Self::Quint => Box::new(lens_quint::QuintParser::new()),
        }
    }
}

/// Dispatch the per-language lens extractor `$extract` for `$lang` over
/// `$source`, boxing each adapter's error type into the shared
/// `Box<dyn Error + Send + Sync>` currency. Every extractor family
/// (cohesion units, complexity units, wrapper findings, function shapes,
/// ...) exposes the same `lens_<lang>::$extract(source, args...)` shape —
/// TypeScript additionally takes its dialect right after the source — so
/// the analyzers and hook cores share this one dispatch instead of each
/// repeating the four-arm match. Trailing `$arg`s are forwarded to every
/// adapter.
macro_rules! dispatch_lens {
    ($lang:expr, $source:expr, $extract:ident $(, $arg:expr)* $(,)?) => {{
        type BoxedError = ::std::boxed::Box<dyn ::std::error::Error + Send + Sync>;
        match $lang {
            $crate::analyze::SourceLang::Rust => ::lens_rust::$extract($source $(, $arg)*)
                .map_err(|e| ::std::boxed::Box::new(e) as BoxedError),
            $crate::analyze::SourceLang::TypeScript(dialect) => {
                ::lens_ts::$extract($source, dialect $(, $arg)*)
                    .map_err(|e| ::std::boxed::Box::new(e) as BoxedError)
            }
            $crate::analyze::SourceLang::Python => ::lens_py::$extract($source $(, $arg)*)
                .map_err(|e| ::std::boxed::Box::new(e) as BoxedError),
            $crate::analyze::SourceLang::Go => ::lens_golang::$extract($source $(, $arg)*)
                .map_err(|e| ::std::boxed::Box::new(e) as BoxedError),
            $crate::analyze::SourceLang::Quint => ::lens_quint::$extract($source $(, $arg)*)
                .map_err(|e| ::std::boxed::Box::new(e) as BoxedError),
        }
    }};
}
pub(crate) use dispatch_lens;

pub(crate) fn relative_display_path(path: &Path, base: &Path) -> String {
    path.strip_prefix(base)
        .unwrap_or(path)
        .to_string_lossy()
        .replace('\\', "/")
}

/// Errors common to single-file analyzers (cohesion, complexity).
///
/// The module-graph analyzers carry extra variants (`UnsupportedRoot`,
/// `MissingMod`) and use the dedicated [`CrateAnalyzerError`] below
/// instead.
#[derive(Debug, thiserror::Error)]
pub enum AnalyzerError {
    #[error("failed to read {path:?}: {source}")]
    Io {
        path: PathBuf,
        #[source]
        source: std::io::Error,
    },
    #[error("path does not exist: {path:?}")]
    PathNotFound { path: PathBuf },
    #[error("unsupported file extension: {path:?}")]
    UnsupportedExtension { path: PathBuf },
    #[error("failed to parse source: {0}")]
    Parse(#[source] Box<dyn std::error::Error + Send + Sync>),
    #[error(
        "{path:?} line {line} is not a Go callgraph row; write the file with `callgraph -algo=vta -test -format '{format}' ./...`",
        format = call_graph::go_callgraph::GO_CALLGRAPH_FORMAT
    )]
    GoCallgraph { path: PathBuf, line: usize },
    #[error("failed to serialize report: {0}")]
    Serialize(#[from] serde_json::Error),
    #[error(
        "similarity scope is too broad: {candidate_pair_count} candidate pairs (eligible functions: {eligible_function_count}, theoretical max pairs: {theoretical_pair_count}, strategy: {strategy}, min_lines: {min_lines}) exceeds limit {max_candidate_pairs}; narrow the scope (path, --exclude, --diff-only, or raise --min-lines)"
    )]
    SimilarityScopeTooBroad {
        eligible_function_count: usize,
        theoretical_pair_count: u128,
        candidate_pair_count: usize,
        max_candidate_pairs: usize,
        min_lines: usize,
        strategy: &'static str,
    },
    /// A similarity score lives in `[0.0, 1.0]`, so a cut outside that
    /// range can never be crossed. Left unchecked it produces an empty
    /// report, which reads as "nothing similar here" — the opposite of
    /// what happened. Fail instead of answering a question that was not
    /// asked.
    #[error("{flag} must be within [0.0, 1.0]; got {value} — no similarity score can reach it")]
    SimilarityScoreOutOfRange { flag: &'static str, value: f64 },
    #[error(
        "--paired-by method is incompatible with --target types: a type definition has no owner::method split to key on; use --paired-by name"
    )]
    TypeTargetPairedByMethod,
    #[error(
        "--paired-by is incompatible with --target blocks: a statement window has no name to key siblings on; drop --paired-by to cluster blocks by similarity"
    )]
    BlockTargetPairedBy,
    #[error("{flag} does not apply to complexity --rollup: a rollup sums the whole analyzed tree")]
    ComplexityRollupOption { flag: &'static str },
    #[error("{flag} only applies to complexity --rollup (or --base)")]
    ComplexityRollupOnly { flag: &'static str },
    #[error("{flag} only applies to cohesion --by-type")]
    CohesionByTypeOnly { flag: &'static str },
    #[error("{flag} does not apply to cohesion --seams or --extract")]
    CohesionSeamOption { flag: &'static str },
    #[error("--allow only applies to hubs --movable")]
    HubsAllowOnly,
    #[error("--without only applies to cycles --granularity source-file")]
    CyclesWithoutOnly,
    #[error("{flag} {name:?} names no file and no declaration in the analyzed paths")]
    DeclarationNoMatch { flag: &'static str, name: String },
    #[error("this report reads Go and Rust only, and {root} holds neither")]
    SourceFileLanguage { root: String },
    #[error("cannot read base revision `{rev}`: {message}")]
    RollupBase { rev: String, message: String },
    #[error("{flag} does not apply to similarity --target {target}")]
    SimilarityTargetOption {
        flag: &'static str,
        target: &'static str,
    },
    #[error(transparent)]
    PathFilter(#[from] PathFilterError),
    #[error("invalid graph query: {message}")]
    InvalidQuery { message: String },
    /// A query with no alphanumeric run tokenizes to nothing and can
    /// never match. Reporting zero hits would read as "the corpus has
    /// nothing like this", which is a different — and wrong — answer.
    #[error("search query {query:?} contains no searchable term")]
    EmptySearchQuery { query: String },
    #[error(transparent)]
    UnsupportedFormat(#[from] jsonl::UnsupportedFormat),
}

/// Errors raised by analyzers that walk a Rust crate from a `.rs` root
/// (coupling, communities, …).
///
/// They reach into the same `lens_rust` extractor and surface the same
/// handful of failure modes.
#[derive(Debug, thiserror::Error)]
pub enum CrateAnalyzerError {
    #[error("failed to read {path:?}: {source}")]
    Io {
        path: PathBuf,
        #[source]
        source: std::io::Error,
    },
    #[error("failed to parse {path:?}: {source}")]
    Parse {
        path: PathBuf,
        #[source]
        source: Box<dyn std::error::Error + Send + Sync>,
    },
    /// The provided path exists but no language backend claims it: not a
    /// crate root, not an entry file, and a directory walk found nothing.
    #[error(
        "unsupported analysis root {path:?}; pass a Rust crate root (.rs file or a directory containing src/lib.rs or src/main.rs), a TS/JS entry file, a Python file/directory, a Go file/module directory, or a Quint file/directory"
    )]
    UnsupportedRoot { path: PathBuf },
    /// `mod foo;` was declared in a parent file but neither `foo.rs` nor
    /// `foo/mod.rs` could be found.
    #[error(
        "module `{parent}::{name}` declared but neither {name}.rs nor {name}/mod.rs found in {near:?}"
    )]
    MissingMod {
        parent: String,
        name: String,
        near: PathBuf,
    },
    #[error("failed to serialize report: {0}")]
    Serialize(#[from] serde_json::Error),
    #[error(transparent)]
    PathFilter(#[from] PathFilterError),
    /// The declaration graph behind `--granularity source-file`.
    #[error(transparent)]
    Declarations(#[from] Box<AnalyzerError>),
    #[error("--entry-glob selects module trees and does not apply to --granularity source-file")]
    EntryGlobSourceFile,
    #[error("--entry-glob requires {path:?} to be a directory")]
    EntryGlobBaseNotDir { path: PathBuf },
    #[error("invalid --entry-glob pattern {pattern:?}: {source}")]
    InvalidEntryGlob {
        pattern: String,
        #[source]
        source: globset::Error,
    },
    #[error("no files matched any --entry-glob pattern under {path:?}; patterns: {patterns:?}")]
    EntryGlobNoMatches {
        path: PathBuf,
        patterns: Vec<String>,
    },
    #[error(transparent)]
    UnsupportedFormat(#[from] jsonl::UnsupportedFormat),
}

impl From<lens_domain::CouplingError> for CrateAnalyzerError {
    fn from(value: lens_domain::CouplingError) -> Self {
        use lens_domain::CouplingError as Inner;
        match value {
            Inner::Io { path, source } => Self::Io { path, source },
            Inner::Parse { path, source } => Self::Parse { path, source },
            Inner::MissingMod { parent, name, near } => Self::MissingMod { parent, name, near },
            Inner::UnsupportedRoot { path, .. } => Self::UnsupportedRoot { path },
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::error::Error as _;
    use std::io;

    #[test]
    fn source_lang_from_extension_covers_ts_family() {
        for (ext, expected) in [
            ("ts", lens_ts::Dialect::Ts),
            ("tsx", lens_ts::Dialect::Tsx),
            ("mts", lens_ts::Dialect::Mts),
            ("cts", lens_ts::Dialect::Cts),
            ("js", lens_ts::Dialect::Js),
            ("jsx", lens_ts::Dialect::Jsx),
            ("mjs", lens_ts::Dialect::Mjs),
            ("cjs", lens_ts::Dialect::Cjs),
            ("astro", lens_ts::Dialect::Astro),
        ] {
            assert_eq!(
                SourceLang::from_extension(ext),
                Some(SourceLang::TypeScript(expected)),
                "extension {ext} should map to dialect {expected:?}",
            );
        }
    }

    #[test]
    fn source_lang_from_extension_keeps_other_languages() {
        assert_eq!(SourceLang::from_extension("rs"), Some(SourceLang::Rust));
        assert_eq!(SourceLang::from_extension("py"), Some(SourceLang::Python));
        assert_eq!(SourceLang::from_extension("go"), Some(SourceLang::Go));
        assert_eq!(SourceLang::from_extension("qnt"), Some(SourceLang::Quint));
        assert_eq!(SourceLang::from_extension("md"), None);
    }

    #[rstest::rstest]
    #[case::io(
        lens_domain::CouplingError::Io { path: "/p".into(), source: io::Error::other("x") },
        "Io",
    )]
    #[case::parse(
        lens_domain::CouplingError::parse("/p", io::Error::other("x")),
        "Parse"
    )]
    #[case::missing_mod(
        lens_domain::CouplingError::MissingMod {
            parent: "crate".into(),
            name: "m".into(),
            near: "/p".into(),
        },
        "MissingMod",
    )]
    #[case::unsupported_root(
        lens_domain::CouplingError::UnsupportedRoot { path: "/p".into(), expected: "a dir" },
        "UnsupportedRoot",
    )]
    fn coupling_error_maps_onto_the_same_variant(
        #[case] err: lens_domain::CouplingError,
        #[case] variant: &str,
    ) {
        let converted = format!("{:?}", CrateAnalyzerError::from(err));
        assert!(converted.starts_with(variant), "got {converted}");
    }

    #[test]
    fn analyzer_error_io_display_includes_path_and_source() {
        let err = AnalyzerError::Io {
            path: PathBuf::from("/tmp/nope.rs"),
            source: io::Error::new(io::ErrorKind::NotFound, "missing"),
        };
        let msg = err.to_string();
        assert!(msg.contains("/tmp/nope.rs"), "got {msg}");
        assert!(msg.contains("missing"), "got {msg}");
        assert!(msg.starts_with("failed to read"), "got {msg}");
    }

    #[test]
    fn analyzer_error_unsupported_extension_display_includes_path() {
        let err = AnalyzerError::UnsupportedExtension {
            path: PathBuf::from("/tmp/file.txt"),
        };
        let msg = err.to_string();
        assert!(msg.contains("/tmp/file.txt"), "got {msg}");
        assert!(msg.contains("unsupported file extension"), "got {msg}");
    }

    #[test]
    fn analyzer_error_parse_display_includes_inner() {
        let err = AnalyzerError::Parse(Box::<dyn std::error::Error + Send + Sync>::from(
            "boom".to_owned(),
        ));
        let msg = err.to_string();
        assert!(msg.contains("boom"), "got {msg}");
        assert!(msg.contains("parse"), "got {msg}");
    }

    #[test]
    fn analyzer_error_serialize_display_includes_inner() {
        let serde_err = serde_json::from_str::<serde_json::Value>("{invalid").unwrap_err();
        let err = AnalyzerError::Serialize(serde_err);
        let msg = err.to_string();
        assert!(msg.contains("serialize"), "got {msg}");
    }

    #[test]
    fn analyzer_error_io_source_is_present() {
        let err = AnalyzerError::Io {
            path: PathBuf::from("/tmp/x"),
            source: io::Error::new(io::ErrorKind::PermissionDenied, "denied"),
        };
        assert!(err.source().is_some());
    }

    #[test]
    fn analyzer_error_parse_source_is_present() {
        let err = AnalyzerError::Parse(Box::<dyn std::error::Error + Send + Sync>::from(
            "boom".to_owned(),
        ));
        assert!(err.source().is_some());
    }

    #[test]
    fn analyzer_error_serialize_source_is_present() {
        let serde_err = serde_json::from_str::<serde_json::Value>("{invalid").unwrap_err();
        let err = AnalyzerError::Serialize(serde_err);
        assert!(err.source().is_some());
    }

    #[test]
    fn analyzer_error_unsupported_extension_has_no_source() {
        let err = AnalyzerError::UnsupportedExtension {
            path: PathBuf::from("/tmp/x.txt"),
        };
        assert!(err.source().is_none());
    }
}
