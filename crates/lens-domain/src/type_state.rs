//! Language-neutral facts about which functions touch which fields.
//!
//! [`crate::cohesion`] measures one `impl` block or one file's method set.
//! These facts keep every field access with the type it was made through,
//! so a pass that sees every file can join one type's state across all of
//! them. Adapters see one file and spell types as [`ValueTypeHint`]s; the
//! join resolves the hints.

use crate::syntax::ValueTypeHint;

/// What one field access does to the state.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum AccessKind {
    Read,
    /// The field is assigned, or something reached through it is
    /// (`s.store[id] = v`, `s.cfg.limit = 1`), or its address is taken
    /// mutably. Mutation inside a called method is only visible for the
    /// calls an adapter recognises by name.
    Write,
    /// The access builds the value rather than using it: a struct
    /// literal's field, a field set on a value the function has just
    /// constructed, an option setter.
    Construct,
}

/// Whether a field is state, a lock around other state, or both.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum FieldRole {
    State,
    /// A lock that holds no data itself (`sync.Mutex`, `Mutex<()>`).
    Lock,
    /// A lock owning the data it guards (`Mutex<Vec<T>>`).
    LockedState,
}

/// One declared field.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StateField {
    pub name: String,
    pub role: FieldRole,
    /// The type a selector on this field reads from, through pointers.
    pub value_type: Option<ValueTypeHint>,
    /// Every named type the annotation mentions, containers included:
    /// `map[string]*Server` holds a `Server`.
    pub holds: Vec<ValueTypeHint>,
}

/// One type declaration: a struct, or (without fields) another type an
/// adapter declares so its name resolves.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StateType {
    pub qualified_name: String,
    /// 1-based inclusive line range of the declaration.
    pub start_line: usize,
    pub end_line: usize,
    pub is_test: bool,
    pub fields: Vec<StateField>,
}

/// The field or fields an access names.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub enum FieldTarget {
    Named(String),
    /// A positional literal (`Point{1, 2}`) sets every field.
    All,
}

/// One field access, spelled through the type of the value it is made on.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct FieldAccess {
    pub owner: ValueTypeHint,
    pub field: FieldTarget,
    pub kind: AccessKind,
}

/// One function or method and the fields it touches.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StateFunction {
    pub qualified_name: String,
    /// The receiver's type, for a method called on a value.
    pub receiver: Option<ValueTypeHint>,
    /// The declared result, where a call's value has that type.
    pub result: Option<ValueTypeHint>,
    pub start_line: usize,
    pub end_line: usize,
    pub is_test: bool,
    pub accesses: Vec<FieldAccess>,
    /// Methods called on the receiver, by name.
    pub receiver_calls: Vec<String>,
    /// Field names selected on a value whose type the file does not
    /// spell out.
    pub untyped_selectors: Vec<String>,
    /// Paths the function names, itself and its locals left out: types,
    /// constants, functions. Sorted; most lead outside the corpus.
    pub mentions: Vec<String>,
}

/// What a [`Declaration`] introduces.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum DeclarationKind {
    /// A struct, enum, interface, trait or alias.
    Type,
    /// A constant or a variable.
    Value,
}

/// One declaration at module scope that is no function.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Declaration {
    pub qualified_name: String,
    pub kind: DeclarationKind,
    /// 1-based inclusive line range.
    pub start_line: usize,
    pub end_line: usize,
    pub is_test: bool,
    /// As [`StateFunction::mentions`].
    pub mentions: Vec<String>,
}

/// Every struct and function of one file.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct TypeStateFacts {
    pub types: Vec<StateType>,
    pub functions: Vec<StateFunction>,
    pub declarations: Vec<Declaration>,
}
