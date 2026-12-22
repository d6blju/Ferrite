use fe_proto::{RiskLevel, Target};
use serde::{Deserialize, Serialize};

use crate::batch::{parse_batch, BatchProgram};
use crate::DslError;

/// Compact state registers stored in Context Section ②.
#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
pub struct StateRegister {
    /// `S:` task status/turn/step/goal summary.
    pub status: Option<String>,
    /// `F:` seen file versions summary.
    pub files: Vec<String>,
    /// `H:` active handles summary.
    pub handles: Vec<String>,
    /// `N:` notes or saved playbooks.
    pub notes: Vec<String>,
    /// `E:` most recent structured error.
    pub error: Option<String>,
}

impl StateRegister {
    /// Render registers into compact multi-line format.
    pub fn to_lines(&self) -> String {
        let mut lines = Vec::new();
        if let Some(s) = &self.status {
            lines.push(format!("S:{s}"));
        }
        if !self.files.is_empty() {
            lines.push(format!("F:{}", self.files.join(",")));
        }
        if !self.handles.is_empty() {
            lines.push(format!("H:{}", self.handles.join(",")));
        }
        if !self.notes.is_empty() {
            lines.push(format!("N:{}", self.notes.join(",")));
        }
        if let Some(e) = &self.error {
            lines.push(format!("E:{e}"));
        }
        lines.join("\n")
    }

    /// Parse register lines back into a `StateRegister`.
    pub fn parse_lines(input: &str) -> Result<Self, DslError> {
        let mut reg = Self::default();
        for raw in input.lines().map(str::trim).filter(|l| !l.is_empty()) {
            if let Some(v) = raw.strip_prefix("S:") {
                reg.status = Some(v.to_string());
            } else if let Some(v) = raw.strip_prefix("F:") {
                reg.files = split_csv(v);
            } else if let Some(v) = raw.strip_prefix("H:") {
                reg.handles = split_csv(v);
            } else if let Some(v) = raw.strip_prefix("N:") {
                reg.notes = split_csv(v);
            } else if let Some(v) = raw.strip_prefix("E:") {
                reg.error = Some(v.to_string());
            } else {
                return Err(DslError::InvalidRegister(raw.to_string()));
            }
        }
        Ok(reg)
    }
}

fn split_csv(s: &str) -> Vec<String> {
    s.split(',')
        .map(str::trim)
        .filter(|x| !x.is_empty())
        .map(ToString::to_string)
        .collect()
}

/// Query variants for `mem_read`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum MemReadQuery {
    Range { start: usize, end: usize },
    Grep { pattern: String, max_matches: usize },
    Count { pattern: String },
}

/// Primitive or batch calls returned by the model.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum PrimitiveCall {
    Exec {
        target: Target,
        cmd: String,
        risk: RiskLevel,
    },
    MemRead {
        handle: String,
        query: MemReadQuery,
    },
    Batch(BatchProgram),
    RunPlaybook {
        name: String,
        target: Option<String>,
    },
    Outline {
        path: String,
        depth: usize,
    },
    ReadCode {
        path: String,
        sym: Option<String>,
        range: Option<(usize, usize)>,
    },
    FindCode {
        pattern: String,
        kind: String,
        path: Option<String>,
    },
    Probe {
        script: String,
        timeout_s: Option<u64>,
    },
    Explore {
        goal: String,
        path: Option<String>,
        max_turns: Option<u8>,
    },
    WriteCode {
        path: String,
        base: Option<u32>,
        content: String,
        check: Option<String>,
        check_cmd: Option<String>,
    },
    PatchCode {
        path: String,
        base: u32,
        search: String,
        replace: String,
        check: Option<String>,
        check_cmd: Option<String>,
    },
    CheckCode {
        kind: String,
        cmd: Option<String>,
    },
    Browse {
        action: String,
        target: String,
        value: Option<String>,
    },
    Gui {
        device: String,
        action: String,
        target: String,
        value: Option<String>,
    },
    Done {
        summary: String,
    },
}

