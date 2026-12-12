use std::fs;
use std::path::{Component, Path, PathBuf};

use tree_sitter::{Language, Node, Parser};

use crate::versions::{normalize_rel, FileVersionTable, ObserveOutcome};
use crate::CodeError;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LangKind {
    Rust,
    Python,
    Go,
    TypeScript,
    Tsx,
}

impl LangKind {
    pub fn from_path(path: &Path) -> Option<Self> {
        let ext = path.extension()?.to_str()?.to_ascii_lowercase();
        match ext.as_str() {
            "rs" => Some(Self::Rust),
            "py" => Some(Self::Python),
            "go" => Some(Self::Go),
            "ts" | "mts" | "cts" | "js" | "mjs" | "cjs" => Some(Self::TypeScript),
            "tsx" | "jsx" => Some(Self::Tsx),
            _ => None,
        }
    }

    fn language(self) -> Language {
        match self {
            Self::Rust => tree_sitter_rust::LANGUAGE.into(),
            Self::Python => tree_sitter_python::LANGUAGE.into(),
            Self::Go => tree_sitter_go::LANGUAGE.into(),
            Self::TypeScript => tree_sitter_typescript::LANGUAGE_TYPESCRIPT.into(),
            Self::Tsx => tree_sitter_typescript::LANGUAGE_TSX.into(),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SymbolInfo {
    pub kind: String,
    pub name: String,
    pub start_line: usize,
    pub end_line: usize,
    pub depth: usize,
}

/// Safely resolve `rel_path` inside `workspace_root`, rejecting `..` escapes.
pub fn resolve_workspace_path(root: &Path, rel_path: &str) -> Result<(PathBuf, String), CodeError> {
    let norm = normalize_rel(rel_path);
    let rel = Path::new(&norm);
    for comp in rel.components() {
        if matches!(comp, Component::ParentDir | Component::RootDir | Component::Prefix(_)) {
            return Err(CodeError::PathTraversal(rel_path.to_string()));
        }
    }
    let full = if norm.is_empty() || norm == "." {
        root.to_path_buf()
    } else {
        root.join(rel)
    };
    Ok((full, if norm.is_empty() { ".".to_string() } else { norm }))
}

/// Extract structural symbols (functions, structs, classes, impls, etc.) using tree-sitter.
pub fn extract_symbols(path: &Path, source: &str) -> Vec<SymbolInfo> {
    let Some(lang_kind) = LangKind::from_path(path) else {
        return Vec::new();
    };
    let mut parser = Parser::new();
    if parser.set_language(&lang_kind.language()).is_err() {
        return Vec::new();
    }
    let Some(tree) = parser.parse(source, None) else {
        return Vec::new();
    };

    let mut out = Vec::new();
    let root = tree.root_node();
    collect_node(lang_kind, root, source.as_bytes(), 0, &mut out);
    out
}

fn collect_node(
    lang: LangKind,
    node: Node<'_>,
    src: &[u8],
    depth: usize,
    out: &mut Vec<SymbolInfo>,
) {
    let kind_str = node.kind();
    let mut child_depth = depth;

    if let Some((sym_kind, sym_name, recurse_inside)) = classify_node(lang, node, kind_str, src) {
        let start_line = node.start_position().row + 1;
        let end_line = node.end_position().row + 1;
        out.push(SymbolInfo {
            kind: sym_kind.to_string(),
            name: sym_name,
            start_line,
            end_line,
            depth,
        });
        if !recurse_inside {
            return;
        }
        child_depth = depth + 1;
    }

    let mut cursor = node.walk();
    for child in node.children(&mut cursor) {
        collect_node(lang, child, src, child_depth, out);
    }
}

fn classify_node(
    lang: LangKind,
    node: Node<'_>,
    kind: &str,
    src: &[u8],
) -> Option<(&'static str, String, bool)> {
    match lang {
        LangKind::Rust => match kind {
            "function_item" => Some(("fn", field_text(node, "name", src)?, false)),
            "function_signature_item" => Some(("fn", field_text(node, "name", src)?, false)),
            "struct_item" => Some(("struct", field_text(node, "name", src)?, false)),
            "enum_item" => Some(("enum", field_text(node, "name", src)?, false)),
            "trait_item" => Some(("trait", field_text(node, "name", src)?, true)),
            "mod_item" => Some(("mod", field_text(node, "name", src)?, true)),
            "type_item" => Some(("type", field_text(node, "name", src)?, false)),
            "impl_item" => {
                let ty = field_text(node, "type", src).unwrap_or_else(|| "?".into());
                let name = if let Some(tr) = field_text(node, "trait", src) {
                    format!("{tr} for {ty}")
                } else {
                    ty
                };
                Some(("impl", name, true))
            }
            _ => None,
        },
        LangKind::Python => match kind {
            "function_definition" => Some(("def", field_text(node, "name", src)?, false)),
            "class_definition" => Some(("class", field_text(node, "name", src)?, true)),
            _ => None,
        },
        LangKind::Go => match kind {
            "function_declaration" => Some(("func", field_text(node, "name", src)?, false)),
            "method_declaration" => Some(("method", field_text(node, "name", src)?, false)),
            "type_spec" => Some(("type", field_text(node, "name", src)?, false)),
            _ => None,
        },
        LangKind::TypeScript | LangKind::Tsx => match kind {
            "function_declaration" => Some(("fn", field_text(node, "name", src)?, false)),
            "method_definition" => Some(("method", field_text(node, "name", src)?, false)),
            "class_declaration" => Some(("class", field_text(node, "name", src)?, true)),
            "interface_declaration" => Some(("interface", field_text(node, "name", src)?, false)),
            "type_alias_declaration" => Some(("type", field_text(node, "name", src)?, false)),
            "enum_declaration" => Some(("enum", field_text(node, "name", src)?, false)),
            _ => None,
        },
    }
}

fn field_text(node: Node<'_>, field: &str, src: &[u8]) -> Option<String> {
    let child = node.child_by_field_name(field)?;
    child
        .utf8_text(src)
        .ok()
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
}

/// Generate symbol outline for a single file (`F:<path>#v<N>` + symbol tree).
pub fn outline_file(
    root: &Path,
    rel_path: &str,
    versions: &mut FileVersionTable,
) -> Result<String, CodeError> {
    let (full, norm) = resolve_workspace_path(root, rel_path)?;
    let content = fs::read_to_string(&full)?;
    let ver = match versions.observe(&norm, &content) {
        ObserveOutcome::Fresh { version }
        | ObserveOutcome::Unchanged { version }
        | ObserveOutcome::Changed {
            new_version: version,
            ..
        } => version,
    };

    let syms = extract_symbols(&full, &content);
    let total_lines = content.lines().count();
    let mut out = format!("F:{norm}#v{ver} ({total_lines}L)");
    for s in syms {
        let indent = "  ".repeat(s.depth);
        out.push_str(&format!(
            "\n{indent}{} {} L{}-{}",
            s.kind, s.name, s.start_line, s.end_line
        ));
    }
    Ok(out)
}

/// Generate a compact repository symbol map for a directory up to `max_depth`.
pub fn outline_dir(
    root: &Path,
    rel_dir: &str,
    max_depth: usize,
    versions: &mut FileVersionTable,
) -> Result<String, CodeError> {
    let (full, norm) = resolve_workspace_path(root, rel_dir)?;
    if full.is_file() {
        return outline_file(root, &norm, versions);
    }

    let mut files = Vec::new();
    collect_files(&full, root, 0, max_depth, &mut files)?;
    files.sort();

    let mut lines = Vec::new();
    lines.push(format!("MAP:{norm} ({} files)", files.len()));
    for rel in files.into_iter().take(60) {
        let full_f = root.join(&rel);
        let Ok(content) = fs::read_to_string(&full_f) else {
            continue;
        };
        let syms = extract_symbols(&full_f, &content);
        let top_syms: Vec<String> = syms
            .into_iter()
            .filter(|s| s.depth == 0)
            .take(8)
            .map(|s| format!("{}({}-{})", s.name, s.start_line, s.end_line))
            .collect();
        let line_count = content.lines().count();
        if top_syms.is_empty() {
            lines.push(format!("{rel} ({line_count}L)"));
        } else {
            lines.push(format!("{rel} ({line_count}L): {}", top_syms.join(", ")));
        }
    }
    Ok(lines.join("\n"))
}

pub(crate) fn collect_files(
    dir: &Path,
    root: &Path,
    cur_depth: usize,
    max_depth: usize,
    out: &mut Vec<String>,
) -> Result<(), CodeError> {
    if cur_depth > max_depth {
        return Ok(());
    }
    let mut entries: Vec<_> = fs::read_dir(dir)?.filter_map(Result::ok).collect();
    entries.sort_by_key(|e| e.file_name());

    for entry in entries {
        let name = entry.file_name();
        let name_s = name.to_string_lossy();
        if matches!(
            name_s.as_ref(),
            ".git" | "target" | "node_modules" | "__pycache__" | ".ferrite"
        ) {
            continue;
        }
        let path = entry.path();
        if path.is_dir() {
            collect_files(&path, root, cur_depth + 1, max_depth, out)?;
        } else if path.is_file() {
            if let Ok(rel) = path.strip_prefix(root) {
                out.push(normalize_rel(&rel.to_string_lossy()));
            }
        }
    }
    Ok(())
}

/// A numbered interval that may be marked as seen only after its source is delivered.
#[derive(Debug)]
pub struct ReadReceipt {
    path: String,
    version: u32,
    start: u32,
    end: u32,
}

impl ReadReceipt {
    pub fn delivered(self, versions: &mut FileVersionTable) {
        if versions.get(&self.path).is_some_and(|rec| rec.version == self.version) {
            versions.mark_range_sent(&self.path, self.start, self.end);
        }
    }
}

/// Synchronous direct delivery (no transport paging or discarded results).
pub fn read_code(
    root: &Path, rel_path: &str, sym: Option<&str>, range: Option<(usize, usize)>,
    versions: &mut FileVersionTable,
) -> Result<String, CodeError> {
    let (text, receipt) = prepare_read_code(root, rel_path, sym, range, versions)?;
    if let Some(receipt) = receipt {
        receipt.delivered(versions);
    }
    Ok(text)
}

/// Observe the latest version but defer delivery accounting to the transport.
pub fn prepare_read_code(
    root: &Path,
    rel_path: &str,
    sym: Option<&str>,
    range: Option<(usize, usize)>,
    versions: &mut FileVersionTable,
) -> Result<(String, Option<ReadReceipt>), CodeError> {
    let (full, norm) = resolve_workspace_path(root, rel_path)?;
    let content = fs::read_to_string(&full)?;
    let file_lines: Vec<&str> = content.lines().collect();
    let total_lines = file_lines.len().max(1);

    let outcome = versions.observe(&norm, &content);
    if let ObserveOutcome::Changed {
        prev_version,
        new_version,
        diff,
    } = outcome
    {
        return Ok((format!(
            "F:{norm}#v{new_version} (diff v{prev_version}->v{new_version})\n{}",
            diff.trim_end()
        ), None));
    }

    let version = match outcome {
        ObserveOutcome::Fresh { version } | ObserveOutcome::Unchanged { version } => version,
        ObserveOutcome::Changed { .. } => unreachable!(),
    };

    let (start_line, end_line) = if let Some(sym_name) = sym {
        let syms = extract_symbols(&full, &content);
        let found = syms
            .iter()
            .find(|s| s.name == sym_name)
            .or_else(|| syms.iter().find(|s| s.name.ends_with(sym_name)))
            .ok_or_else(|| CodeError::SymbolNotFound {
                path: norm.clone(),
                sym: sym_name.to_string(),
            })?;
        (found.start_line, found.end_line)
    } else if let Some((s, e)) = range {
        let s = s.max(1).min(total_lines);
        let e = e.max(s).min(total_lines);
        (s, e)
    } else {
        (1, total_lines.min(120))
    };

    if matches!(outcome, ObserveOutcome::Unchanged { .. })
        && versions.is_range_covered(&norm, start_line as u32, end_line as u32)
    {
        return Ok((format!("=same F:{norm}#v{version} L{start_line}-{end_line}"), None));
    }

    let mut out = format!("F:{norm}#v{version} L{start_line}-{end_line}");
    if !file_lines.is_empty() {
        for lineno in start_line..=end_line {
            if let Some(text) = file_lines.get(lineno - 1) {
                out.push_str(&format!("\n{lineno}:{text}"));
            }
        }
    }
    Ok((out, Some(ReadReceipt { path: norm, version, start: start_line as u32, end: end_line as u32 })))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn tree_sitter_outlines_rust_python_go_ts() {
        let rs_syms = extract_symbols(
            Path::new("a.rs"),
            "struct Auth { id: u32 }\nimpl Auth {\n  fn verify(&self) -> bool { true }\n}\nfn helper() {}\n",
        );
        assert!(rs_syms.iter().any(|s| s.kind == "struct" && s.name == "Auth"));
        assert!(rs_syms.iter().any(|s| s.kind == "fn" && s.name == "verify"));
        assert!(rs_syms.iter().any(|s| s.kind == "fn" && s.name == "helper"));

        let py_syms = extract_symbols(
            Path::new("a.py"),
            "class Service:\n    def run(self):\n        return 1\n",
        );
        assert!(py_syms.iter().any(|s| s.kind == "class" && s.name == "Service"));
        assert!(py_syms.iter().any(|s| s.kind == "def" && s.name == "run"));

        let go_syms = extract_symbols(
            Path::new("a.go"),
            "package main\ntype Cfg struct{}\nfunc main() {}\n",
        );
        assert!(go_syms.iter().any(|s| s.kind == "type" && s.name == "Cfg"));
        assert!(go_syms.iter().any(|s| s.kind == "func" && s.name == "main"));

        let ts_syms = extract_symbols(
            Path::new("a.ts"),
            "interface User { id: number }\nfunction greet(u: User) { return u.id; }\n",
        );
        assert!(ts_syms.iter().any(|s| s.kind == "interface" && s.name == "User"));
        assert!(ts_syms.iter().any(|s| s.kind == "fn" && s.name == "greet"));
    }

    #[test]
    fn read_code_dedup_and_external_change_diff() {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("lib.rs");
        fs::write(&file, "fn add(a: i32, b: i32) -> i32 {\n    a + b\n}\n").unwrap();

        let mut vt = FileVersionTable::new();
        let r1 = read_code(dir.path(), "lib.rs", Some("add"), None, &mut vt).unwrap();
        assert!(r1.starts_with("F:lib.rs#v1 L1-3\n1:fn add"));

        // Second read of unchanged file returns zero content.
        let r2 = read_code(dir.path(), "lib.rs", Some("add"), None, &mut vt).unwrap();
        assert_eq!(r2, "=same F:lib.rs#v1 L1-3");

        // External edit triggers unified diff on next read.
        fs::write(&file, "fn add(a: i32, b: i32) -> i32 {\n    a + b + 1\n}\n").unwrap();
        let r3 = read_code(dir.path(), "lib.rs", Some("add"), None, &mut vt).unwrap();
        assert!(r3.contains("F:lib.rs#v2 (diff v1->v2)"));
        assert!(r3.contains("-    a + b"));
        assert!(r3.contains("+    a + b + 1"));
    }
}
