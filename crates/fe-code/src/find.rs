use std::fs;
use std::path::Path;

use regex::Regex;

use crate::symbols::{collect_files, extract_symbols, resolve_workspace_path, SymbolInfo};
use crate::CodeError;

const DEFAULT_MAX_RESULTS: usize = 50;
const MAX_FIND_FILE_BYTES: u64 = 4 * 1024 * 1024;

/// Search workspace definitions (`kind=def`) or references (`kind=ref|text`),
/// returning compact `path:line:sym` entries.
pub fn find_in_workspace(
    root: &Path,
    pattern: &str,
    kind: &str,
) -> Result<String, CodeError> {
    find_in_workspace_scoped(root, pattern, kind, None)
}

/// Scoped search over `root` (or relative file/directory `scope_path`), pre-filtering
/// raw file text before invoking `tree-sitter` so multi-thousand-file repositories
/// complete in milliseconds instead of tens of seconds.
pub fn find_in_workspace_scoped(
    root: &Path,
    pattern: &str,
    kind: &str,
    scope_path: Option<&str>,
) -> Result<String, CodeError> {
    let mut files = Vec::new();
    if let Some(scope) = scope_path.map(str::trim).filter(|s| !s.is_empty() && *s != ".") {
        let (full_scope, norm_scope) = resolve_workspace_path(root, scope)?;
        if !full_scope.exists() {
            return Err(CodeError::Io(std::io::Error::new(
                std::io::ErrorKind::NotFound,
                format!("search path not found: {norm_scope}"),
            )));
        }
        if full_scope.is_file() {
            files.push(norm_scope);
        } else {
            collect_files(&full_scope, root, 0, 16, &mut files)?;
            files.sort();
        }
    } else {
        collect_files(root, root, 0, 16, &mut files)?;
        files.sort();
    }

    let normalized_pat = if kind.eq_ignore_ascii_case("def") && pattern.contains("::") {
        pattern.replace("::", ".")
    } else {
        pattern.to_string()
    };
    let re = Regex::new(&normalized_pat)
        .unwrap_or_else(|_| Regex::new(&regex::escape(&normalized_pat)).unwrap());
    let def_mode = kind.eq_ignore_ascii_case("def");
    let text_mode = kind.eq_ignore_ascii_case("text");
    let def_hints = if def_mode {
        extract_def_prefilter_literals(&normalized_pat)
    } else {
        Vec::new()
    };

    let mut hits = Vec::new();
    let mut total = 0usize;

    for rel in files {
        let full = root.join(&rel);
        let Ok(meta) = fs::metadata(&full) else {
            continue;
        };
        if !meta.is_file() || meta.len() > MAX_FIND_FILE_BYTES {
            continue;
        }
        let Ok(raw) = fs::read(&full) else {
            continue;
        };
        if raw[..raw.len().min(4096)].contains(&0) {
            continue;
        }
        let Ok(content) = String::from_utf8(raw) else {
            continue;
        };

        if def_mode {
            if !def_hints.iter().all(|lit| content.contains(lit.as_str())) {
                continue;
            }
            let syms = extract_symbols(&full, &content);
            for s in syms {
                if re.is_match(&s.name) || re.is_match(&s.qualified_name) {
                    total += 1;
                    if hits.len() < DEFAULT_MAX_RESULTS {
                        let shown = if s.depth > 0 {
                            &s.qualified_name
                        } else {
                            &s.name
                        };
                        hits.push(format!("{rel}:{}:{} {shown}", s.start_line, s.kind));
                    }
                }
            }
        } else {
            // Fast pre-check: skip AST extraction entirely when no line can match `re`.
            if !re.is_match(&content) {
                continue;
            }
            let syms = if !text_mode && hits.len() < DEFAULT_MAX_RESULTS {
                extract_symbols(&full, &content)
            } else {
                Vec::new()
            };
            for (idx, line) in content.lines().enumerate() {
                if re.is_match(line) {
                    total += 1;
                    if hits.len() < DEFAULT_MAX_RESULTS {
                        let lineno = idx + 1;
                        let enc = if text_mode {
                            "-"
                        } else {
                            enclosing_symbol(&syms, lineno).unwrap_or("-")
                        };
                        hits.push(format!("{rel}:{lineno}:{enc} | {}", line.trim()));
                    }
                }
            }
        }
    }

    if total == 0 {
        return Ok("none".to_string());
    }
    if total > hits.len() {
        hits.push(format!("+{} more", total - hits.len()));
    }
    Ok(hits.join("\n"))
}