impl PrimitiveCall {
    pub fn to_dsl(&self) -> String {
        match self {
            Self::Exec { target, cmd, risk } => {
                let tgt = match target {
                    Target::Local => String::new(),
                    Target::Device(alias) => format!(" @{alias}"),
                };
                format!("exec {risk}{tgt} {cmd}")
            }
            Self::MemRead { handle, query } => {
                let h = if handle.starts_with("H:") {
                    handle.clone()
                } else {
                    format!("H:{handle}")
                };
                match query {
                    MemReadQuery::Range { start, end } => {
                        format!("mem_read {h} range={start}-{end}")
                    }
                    MemReadQuery::Grep {
                        pattern,
                        max_matches,
                    } => {
                        format!("mem_read {h} grep={pattern} max={max_matches}")
                    }
                    MemReadQuery::Count { pattern } => format!("mem_read {h} count={pattern}"),
                }
            }
            Self::Batch(prog) => prog.to_dsl(),
            Self::RunPlaybook { name, target } => match target {
                Some(t) => format!("N:run {name} {t}"),
                None => format!("N:run {name}"),
            },
            Self::Outline { path, depth } => format!("outline {path} depth={depth}"),
            Self::ReadCode { path, sym, range } => {
                if let Some(s) = sym {
                    format!("read {path} sym={s}")
                } else if let Some((a, b)) = range {
                    format!("read {path} range={a}-{b}")
                } else {
                    format!("read {path}")
                }
            }
            Self::FindCode {
                pattern,
                kind,
                path,
            } => match path {
                Some(p) => format!("find {pattern} kind={kind} path={p}"),
                None => format!("find {pattern} kind={kind}"),
            },
            Self::Probe { script, timeout_s } => {
                let mut hdr = "probe".to_string();
                if let Some(t) = timeout_s {
                    hdr.push_str(&format!(" timeout={t}s"));
                }
                format!("{hdr}\n<<<SCRIPT\n{script}\n>>>END")
            }
            Self::Explore {
                goal,
                path,
                max_turns,
            } => {
                let mut hdr = "explore".to_string();
                if let Some(p) = path {
                    hdr.push_str(&format!(" path={p}"));
                }
                if let Some(n) = max_turns {
                    hdr.push_str(&format!(" max_turns={n}"));
                }
                let single_line = goal.replace('\r', " ").replace('\n', " ");
                format!("{hdr} {single_line}")
            }
            Self::WriteCode {
                path,
                base,
                content,
                check,
                check_cmd,
            } => {
                let mut hdr = format!("write {path}");
                if let Some(b) = base {
                    hdr.push_str(&format!(" base=v{b}"));
                }
                if let Some(ck) = check {
                    hdr.push_str(&format!(" check={ck}"));
                }
                if let Some(cc) = check_cmd {
                    hdr.push_str(&format!(" cmd={cc}"));
                }
                format!("{hdr}\n<<<CONTENT\n{content}\n>>>END")
            }
            Self::PatchCode {
                path,
                base,
                search,
                replace,
                check,
                check_cmd,
            } => {
                let mut hdr = format!("patch {path} base=v{base}");
                if let Some(ck) = check {
                    hdr.push_str(&format!(" check={ck}"));
                }
                if let Some(cc) = check_cmd {
                    hdr.push_str(&format!(" cmd={cc}"));
                }
                format!("{hdr}\n<<<SEARCH\n{search}\n===REPLACE\n{replace}\n>>>END")
            }
            Self::CheckCode { kind, cmd } => match cmd {
                Some(c) => format!("check {kind} cmd={c}"),
                None => format!("check {kind}"),
            },
            Self::Browse {
                action,
                target,
                value,
            } => match value {
                Some(v) => format!("browse {action} {target} val={v}"),
                None => format!("browse {action} {target}"),
            },
            Self::Gui {
                device,
                action,
                target,
                value,
            } => match value {
                Some(v) => format!("gui @{device} {action} {target} val={v}"),
                None => format!("gui @{device} {action} {target}"),
            },
            Self::Done { summary } => format!("done {summary}"),
        }
    }
}

