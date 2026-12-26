//! Joins one type's state across every file that touches it.
//!
//! The adapters' [`TypeStateFacts`] say, per file, which function reads,
//! writes or constructs which field, with the owner spelled as a
//! [`ValueTypeHint`]. This pass resolves those hints against every
//! declaration of the corpus and hands back one [`TypeState`] per struct.

use std::collections::{BTreeMap, BTreeSet, HashMap};

use lens_domain::{
    AccessKind, FieldTarget, MethodCohesion, StateFunction, StateType, TypeStateFacts,
    ValueTypeHint,
};
use lens_golang::GoTypeFacts;

use super::super::call_graph::go_types::GoTypeIndex;

/// The two languages whose types can spread their methods over files and
/// whose field types are written down.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub(super) enum StateLang {
    Go,
    Rust,
}

/// One scanned file.
#[derive(Debug)]
pub(super) struct StateFile {
    pub display_path: String,
    pub module: String,
    pub lang: StateLang,
    pub facts: TypeStateFacts,
    pub go_facts: Option<GoTypeFacts>,
    /// Parallel to `facts.types` / `facts.functions`: inside the diff
    /// gate, or `true` when there is none.
    pub types_changed: Vec<bool>,
    pub functions_changed: Vec<bool>,
}

/// How a function uses one field.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub(super) struct Usage {
    pub reads: bool,
    pub writes: bool,
    pub constructs: bool,
}

impl Usage {
    fn add(&mut self, kind: AccessKind) {
        match kind {
            AccessKind::Read => self.reads = true,
            AccessKind::Write => self.writes = true,
            AccessKind::Construct => self.constructs = true,
        }
    }

    /// Whether the function uses the field beyond building the value.
    pub fn uses_state(self) -> bool {
        self.reads || self.writes
    }
}

/// A function of the corpus: `(file index, function index)`.
pub(super) type FunctionId = (usize, usize);

/// One type with everything the corpus does to its fields.
#[derive(Debug)]
pub(super) struct TypeState<'a> {
    pub file: usize,
    pub decl: &'a StateType,
    /// Methods with a receiver, in file order.
    pub methods: Vec<FunctionId>,
    /// Parallel to `decl.fields`.
    pub usage: Vec<BTreeMap<FunctionId, Usage>>,
    /// Selectors named like one of the fields, on a value whose type
    /// could not be resolved.
    pub unresolved_selectors: usize,
    /// Parallel to `decl.fields`: indices of the types each one holds.
    pub holds: Vec<BTreeSet<usize>>,
}

/// Selectors on values of unknown type, counted by field name.
type UnresolvedSelectors<'a> = HashMap<(StateLang, &'a str), usize>;

/// Every declared struct with its usage, in declaration order.
pub(super) fn join(files: &[StateFile]) -> Vec<TypeState<'_>> {
    let resolver = Resolver::new(files);
    let mut types = resolver.declared();
    let mut unresolved = UnresolvedSelectors::new();
    let functions = files.iter().enumerate().flat_map(|(file_index, file)| {
        let functions = file.facts.functions.iter().enumerate();
        functions.map(move |(index, function)| ((file_index, index), file.lang, function))
    });
    for (id, lang, function) in functions {
        if let Some(receiver) = &function.receiver
            && let Some(ty) = resolver.type_index(lang, receiver)
        {
            types[ty].methods.push(id);
        }
        for name in &function.untyped_selectors {
            *unresolved.entry((lang, name)).or_default() += 1;
        }
        for access in &function.accesses {
            match resolver.target(lang, &access.owner, &access.field) {
                Target::Fields(ty, fields) => types[ty].record(&fields, id, access.kind),
                Target::Unresolved(name) => *unresolved.entry((lang, name)).or_default() += 1,
                Target::Elsewhere => {}
            }
        }
    }
    for ty in &mut types {
        ty.settle(files[ty.file].lang, &resolver, &unresolved);
    }
    types
}

