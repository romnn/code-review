//! Named syntactic scopes, such as `impl Ledger › fn apply_batch`, for breadcrumbs that say where
//! a hunk sits in its file.
//!
//! Scopes are a reading aid only: they come from tree-sitter's error-recovering parse, so a file
//! with syntax errors still gets the scopes the parser could recover, and nothing about review
//! state depends on them.

use std::ops::ControlFlow;

use serde::Serialize;
use tree_sitter::{Node, ParseOptions, Parser, Tree};

use crate::syntax::Language;

/// What kind of construct a scope is.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum ScopeKind {
    /// A module or namespace.
    Module,
    /// A struct, enum, union, class, interface or type declaration.
    Type,
    /// A Rust `impl` block.
    Impl,
    /// A Rust trait.
    Trait,
    /// A function, method or function-valued binding.
    Function,
    /// A JSON object member or a TOML table.
    Section,
}

/// One named scope of a file.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct Scope {
    /// What kind of construct it is.
    pub kind: ScopeKind,
    /// How it reads in a breadcrumb, in the language's own words: `fn apply_batch`,
    /// `impl Display for Ledger`, `class Parser`, `def parse`, `func (*Ledger) Apply`, `[package]`.
    pub label: String,
    /// The zero-based line where it starts.
    pub start_line: usize,
    /// The zero-based line where it ends, inclusive.
    pub end_line: usize,
}

/// Every named scope of one file, for finding the scopes around a line.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ScopeMap {
    /// Scopes in document order; a scope comes before the scopes nested in it.
    scopes: Vec<Scope>,
}

impl ScopeMap {
    /// Parses `text` as the language of `path`; unsupported languages have no scopes.
    #[must_use]
    pub fn for_path(path: &str, text: &str) -> Self {
        Language::from_path(path).map_or_else(Self::default, |language| Self::new(language, text))
    }

    /// Parses `text` as `language`.
    #[must_use]
    pub fn new(language: Language, text: &str) -> Self {
        Self::until(language, text, &|| false).unwrap_or_default()
    }

    /// Parses `text` as `language`, giving up once `stop` says to: `None` when the parse or
    /// the walk over its tree did not finish before.
    ///
    /// `stop` is asked before the parse, every few hundred parser steps and every few thousand
    /// nodes of the walk, on the calling thread.
    /// It must not panic: tree-sitter calls it during the parse through an `extern "C"`
    /// function, where a panic aborts the process.
    /// A caller with a time budget for a file, such as a highlighter running in the
    /// background, stops it when the budget runs out or when it no longer wants the result;
    /// [`ScopeMap::new`] never stops.
    #[must_use]
    pub fn until(language: Language, text: &str, stop: &dyn Fn() -> bool) -> Option<Self> {
        // tree-sitter first asks for progress some way into the parse, which a small file
        // never reaches.
        if stop() {
            return None;
        }
        let mut parser = Parser::new();
        if parser.set_language(&language.grammar()).is_err() {
            return Some(Self::default());
        }
        let bytes = text.as_bytes();
        let mut read = |offset: usize, _| bytes.get(offset..).unwrap_or_default();
        // tree-sitter asks this every few hundred parser steps.
        let mut progress = |_: &tree_sitter::ParseState| {
            if stop() {
                ControlFlow::Break(())
            } else {
                ControlFlow::Continue(())
            }
        };
        let options = ParseOptions::new().progress_callback(&mut progress);
        let tree = parser.parse_with_options(&mut read, None, Some(options))?;
        let scopes = collect(language, tree.root_node(), text, stop)?;
        Some(Self { scopes })
    }

    /// Reads the scopes from `tree`, a parse of `text` as `language`, for callers that parse
    /// the file anyway.
    #[must_use]
    pub fn from_tree(language: Language, tree: &Tree, text: &str) -> Self {
        Self {
            scopes: collect(language, tree.root_node(), text, &|| false).unwrap_or_default(),
        }
    }

    /// The scopes that contain the zero-based `line` and started on an earlier line, outermost
    /// first. A scope whose first line is `line` is left out: that line already shows it.
    #[must_use]
    pub fn enclosing(&self, line: usize) -> Vec<&Scope> {
        self.scopes
            .iter()
            .filter(|scope| scope.start_line < line && line <= scope.end_line)
            .collect()
    }