/// Parse a primitive call, batch program (`B:...`), or playbook invocation (`N:run ...`).
pub fn parse_primitive(input: &str) -> Result<PrimitiveCall, DslError> {
    let unfenced: Vec<&str> = input
        .lines()
        .map(str::trim)
        .filter(|l| !l.is_empty() && !l.starts_with("```"))
        .collect();

    let Some(&line) = unfenced.first() else {
        return Err(DslError::InvalidPrimitive(input.to_string()));
    };

    if line.starts_with("B:") {
        let joined = unfenced.join("\n");
        let prog = parse_batch(&joined)?;
        return Ok(PrimitiveCall::Batch(prog));
    }

    if let Some(rest) = line.strip_prefix("write") {
        if rest.starts_with(char::is_whitespace) {
            return parse_write_block(input);
        }
    }

    if let Some(rest) = line.strip_prefix("probe") {
        if rest.is_empty() || rest.starts_with(char::is_whitespace) {
            return parse_probe_block(input);
        }
    }

    if let Some(rest) = line.strip_prefix("explore") {
        if rest.starts_with(char::is_whitespace) {
            return parse_explore(rest.trim(), line);
        }
    }

    if let Some(rest) = line.strip_prefix("patch") {
        if rest.starts_with(char::is_whitespace) {
            return parse_patch_block(input);
        }
    }

    if let Some(rest) = line.strip_prefix("outline") {
        if rest.starts_with(char::is_whitespace) {
            return parse_outline(rest.trim(), line);
        }
    }

    if let Some(rest) = line.strip_prefix("read") {
        if rest.starts_with(char::is_whitespace) {
            return parse_read_code(rest.trim(), line);
        }
    }

    if let Some(rest) = line.strip_prefix("find") {
        if rest.starts_with(char::is_whitespace) {
            return parse_find_code(rest.trim(), line);
        }
    }

    if let Some(rest) = line.strip_prefix("check") {
        if rest.starts_with(char::is_whitespace) {
            return parse_check_code(rest.trim(), line);
        }
    }

    if let Some(rest) = line.strip_prefix("browse") {
        if rest.starts_with(char::is_whitespace) {
            return parse_browse(rest.trim(), line);
        }
    }

    if let Some(rest) = line.strip_prefix("gui") {
        if rest.starts_with(char::is_whitespace) {
            return parse_gui(rest.trim(), line);
        }
    }

    if let Some(rest) = line.strip_prefix("N:run") {
        if rest.starts_with(char::is_whitespace) {
            let mut parts = rest.split_whitespace();
            let Some(name) = parts.next() else {
                return Err(DslError::InvalidPrimitive(line.to_string()));
            };
            let target = parts.next().map(|t| t.trim_start_matches('@').to_string());
            if parts.next().is_some() {
                return Err(DslError::InvalidPrimitive(line.to_string()));
            }
            return Ok(PrimitiveCall::RunPlaybook {
                name: name.to_string(),
                target,
            });
        }
    }

    if let Some(rest) = line.strip_prefix("done") {
        if rest.is_empty() || rest.starts_with(char::is_whitespace) {
            let summary = rest.trim();
            if summary.is_empty() {
                return Err(DslError::InvalidPrimitive("done requires a summary".into()));
            }
            return Ok(PrimitiveCall::Done {
                summary: summary.to_string(),
            });
        }
    }

    if let Some(rest) = line.strip_prefix("mem_read") {
        if rest.starts_with(char::is_whitespace) {
            return parse_mem_read(rest.trim(), line);
        }
    }

    if let Some(rest) = line.strip_prefix("exec") {
        if rest.starts_with(char::is_whitespace) {
            if unfenced.len() != 1 {
                return Err(DslError::InvalidPrimitive(
                    "exec takes one line; use patch for multiline file edits".into(),
                ));
            }
            return parse_exec(rest.trim(), line);
        }
    }

    Err(DslError::InvalidPrimitive(line.to_string()))
}

fn parse_exec(rest: &str, full: &str) -> Result<PrimitiveCall, DslError> {
    let mut s = rest.trim_start();
    let mut risk = RiskLevel::R0;
    let mut target = Target::Local;

    // Optional risk prefix (R0/R1/R2/R3)
    if let Some((first, tail)) = split_first_token(s) {
        let label = first
            .strip_prefix('[')
            .and_then(|label| label.strip_suffix(']'))
            .unwrap_or(first);
        if let Some(r) = RiskLevel::parse_str(label) {
            risk = r;
            s = tail.trim_start();
        }
    }

    // Optional @alias target
    if let Some((first, tail)) = split_first_token(s) {
        if let Some(alias) = first.strip_prefix('@') {
            if alias.is_empty() {
                return Err(DslError::InvalidPrimitive(full.to_string()));
            }
            target = Target::Device(alias.to_string());
            s = tail.trim_start();
        }
    }

    if s.is_empty() {
        return Err(DslError::InvalidPrimitive(full.to_string()));
    }

    Ok(PrimitiveCall::Exec {
        target,
        cmd: s.to_string(),
        risk,
    })
}

fn parse_mem_read(rest: &str, full: &str) -> Result<PrimitiveCall, DslError> {
    let (handle_tok, tail) =
        split_first_token(rest).ok_or_else(|| DslError::InvalidPrimitive(full.to_string()))?;
    let handle = if handle_tok.starts_with("H:") {
        handle_tok.to_string()
    } else {
        format!("H:{handle_tok}")
    };

    let tail = tail.trim();
    if tail.is_empty() {
        return Ok(PrimitiveCall::MemRead {
            handle,
            query: MemReadQuery::Range { start: 1, end: 50 },
        });
    }

    let mut max_matches = 20usize;
    let mut query: Option<MemReadQuery> = None;

    for tok in tail.split_whitespace() {
        if let Some(r) = tok.strip_prefix("range=") {
            let (a, b) = r
                .split_once('-')
                .ok_or_else(|| DslError::InvalidPrimitive(full.to_string()))?;
            let start = a
                .parse()
                .map_err(|_| DslError::InvalidPrimitive(full.to_string()))?;
            let end = b
                .parse()
                .map_err(|_| DslError::InvalidPrimitive(full.to_string()))?;
            query = Some(MemReadQuery::Range { start, end });
        } else if let Some(pat) = tok.strip_prefix("grep=") {
            query = Some(MemReadQuery::Grep {
                pattern: pat.to_string(),
                max_matches,
            });
        } else if let Some(pat) = tok.strip_prefix("count=") {
            query = Some(MemReadQuery::Count {
                pattern: pat.to_string(),
            });
        } else if let Some(m) = tok.strip_prefix("max=") {
            max_matches = m
                .parse()
                .map_err(|_| DslError::InvalidPrimitive(full.to_string()))?;
            if let Some(MemReadQuery::Grep {
                max_matches: ref mut mm,
                ..
            }) = query
            {
                *mm = max_matches;
            }
        } else {
            return Err(DslError::InvalidPrimitive(full.to_string()));
        }
    }

    let query = query.ok_or_else(|| DslError::InvalidPrimitive(full.to_string()))?;
    Ok(PrimitiveCall::MemRead { handle, query })
}