impl TypeState<'_> {
    fn record(&mut self, fields: &[usize], id: FunctionId, kind: AccessKind) {
        for &field in fields {
            self.usage[field].entry(id).or_default().add(kind);
        }
    }

    /// Fill in what needs the whole corpus read first.
    fn settle(
        &mut self,
        lang: StateLang,
        resolver: &Resolver<'_>,
        unresolved: &UnresolvedSelectors<'_>,
    ) {
        for field in &self.decl.fields {
            let selectors = unresolved.get(&(lang, field.name.as_str()));
            self.unresolved_selectors += selectors.copied().unwrap_or_default();
            let held = field.holds.iter();
            self.holds.push(
                held.filter_map(|hint| resolver.type_index(lang, hint))
                    .collect(),
            );
        }
    }
}

/// What a selector was found to name.
enum Target<'f> {
    /// Fields (by index) of the type at this index.
    Fields(usize, Vec<usize>),
    /// A method, or a field of a type outside the corpus.
    Elsewhere,
    /// The value's type is unknown, so the selector could be any type's
    /// field of this name.
    Unresolved(&'f str),
}

struct Resolver<'a> {
    files: &'a [StateFile],
    /// `(language, qualified name)` → index into the declared types.
    index: HashMap<(StateLang, &'a str), usize>,
    declared: Vec<(usize, &'a StateType)>,
    go: GoTypeIndex<'a>,
    rust: RustTypeIndex<'a>,
}

impl<'a> Resolver<'a> {
    fn new(files: &'a [StateFile]) -> Self {
        let mut index = HashMap::new();
        let mut declared = Vec::new();
        let mut go = GoTypeIndex::empty();
        let mut rust = RustTypeIndex::default();
        for (file_index, file) in files.iter().enumerate() {
            for ty in &file.facts.types {
                // Build-tagged Go files can declare one type twice; the
                // first declaration stands for both.
                index
                    .entry((file.lang, ty.qualified_name.as_str()))
                    .or_insert_with(|| {
                        declared.push((file_index, ty));
                        declared.len() - 1
                    });
            }
            match file.lang {
                StateLang::Go => go.add_file(
                    &file.module,
                    file.facts
                        .functions
                        .iter()
                        .map(|f| f.qualified_name.as_str()),
                    file.go_facts.as_ref(),
                ),
                StateLang::Rust => rust.add(&file.facts),
            }
        }
        Self {
            files,
            index,
            declared,
            go,
            rust,
        }
    }

    fn declared(&self) -> Vec<TypeState<'a>> {
        self.declared
            .iter()
            .map(|&(file, decl)| TypeState {
                file,
                decl,
                methods: Vec::new(),
                usage: vec![BTreeMap::new(); decl.fields.len()],
                unresolved_selectors: 0,
                holds: Vec::new(),
            })
            .collect()
    }

    fn type_name(&self, lang: StateLang, hint: &ValueTypeHint) -> Option<&'a str> {
        match lang {
            StateLang::Go => self.go.type_of(hint),
            StateLang::Rust => self.rust.type_of(hint),
        }
    }

    fn type_index(&self, lang: StateLang, hint: &ValueTypeHint) -> Option<usize> {
        let name = self.type_name(lang, hint)?;
        self.index.get(&(lang, name)).copied()
    }

    fn target<'f>(
        &self,
        lang: StateLang,
        owner: &ValueTypeHint,
        field: &'f FieldTarget,
    ) -> Target<'f> {
        let Some(owner_name) = self.type_name(lang, owner) else {
            return match field {
                FieldTarget::Named(name) if !self.is_external(lang, owner) => {
                    Target::Unresolved(name)
                }
                _ => Target::Elsewhere,
            };
        };
        let declarer = match (lang, field) {
            (StateLang::Go, FieldTarget::Named(name)) => self.go.field_declarer(owner_name, name),
            _ => Some(owner_name),
        };
        let Some(ty) = declarer.and_then(|name| self.index.get(&(lang, name)).copied()) else {
            return Target::Elsewhere;
        };
        let fields = self.declared[ty].1.fields.iter().enumerate();
        let named: Vec<usize> = fields
            .filter(|(_, declared)| match field {
                FieldTarget::Named(name) => declared.name == *name,
                FieldTarget::All => true,
            })
            .map(|(index, _)| index)
            .collect();
        if named.is_empty() {
            Target::Elsewhere
        } else {
            Target::Fields(ty, named)
        }
    }

    /// Whether `hint` names a type of a package or crate the corpus does
    /// not hold.
    fn is_external(&self, lang: StateLang, hint: &ValueTypeHint) -> bool {
        match lang {
            StateLang::Go => self.go.names_external_package(hint),
            StateLang::Rust => match hint {
                ValueTypeHint::Named(path) => {
                    let krate = crate_of(path);
                    !self
                        .files
                        .iter()
                        .any(|file| file.lang == lang && crate_of(&file.module) == krate)
                }
                _ => false,
            },
        }
    }
}