    /// Every scope of the file, in document order.
    #[must_use]
    pub fn scopes(&self) -> &[Scope] {
        &self.scopes
    }
}

/// Joins scopes into one breadcrumb, `impl Ledger › fn apply_batch`.
#[must_use]
pub fn breadcrumb(scopes: &[&Scope]) -> String {
    scopes
        .iter()
        .map(|scope| scope.label.as_str())
        .collect::<Vec<_>>()
        .join(" › ")
}

/// How many nodes the walk visits between asking whether to stop.
const NODES_PER_CHECK: usize = 4096;

/// The scopes at and below `root`, in document order: a node before its named children, and
/// those in order, as a depth-first walk visits them.
///
/// The walk keeps its own stack instead of recursing, so a deeply nested file, such as JSON
/// with tens of thousands of nested arrays, cannot overflow the thread's stack.
/// `None` when `stop` says to stop first.
fn collect(
    language: Language,
    root: Node<'_>,
    text: &str,
    stop: &dyn Fn() -> bool,
) -> Option<Vec<Scope>> {
    let mut scopes = Vec::new();
    let mut pending = vec![root];
    let mut visited = 0_usize;
    while let Some(node) = pending.pop() {
        visited += 1;
        if visited.is_multiple_of(NODES_PER_CHECK) && stop() {
            return None;
        }
        if let Some((kind, label)) = scope_of(language, node, text) {
            scopes.push(Scope {
                kind,
                label,
                start_line: node.start_position().row,
                end_line: node.end_position().row,
            });
        }
        // Reversed, so the first child comes off the stack first.
        let mut cursor = node.walk();
        let children: Vec<Node<'_>> = node.named_children(&mut cursor).collect();
        pending.extend(children.into_iter().rev());
    }
    Some(scopes)
}

/// The text of `node`'s field `field`, with its whitespace collapsed to single spaces.
fn field(node: Node<'_>, field: &str, text: &str) -> Option<String> {
    let child = node.child_by_field_name(field)?;
    let raw = text.get(child.byte_range())?;
    Some(raw.split_whitespace().collect::<Vec<_>>().join(" "))
}

/// Whether `node` is a scope, and its kind and label.
fn scope_of(language: Language, node: Node<'_>, text: &str) -> Option<(ScopeKind, String)> {
    let name = || field(node, "name", text);
    match language {
        Language::Rust => rust_scope(node, text),
        Language::Python => match node.kind() {
            "class_definition" => Some((ScopeKind::Type, format!("class {}", name()?))),
            "function_definition" => Some((ScopeKind::Function, format!("def {}", name()?))),
            _ => None,
        },
        Language::Go => match node.kind() {
            "function_declaration" => Some((ScopeKind::Function, format!("func {}", name()?))),
            "method_declaration" => {
                let receiver = node
                    .child_by_field_name("receiver")
                    .and_then(|receiver| receiver.named_child(0))
                    .and_then(|parameter| field(parameter, "type", text));
                Some((
                    ScopeKind::Function,
                    match receiver {
                        Some(receiver) => format!("func ({receiver}) {}", name()?),
                        None => format!("func {}", name()?),
                    },
                ))
            }
            "type_spec" => Some((ScopeKind::Type, format!("type {}", name()?))),
            _ => None,
        },
        Language::JavaScript | Language::TypeScript | Language::Tsx => script_scope(node, text),
        Language::Json => {
            if node.kind() != "pair" {
                return None;
            }
            let value = node.child_by_field_name("value")?;
            if !matches!(value.kind(), "object" | "array") {
                return None;
            }
            let key = field(node, "key", text)?;
            Some((ScopeKind::Section, key.trim_matches('"').to_owned()))
        }
        Language::Toml => match node.kind() {
            "table" | "table_array_element" => {
                let key = node.named_child(0)?;
                let key = text.get(key.byte_range())?.trim();
                let label = if node.kind() == "table" {
                    format!("[{key}]")
                } else {
                    format!("[[{key}]]")
                };
                Some((ScopeKind::Section, label))
            }
            _ => None,
        },
        Language::Markdown => None,
    }
}

