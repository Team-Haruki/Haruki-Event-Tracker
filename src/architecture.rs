//! Check explicit imports and qualified Rust paths before macro expansion.
use std::collections::{BTreeMap, BTreeSet};
use std::path::Path;

use syn::visit::{self, Visit};
use syn::{ItemMod, ItemUse, UseTree};

type Graph = BTreeMap<String, BTreeSet<String>>;

#[derive(Default)]
struct References {
    module: Vec<String>,
    edges: Graph,
    violations: Vec<String>,
}

impl References {
    fn reference(&mut self, path: &[String]) {
        let Some((prefix, mut rest)) = path.split_first() else {
            return;
        };
        let mut target = match prefix.as_str() {
            "crate" => Vec::new(),
            "self" => self.module.clone(),
            "super" => {
                let mut parts = self.module.clone();
                parts.pop();
                while rest.first().is_some_and(|p| p == "super") {
                    parts.pop();
                    rest = &rest[1..];
                }
                parts
            }
            "axum" | "sea_orm" => vec![prefix.clone()],
            _ => return,
        };
        target.extend_from_slice(rest);
        let (Some(from), Some(to)) = (self.module.first(), target.first()) else {
            return;
        };
        if from != to && prefix != "axum" && prefix != "sea_orm" {
            self.edges
                .entry(from.clone())
                .or_default()
                .insert(to.clone());
        }

        let src = self.module.join("::");
        let dst = target.join("::");
        let under = |name: &str, root: &str| {
            name == root || name.strip_prefix(root).is_some_and(|s| s.starts_with("::"))
        };
        if matches!(
            (from.as_str(), to.as_str()),
            ("tracker" | "cluster", "api") | ("api", "tracker")
        ) || (from == "model" && to != "model")
            || (under(&src, "api::leaderboard") && (to == "axum" || under(&dst, "api::handler")))
            || (under(&src, "db::query::trace") && under(&dst, "db::query::web"))
            || (under(&src, "model::trace_columns") && under(&dst, "model::api"))
        {
            self.violations.push(format!("{src} -> {dst}"));
        }
    }

    fn import(&mut self, prefix: &mut Vec<String>, tree: &UseTree) {
        match tree {
            UseTree::Path(path) => {
                prefix.push(path.ident.to_string());
                self.import(prefix, &path.tree);
                prefix.pop();
            }
            UseTree::Group(group) => {
                for tree in &group.items {
                    self.import(prefix, tree)
                }
            }
            leaf => {
                let name = match leaf {
                    UseTree::Name(n) => n.ident.to_string(),
                    UseTree::Rename(r) => r.ident.to_string(),
                    _ => "*".into(),
                };
                prefix.push(name);
                self.reference(prefix);
                prefix.pop();
            }
        }
    }
}

fn test_only(attrs: &[syn::Attribute]) -> bool {
    attrs.iter().any(|a| {
        a.path().is_ident("cfg") && a.parse_args::<syn::Ident>().is_ok_and(|i| i == "test")
    })
}

impl<'ast> Visit<'ast> for References {
    fn visit_item_mod(&mut self, item: &'ast ItemMod) {
        if test_only(&item.attrs) {
            return;
        }
        self.module.push(item.ident.to_string());
        if item.content.is_some() {
            visit::visit_item_mod(self, item);
        } else {
            let path = Path::new(env!("CARGO_MANIFEST_DIR"))
                .join("src")
                .join(self.module.join("/"))
                .with_extension("rs");
            let code = std::fs::read_to_string(&path)
                .unwrap_or_else(|e| panic!("{}: {e}", path.display()));
            self.visit_file(&syn::parse_file(&code).unwrap());
        }
        self.module.pop();
    }
    fn visit_item_use(&mut self, item: &'ast ItemUse) {
        if !test_only(&item.attrs) {
            self.import(&mut Vec::new(), &item.tree);
        }
    }
    fn visit_path(&mut self, path: &'ast syn::Path) {
        if path.segments.len() > 1 {
            self.reference(
                &path
                    .segments
                    .iter()
                    .map(|s| s.ident.to_string())
                    .collect::<Vec<_>>(),
            );
        }
        visit::visit_path(self, path);
    }
}

fn cycles(graph: &Graph) -> Vec<&str> {
    let mut cycles = Vec::new();
    for start in graph.keys() {
        let mut seen = BTreeSet::new();
        let mut work = vec![start];
        while let Some(node) = work.pop() {
            for next in graph.get(node).into_iter().flatten() {
                if next == start {
                    cycles.push(start.as_str());
                } else if seen.insert(next) {
                    work.push(next);
                }
            }
        }
    }
    cycles
}

#[test]
fn production_module_boundaries() {
    let mut refs = References::default();
    refs.visit_file(&syn::parse_file(include_str!("lib.rs")).unwrap());
    assert!(refs.edges.contains_key("app"));
    assert_eq!(refs.violations, Vec::<String>::new());
    assert_eq!(cycles(&refs.edges), Vec::<&str>::new());
}

#[test]
fn detects_grouped_imports_relative_paths_and_cycles() {
    let fixture = syn::parse_quote! {
        mod api {mod leaderboard {use super::super::{model, tracker as jobs};}}
        mod tracker {fn run(){crate::api::start();}}
        mod model {#[cfg(test)] mod tests {use crate::api;}}
    };
    let mut refs = References::default();
    refs.visit_file(&fixture);
    assert_eq!(cycles(&refs.edges), ["api", "tracker"]);
    assert_eq!(
        refs.violations,
        ["api::leaderboard -> tracker", "tracker -> api::start"]
    );
}