fn crate_of(path: &str) -> &str {
    path.split("::").next().unwrap_or(path)
}

/// Rust declarations by absolute path. A path can also name a type
/// through a re-export or a glob, so one that names no declaration falls
/// back to the crate's type of that name when there is only one, or only
/// one in an enclosing module.
#[derive(Default)]
struct RustTypeIndex<'a> {
    types: HashMap<&'a str, &'a StateType>,
    by_name: HashMap<&'a str, Vec<&'a str>>,
    results: HashMap<&'a str, &'a ValueTypeHint>,
}

impl<'a> RustTypeIndex<'a> {
    fn add(&mut self, facts: &'a TypeStateFacts) {
        for ty in &facts.types {
            let path = ty.qualified_name.as_str();
            self.types.insert(path, ty);
            self.by_name
                .entry(last_segment(path))
                .or_default()
                .push(path);
        }
        for function in &facts.functions {
            if let Some(result) = &function.result {
                self.results.insert(&function.qualified_name, result);
            }
        }
    }

    fn type_of(&self, hint: &ValueTypeHint) -> Option<&'a str> {
        match hint {
            ValueTypeHint::Named(path) => self.named(path),
            // A call of a tuple struct's name builds the struct.
            ValueTypeHint::CallResult { callee, .. } => {
                let result = self.result(callee);
                result.or_else(|| self.named(callee))
            }
            ValueTypeHint::MethodResult {
                receiver, method, ..
            } => {
                let owner = self.type_of(receiver)?;
                self.type_of(self.results.get(format!("{owner}::{method}").as_str())?)
            }
            ValueTypeHint::Field { owner, field } => {
                let owner = self.types.get(self.type_of(owner)?)?;
                let field = owner.fields.iter().find(|f| f.name == *field)?;
                self.type_of(field.value_type.as_ref()?)
            }
            ValueTypeHint::PackageVar(_) => None,
        }
    }

    /// The type a call to `callee` returns: a function of that path, or
    /// an associated function of a type the path reaches indirectly.
    fn result(&self, callee: &str) -> Option<&'a str> {
        if let Some(result) = self.results.get(callee) {
            return self.type_of(result);
        }
        let (owner, name) = callee.rsplit_once("::")?;
        let owner = self.named(owner)?;
        self.type_of(self.results.get(format!("{owner}::{name}").as_str())?)
    }

    fn named(&self, path: &str) -> Option<&'a str> {
        if let Some((path, _)) = self.types.get_key_value(path) {
            return Some(path);
        }
        let krate = crate_of(path);
        let candidates: Vec<&'a str> = self
            .by_name
            .get(last_segment(path))?
            .iter()
            .copied()
            .filter(|candidate| crate_of(candidate) == krate)
            .collect();
        if let [only] = candidates[..] {
            return Some(only);
        }
        candidates
            .into_iter()
            .filter(|candidate| {
                candidate
                    .rsplit_once("::")
                    .is_some_and(|(module, _)| path.starts_with(&format!("{module}::")))
            })
            .max_by_key(|candidate| candidate.len())
    }
}