fn parse_outline(rest: &str, full: &str) -> Result<PrimitiveCall, DslError> {
    let mut parts = rest.split_whitespace();
    let Some(path) = parts.next() else {
        return Err(DslError::InvalidPrimitive(full.to_string()));
    };
    let mut depth = 2usize;
    for tok in parts {
        if let Some(v) = tok.strip_prefix("depth=") {
            depth = v
                .parse()
                .map_err(|_| DslError::InvalidPrimitive(full.to_string()))?;
        } else {
            return Err(DslError::InvalidPrimitive(full.to_string()));
        }
    }
    Ok(PrimitiveCall::Outline {
        path: path.to_string(),
        depth,
    })
}

fn parse_read_code(rest: &str, full: &str) -> Result<PrimitiveCall, DslError> {
    let mut parts = rest.split_whitespace();
    let Some(path) = parts.next() else {
        return Err(DslError::InvalidPrimitive(full.to_string()));
    };
    let mut sym = None;
    let mut range = None;
    for tok in parts {
        if let Some(s) = tok.strip_prefix("sym=") {
            sym = Some(s.to_string());
        } else if let Some(r) = tok.strip_prefix("range=") {
            let (a, b) = r
                .split_once('-')
                .ok_or_else(|| DslError::InvalidPrimitive(full.to_string()))?;
            let start = a
                .parse()
                .map_err(|_| DslError::InvalidPrimitive(full.to_string()))?;
            let end = b
                .parse()
                .map_err(|_| DslError::InvalidPrimitive(full.to_string()))?;
            range = Some((start, end));
        } else {
            return Err(DslError::InvalidPrimitive(full.to_string()));
        }
    }
    Ok(PrimitiveCall::ReadCode {
        path: path.to_string(),
        sym,
        range,
    })
}

fn parse_find_code(rest: &str, full: &str) -> Result<PrimitiveCall, DslError> {
    let mut parts = rest.split_whitespace();
    let Some(pattern) = parts.next() else {
        return Err(DslError::InvalidPrimitive(full.to_string()));
    };
    let mut kind = "ref".to_string();
    let mut path = None;
    for tok in parts {
        if let Some(k) = tok.strip_prefix("kind=") {
            kind = k.to_string();
        } else if let Some(p) = tok.strip_prefix("path=") {
            if p.is_empty() {
                return Err(DslError::InvalidPrimitive(full.to_string()));
            }
            path = Some(p.to_string());
        } else {
            return Err(DslError::InvalidPrimitive(full.to_string()));
        }
    }
    Ok(PrimitiveCall::FindCode {
        pattern: pattern.to_string(),
        kind,
        path,
    })
}

fn parse_check_code(rest: &str, full: &str) -> Result<PrimitiveCall, DslError> {
    let (kind, tail) =
        split_first_token(rest).ok_or_else(|| DslError::InvalidPrimitive(full.to_string()))?;
    let tail = tail.trim();
    let cmd = if tail.is_empty() {
        None
    } else if let Some(c) = tail.strip_prefix("cmd=") {
        Some(c.to_string())
    } else {
        return Err(DslError::InvalidPrimitive(full.to_string()));
    };
    Ok(PrimitiveCall::CheckCode {
        kind: kind.to_string(),
        cmd,
    })
}

