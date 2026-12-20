use std::collections::HashMap;
use std::path::Path;
use std::process::Stdio;
use std::sync::OnceLock;

use fe_io::{HandlePool, IngestResult};
use regex::Regex;
use tokio::process::Command;

use crate::CodeError;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CheckOutcome {
    pub passed: bool,
    pub compact_text: String,
    pub handle: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct ParsedDiag {
    file: String,
    line: String,
    code: String,
    msg: String,
}

fn rust_err_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| {
        Regex::new(r"^error(?:\[(E\d+)\])?:\s*(.+)$").expect("valid rustc error regex")
    })
}

fn rust_loc_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| Regex::new(r"^\s*-->\s+([^:\s]+):(\d+):(\d+)").expect("valid rust loc"))
}

fn rust_short_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| {
        Regex::new(r"^([^\s:][^:]*):(\d+):\d+:\s*error(?:\[(E\d+)\])?:\s*(.+)$")
            .expect("valid rust short regex")
    })
}

fn tsc_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| {
        Regex::new(r"^([^\s(]+)\((\d+),\d+\):\s*error\s+(TS\d+):\s*(.+)$")
            .expect("valid tsc regex")
    })
}

fn go_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| {
        Regex::new(r"^([^\s:]+\.go):(\d+)(?::\d+)?:\s*(.+)$").expect("valid go regex")
    })
}

fn pytest_fail_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| {
        Regex::new(r"^FAILED\s+([^\s:]+::\S+)\s*-\s*(.+)$").expect("valid pytest regex")
    })
}

fn pytest_loc_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| {
        Regex::new(r"^([^\s:]+\.py):(\d+):\s*([A-Za-z_]\w*Error|AssertionError.*)$")
            .expect("valid pytest loc regex")
    })
}

/// Parse compiler/test output into compact deduplicated `E:<file>:<line>:<code>:<msg>` lines,
/// storing full output into `HandlePool` when large.
pub fn parse_check_output(
    raw: &str,
    passed: bool,
    pool: &mut HandlePool,
) -> Result<CheckOutcome, CodeError> {
    let (inline, handle) = match pool.ingest(raw)? {
        IngestResult::Inline(text) => (Some(text), None),
        IngestResult::Paged(p) => (None, Some(p.handle)),
    };

    if passed {
        // unittest discovery can exit successfully even when the suite was empty.
        let mut counts = raw.lines().filter_map(|line| {
            let mut fields = line.trim().strip_prefix("Ran ")?.split_whitespace();
            let count = fields.next()?.parse::<usize>().ok()?;
            matches!(fields.next()?, "test" | "tests").then_some(count)
        }).peekable();
        if counts.peek().is_some() && counts.all(|count| count == 0) {
            return Ok(CheckOutcome {
                passed: false,
                compact_text: "E:NO_TESTS Ran zero tests. Check discovery or run explicit assertions.".into(),
                handle,
            });
        }
        // Short probes often print individual outcomes. A bare exit code loses
        // those observations and causes the model to rerun the same check.
        let summary = match inline.as_deref().map(str::trim) {
            Some("") => "check passed",
            Some(text) => text,
            None => raw.lines().rev()
                .find(|line| line.len() <= 256 && line.contains("test result:"))
                .unwrap_or("exit=0; see output handle"),
        };
        return Ok(CheckOutcome {
            passed: true,
            compact_text: format!("ok {summary}"),
            handle,
        });
    }

    let diags = extract_diagnostics(raw);
    if diags.is_empty() {
        let tail: Vec<&str> = raw
            .lines()
            .map(str::trim)
            .filter(|l| !l.is_empty())
            .rev()
            .take(6)
            .collect();
        let snippet: Vec<&str> = tail.into_iter().rev().collect();
        let mut text = String::from("E:CHECK_FAILED\n");
        // unittest prints one traceback per failure. The tail alone often says
        // only "ValueError not raised", losing the link to the tests just read.
        for header in raw.lines().filter(|line| {
            line.starts_with("FAIL: ") || line.starts_with("ERROR: ")
        }).take(8) {
            text.extend(header.chars().take(100));
            text.push('\n');
        }
        text.push_str(&snippet.join("\n"));
        if let Some(h) = &handle {
            text.push_str(&format!("\n{h}"));
        }
        return Ok(CheckOutcome {
            passed: false,
            compact_text: text,
            handle,
        });
    }

    let mut seen_by_code: HashMap<String, usize> = HashMap::new();
    let mut primary_lines = Vec::new();
    let mut similar_counts: HashMap<String, usize> = HashMap::new();

    for d in diags {
        let key = d.code.clone();
        let count = seen_by_code.entry(key.clone()).or_insert(0);
        *count += 1;
        if *count <= 2 {
            primary_lines.push(format!("E:{}:{}:{}:{}", d.file, d.line, d.code, d.msg));
        } else {
            *similar_counts.entry(key).or_insert(0) += 1;
        }
    }

    let mut codes: Vec<String> = similar_counts.keys().cloned().collect();
    codes.sort();
    for code in codes {
        let n = similar_counts[&code];
        if let Some(h) = &handle {
            primary_lines.push(format!("+{n} similar({code}) {h}"));
        } else {
            primary_lines.push(format!("+{n} similar({code})"));
        }
    }
    if similar_counts.is_empty() {
        if let Some(h) = &handle {
            primary_lines.push(h.clone());
        }
    }

    Ok(CheckOutcome {
        passed: false,
        compact_text: primary_lines.join("\n"),
        handle,
    })
}

