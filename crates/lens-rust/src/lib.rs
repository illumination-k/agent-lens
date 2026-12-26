//! Rust-language adapter for `agent-lens` similarity analysis.
//!
//! Implements [`lens_domain::LanguageParser`] on top of [`syn`], extracting
//! every free, `impl`-bound, and `trait`-default function into a
//! [`lens_domain::FunctionDef`]. Each function is lowered to a generic
//! [`lens_domain::TreeNode`] by projecting the `syn` signature and body into
//! syntax categories such as parameters, type paths, calls, method calls, and
//! control-flow nodes that the APTED algorithm can tell apart.

#![cfg_attr(test, allow(clippy::unwrap_used, clippy::expect_used))]

mod attrs;
mod call_index;
mod cohesion;
mod common;
mod complexity;
mod coupling;
mod dependence;
mod macro_args;
mod macro_items;
mod mentions;
mod method_names;
mod module_scope;
mod parser;
#[cfg(test)]
mod proptests;
mod statements;
mod traits;
mod type_defs;
mod type_state;
mod wrapper;

pub use call_index::{
    CallIndexOptions, CallKind, CallSite, ReExportScope, UseAlias, ValueReferenceShape,
    extract_call_shapes_with_module, extract_call_sites, extract_call_sites_with_options,
    extract_call_sites_with_options_and_base_module, extract_value_reference_shapes_with_module,
};
pub use cohesion::{CohesionError, extract_cohesion_units};
pub use complexity::{ComplexityError, extract_complexity_units};
pub use coupling::{CrateModule, build_module_tree, extract_edges, type_census};
pub use dependence::RustVocabulary;
pub use lens_domain::{CouplingError, WrapperFinding};
pub use macro_items::{ImplMacroCall, MacroFacts, MacroTemplate, extract_macro_facts_with_module};
pub use method_names::{BUILTIN_FUNCTION_NAMES, INERT_ATTRIBUTE_NAMES, UBIQUITOUS_METHOD_NAMES};
pub use parser::{
    RustFunctionDef, RustParseError, RustParser, extract_function_shapes_with_module,
    extract_functions_with_module,
};
pub use statements::extract_statement_seqs;
pub use traits::extract_trait_shapes_with_module;
pub use type_defs::extract_type_defs;
pub use type_state::extract_type_state_with_module;
pub use wrapper::find_wrappers;