fn parse_patch_block(input: &str) -> Result<PrimitiveCall, DslError> {
    let raw_lines: Vec<&str> = input
        .lines()
        .filter(|l| !l.trim().starts_with("```"))
        .collect();
    let header_idx = raw_lines
        .iter()
        .position(|l| !l.trim().is_empty())
        .ok_or_else(|| DslError::InvalidPrimitive(input.to_string()))?;
    let header = raw_lines[header_idx].trim_start();
    let rest = header
        .strip_prefix("patch")
        .map(str::trim_start)
        .ok_or_else(|| DslError::InvalidPrimitive(header.to_string()))?;

    let (path, rest) = split_first_token(rest)
        .ok_or_else(|| DslError::InvalidPrimitive(header.to_string()))?;
    let (base_tok, mut rest) = split_first_token(rest)
        .ok_or_else(|| DslError::InvalidPrimitive(header.to_string()))?;
    let base: u32 = base_tok
        .strip_prefix("base=v")
        .or_else(|| base_tok.strip_prefix("base="))
        .and_then(|v| v.parse().ok())
        .ok_or_else(|| DslError::InvalidPrimitive(header.to_string()))?;

    let mut check = None;
    let mut check_cmd = None;
    while let Some((tok, tail)) = split_first_token(rest) {
        if let Some(command) = rest.trim_start().strip_prefix("cmd=") {
            check_cmd = Some(command.trim_start().to_string());
            break;
        }
        let kind = tok
            .strip_prefix("check=")
            .ok_or_else(|| DslError::InvalidPrimitive(header.to_string()))?;
        check = Some(kind.to_string());
        rest = tail;
    }

    let body = &raw_lines[header_idx + 1..];
    let s_idx = single_marker_index(body, "<<<SEARCH")?;
    let r_idx = single_marker_index(body, "===REPLACE")?;
    let e_idx = single_marker_index(body, ">>>END")?;

    if !(s_idx < r_idx && r_idx < e_idx) {
        return Err(DslError::InvalidPrimitive("malformed patch markers".into()));
    }

    let continuation = &body[..s_idx];
    if continuation.iter().any(|line| !line.trim().is_empty()) {
        let command = check_cmd.as_mut().ok_or_else(invalid_patch_check)?;
        for line in continuation {
            command.push('\n');
            command.push_str(line);
        }
        if !matches!(check.as_deref(), Some("test" | "build" | "lint"))
            || !is_python_script_command(command)
        {
            return Err(invalid_patch_check());
        }
    } else if let Some(command) = &mut check_cmd {
        *command = command.split_whitespace().collect::<Vec<_>>().join(" ");
    }

    let search = body[s_idx + 1..r_idx].join("\n");
    let replace = body[r_idx + 1..e_idx].join("\n");

    Ok(PrimitiveCall::PatchCode {
        path: path.to_string(),
        base,
        search,
        replace,
        check,
        check_cmd,
    })
}

fn parse_write_block(input: &str) -> Result<PrimitiveCall, DslError> {
    let raw_lines: Vec<&str> = input
        .lines()
        .filter(|l| !l.trim().starts_with("```"))
        .collect();
    let header_idx = raw_lines
        .iter()
        .position(|l| !l.trim().is_empty())
        .ok_or_else(|| DslError::InvalidPrimitive(input.to_string()))?;
    let header = raw_lines[header_idx].trim_start();
    let rest = header
        .strip_prefix("write")
        .map(str::trim_start)
        .ok_or_else(|| DslError::InvalidPrimitive(header.to_string()))?;

    let (path, mut rest) = split_first_token(rest)
        .ok_or_else(|| DslError::InvalidPrimitive(header.to_string()))?;
    let mut base = None;
    let mut check = None;
    let mut check_cmd = None;
    while let Some((tok, tail)) = split_first_token(rest) {
        if let Some(command) = rest.trim_start().strip_prefix("cmd=") {
            check_cmd = Some(command.trim_start().to_string());
            break;
        }
        if let Some(b_str) = tok.strip_prefix("base=v").or_else(|| tok.strip_prefix("base=")) {
            let parsed: u32 = b_str
                .parse()
                .ok()
                .filter(|&v| v > 0)
                .ok_or_else(|| DslError::InvalidPrimitive(header.to_string()))?;
            if base.replace(parsed).is_some() {
                return Err(DslError::InvalidPrimitive(header.to_string()));
            }
            rest = tail;
            continue;
        }
        let kind = tok
            .strip_prefix("check=")
            .ok_or_else(|| DslError::InvalidPrimitive(header.to_string()))?;
        check = Some(kind.to_string());
        rest = tail;
    }
    if check_cmd.is_some() && check.is_none() {
        return Err(DslError::InvalidPrimitive(header.to_string()));
    }

    let body = &raw_lines[header_idx + 1..];
    let c_idx = single_marker_index(body, "<<<CONTENT")?;
    let e_idx = single_marker_index(body, ">>>END")?;
    if c_idx >= e_idx {
        return Err(DslError::InvalidPrimitive("malformed write markers".into()));
    }
    let continuation = &body[..c_idx];
    if continuation.iter().any(|line| !line.trim().is_empty()) {
        let command = check_cmd.as_mut().ok_or_else(invalid_patch_check)?;
        for line in continuation {
            command.push('\n');
            command.push_str(line);
        }
        if !matches!(check.as_deref(), Some("test" | "build" | "lint"))
            || !is_python_script_command(command)
        {
            return Err(invalid_patch_check());
        }
    } else if let Some(command) = &mut check_cmd {
        *command = command.split_whitespace().collect::<Vec<_>>().join(" ");
    }

    let content = body[c_idx + 1..e_idx].join("\n");
    Ok(PrimitiveCall::WriteCode {
        path: path.to_string(),
        base,
        content,
        check,
        check_cmd,
    })
}