fn extract_diagnostics(raw: &str) -> Vec<ParsedDiag> {
    let lines: Vec<&str> = raw.lines().collect();
    let mut out = Vec::new();
    let mut i = 0;

    while i < lines.len() {
        let line = lines[i];

        if let Some(cap) = rust_short_re().captures(line) {
            out.push(ParsedDiag {
                file: cap[1].to_string(),
                line: cap[2].to_string(),
                code: cap.get(3).map_or("ERR", |m| m.as_str()).to_string(),
                msg: cap[4].trim().to_string(),
            });
            i += 1;
            continue;
        }

        if let Some(cap) = rust_err_re().captures(line.trim()) {
            let code = cap.get(1).map_or("ERR", |m| m.as_str()).to_string();
            let msg = cap[2].trim().to_string();
            // Look ahead a few lines for `--> file:line:col`
            let mut file = "?".to_string();
            let mut lineno = "0".to_string();
            for next in lines.iter().skip(i + 1).take(5) {
                if let Some(lcap) = rust_loc_re().captures(next) {
                    file = lcap[1].to_string();
                    lineno = lcap[2].to_string();
                    break;
                }
            }
            if file != "?" {
                out.push(ParsedDiag {
                    file,
                    line: lineno,
                    code,
                    msg,
                });
            }
            i += 1;
            continue;
        }

        if let Some(cap) = tsc_re().captures(line.trim()) {
            out.push(ParsedDiag {
                file: cap[1].to_string(),
                line: cap[2].to_string(),
                code: cap[3].to_string(),
                msg: cap[4].trim().to_string(),
            });
            i += 1;
            continue;
        }

        if let Some(cap) = go_re().captures(line.trim()) {
            out.push(ParsedDiag {
                file: cap[1].to_string(),
                line: cap[2].to_string(),
                code: "GO".to_string(),
                msg: cap[3].trim().to_string(),
            });
            i += 1;
            continue;
        }

        if let Some(cap) = pytest_loc_re().captures(line.trim()) {
            out.push(ParsedDiag {
                file: cap[1].to_string(),
                line: cap[2].to_string(),
                code: "PYTEST".to_string(),
                msg: cap[3].trim().to_string(),
            });
            i += 1;
            continue;
        }

        if let Some(cap) = pytest_fail_re().captures(line.trim()) {
            out.push(ParsedDiag {
                file: cap[1].to_string(),
                line: "0".to_string(),
                code: "PYTEST".to_string(),
                msg: cap[2].trim().to_string(),
            });
            i += 1;
            continue;
        }

        i += 1;
    }

    out
}

/// Detect project toolchain or run `cmd_override`, returning parsed check diagnostics.
pub async fn run_check(
    root: &Path,
    kind: &str,
    cmd_override: Option<&str>,
    pool: &mut HandlePool,
) -> Result<CheckOutcome, CodeError> {
    let cmd = match cmd_override {
        Some(c) if !c.trim().is_empty() => c.to_string(),
        _ => detect_check_command(root, kind)?,
    };

    let output = Command::new("sh")
        .arg("-c")
        .arg(&cmd)
        .current_dir(root)
        .env("PAGER", "cat")
        .env("CARGO_TERM_COLOR", "never")
        .env("RUSTFLAGS", "")
        .stdin(Stdio::null())
        .output()
        .await?;

    let passed = output.status.success();
    let mut combined = String::from_utf8_lossy(&output.stdout).into_owned();
    let err = String::from_utf8_lossy(&output.stderr);
    if !err.is_empty() {
        if !combined.is_empty() && !combined.ends_with('\n') {
            combined.push('\n');
        }
        combined.push_str(&err);
    }

    parse_check_output(&combined, passed, pool)
}

