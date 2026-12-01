//! Symbol extraction with tree-sitter, plus a plain-text fallback (FR-19).
//!
//! Node-kind walking is used instead of queries on purpose: grammar versions
//! drift and a query that fails to compile would silently disable indexing for
//! a whole language. Kind matching degrades to "no symbols" instead.

use tree_sitter::{Language, Node, Parser};

#[derive(Debug, Clone, PartialEq)]
pub struct Symbol {
    pub name: String,
    pub kind: String,
    pub line: u32,
}

#[derive(Debug, Clone, PartialEq)]
pub struct Reference {
    pub name: String,
    pub line: u32,
    /// Enclosing definition, when the reference is inside one. This is what
    /// makes one-hop call-graph expansion possible without a full resolver.
    pub from_symbol: Option<String>,
}

#[derive(Debug, Clone, Default)]
pub struct ParsedFile {
    pub lang: String,
    pub symbols: Vec<Symbol>,
    pub imports: Vec<String>,
    pub references: Vec<Reference>,
    pub has_symbols: bool,
}

struct Spec {
    name: &'static str,
    defs: &'static [(&'static str, &'static str)],
    imports: &'static [&'static str],
    idents: &'static [&'static str],
}

const RUST: Spec = Spec {
    name: "rust",
    defs: &[
        ("function_item", "fn"),
        ("struct_item", "struct"),
        ("enum_item", "enum"),
        ("trait_item", "trait"),
        ("impl_item", "impl"),
        ("const_item", "const"),
        ("static_item", "static"),
        ("mod_item", "mod"),
        ("macro_definition", "macro"),
    ],
    imports: &["use_declaration"],
    idents: &["identifier", "type_identifier"],
};

const PYTHON: Spec = Spec {
    name: "python",
    defs: &[("function_definition", "fn"), ("class_definition", "class")],
    imports: &["import_statement", "import_from_statement"],
    idents: &["identifier"],
};

const JAVASCRIPT: Spec = Spec {
    name: "javascript",
    defs: &[
        ("function_declaration", "fn"),
        ("class_declaration", "class"),
        ("method_definition", "method"),
        ("variable_declarator", "var"),
    ],
    imports: &["import_statement"],
    idents: &["identifier", "property_identifier"],
};

const TYPESCRIPT: Spec = Spec {
    name: "typescript",
    defs: &[
        ("function_declaration", "fn"),
        ("class_declaration", "class"),
        ("method_definition", "method"),
        ("interface_declaration", "interface"),
        ("type_alias_declaration", "type"),
        ("enum_declaration", "enum"),
        ("variable_declarator", "var"),
    ],
    imports: &["import_statement"],
    idents: &["identifier", "property_identifier", "type_identifier"],
};

const GO: Spec = Spec {
    name: "go",
    defs: &[
        ("function_declaration", "fn"),
        ("method_declaration", "method"),
        ("type_declaration", "type"),
    ],
    imports: &["import_declaration"],
    idents: &["identifier", "type_identifier"],
};

const JAVA: Spec = Spec {
    name: "java",
    defs: &[
        ("method_declaration", "method"),
        ("class_declaration", "class"),
        ("interface_declaration", "interface"),
        ("enum_declaration", "enum"),
    ],
    imports: &["import_declaration"],
    idents: &["identifier"],
};

const C: Spec = Spec {
    name: "c",
    defs: &[
        ("function_definition", "fn"),
        ("struct_specifier", "struct"),
        ("enum_specifier", "enum"),
        ("type_definition", "typedef"),
    ],
    imports: &["preproc_include"],
    idents: &["identifier", "type_identifier"],
};

const CPP: Spec = Spec {
    name: "cpp",
    defs: &[
        ("function_definition", "fn"),
        ("class_specifier", "class"),
        ("struct_specifier", "struct"),
        ("namespace_definition", "namespace"),
        ("enum_specifier", "enum"),
    ],
    imports: &["preproc_include"],
    idents: &["identifier", "type_identifier", "field_identifier"],
};