pub(super) fn last_segment(path: &str) -> &str {
    path.rsplit("::").next().unwrap_or(path)
}

/// The cohesion entry of one method over the type's own fields.
/// Construction does not connect methods, so it is left out.
pub(super) fn method_cohesion(
    ty: &TypeState<'_>,
    id: FunctionId,
    function: &StateFunction,
    siblings: &std::collections::HashSet<String>,
) -> MethodCohesion {
    let fields = ty
        .decl
        .fields
        .iter()
        .zip(&ty.usage)
        .filter(|(_, usage)| usage.get(&id).is_some_and(|usage| usage.uses_state()))
        .map(|(field, _)| field.name.clone())
        .collect();
    MethodCohesion::from_refs(
        last_segment(&function.qualified_name),
        function.start_line,
        function.end_line,
        fields,
        function.receiver_calls.clone(),
        siblings,
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use rstest::rstest;

    fn rust_file(module: &str, source: &str) -> StateFile {
        file(
            module,
            StateLang::Rust,
            lens_rust::extract_type_state_with_module(source, module).unwrap(),
            None,
        )
    }

    fn go_file(module: &str, source: &str) -> StateFile {
        let source = format!("package {module}\n{source}\n");
        let (facts, go) = lens_golang::extract_type_state_with_module(&source, module).unwrap();
        file(module, StateLang::Go, facts, Some(go))
    }

    fn file(
        module: &str,
        lang: StateLang,
        facts: TypeStateFacts,
        go_facts: Option<GoTypeFacts>,
    ) -> StateFile {
        StateFile {
            display_path: module.to_owned(),
            module: module.to_owned(),
            lang,
            types_changed: vec![true; facts.types.len()],
            functions_changed: vec![true; facts.functions.len()],
            facts,
            go_facts,
        }
    }

    /// `Type.field` for every field some function reads or writes.
    fn used(files: &[StateFile]) -> Vec<String> {
        join(files)
            .iter()
            .flat_map(|ty| {
                ty.decl
                    .fields
                    .iter()
                    .zip(&ty.usage)
                    .filter(|(_, usage)| usage.values().any(|u| u.uses_state()))
                    .map(|(field, _)| format!("{}.{}", ty.decl.qualified_name, field.name))
                    .collect::<Vec<_>>()
            })
            .collect()
    }

    #[rstest]
    #[case::imported("use crate::model::S; impl S { fn m(&self) { self.a; } }", &["app::model::S.a"])]
    #[case::re_exported("use crate::S; impl S { fn m(&self) { self.a; } }", &["app::model::S.a"])]
    #[case::glob("use crate::model::*; fn m(s: &S) { s.a; }", &["app::model::S.a"])]
    #[case::through_field(
        "use crate::model::W; fn m(w: &W) { w.s.a; }",
        &["app::model::S.a", "app::model::W.s"]
    )]
    #[case::function_result("fn m() { crate::model::make().a; }", &["app::model::S.a"])]
    #[case::associated_result("use crate::S; fn m() { S::new().a; }", &["app::model::S.a"])]
    #[case::method_result(
        "use crate::model::W; fn m(w: W) { w.get().a; }",
        &["app::model::S.a"]
    )]
    #[case::other_crate("use dep::S; fn m(s: S) { s.a; }", &[])]
    #[case::same_name_enum("use crate::model::K; enum S {} fn m(s: S) { s.a; }", &[])]
    fn rust_accesses_resolve_across_files(#[case] source: &str, #[case] expected: &[&str]) {
        let model = "pub struct S { a: u32 } pub struct W { s: Box<S> } \
                     pub fn make() -> S { S { a: 1 } } \
                     impl S { pub fn new() -> Self { S { a: 1 } } } \
                     impl W { pub fn get(&self) -> &S { loop {} } }";
        let files = [
            rust_file("app::model", model),
            rust_file("app::ops", source),
        ];
        assert_eq!(used(&files), expected);
    }

    /// Two types of one name: a path through a glob takes the one in the
    /// nearest enclosing module, and an unrelated module takes neither.
    #[rstest]
    #[case::nearest_enclosing("app::a::ops", &["app::a::S.a"])]
    #[case::crate_root("app::c", &["app::S.a"])]
    fn an_ambiguous_rust_name_resolves_outwards(#[case] module: &str, #[case] expected: &[&str]) {
        let files = [
            rust_file("app", "struct S { a: u32 }"),
            rust_file("app::a", "struct S { a: u32 }"),
            rust_file(module, "use super::*; fn m(s: S) { s.a; }"),
        ];
        assert_eq!(used(&files), expected);
    }

    #[rstest]
    #[case::other_file("func (s *S) M() { _ = s.a }", &["m::S.a"])]
    #[case::promoted("func M(w *W) { _ = w.a }", &["m::S.a"])]
    #[case::through_field("func M(w *W) { _ = w.S.a }", &["m::S.a", "m::W.S"])]
    #[case::constructor_result("func M() { s := New(); _ = s.a }", &["m::S.a"])]
    #[case::method_value("func (s *S) M() { s.Run() }", &[])]
    fn go_accesses_resolve_across_files(#[case] source: &str, #[case] expected: &[&str]) {
        let model = "type S struct { a int }\ntype W struct { *S }\n\
                     func New() *S { return &S{a: 1} }\nfunc (s *S) Run() {}\n";
        assert_eq!(used(&[go_file("m", model), go_file("m", source)]), expected);
    }

    /// A same-named type of the other language stays a type of its own.
    #[test]
    fn languages_do_not_share_type_names() {
        let files = [
            go_file("m", "type S struct { a int }"),
            rust_file(
                "m",
                "struct S { a: u32 } impl S { fn m(&self) { self.a; } }",
            ),
        ];
        let types = join(&files);
        assert_eq!(types.len(), 2);
        assert_eq!((types[0].methods.len(), types[1].methods.len()), (0, 1));
        assert!(types[0].usage[0].is_empty());
    }

    /// Only selectors that could be the type's own are held against it.
    #[test]
    fn unresolved_selectors_count_against_types_with_that_field() {
        let files = [rust_file(
            "app",
            "struct S { a: u32, b: u32 } struct T { c: u32 } \
             fn m(xs: Vec<S>, e: std::X) { for x in xs { x.a; x.b; x.z; } e.a; m2().a; }",
        )];
        let counts: Vec<usize> = join(&files)
            .iter()
            .map(|ty| ty.unresolved_selectors)
            .collect();
        assert_eq!(counts, [3, 0]);
    }

    /// A type of this crate that no file declares could be any type here;
    /// one of another crate could not.
    #[test]
    fn an_undeclared_type_is_unresolved_only_within_the_crate() {
        let files = [rust_file(
            "app",
            "struct S { a: u32 } \
             fn m(own: crate::Generated, other: dep::Thing) { own.a; own.a; other.a; }",
        )];
        assert_eq!(join(&files)[0].unresolved_selectors, 2);
    }

    #[test]
    fn go_duplicate_declarations_and_held_types_join() {
        let files = [
            go_file("m", "type S struct { a int; w map[string]*W }"),
            go_file(
                "m",
                "type S struct { a int; w map[string]*W }\ntype W struct { s *S }",
            ),
        ];
        let types = join(&files);
        assert_eq!(types.len(), 2);
        assert_eq!(types[0].holds, [BTreeSet::new(), BTreeSet::from([1])]);
        assert_eq!(types[1].holds, [BTreeSet::from([0])]);
    }
}