pub fn detect_check_command(root: &Path, kind: &str) -> Result<String, CodeError> {
    if root.join("Cargo.toml").exists() {
        return Ok(match kind {
            "test" => "cargo test --offline".to_string(),
            "lint" => "cargo clippy --offline".to_string(),
            _ => "cargo check --offline".to_string(),
        });
    }
    if root.join("go.mod").exists() {
        return Ok(match kind {
            "test" => "go test ./...".to_string(),
            "lint" => "go vet ./...".to_string(),
            _ => "go build ./...".to_string(),
        });
    }
    if root.join("package.json").exists() {
        return Ok(match kind {
            "test" => "npm test".to_string(),
            "lint" => "npx eslint .".to_string(),
            _ => "npx tsc --noEmit".to_string(),
        });
    }
    if root.join("pytest.ini").exists()
        || root.join("pyproject.toml").exists()
        || root.join("tests").exists()
    {
        return Ok("pytest -q".to_string());
    }
    Err(CodeError::UnsupportedCheck(root.display().to_string()))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn passing_probe_keeps_short_observations_and_pages_large_output() {
        let dir = tempfile::tempdir().unwrap();
        let mut pool = HandlePool::open(dir.path()).unwrap();
        let result = parse_check_output("valid: passed\ninvalid: unexpected value\n", true, &mut pool).unwrap();
        assert_eq!(result.compact_text, "ok valid: passed\ninvalid: unexpected value");
        let large = parse_check_output(&"x".repeat(4096), true, &mut pool).unwrap();
        assert!(large.handle.is_some());
        assert!(large.compact_text.len() < 100);
    }

    #[test]
    fn unittest_keeps_multiple_failure_names_with_the_last_assertion() {
        let dir = tempfile::tempdir().unwrap();
        let mut pool = HandlePool::open(dir.path()).unwrap();
        let raw = format!(
            "FAIL: test_first (Suite)\n{}\nERROR: test_next (Suite)\nTraceback:\n  File ...\n  self.assertEqual(a, b)\nAssertionError: 1 != 2\n---\nRan 3 tests\nFAILED (failures=1, errors=1)",
            "x".repeat(2000)
        );
        let result = parse_check_output(&raw, false, &mut pool).unwrap();
        assert!(!result.passed);
        assert!(result.compact_text.contains("FAIL: test_first"));
        assert!(result.compact_text.contains("ERROR: test_next"));
        assert!(result.compact_text.contains("AssertionError: 1 != 2"));
        assert!(result.compact_text.len() < 400);
        assert!(result.handle.is_some());
    }

    #[test]
    fn empty_unittest_discovery_is_not_verification() {
        let dir = tempfile::tempdir().unwrap();
        let mut pool = HandlePool::open(dir.path()).unwrap();
        let empty = "Ran 0 tests in 0.000s\n\nOK";
        let result = parse_check_output(empty, true, &mut pool).unwrap();
        assert!(!result.passed);
        assert!(result.compact_text.starts_with("E:NO_TESTS"));
        for output in ["", "Ran 1 test in 0.001s\nRan 0 tests in 0.000s\nOK"] {
            assert!(parse_check_output(output, true, &mut pool).unwrap().passed);
        }
    }

    #[test]
    fn parse_rustc_with_dedup_plus_tsc_go_pytest() {
        let dir = tempfile::tempdir().unwrap();
        let mut pool = HandlePool::open(dir.path()).unwrap();

        let mut rust_raw = String::new();
        for line in [42, 57, 63, 71, 88] {
            rust_raw.push_str(&format!(
                "error[E0308]: mismatched types\n  --> src/auth.rs:{line}:5\n   |\n{line} |     tok\n   |     ^^^ expected `&str`, found `String`\n\n"
            ));
        }
        // Pad > 1536 bytes with distinct lines (so duplicate-line collapse keeps >1536B) to trigger handle storage.
        for i in 0..120 {
            rust_raw.push_str(&format!("// note line {i:03} diagnostic context padding\n"));
        }

        let res = parse_check_output(&rust_raw, false, &mut pool).unwrap();
        assert!(!res.passed);
        assert!(res.handle.is_some());
        assert!(res.compact_text.contains("E:src/auth.rs:42:E0308:mismatched types"));
        assert!(res.compact_text.contains("+3 similar(E0308) H:m1"));

        let tsc_raw = "src/index.ts(10,3): error TS2322: Type 'number' is not assignable to type 'string'.\n";
        let tsc_res = parse_check_output(tsc_raw, false, &mut pool).unwrap();
        assert_eq!(
            tsc_res.compact_text,
            "E:src/index.ts:10:TS2322:Type 'number' is not assignable to type 'string'."
        );

        let go_raw = "./main.go:18:2: undefined: missingVar\n";
        let go_res = parse_check_output(go_raw, false, &mut pool).unwrap();
        assert_eq!(go_res.compact_text, "E:./main.go:18:GO:undefined: missingVar");

        let py_raw = "FAILED tests/test_math.py::test_mul - AssertionError: assert 5 == 6\n";
        let py_res = parse_check_output(py_raw, false, &mut pool).unwrap();
        assert_eq!(
            py_res.compact_text,
            "E:tests/test_math.py::test_mul:0:PYTEST:AssertionError: assert 5 == 6"
        );
    }
}