/// Extract mandatory literal identifier substrings from a definition pattern
/// when the pattern contains no alternation (`|`) or optional quantifiers (`?`, `*`).
/// Every symbol name comes verbatim from UTF-8 slices of the file, so any file lacking
/// a mandatory literal cannot contain a matching definition.
fn extract_def_prefilter_literals(pattern: &str) -> Vec<String> {
    if pattern.contains(['|', '?', '*', '{', '[', '\\']) {
        return Vec::new();
    }
    let trimmed = pattern.trim_start_matches('^').trim_end_matches('$');
    trimmed
        .split('.')
        .filter(|part| {
            !part.is_empty()
                && part
                    .bytes()
                    .all(|b| b.is_ascii_alphanumeric() || b == b'_')
        })
        .map(ToString::to_string)
        .collect()
}

fn enclosing_symbol<'a>(syms: &'a [SymbolInfo], line: usize) -> Option<&'a str> {
    syms.iter()
        .filter(|s| s.start_line <= line && line <= s.end_line)
        .max_by_key(|s| (s.depth, std::cmp::Reverse(s.end_line - s.start_line)))
        .map(|s| {
            if s.depth > 0 {
                s.qualified_name.as_str()
            } else {
                s.name.as_str()
            }
        })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn find_definitions_and_references() {
        let dir = tempfile::tempdir().unwrap();
        fs::write(
            dir.path().join("auth.rs"),
            "pub fn check_token(t: &str) -> bool {\n    !t.is_empty()\n}\n",
        )
        .unwrap();
        fs::write(
            dir.path().join("main.rs"),
            "mod auth;\nfn handle() -> bool {\n    auth::check_token(\"abc\")\n}\n",
        )
        .unwrap();

        let defs = find_in_workspace(dir.path(), "check_token", "def").unwrap();
        assert_eq!(defs, "auth.rs:1:fn check_token");

        let refs = find_in_workspace(dir.path(), "check_token", "ref").unwrap();
        assert!(refs.contains("auth.rs:1:check_token"));
        assert!(refs.contains("main.rs:3:handle"));
    }

    #[test]
    fn scoped_find_resolves_qualified_methods_and_runs_fast_on_1000_files() {
        let dir = tempfile::tempdir().unwrap();
        let pkg = dir.path().join("pkg");
        let noise = dir.path().join("noise");
        fs::create_dir_all(&pkg).unwrap();
        fs::create_dir_all(&noise).unwrap();
        for i in 0..1000 {
            fs::write(
                noise.join(format!("m_{i:04}.py")),
                "class Helper:\n    def compute(self, x):\n        return x + 1\n",
            )
            .unwrap();
        }
        fs::write(
            pkg.join("numbers.py"),
            "class Number:\n    def _eval_power(self, expt):\n        return None\n\nclass Zero(Number):\n    def _eval_power(self, expt):\n        return 0\n",
        )
        .unwrap();

        let t0 = std::time::Instant::now();
        let hit_ref = find_in_workspace(dir.path(), "_eval_power", "ref").unwrap();
        let elapsed_ref = t0.elapsed();
        assert!(hit_ref.contains("pkg/numbers.py:6:Zero._eval_power"));
        assert!(elapsed_ref.as_millis() < 1500, "ref took {:?}", elapsed_ref);

        let t1 = std::time::Instant::now();
        let hit_def = find_in_workspace(dir.path(), "Zero._eval_power", "def").unwrap();
        let elapsed_def = t1.elapsed();
        assert_eq!(hit_def, "pkg/numbers.py:6:def Zero._eval_power");
        assert!(elapsed_def.as_millis() < 1500, "def took {:?}", elapsed_def);

        let scoped = find_in_workspace_scoped(dir.path(), "compute", "def", Some("pkg")).unwrap();
        assert_eq!(scoped, "none");
    }
}