fn spec_for_ext(ext: &str) -> Option<(&'static Spec, Language)> {
    let (spec, lang) = match ext {
        "rs" => (&RUST, tree_sitter_rust::LANGUAGE.into()),
        "py" | "pyi" => (&PYTHON, tree_sitter_python::LANGUAGE.into()),
        "js" | "jsx" | "mjs" | "cjs" => (&JAVASCRIPT, tree_sitter_javascript::LANGUAGE.into()),
        "ts" | "tsx" => (&TYPESCRIPT, tree_sitter_typescript::LANGUAGE_TYPESCRIPT.into()),
        "go" => (&GO, tree_sitter_go::LANGUAGE.into()),
        "java" => (&JAVA, tree_sitter_java::LANGUAGE.into()),
        "c" | "h" => (&C, tree_sitter_c::LANGUAGE.into()),
        "cc" | "cpp" | "cxx" | "hpp" | "hh" | "hxx" => (&CPP, tree_sitter_cpp::LANGUAGE.into()),
        _ => return None,
    };
    Some((spec, lang))
}

pub fn language_name(ext: &str) -> Option<&'static str> {
    spec_for_ext(ext).map(|(s, _)| s.name)
}

/// Parse a file. Unknown extensions return an empty `ParsedFile` flagged as
/// symbol-less, which the retrieval layer labels "无符号信息".
pub fn parse(ext: &str, source: &str) -> ParsedFile {
    let Some((spec, lang)) = spec_for_ext(ext) else {
        return ParsedFile { lang: "plain".into(), has_symbols: false, ..Default::default() };
    };
    let mut parser = Parser::new();
    if parser.set_language(&lang).is_err() {
        return ParsedFile { lang: spec.name.into(), has_symbols: false, ..Default::default() };
    }
    let Some(tree) = parser.parse(source, None) else {
        return ParsedFile { lang: spec.name.into(), has_symbols: false, ..Default::default() };
    };

    let bytes = source.as_bytes();
    let mut out = ParsedFile { lang: spec.name.into(), has_symbols: false, ..Default::default() };

    // Pass 1: definitions and imports.
    collect_defs(tree.root_node(), bytes, spec, &mut out);
    out.has_symbols = !out.symbols.is_empty();

    // Pass 2: references, now that the symbol set is known.
    let names: std::collections::HashSet<String> = out.symbols.iter().map(|s| s.name.clone()).collect();
    if !names.is_empty() {
        collect_refs(tree.root_node(), bytes, spec, &names, None, &mut out);
    }
    out
}

fn collect_defs(node: Node<'_>, src: &[u8], spec: &Spec, out: &mut ParsedFile) {
    let kind = node.kind();

    if let Some((_, sym_kind)) = spec.defs.iter().find(|(k, _)| *k == kind) {
        if let Some(name) = extract_name(node, src) {
            out.symbols.push(Symbol {
                name,
                kind: (*sym_kind).to_string(),
                line: node.start_position().row as u32 + 1,
            });
        }
    }

    if spec.imports.contains(&kind) {
        if let Ok(text) = node.utf8_text(src) {
            let t = text.trim().replace('\n', " ");
            if !t.is_empty() {
                out.imports.push(t.chars().take(200).collect());
            }
        }
    }

    let mut cursor = node.walk();
    for child in node.children(&mut cursor) {
        collect_defs(child, src, spec, out);
    }
}

fn collect_refs(
    node: Node<'_>,
    src: &[u8],
    spec: &Spec,
    names: &std::collections::HashSet<String>,
    enclosing: Option<&str>,
    out: &mut ParsedFile,
) {
    let kind = node.kind();

    if spec.defs.iter().any(|(k, _)| *k == kind) {
        if let Some(n) = extract_name(node, src) {
            let mut cursor = node.walk();
            for child in node.children(&mut cursor) {
                collect_refs(child, src, spec, names, Some(&n), out);
            }
            return;
        }
    }

    if spec.idents.contains(&kind) {
        if let Ok(text) = node.utf8_text(src) {
            if names.contains(text) {
                out.references.push(Reference {
                    name: text.to_string(),
                    line: node.start_position().row as u32 + 1,
                    from_symbol: enclosing.map(|s| s.to_string()),
                });
            }
        }
    }

    let mut cursor = node.walk();
    for child in node.children(&mut cursor) {
        collect_refs(child, src, spec, names, enclosing, out);
    }
}

