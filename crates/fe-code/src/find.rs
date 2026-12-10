use std::fs;
use std::path::Path;

use regex::Regex;

use crate::symbols::{collect_files, extract_symbols, SymbolInfo};
use crate::CodeError;

const DEFAULT_MAX_RESULTS: usize = 50;

/// Search workspace definitions (`kind=def`) or references (`kind=ref|any`),
/// returning compact `path:line:sym` entries.
pub fn find_in_workspace(
    root: &Path,
    pattern: &str,
    kind: &str,
) -> Result<String, CodeError> {
    let mut files = Vec::new();
    collect_files(root, root, 0, 16, &mut files)?;
    files.sort();

    let re = Regex::new(pattern).unwrap_or_else(|_| Regex::new(&regex::escape(pattern)).unwrap());
    let mut hits = Vec::new();
    let mut total = 0usize;

    for rel in files {
        let full = root.join(&rel);
        let Ok(content) = fs::read_to_string(&full) else {
            continue;
        };

        if kind.eq_ignore_ascii_case("def") {
            let syms = extract_symbols(&full, &content);
            for s in syms {
                if re.is_match(&s.name) {
                    total += 1;
                    if hits.len() < DEFAULT_MAX_RESULTS {
                        hits.push(format!("{rel}:{}:{} {}", s.start_line, s.kind, s.name));
                    }
                }
            }
        } else {
            let syms = extract_symbols(&full, &content);
            for (idx, line) in content.lines().enumerate() {
                if re.is_match(line) {
                    total += 1;
                    if hits.len() < DEFAULT_MAX_RESULTS {
                        let lineno = idx + 1;
                        let enc = enclosing_symbol(&syms, lineno).unwrap_or("-");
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

fn enclosing_symbol<'a>(syms: &'a [SymbolInfo], line: usize) -> Option<&'a str> {
    syms.iter()
        .filter(|s| s.start_line <= line && line <= s.end_line)
        .max_by_key(|s| (s.depth, std::cmp::Reverse(s.end_line - s.start_line)))
        .map(|s| s.name.as_str())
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
}