fn parse_probe_block(input: &str) -> Result<PrimitiveCall, DslError> {
    let raw_lines: Vec<&str> = input
        .lines()
        .filter(|l| !l.trim().starts_with("```"))
        .collect();
    let header_idx = raw_lines
        .iter()
        .position(|l| !l.trim().is_empty())
        .ok_or_else(|| DslError::InvalidPrimitive(input.to_string()))?;
    let header = raw_lines[header_idx].trim_start();
    let rest = header
        .strip_prefix("probe")
        .map(str::trim)
        .ok_or_else(|| DslError::InvalidPrimitive(header.to_string()))?;

    let mut timeout_s = None;
    for tok in rest.split_whitespace() {
        if let Some(raw_t) = tok.strip_prefix("timeout=").or_else(|| tok.strip_prefix("timeout_s=")) {
            let trimmed = raw_t.strip_suffix('s').unwrap_or(raw_t);
            let parsed: u64 = trimmed
                .parse()
                .ok()
                .filter(|&v| (1..=60).contains(&v))
                .ok_or_else(|| DslError::InvalidPrimitive(header.to_string()))?;
            if timeout_s.replace(parsed).is_some() {
                return Err(DslError::InvalidPrimitive(header.to_string()));
            }
        } else {
            return Err(DslError::InvalidPrimitive(header.to_string()));
        }
    }

    let body = &raw_lines[header_idx + 1..];
    let s_idx = single_marker_index(body, "<<<SCRIPT")?;
    let e_idx = single_marker_index(body, ">>>END")?;
    if s_idx >= e_idx || body[..s_idx].iter().any(|l| !l.trim().is_empty()) {
        return Err(DslError::InvalidPrimitive("malformed probe markers".into()));
    }
    let script = body[s_idx + 1..e_idx].join("\n");
    if script.trim().is_empty() {
        return Err(DslError::InvalidPrimitive("probe requires a nonempty script".into()));
    }
    Ok(PrimitiveCall::Probe { script, timeout_s })
}

fn parse_explore(rest: &str, full: &str) -> Result<PrimitiveCall, DslError> {
    let mut s = rest.trim_start();
    let mut path = None;
    let mut max_turns = None;

    while let Some((tok, tail)) = split_first_token(s) {
        if let Some(p) = tok.strip_prefix("path=") {
            if p.is_empty() || path.replace(p.to_string()).is_some() {
                return Err(DslError::InvalidPrimitive(full.to_string()));
            }
            s = tail.trim_start();
            continue;
        }
        if let Some(raw_n) = tok.strip_prefix("max_turns=") {
            let parsed: u8 = raw_n
                .parse()
                .ok()
                .filter(|&v| (1..=10).contains(&v))
                .ok_or_else(|| DslError::InvalidPrimitive(full.to_string()))?;
            if max_turns.replace(parsed).is_some() {
                return Err(DslError::InvalidPrimitive(full.to_string()));
            }
            s = tail.trim_start();
            continue;
        }
        break;
    }

    let goal = s.trim();
    if goal.is_empty() {
        return Err(DslError::InvalidPrimitive("explore requires a goal".into()));
    }
    Ok(PrimitiveCall::Explore {
        goal: goal.to_string(),
        path,
        max_turns,
    })
}

fn single_marker_index(body: &[&str], marker: &str) -> Result<usize, DslError> {
    let mut matches = body
        .iter()
        .enumerate()
        .filter(|(_, l)| l.trim() == marker)
        .map(|(i, _)| i);
    let first = matches
        .next()
        .ok_or_else(|| DslError::InvalidPrimitive(format!("patch missing {marker}")))?;
    if matches.next().is_some() {
        return Err(DslError::InvalidPrimitive(
            "patch must contain exactly one <<<SEARCH, ===REPLACE, and >>>END marker".into(),
        ));
    }
    Ok(first)
}

fn invalid_patch_check() -> DslError {
    DslError::InvalidPrimitive(
        "multiline patch verification requires check= with python3 -c and one quoted script".into(),
    )
}