fn extract_name(node: Node<'_>, src: &[u8]) -> Option<String> {
    if let Some(n) = node.child_by_field_name("name") {
        if let Ok(t) = n.utf8_text(src) {
            let t = t.trim();
            if !t.is_empty() {
                return Some(t.to_string());
            }
        }
    }
    // impl blocks: `impl Foo` / `impl Trait for Foo`
    if node.kind() == "impl_item" {
        if let Some(t) = node.child_by_field_name("type") {
            if let Ok(s) = t.utf8_text(src) {
                return Some(s.trim().to_string());
            }
        }
    }
    // C/C++ function definitions nest the name under declarator.
    if node.kind() == "function_definition" {
        if let Some(d) = node.child_by_field_name("declarator") {
            if let Some(n) = deepest_identifier(d, src) {
                return Some(n);
            }
        }
    }
    // Fallback: first identifier-ish child.
    let mut cursor = node.walk();
    for child in node.children(&mut cursor) {
        let k = child.kind();
        if k == "identifier" || k == "type_identifier" || k == "field_identifier" || k == "property_identifier" {
            if let Ok(t) = child.utf8_text(src) {
                let t = t.trim();
                if !t.is_empty() {
                    return Some(t.to_string());
                }
            }
        }
    }
    None
}

fn deepest_identifier(node: Node<'_>, src: &[u8]) -> Option<String> {
    let k = node.kind();
    if k == "identifier" || k == "field_identifier" || k == "type_identifier" {
        return node.utf8_text(src).ok().map(|s| s.trim().to_string());
    }
    let mut cursor = node.walk();
    for child in node.children(&mut cursor) {
        if let Some(n) = deepest_identifier(child, src) {
            return Some(n);
        }
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn rust_symbols_and_refs() {
        let src = r#"
use std::io;
pub struct Foo { x: i32 }
pub fn alpha() { beta(); }
pub fn beta() { let f = Foo { x: 1 }; }
"#;
        let p = parse("rs", src);
        assert!(p.has_symbols);
        let names: Vec<&str> = p.symbols.iter().map(|s| s.name.as_str()).collect();
        assert!(names.contains(&"alpha"));
        assert!(names.contains(&"beta"));
        assert!(names.contains(&"Foo"));
        assert!(!p.imports.is_empty());
        assert!(p.references.iter().any(|r| r.name == "beta"));
    }

    #[test]
    fn python_symbols() {
        let p = parse("py", "import os\nclass A:\n    def m(self):\n        pass\n");
        let names: Vec<&str> = p.symbols.iter().map(|s| s.name.as_str()).collect();
        assert!(names.contains(&"A"));
        assert!(names.contains(&"m"));
        assert!(p.imports.iter().any(|i| i.contains("import os")));
    }

    #[test]
    fn unknown_extension_has_no_symbols() {
        let p = parse("xyz", "whatever");
        assert!(!p.has_symbols);
        assert_eq!(p.lang, "plain");
    }

    #[test]
    fn c_function_name_from_declarator() {
        let p = parse("c", "int add(int a, int b) { return a + b; }");
        assert!(p.symbols.iter().any(|s| s.name == "add"), "{:?}", p.symbols);
    }

    #[test]
    fn typescript_interface() {
        let p = parse("ts", "export interface User { id: string }\nexport function f(): void {}");
        let names: Vec<&str> = p.symbols.iter().map(|s| s.name.as_str()).collect();
        assert!(names.contains(&"User"), "{names:?}");
        assert!(names.contains(&"f"));
    }
}