fn rust_scope(node: Node<'_>, text: &str) -> Option<(ScopeKind, String)> {
    let name = || field(node, "name", text);
    match node.kind() {
        "mod_item" => Some((ScopeKind::Module, format!("mod {}", name()?))),
        "struct_item" => Some((ScopeKind::Type, format!("struct {}", name()?))),
        "enum_item" => Some((ScopeKind::Type, format!("enum {}", name()?))),
        "union_item" => Some((ScopeKind::Type, format!("union {}", name()?))),
        "trait_item" => Some((ScopeKind::Trait, format!("trait {}", name()?))),
        "impl_item" => {
            let target = field(node, "type", text)?;
            Some((
                ScopeKind::Impl,
                match field(node, "trait", text) {
                    Some(implemented) => format!("impl {implemented} for {target}"),
                    None => format!("impl {target}"),
                },
            ))
        }
        "function_item" | "function_signature_item" => {
            Some((ScopeKind::Function, format!("fn {}", name()?)))
        }
        "macro_definition" => Some((ScopeKind::Function, format!("macro_rules! {}", name()?))),
        _ => None,
    }
}

fn script_scope(node: Node<'_>, text: &str) -> Option<(ScopeKind, String)> {
    let name = || field(node, "name", text);
    match node.kind() {
        "class_declaration" | "abstract_class_declaration" | "class" => {
            Some((ScopeKind::Type, format!("class {}", name()?)))
        }
        "interface_declaration" => Some((ScopeKind::Type, format!("interface {}", name()?))),
        "enum_declaration" => Some((ScopeKind::Type, format!("enum {}", name()?))),
        "internal_module" | "module" => Some((ScopeKind::Module, format!("namespace {}", name()?))),
        "function_declaration" | "generator_function_declaration" => {
            Some((ScopeKind::Function, format!("function {}", name()?)))
        }
        "method_definition" => Some((ScopeKind::Function, format!("{}()", name()?))),
        // `const handler = () => {}` and `const f = function () {}`.
        "variable_declarator" => {
            let value = node.child_by_field_name("value")?;
            matches!(
                value.kind(),
                "arrow_function" | "function_expression" | "function"
            )
            .then(|| Some((ScopeKind::Function, format!("{}()", name()?))))
            .flatten()
        }
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use indoc::indoc;

    use super::*;

    /// The breadcrumb at the zero-based `line` of `text`.
    fn at(language: Language, text: &str, line: usize) -> String {
        breadcrumb(&ScopeMap::new(language, text).enclosing(line))
    }

    #[test]
    fn rust_scopes_name_impls_traits_and_functions() {
        let text = indoc! {"
            mod ledger {
            impl Display for Ledger {
            fn fmt(&self) {
            let a = 1;
            }
            }
            impl<T> Ledger<T> {
            fn apply(&mut self) {
            self.n += 1;
            }
            }
            }
        "};
        assert_eq!(
            at(Language::Rust, text, 3),
            "mod ledger › impl Display for Ledger › fn fmt"
        );
        assert_eq!(
            at(Language::Rust, text, 8),
            "mod ledger › impl Ledger<T> › fn apply"
        );
        // A scope's own first line is not inside it.
        assert_eq!(at(Language::Rust, text, 7), "mod ledger › impl Ledger<T>");
        assert_eq!(at(Language::Rust, text, 0), "");
    }

    #[test]
    fn python_scopes_are_classes_and_defs() {
        let text = indoc! {"
            class Parser:
                def parse(self):
                    return 1

            def main():
                pass
        "};
        assert_eq!(at(Language::Python, text, 2), "class Parser › def parse");
        assert_eq!(at(Language::Python, text, 5), "def main");
    }

    #[test]
    fn go_methods_name_their_receiver() {
        let text = indoc! {"
            package main

            func (l *Ledger) Apply() {
            \tl.n++
            }

            type T struct {
            \tA int
            }
        "};
        assert_eq!(at(Language::Go, text, 3), "func (*Ledger) Apply");
        assert_eq!(at(Language::Go, text, 7), "type T");
    }

    #[test]
    fn script_scopes_include_methods_and_function_bindings() {
        let text = indoc! {"
            class View {
              render() {
                return 1;
              }
            }
            const onClick = () => {
              go();
            };
        "};
        assert_eq!(at(Language::TypeScript, text, 2), "class View › render()");
        assert_eq!(at(Language::JavaScript, text, 6), "onClick()");
        let tsx = indoc! {"
            function App() {
              return <div>
              </div>;
            }
        "};
        assert_eq!(at(Language::Tsx, tsx, 2), "function App");
    }

    #[test]
    fn json_and_toml_scopes_are_sections() {
        let json = indoc! {r#"
            {
              "server": {
                "port": 1
              }
            }
        "#};
        assert_eq!(at(Language::Json, json, 2), "server");
        let toml = indoc! {r#"
            [package]
            name = "a"

            [[bin]]
            name = "b"
        "#};
        assert_eq!(at(Language::Toml, toml, 1), "[package]");
        assert_eq!(at(Language::Toml, toml, 4), "[[bin]]");
    }

    /// A deeply nested file walks without recursion: 100,000 nested JSON arrays inside a
    /// member, far past what a recursive walk survives on a 2 MiB thread, give the member's one
    /// scope on such a thread.
    #[test]
    fn deep_nesting_does_not_overflow_the_stack() {
        let depth = 100_000;
        let text = format!(r#"{{"deep": {}{}}}"#, "[".repeat(depth), "]".repeat(depth));
        let scopes = std::thread::Builder::new()
            .stack_size(2 * 1024 * 1024)
            .spawn(move || ScopeMap::new(Language::Json, &text))
            .unwrap()
            .join()
            .expect("the walk returns instead of overflowing the stack");
        let labels: Vec<&str> = scopes
            .scopes()
            .iter()
            .map(|scope| scope.label.as_str())
            .collect();
        assert_eq!(labels, ["deep"]);
    }

    /// A parse told to stop gives no scopes, while the same text parsed without stopping has
    /// them all.
    #[test]
    fn a_stopped_parse_gives_no_scopes() {
        let text = "fn f() {}\n".repeat(20_000);
        assert_eq!(ScopeMap::until(Language::Rust, &text, &|| true), None);
        let whole = ScopeMap::until(Language::Rust, &text, &|| false).unwrap();
        assert_eq!(whole.scopes().len(), 20_000);
        assert_eq!(whole, ScopeMap::new(Language::Rust, &text));
    }

    /// A stop asked for once the parse is under way stops it there, not only before it starts.
    ///
    /// The text is long enough for the parser to ask, but has too few named nodes for the walk
    /// over its tree to reach its own check, so only the parser's can stop it.
    #[test]
    fn a_stop_during_the_parse_gives_no_scopes() {
        let text = "fn f() {}\n".repeat(500);
        let asked = std::cell::Cell::new(0_usize);
        let stop = || {
            asked.set(asked.get() + 1);
            asked.get() > 1
        };
        assert_eq!(ScopeMap::until(Language::Rust, &text, &stop), None);
        assert!(asked.get() > 1, "the parse asked again once it began");
    }

    /// Scopes keep document order, outer before inner and siblings in order.
    #[test]
    fn scopes_come_in_document_order() {
        let text = indoc! {"
            mod a {
                fn one() {}
                mod b {
                    fn two() {}
                }
                fn three() {}
            }
            fn four() {}
        "};
        let labels: Vec<String> = ScopeMap::new(Language::Rust, text)
            .scopes()
            .iter()
            .map(|scope| scope.label.clone())
            .collect();
        assert_eq!(
            labels,
            ["mod a", "fn one", "mod b", "fn two", "fn three", "fn four"]
        );
    }

    /// Unsupported files have no scopes, and broken files keep what the parser recovers.
    #[test]
    fn unsupported_and_broken_files() {
        assert_eq!(
            ScopeMap::for_path(
                "notes.txt",
                indoc! {"
                    fn f() {
                    }
                "}
            )
            .scopes(),
            &[] as &[Scope]
        );
        let broken = indoc! {"
            impl Ledger {
                fn f(&self) {
                    let x = ;
                }
            }
        "};
        assert_eq!(at(Language::Rust, broken, 2), "impl Ledger › fn f");
    }
}
