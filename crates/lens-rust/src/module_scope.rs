//! What a path written in one Rust module refers to.

use std::collections::{HashMap, HashSet};

use lens_domain::{DeclarationKind, ValueTypeHint, qualify_module};
use syn::{Attribute, Ident, Item, Path, Type};

use crate::call_index::{absolutize_use_segments, use_leaves};

/// The names one module scope can spell a type by.
pub(crate) struct ModuleScope<'a> {
    module: &'a str,
    declared: HashSet<String>,
    imported: HashMap<String, String>,
    has_glob: bool,
}

impl<'a> ModuleScope<'a> {
    pub(crate) fn new(items: &[Item], module: &'a str) -> Self {
        let child_modules: HashSet<String> = items
            .iter()
            .filter_map(|item| match item {
                Item::Mod(item_mod) => Some(item_mod.ident.to_string()),
                _ => None,
            })
            .collect();
        let mut scope = Self {
            module,
            declared: HashSet::new(),
            imported: HashMap::new(),
            has_glob: false,
        };
        for item in items {
            if let Item::Use(item) = item {
                scope.import(use_leaves(&child_modules, &item.tree));
            }
            if let Some(name) = declared_name(item) {
                scope.declared.insert(name.to_string());
            }
        }
        scope
    }

    pub(crate) fn module(&self) -> &str {
        self.module
    }

    fn import(&mut self, leaves: Vec<(String, Vec<String>)>) {
        for (name, segments) in leaves {
            if name == "*" {
                self.has_glob = true;
                continue;
            }
            let target = absolutize_use_segments(self.module, &segments)
                .unwrap_or_else(|| segments.join("::"));
            self.imported.insert(name, target);
        }
    }

    /// The absolute spelling of `path`, or `None` for a name this scope
    /// neither declares nor imports: a prelude type or a type parameter.
    /// A glob import could bring any name in, so then the bare name is
    /// placed in this module for the cross-file pass to look further.
    pub(crate) fn qualify(&self, path: &Path, self_type: Option<&str>) -> Option<String> {
        let mut segments: Vec<String> = path.segments.iter().map(|s| s.ident.to_string()).collect();
        let first = segments.first()?.clone();
        if first == "Self" {
            segments[0] = self_type?.to_owned();
            return Some(segments.join("::"));
        }
        if let Some(absolute) = matches!(first.as_str(), "crate" | "self" | "super")
            .then(|| absolutize_use_segments(self.module, &segments))
            .flatten()
        {
            return Some(absolute);
        }
        if let Some(target) = self.imported.get(&first) {
            segments[0].clone_from(target);
            return Some(segments.join("::"));
        }
        if segments.len() > 1 && !self.declared.contains(&first) {
            return Some(segments.join("::"));
        }
        (self.declared.contains(&first) || self.has_glob)
            .then(|| qualify_module(self.module, &segments.join("::")))
    }

    /// The type a field expression on a value of `ty` reads from:
    /// references and the owning pointers dereference on their own.
    pub(crate) fn value_type(&self, ty: &Type, self_type: Option<&str>) -> Option<ValueTypeHint> {
        match peel_pointers(ty) {
            Type::Path(path) if path.qself.is_none() => self
                .qualify(&path.path, self_type)
                .map(ValueTypeHint::Named),
            _ => None,
        }
    }
}

/// `ty` through references, parentheses, `Box`, `Rc` and `Arc`.
pub(crate) fn peel_pointers(ty: &Type) -> &Type {
    match ty {
        Type::Reference(reference) => peel_pointers(&reference.elem),
        Type::Paren(paren) => peel_pointers(&paren.elem),
        Type::Path(path) => match path.path.segments.last() {
            Some(last) if matches!(last.ident.to_string().as_str(), "Box" | "Rc" | "Arc") => {
                first_type_argument(last).map_or(ty, peel_pointers)
            }
            _ => ty,
        },
        _ => ty,
    }
}

pub(crate) fn first_type_argument(segment: &syn::PathSegment) -> Option<&Type> {
    let syn::PathArguments::AngleBracketed(arguments) = &segment.arguments else {
        return None;
    };
    arguments.args.iter().find_map(|argument| match argument {
        syn::GenericArgument::Type(ty) => Some(ty),
        _ => None,
    })
}

/// The name, kind and attributes of a type, constant or static.
pub(crate) fn named_item(item: &Item) -> Option<(&Ident, DeclarationKind, &[Attribute])> {
    let (ident, kind, attrs) = match item {
        Item::Struct(item) => (&item.ident, DeclarationKind::Type, &item.attrs),
        Item::Enum(item) => (&item.ident, DeclarationKind::Type, &item.attrs),
        Item::Union(item) => (&item.ident, DeclarationKind::Type, &item.attrs),
        Item::Trait(item) => (&item.ident, DeclarationKind::Type, &item.attrs),
        Item::Type(item) => (&item.ident, DeclarationKind::Type, &item.attrs),
        Item::Const(item) => (&item.ident, DeclarationKind::Value, &item.attrs),
        Item::Static(item) => (&item.ident, DeclarationKind::Value, &item.attrs),
        _ => return None,
    };
    Some((ident, kind, attrs))
}

/// The name an item gives its module scope.
fn declared_name(item: &Item) -> Option<&Ident> {
    match item {
        Item::Fn(item) => Some(&item.sig.ident),
        Item::Mod(item) => Some(&item.ident),
        _ => named_item(item).map(|(ident, ..)| ident),
    }
}