/// Whether a shell command is Python -c with one quoted argument and no shell expansion.
pub fn is_python_script_command(command: &str) -> bool {
    if command.contains('\0') {
        return false;
    }
    let Some(("python" | "python3", args)) = split_first_token(command) else {
        return false;
    };
    let Some(("-c", script)) = split_first_token(args) else {
        return false;
    };
    let mut bytes = script.trim().bytes();
    let Some(quote @ (b'\'' | b'"')) = bytes.next() else {
        return false;
    };
    while let Some(byte) = bytes.next() {
        match byte {
            byte if byte == quote => return bytes.next().is_none(),
            b'\\' if quote == b'"' => {
                bytes.next();
            }
            b'$' | b'`' if quote == b'"' => return false,
            _ => {}
        }
    }
    false
}

fn parse_browse(rest: &str, full: &str) -> Result<PrimitiveCall, DslError> {
    let (action, tail) =
        split_first_token(rest).ok_or_else(|| DslError::InvalidPrimitive(full.to_string()))?;
    let tail = tail.trim();
    let (target, val_tail) = match split_first_token(tail) {
        Some((t, vt)) => (t.to_string(), vt.trim()),
        None => ("current".to_string(), ""),
    };
    let value = if val_tail.is_empty() {
        None
    } else if let Some(v) = val_tail.strip_prefix("val=") {
        Some(v.to_string())
    } else {
        return Err(DslError::InvalidPrimitive(full.to_string()));
    };
    Ok(PrimitiveCall::Browse {
        action: action.to_string(),
        target,
        value,
    })
}

fn parse_gui(rest: &str, full: &str) -> Result<PrimitiveCall, DslError> {
    let (dev_tok, tail) =
        split_first_token(rest).ok_or_else(|| DslError::InvalidPrimitive(full.to_string()))?;
    let device = dev_tok.trim_start_matches('@').to_string();
    let (action, tail2) = split_first_token(tail.trim())
        .ok_or_else(|| DslError::InvalidPrimitive(full.to_string()))?;
    let (target, val_tail) = match split_first_token(tail2.trim()) {
        Some((t, vt)) => (t.to_string(), vt.trim()),
        None => ("root".to_string(), ""),
    };
    let value = if val_tail.is_empty() {
        None
    } else if let Some(v) = val_tail.strip_prefix("val=") {
        Some(v.to_string())
    } else {
        return Err(DslError::InvalidPrimitive(full.to_string()));
    };
    Ok(PrimitiveCall::Gui {
        device,
        action: action.to_string(),
        target,
        value,
    })
}

