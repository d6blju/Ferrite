use std::collections::HashMap;
use std::fs;
use std::path::{Component, Path, PathBuf};

use tree_sitter::{Language, Node, Parser};

use crate::versions::{merge_range, normalize_rel, FileVersionTable, ObserveOutcome};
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
    pub qualified_name: String,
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
    collect_node(lang_kind, root, source.as_bytes(), 0, None, &mut out);
    out
}

fn collect_node(
    lang: LangKind,
    node: Node<'_>,
    src: &[u8],
    depth: usize,
    parent_scope: Option<&str>,
    out: &mut Vec<SymbolInfo>,
) {
    let kind_str = node.kind();
    let mut child_depth = depth;
    let mut next_scope: Option<String> = parent_scope.map(ToString::to_string);

    if let Some((sym_kind, sym_name, recurse_inside)) = classify_node(lang, node, kind_str, src) {
        let start_line = node.start_position().row + 1;
        let end_line = node.end_position().row + 1;
        let scope_segment = if sym_kind == "impl" {
            sym_name.rsplit(" for ").next().unwrap_or(&sym_name)
        } else {
            sym_name.as_str()
        };
        let computed_next_scope = match parent_scope {
            Some(prefix) if sym_kind != "impl" => format!("{prefix}.{scope_segment}"),
            _ => scope_segment.to_string(),
        };
        let qualified_name = match parent_scope {
            Some(prefix) if sym_kind != "impl" => format!("{prefix}.{sym_name}"),
            _ => sym_name.clone(),
        };
        out.push(SymbolInfo {
            kind: sym_kind.to_string(),
            name: sym_name,
            qualified_name,
            start_line,
            end_line,
            depth,
        });
        if !recurse_inside {
            return;
        }
        child_depth = depth + 1;
        next_scope = Some(computed_next_scope);
    }

    let mut cursor = node.walk();
    for child in node.children(&mut cursor) {
        collect_node(
            lang,
            child,
            src,
            child_depth,
            next_scope.as_deref(),
            out,
        );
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

    let total_files = files.len();
    let mut lines = Vec::new();
    lines.push(format!("MAP:{norm} ({total_files} files)"));
    for rel in files.into_iter().take(60) {
        let full_f = root.join(&rel);
        if let Ok(meta) = fs::metadata(&full_f) {
            if meta.len() > 4 * 1024 * 1024 {
                lines.push(format!("{rel} ({}B, skipped large file)", meta.len()));
                continue;
            }
        }
        let Ok(content) = fs::read_to_string(&full_f) else {
            continue;
        };
        let syms = extract_symbols(&full_f, &content);
        let top_syms: Vec<String> = syms
            .into_iter()
            .filter(|s| s.depth <= 1)
            .take(10)
            .map(|s| {
                let label = if s.depth > 0 { &s.qualified_name } else { &s.name };
                format!("{label}({}-{})", s.start_line, s.end_line)
            })
            .collect();
        let line_count = content.lines().count();
        if top_syms.is_empty() {
            lines.push(format!("{rel} ({line_count}L)"));
        } else {
            lines.push(format!("{rel} ({line_count}L): {}", top_syms.join(", ")));
        }
    }
    if total_files > 60 {
        lines.push(format!(
            "... (+{} more files omitted; pass a subdirectory path to outline or find)",
            total_files - 60
        ));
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

/// Read a file by symbol name or line range with version deduplication and diff emission.
pub fn read_code(
    root: &Path,
    rel_path: &str,
    sym: Option<&str>,
    range: Option<(usize, usize)>,
    versions: &mut FileVersionTable,
) -> Result<String, CodeError> {
    read_code_with_inline_limit(root, rel_path, sym, range, versions, usize::MAX)
}

/// Only mark ranges whose full numbered source fits the caller's inline budget.
pub fn read_code_with_inline_limit(
    root: &Path,
    rel_path: &str,
    sym: Option<&str>,
    range: Option<(usize, usize)>,
    versions: &mut FileVersionTable,
    inline_limit: usize,
) -> Result<String, CodeError> {
    render_read(root, rel_path, sym, range, versions, Delivery::Inline(inline_limit))
}

/// A batch may consume a read internally, page it, or drop it on an early return.
/// Keep intra-batch deduplication separate from what the model has actually seen.
#[derive(Default)]
pub struct BatchReads {
    ranges: HashMap<(String, u32), Vec<(u32, u32)>>,
    inline: HashMap<String, SourceRange>,
}

struct SourceRange {
    path: String,
    version: u32,
    start: u32,
    end: u32,
}

impl BatchReads {
    pub fn read(
        &mut self,
        root: &Path,
        rel_path: &str,
        sym: Option<&str>,
        range: Option<(usize, usize)>,
        versions: &mut FileVersionTable,
    ) -> Result<String, CodeError> {
        render_read(root, rel_path, sym, range, versions, Delivery::Batch(self))
    }

    /// Only exact, locally rendered source can establish coverage. Never parse a
    /// filename, version or range supplied by an arbitrary command's output.
    pub fn confirm_inline(&self, versions: &mut FileVersionTable, text: &str) {
        let Some(source) = self.inline.get(text) else {
            return;
        };
        if versions.get(&source.path).is_some_and(|rec| rec.version == source.version) {
            versions.mark_range_sent(&source.path, source.start, source.end);
        }
    }
}

enum Delivery<'a> {
    Inline(usize),
    Batch(&'a mut BatchReads),
}

fn render_read(
    root: &Path,
    rel_path: &str,
    sym: Option<&str>,
    range: Option<(usize, usize)>,
    versions: &mut FileVersionTable,
    mut delivery: Delivery<'_>,
) -> Result<String, CodeError> {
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
        return Ok(format!(
            "F:{norm}#v{new_version} (diff v{prev_version}->v{new_version})\n{}",
            diff.trim_end()
        ));
    }

    let version = match outcome {
        ObserveOutcome::Fresh { version } | ObserveOutcome::Unchanged { version } => version,
        ObserveOutcome::Changed { .. } => unreachable!(),
    };

    let (start_line, end_line) = if let Some(sym_name) = sym {
        let syms = extract_symbols(&full, &content);
        let found = resolve_symbol(&syms, &norm, sym_name)?;
        (found.start_line, found.end_line)
    } else if let Some((s, e)) = range {
        let s = s.max(1).min(total_lines);
        let e = e.max(s).min(total_lines);
        (s, e)
    } else {
        (1, total_lines.min(120))
    };

    let (start, end) = (start_line as u32, end_line as u32);
    let covered = match &mut delivery {
        Delivery::Inline(_) => versions.is_range_covered(&norm, start, end),
        Delivery::Batch(batch) => {
            let ranges = batch.ranges.entry((norm.clone(), version))
                .or_insert_with(|| versions.sent_ranges(&norm));
            let covered = ranges.iter().any(|&(a, b)| a <= start && end <= b);
            if !covered {
                merge_range(ranges, start, end);
            }
            covered
        }
    };
    if covered {
        return Ok(format!("=same F:{norm}#v{version} L{start_line}-{end_line}"));
    }

    let mut out = format!("F:{norm}#v{version} L{start_line}-{end_line}");
    if !file_lines.is_empty() {
        for lineno in start_line..=end_line {
            if let Some(text) = file_lines.get(lineno - 1) {
                out.push_str(&format!("\n{lineno}:{text}"));
            }
        }
    }
    match delivery {
        Delivery::Inline(limit) => {
            if out.len() <= limit {
                versions.mark_range_sent(&norm, start, end);
            }
        }
        Delivery::Batch(batch) => {
            if out.len() <= fe_io::pool::INLINE_THRESHOLD_BYTES {
                batch.inline.insert(out.clone(), SourceRange { path: norm, version, start, end });
            }
        }
    }
    Ok(out)
}

fn resolve_symbol<'a>(
    syms: &'a [SymbolInfo],
    path: &str,
    sym_name: &str,
) -> Result<&'a SymbolInfo, CodeError> {
    let query = sym_name.replace("::", ".");
    let format_candidates = |matches: &[&SymbolInfo]| -> String {
        matches
            .iter()
            .take(12)
            .map(|s| format!("{}@L{}-{}", s.qualified_name, s.start_line, s.end_line))
            .collect::<Vec<_>>()
            .join(", ")
    };

    let exact_qual: Vec<&SymbolInfo> = syms
        .iter()
        .filter(|s| s.qualified_name == query)
        .collect();
    if exact_qual.len() == 1 {
        return Ok(exact_qual[0]);
    }
    if exact_qual.len() > 1 {
        return Err(CodeError::SymbolAmbiguous {
            path: path.to_string(),
            sym: sym_name.to_string(),
            count: exact_qual.len(),
            candidates: format_candidates(&exact_qual),
        });
    }

    let exact_name: Vec<&SymbolInfo> = syms.iter().filter(|s| s.name == query).collect();
    if exact_name.len() == 1 {
        return Ok(exact_name[0]);
    }
    if exact_name.len() > 1 {
        return Err(CodeError::SymbolAmbiguous {
            path: path.to_string(),
            sym: sym_name.to_string(),
            count: exact_name.len(),
            candidates: format_candidates(&exact_name),
        });
    }

    let dot_suffix = format!(".{query}");
    let suffix: Vec<&SymbolInfo> = syms
        .iter()
        .filter(|s| s.qualified_name.ends_with(&dot_suffix) || s.name.ends_with(&query))
        .collect();
    match suffix.as_slice() {
        [only] => Ok(*only),
        [] => Err(CodeError::SymbolNotFound {
            path: path.to_string(),
            sym: sym_name.to_string(),
        }),
        many => Err(CodeError::SymbolAmbiguous {
            path: path.to_string(),
            sym: sym_name.to_string(),
            count: many.len(),
            candidates: format_candidates(many),
        }),
    }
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
    fn batch_only_commits_source_present_in_the_final_inline_results() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        let file = "sample.txt";
        fs::write(root.join(file), format!("old\nhidden\nkept\n{}\n", "x".repeat(2000))).unwrap();
        let mut vt = FileVersionTable::new();
        read_code(root, file, None, Some((1, 1)), &mut vt).unwrap();

        let mut batch = BatchReads::default();
        batch.read(root, file, None, Some((2, 2)), &mut vt).unwrap();
        let kept = batch.read(root, file, None, Some((3, 3)), &mut vt).unwrap();
        let paged = batch.read(root, file, None, Some((4, 4)), &mut vt).unwrap();
        assert!(paged.len() > fe_io::pool::INLINE_THRESHOLD_BYTES);
        // Guards and references still see the same deduplication within a batch.
        assert_eq!(batch.read(root, file, None, None, &mut vt).unwrap(), "=same F:sample.txt#v1 L1-4");
        assert_eq!(vt.sent_ranges(file), vec![(1, 1)]);

        batch.confirm_inline(&mut vt, "F:sample.txt#v1 L2-2\n2:invented");
        batch.confirm_inline(&mut vt, &kept);
        assert_eq!(vt.sent_ranges(file), vec![(1, 1), (3, 3)]);
        let hidden = read_code(root, file, None, Some((2, 2)), &mut vt).unwrap();
        assert!(hidden.ends_with("\n2:hidden"));
        assert_eq!(vt.sent_ranges(file), vec![(1, 3)]);
        assert!(!vt.is_range_covered(file, 4, 4));
    }

    #[test]
    fn dropped_batch_and_old_versions_cannot_hide_fresh_source() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        let file = "sample.txt";
        fs::write(root.join(file), "before\n").unwrap();
        let mut vt = FileVersionTable::new();
        let mut batch = BatchReads::default();
        let first = batch.read(root, file, None, None, &mut vt).unwrap();
        drop(batch);
        let mut next = BatchReads::default();
        assert_eq!(next.read(root, file, None, None, &mut vt).unwrap(), first);
        fs::write(root.join(file), "after\n").unwrap();
        let diff = next.read(root, file, None, None, &mut vt).unwrap();
        next.confirm_inline(&mut vt, &first);
        next.confirm_inline(&mut vt, &diff);
        assert!(vt.sent_ranges(file).is_empty());
        assert_eq!(read_code(root, file, None, None, &mut vt).unwrap(), "F:sample.txt#v2 L1-1\n1:after");
    }

    #[test]
    fn paged_source_preserves_only_inline_ranges_of_the_same_version() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        let path = root.join("data.txt");
        let mut vt = FileVersionTable::new();
        let read = |vt: &mut FileVersionTable, range| {
            read_code_with_inline_limit(root, "data.txt", None, range, vt, 64).unwrap()
        };
        fs::write(&path, format!("first\n{}\n", "a".repeat(100))).unwrap();
        assert!(read(&mut vt, Some((1, 1))).contains("1:first"));
        assert!(read(&mut vt, None).len() > 64);
        assert_eq!(vt.sent_ranges("data.txt"), vec![(1, 1)]);
        assert_eq!(read(&mut vt, Some((1, 1))), "=same F:data.txt#v1 L1-1");

        fs::write(&path, format!("changed\n{}\n", "b".repeat(100))).unwrap();
        let diff = read(&mut vt, None);
        assert!(diff.contains("diff v1->v2") && diff.len() > 64);
        assert!(vt.sent_ranges("data.txt").is_empty());
        assert_eq!(read(&mut vt, Some((1, 1))), "F:data.txt#v2 L1-1\n1:changed");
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

    #[test]
    fn qualified_class_method_resolution_and_multi_method_disambiguation() {
        let dir = tempfile::tempdir().unwrap();
        fs::write(
            dir.path().join("numbers.py"),
            "class Number:\n    def _eval_power(self, e):\n        return None\n\nclass Zero:\n    def _eval_power(self, e):\n        return 0\n",
        )
        .unwrap();
        let mut vt = FileVersionTable::new();

        // Unqualified `_eval_power` matches 2 classes -> returns E:AMBIGUOUS with both locations!
        let amb = read_code(dir.path(), "numbers.py", Some("_eval_power"), None, &mut vt)
            .unwrap_err()
            .to_string();
        assert!(amb.starts_with("E:AMBIGUOUS"));
        assert!(amb.contains("Number._eval_power@L2-3"));
        assert!(amb.contains("Zero._eval_power@L6-7"));

        // Qualified `Zero._eval_power` jumps straight to lines 6-7!
        let zero = read_code(dir.path(), "numbers.py", Some("Zero._eval_power"), None, &mut vt).unwrap();
        assert!(zero.starts_with("F:numbers.py#v1 L6-7\n6:    def _eval_power"));
        assert!(zero.contains("7:        return 0"));
    }
}