fn split_first_token(s: &str) -> Option<(&str, &str)> {
    let s = s.trim_start();
    if s.is_empty() {
        return None;
    }
    match s.find(char::is_whitespace) {
        Some(idx) => Some((&s[..idx], &s[idx..])),
        None => Some((s, "")),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn state_register_roundtrip() {
        let reg = StateRegister {
            status: Some("Running|turn=3|step=5".into()),
            files: vec!["src/auth.rs#v4@L40-88".into()],
            handles: vec!["H:m1(120L)".into()],
            notes: vec!["diag_ngx@h42".into()],
            error: Some("IDLE_TIMEOUT@5".into()),
        };
        let rendered = reg.to_lines();
        let parsed = StateRegister::parse_lines(&rendered).unwrap();
        assert_eq!(reg, parsed);
    }

    #[test]
    fn exec_handles_bracketed_risk_and_rejects_truncated_commands() {
        assert_eq!(
            parse_primitive("exec [R2] cat sample.log").unwrap(),
            parse_primitive("exec R2 cat sample.log").unwrap(),
        );
        assert!(parse_primitive("exec R0 python3 - <<'END'\nprint('hi')\nEND").is_err());
    }

    #[test]
    fn patch_check_preserves_one_multiline_python_argument() {
        let command = "python3 -c \"import units; assert units.mib_to_bytes(2)==2097152; \ntry: units.mib_to_bytes(-1)\nexcept ValueError: pass\nelse: raise SystemExit('no ValueError')\"";
        let edits = "<<<SEARCH\ndef mib_to_bytes(mib)\n===REPLACE\ndef mib_to_bytes(mib):\n>>>END";
        let action =
            parse_primitive(&format!("patch units.py base=v1 check=test cmd={command}\n{edits}"))
                .unwrap();
        assert!(matches!(
            &action, PrimitiveCall::PatchCode { check_cmd: Some(cmd), .. } if cmd == command
        ));
        assert_eq!(parse_primitive(&action.to_dsl()).unwrap(), action);
        for invalid in [
            format!("{command}\necho extra"),
            "python3 -c \"import units\nprint($VALUE)\"".into(),
            "echo 'line one\nline two'".into(),
        ] {
            assert!(parse_primitive(&format!(
                "patch units.py base=v1 check=test cmd={invalid}\n{edits}"
            ))
            .is_err());
        }
    }

    #[test]
    fn primitive_calls_roundtrip() {
        let exec = PrimitiveCall::Exec {
            target: Target::Device("h42".into()),
            cmd: "tail -n 20 /var/log/nginx/error.log".into(),
            risk: RiskLevel::R0,
        };
        assert_eq!(parse_primitive(&exec.to_dsl()).unwrap(), exec);

        let mr = PrimitiveCall::MemRead {
            handle: "H:m1".into(),
            query: MemReadQuery::Grep {
                pattern: "CRITICAL".into(),
                max_matches: 10,
            },
        };
        assert_eq!(parse_primitive(&mr.to_dsl()).unwrap(), mr);

        let done = PrimitiveCall::Done {
            summary: "Found 2 critical errors in log".into(),
        };
        assert_eq!(parse_primitive(&done.to_dsl()).unwrap(), done);

        let batch_txt = "B:max=4,t=10s\n1 ls /tmp ?empty>R:empty\n2 cat /etc/hosts @keep\nR";
        let parsed_batch = parse_primitive(batch_txt).unwrap();
        assert!(matches!(parsed_batch, PrimitiveCall::Batch(ref b) if b.steps.len() == 2));

        let pb = parse_primitive("N:run diag_ngx h42").unwrap();
        assert_eq!(
            pb,
            PrimitiveCall::RunPlaybook {
                name: "diag_ngx".into(),
                target: Some("h42".into()),
            }
        );
        assert_eq!(pb.to_dsl(), "N:run diag_ngx h42");

        let ol = PrimitiveCall::Outline {
            path: "src".into(),
            depth: 3,
        };
        assert_eq!(parse_primitive(&ol.to_dsl()).unwrap(), ol);

        let rd = PrimitiveCall::ReadCode {
            path: "src/lib.rs".into(),
            sym: Some("verify".into()),
            range: None,
        };
        assert_eq!(parse_primitive(&rd.to_dsl()).unwrap(), rd);

        let fn_call = PrimitiveCall::FindCode {
            pattern: "check_token".into(),
            kind: "def".into(),
            path: None,
        };
        assert_eq!(parse_primitive(&fn_call.to_dsl()).unwrap(), fn_call);

        let fn_scoped = PrimitiveCall::FindCode {
            pattern: "_eval_power".into(),
            kind: "ref".into(),
            path: Some("sympy/core".into()),
        };
        assert_eq!(parse_primitive(&fn_scoped.to_dsl()).unwrap(), fn_scoped);

        let prb = PrimitiveCall::Probe {
            script: "import os\nprint(len(os.listdir('.')))".into(),
            timeout_s: Some(15),
        };
        assert_eq!(parse_primitive(&prb.to_dsl()).unwrap(), prb);

        let exp = PrimitiveCall::Explore {
            goal: "Locate Zero._eval_power".into(),
            path: Some("sympy/core".into()),
            max_turns: Some(6),
        };
        assert_eq!(parse_primitive(&exp.to_dsl()).unwrap(), exp);

        let wr = PrimitiveCall::WriteCode {
            path: "scripts/apply.vim".into(),
            base: Some(1),
            content: ":%s/old/new/g\n:wq".into(),
            check: Some("test".into()),
            check_cmd: Some("pytest -q".into()),
        };
        assert_eq!(parse_primitive(&wr.to_dsl()).unwrap(), wr);

        let pt = PrimitiveCall::PatchCode {
            path: "src/lib.rs".into(),
            base: 2,
            search: "    a + b".into(),
            replace: "    a * b".into(),
            check: Some("test".into()),
            check_cmd: None,
        };
        assert_eq!(parse_primitive(&pt.to_dsl()).unwrap(), pt);

        let dup_marker = "patch src/lib.rs base=v1\n<<<SEARCH\na\n===REPLACE\nb\n===REPLACE\nc\n>>>END";
        assert!(parse_primitive(dup_marker).is_err());

        let ck = PrimitiveCall::CheckCode {
            kind: "test".into(),
            cmd: Some("cargo test --offline".into()),
        };
        assert_eq!(parse_primitive(&ck.to_dsl()).unwrap(), ck);

        let br = PrimitiveCall::Browse {
            action: "type".into(),
            target: "1".into(),
            value: Some("alice@example.com".into()),
        };
        assert_eq!(parse_primitive(&br.to_dsl()).unwrap(), br);

        let gui = PrimitiveCall::Gui {
            device: "win215".into(),
            action: "click".into(),
            target: "2".into(),
            value: None,
        };
        assert_eq!(parse_primitive(&gui.to_dsl()).unwrap(), gui);
    }
}
