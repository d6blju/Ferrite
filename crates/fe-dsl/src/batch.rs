use std::collections::HashSet;
use std::fmt;

use serde::{Deserialize, Serialize};

use crate::DslError;

/// A parsed and validated speculative batch program.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct BatchProgram {
    pub max_steps: u32,
    pub timeout_ms: u64,
    pub steps: Vec<BatchStep>,
}

/// A single step inside a batch program.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct BatchStep {
    pub num: u32,
    pub target: Option<String>,
    pub command: String,
    pub refs: Vec<u32>,
    pub guards: Vec<Guard>,
    pub keep: bool,
}

/// Conditional guard attached to a batch step.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Guard {
    pub cond: GuardCond,
    pub action: GuardAction,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum GuardCond {
    RcNeZero,
    RcEq(i32),
    Empty,
    NonEmpty,
    Match(String),
    NoMatch(String),
    Eq(i64),
    Gt(i64),
    Lt(i64),
    Ne(String),
    Timeout,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum GuardAction {
    Jump(u32),
    Return(Option<String>),
    Abort,
}

impl fmt::Display for GuardCond {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::RcNeZero => f.write_str("rc!=0"),
            Self::RcEq(v) => write!(f, "rc=={v}"),
            Self::Empty => f.write_str("empty"),
            Self::NonEmpty => f.write_str("nonempty"),
            Self::Match(re) => write!(f, "match({re})"),
            Self::NoMatch(re) => write!(f, "nomatch({re})"),
            Self::Eq(v) => write!(f, "eq({v})"),
            Self::Gt(v) => write!(f, "gt({v})"),
            Self::Lt(v) => write!(f, "lt({v})"),
            Self::Ne(s) => write!(f, "ne({s})"),
            Self::Timeout => f.write_str("timeout"),
        }
    }
}

impl fmt::Display for GuardAction {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Jump(n) => write!(f, "{n}"),
            Self::Return(None) => f.write_str("R"),
            Self::Return(Some(tag)) => write!(f, "R:{tag}"),
            Self::Abort => f.write_str("X"),
        }
    }
}

impl fmt::Display for Guard {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "?{}>{}", self.cond, self.action)
    }
}

impl BatchProgram {
    /// Serialize back into canonical batch DSL text.
    pub fn to_dsl(&self) -> String {
        let mut out = String::new();
        let t_str = if self.timeout_ms % 60_000 == 0 && self.timeout_ms >= 60_000 {
            format!("{}m", self.timeout_ms / 60_000)
        } else if self.timeout_ms % 1_000 == 0 {
            format!("{}s", self.timeout_ms / 1_000)
        } else {
            format!("{}ms", self.timeout_ms)
        };
        out.push_str(&format!("B:max={},t={}\n", self.max_steps, t_str));
        for step in &self.steps {
            out.push_str(&step.num.to_string());
            if let Some(target) = &step.target {
                out.push_str(&format!(" @{target}"));
            }
            out.push(' ');
            out.push_str(&step.command);
            for g in &step.guards {
                out.push(' ');
                out.push_str(&g.to_string());
            }
            if step.keep {
                out.push_str(" @keep");
            }
            out.push('\n');
        }
        out.push('R');
        out
    }
}

/// Parse and validate a batch program DSL string.
pub fn parse_batch(input: &str) -> Result<BatchProgram, DslError> {
    let lines: Vec<&str> = input
        .lines()
        .map(str::trim)
        .filter(|l| !l.is_empty() && !l.starts_with('#'))
        .collect();

    if lines.is_empty() {
        return Err(DslError::EmptyInput);
    }

    let (max_steps, timeout_ms) = parse_header(lines[0])?;

    let mut terminated = false;
    let mut steps = Vec::new();
    let mut prev_num: Option<u32> = None;
    let mut seen_steps = HashSet::new();

    for (idx, line) in lines.iter().enumerate().skip(1) {
        if *line == "R" {
            if idx != lines.len() - 1 {
                return Err(DslError::InvalidStep(
                    "content found after terminating 'R'".into(),
                ));
            }
            terminated = true;
            break;
        }

        let step = parse_step_line(line)?;
        if step.num == 0 {
            return Err(DslError::InvalidStep("step number must be >= 1".into()));
        }
        if let Some(prev) = prev_num {
            if step.num <= prev {
                return Err(DslError::NonIncreasingStep {
                    prev,
                    found: step.num,
                });
            }
        }
        for &r in &step.refs {
            if r >= step.num || !seen_steps.contains(&r) {
                return Err(DslError::InvalidOutputRef {
                    step: step.num,
                    ref_step: r,
                });
            }
        }
        prev_num = Some(step.num);
        seen_steps.insert(step.num);
        steps.push(step);
    }

    if !terminated {
        return Err(DslError::MissingTerminator);
    }

    if steps.is_empty() {
        return Err(DslError::InvalidStep("batch contains no steps".into()));
    }

    // Validate all jump targets point to an existing step other than self.
    for step in &steps {
        for g in &step.guards {
            if let GuardAction::Jump(target) = g.action {
                if target == step.num || !seen_steps.contains(&target) {
                    return Err(DslError::InvalidJumpTarget {
                        step: step.num,
                        target,
                    });
                }
            }
        }
    }

    Ok(BatchProgram {
        max_steps,
        timeout_ms,
        steps,
    })
}

fn parse_header(line: &str) -> Result<(u32, u64), DslError> {
    let rest = line
        .strip_prefix("B:")
        .ok_or_else(|| DslError::InvalidHeader(line.to_string()))?;

    let mut max_steps: Option<u32> = None;
    let mut timeout_ms: Option<u64> = None;

    for part in rest.split(',') {
        let part = part.trim();
        if let Some(val) = part.strip_prefix("max=") {
            let n: u32 = val
                .parse()
                .map_err(|_| DslError::InvalidHeader(line.to_string()))?;
            if n == 0 {
                return Err(DslError::InvalidHeader("max must be > 0".into()));
            }
            max_steps = Some(n);
        } else if let Some(val) = part.strip_prefix("t=") {
            timeout_ms = Some(parse_duration_ms(val).ok_or_else(|| {
                DslError::InvalidHeader(format!("invalid duration '{val}'"))
            })?);
        } else {
            return Err(DslError::InvalidHeader(line.to_string()));
        }
    }

    Ok((
        max_steps.unwrap_or(8),
        timeout_ms.unwrap_or(30_000),
    ))
}

fn parse_duration_ms(s: &str) -> Option<u64> {
    let s = s.trim();
    if let Some(v) = s.strip_suffix("ms") {
        v.parse::<u64>().ok()
    } else if let Some(v) = s.strip_suffix('s') {
        v.parse::<u64>().ok().map(|x| x * 1_000)
    } else if let Some(v) = s.strip_suffix('m') {
        v.parse::<u64>().ok().map(|x| x * 60_000)
    } else {
        None
    }
}

/// Split line tokens preserving quoted strings so trailing `@keep` and `?cond>act`
/// are extracted accurately without corrupting commands containing `?` or `@` in quotes.
fn tokenize_preserving_quotes(line: &str) -> Vec<(usize, usize)> {
    let bytes = line.as_bytes();
    let mut spans = Vec::new();
    let mut i = 0;
    let n = bytes.len();

    while i < n {
        while i < n && bytes[i].is_ascii_whitespace() {
            i += 1;
        }
        if i >= n {
            break;
        }
        let start = i;
        let mut quote: Option<u8> = None;
        let mut paren_depth: usize = 0;
        while i < n {
            let b = bytes[i];
            if let Some(q) = quote {
                if b == b'\\' && q == b'"' && i + 1 < n {
                    i += 2;
                    continue;
                }
                if b == q {
                    quote = None;
                }
                i += 1;
            } else if b == b'\'' || b == b'"' {
                quote = Some(b);
                i += 1;
            } else if b == b'(' {
                paren_depth += 1;
                i += 1;
            } else if b == b')' && paren_depth > 0 {
                paren_depth -= 1;
                i += 1;
            } else if b.is_ascii_whitespace() && paren_depth == 0 {
                break;
            } else {
                i += 1;
            }
        }
        spans.push((start, i));
    }

    spans
}

fn parse_step_line(line: &str) -> Result<BatchStep, DslError> {
    let spans = tokenize_preserving_quotes(line);
    if spans.len() < 2 {
        return Err(DslError::InvalidStep(line.to_string()));
    }

    let num: u32 = line[spans[0].0..spans[0].1]
        .parse()
        .map_err(|_| DslError::InvalidStep(line.to_string()))?;

    let mut idx = 1;
    let mut target = None;
    let first_tok = &line[spans[idx].0..spans[idx].1];
    if let Some(alias) = first_tok.strip_prefix('@') {
        if alias != "keep" && !alias.is_empty() {
            target = Some(alias.to_string());
            idx += 1;
        }
    }

    if idx >= spans.len() {
        return Err(DslError::InvalidStep(line.to_string()));
    }

    // Peel trailing @keep and ?cond>action tokens from right to left.
    let mut end = spans.len();
    let mut keep = false;
    let mut guards_rev = Vec::new();

    while end > idx {
        let tok = &line[spans[end - 1].0..spans[end - 1].1];
        if tok == "@keep" {
            keep = true;
            end -= 1;
        } else if tok.starts_with('?') && tok.contains('>') {
            guards_rev.push(parse_guard(tok)?);
            end -= 1;
        } else {
            break;
        }
    }

    if idx >= end {
        return Err(DslError::InvalidStep(line.to_string()));
    }

    guards_rev.reverse();
    let cmd_start = spans[idx].0;
    let cmd_end = spans[end - 1].1;
    let command = line[cmd_start..cmd_end].trim().to_string();
    let refs = extract_output_refs(&command);

    Ok(BatchStep {
        num,
        target,
        command,
        refs,
        guards: guards_rev,
        keep,
    })
}

fn extract_output_refs(command: &str) -> Vec<u32> {
    let mut refs = Vec::new();
    let bytes = command.as_bytes();
    let mut i = 0;
    let mut quote: Option<u8> = None;

    while i < bytes.len() {
        let b = bytes[i];
        if let Some(q) = quote {
            if b == b'\\' && q == b'"' && i + 1 < bytes.len() {
                i += 2;
                continue;
            }
            if b == q {
                quote = None;
            }
            i += 1;
            continue;
        }
        if b == b'\'' || b == b'"' {
            quote = Some(b);
            i += 1;
            continue;
        }
        if b == b'@' {
            let at_boundary = i == 0
                || bytes[i - 1].is_ascii_whitespace()
                || matches!(bytes[i - 1], b'|' | b',' | b'(' | b'=');
            if at_boundary {
                let mut j = i + 1;
                while j < bytes.len() && bytes[j].is_ascii_digit() {
                    j += 1;
                }
                let followed_by_boundary = j > i + 1
                    && (j == bytes.len()
                        || bytes[j].is_ascii_whitespace()
                        || matches!(bytes[j], b'|' | b';' | b')' | b','));
                if followed_by_boundary {
                    if let Ok(n) = command[i + 1..j].parse::<u32>() {
                        if !refs.contains(&n) {
                            refs.push(n);
                        }
                    }
                    i = j;
                    continue;
                }
            }
        }
        i += 1;
    }

    refs
}

fn parse_guard(tok: &str) -> Result<Guard, DslError> {
    let body = tok
        .strip_prefix('?')
        .ok_or_else(|| DslError::InvalidGuard(tok.to_string()))?;
    let (cond_str, act_str) = split_guard_arrow(body)
        .ok_or_else(|| DslError::InvalidGuard(tok.to_string()))?;

    let cond = parse_guard_cond(cond_str, tok)?;
    let action = parse_guard_action(act_str, tok)?;
    Ok(Guard { cond, action })
}

fn split_guard_arrow(body: &str) -> Option<(&str, &str)> {
    let mut paren_depth: usize = 0;
    for (idx, ch) in body.char_indices() {
        match ch {
            '(' => paren_depth += 1,
            ')' => paren_depth = paren_depth.saturating_sub(1),
            '>' if paren_depth == 0 => {
                return Some((&body[..idx], &body[idx + 1..]));
            }
            _ => {}
        }
    }
    None
}

fn parse_guard_cond(s: &str, full: &str) -> Result<GuardCond, DslError> {
    if s == "rc!=0" {
        return Ok(GuardCond::RcNeZero);
    }
    if let Some(rest) = s.strip_prefix("rc==") {
        let v = rest
            .parse::<i32>()
            .map_err(|_| DslError::InvalidGuard(full.to_string()))?;
        return Ok(GuardCond::RcEq(v));
    }
    if s == "empty" {
        return Ok(GuardCond::Empty);
    }
    if s == "nonempty" {
        return Ok(GuardCond::NonEmpty);
    }
    if s == "timeout" {
        return Ok(GuardCond::Timeout);
    }
    if let Some(inner) = strip_call(s, "match") {
        return Ok(GuardCond::Match(inner.to_string()));
    }
    if let Some(inner) = strip_call(s, "nomatch") {
        return Ok(GuardCond::NoMatch(inner.to_string()));
    }
    if let Some(inner) = strip_call(s, "eq") {
        let v = inner
            .parse::<i64>()
            .map_err(|_| DslError::InvalidGuard(full.to_string()))?;
        return Ok(GuardCond::Eq(v));
    }
    if let Some(inner) = strip_call(s, "gt") {
        let v = inner
            .parse::<i64>()
            .map_err(|_| DslError::InvalidGuard(full.to_string()))?;
        return Ok(GuardCond::Gt(v));
    }
    if let Some(inner) = strip_call(s, "lt") {
        let v = inner
            .parse::<i64>()
            .map_err(|_| DslError::InvalidGuard(full.to_string()))?;
        return Ok(GuardCond::Lt(v));
    }
    if let Some(inner) = strip_call(s, "ne") {
        return Ok(GuardCond::Ne(inner.to_string()));
    }
    Err(DslError::InvalidGuard(full.to_string()))
}

fn strip_call<'a>(s: &'a str, name: &str) -> Option<&'a str> {
    let rest = s.strip_prefix(name)?;
    let rest = rest.strip_prefix('(')?;
    rest.strip_suffix(')')
}

fn parse_guard_action(s: &str, full: &str) -> Result<GuardAction, DslError> {
    if s == "X" {
        return Ok(GuardAction::Abort);
    }
    if s == "R" {
        return Ok(GuardAction::Return(None));
    }
    if let Some(tag) = s.strip_prefix("R:") {
        if tag.is_empty() {
            return Err(DslError::InvalidGuard(full.to_string()));
        }
        return Ok(GuardAction::Return(Some(tag.to_string())));
    }
    if let Ok(step) = s.parse::<u32>() {
        return Ok(GuardAction::Jump(step));
    }
    Err(DslError::InvalidGuard(full.to_string()))
}

/// Compact structured return produced by the batch executor.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct BatchReturn {
    pub reason: ReturnReason,
    pub at_step: u32,
    pub ok: Vec<OkRange>,
    pub keep: Vec<KeepEntry>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum ReturnReason {
    Done,
    Err,
    Timeout,
    Abort,
    Return(Option<String>),
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct OkRange {
    pub start: u32,
    pub end: u32,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct KeepEntry {
    pub step: u32,
    pub value: KeepValue,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum KeepValue {
    Handle { id: String, lines: u32 },
    Inline(String),
}

pub fn format_batch_return(ret: &BatchReturn) -> String {
    let reason_str = match &ret.reason {
        ReturnReason::Done => "done".to_string(),
        ReturnReason::Err => "err".to_string(),
        ReturnReason::Timeout => "timeout".to_string(),
        ReturnReason::Abort => "abort".to_string(),
        ReturnReason::Return(None) => "R".to_string(),
        ReturnReason::Return(Some(tag)) => format!("R:{tag}"),
    };

    let ok_str = if ret.ok.is_empty() {
        "none".to_string()
    } else {
        ret.ok
            .iter()
            .map(|r| {
                if r.start == r.end {
                    r.start.to_string()
                } else {
                    format!("{}-{}", r.start, r.end)
                }
            })
            .collect::<Vec<_>>()
            .join(",")
    };

    let keep_str = if ret.keep.is_empty() {
        "none".to_string()
    } else {
        ret.keep
            .iter()
            .map(|k| match &k.value {
                KeepValue::Handle { id, lines } => {
                    let bare = id.strip_prefix("H:").unwrap_or(id);
                    format!("{}=H:{}({}L)", k.step, bare, lines)
                }
                KeepValue::Inline(s) => {
                    let escaped = s.replace('\\', "\\\\").replace('"', "\\\"");
                    format!("{}=\"{escaped}\"", k.step)
                }
            })
            .collect::<Vec<_>>()
            .join(",")
    };

    format!("BR:{reason_str}@{}|ok:{ok_str}|keep:{keep_str}", ret.at_step)
}

pub fn parse_batch_return(line: &str) -> Result<BatchReturn, DslError> {
    let body = line
        .trim()
        .strip_prefix("BR:")
        .ok_or_else(|| DslError::InvalidBatchReturn(line.to_string()))?;

    let parts: Vec<&str> = split_top_level(body, '|');
    if parts.len() != 3 {
        return Err(DslError::InvalidBatchReturn(line.to_string()));
    }

    let (reason_str, step_str) = parts[0]
        .rsplit_once('@')
        .ok_or_else(|| DslError::InvalidBatchReturn(line.to_string()))?;
    let at_step: u32 = step_str
        .parse()
        .map_err(|_| DslError::InvalidBatchReturn(line.to_string()))?;

    let reason = match reason_str {
        "done" => ReturnReason::Done,
        "err" => ReturnReason::Err,
        "timeout" => ReturnReason::Timeout,
        "abort" => ReturnReason::Abort,
        "R" => ReturnReason::Return(None),
        other => {
            if let Some(tag) = other.strip_prefix("R:") {
                ReturnReason::Return(Some(tag.to_string()))
            } else {
                return Err(DslError::InvalidBatchReturn(line.to_string()));
            }
        }
    };

    let ok_part = parts[1]
        .strip_prefix("ok:")
        .ok_or_else(|| DslError::InvalidBatchReturn(line.to_string()))?;
    let ok = if ok_part == "none" {
        Vec::new()
    } else {
        let mut ranges = Vec::new();
        for item in ok_part.split(',') {
            if let Some((a, b)) = item.split_once('-') {
                let start = a
                    .parse()
                    .map_err(|_| DslError::InvalidBatchReturn(line.to_string()))?;
                let end = b
                    .parse()
                    .map_err(|_| DslError::InvalidBatchReturn(line.to_string()))?;
                ranges.push(OkRange { start, end });
            } else {
                let n = item
                    .parse()
                    .map_err(|_| DslError::InvalidBatchReturn(line.to_string()))?;
                ranges.push(OkRange { start: n, end: n });
            }
        }
        ranges
    };

    let keep_part = parts[2]
        .strip_prefix("keep:")
        .ok_or_else(|| DslError::InvalidBatchReturn(line.to_string()))?;
    let keep = if keep_part == "none" {
        Vec::new()
    } else {
        let mut entries = Vec::new();
        for item in split_top_level(keep_part, ',') {
            let (s_str, val_str) = item
                .split_once('=')
                .ok_or_else(|| DslError::InvalidBatchReturn(line.to_string()))?;
            let step: u32 = s_str
                .parse()
                .map_err(|_| DslError::InvalidBatchReturn(line.to_string()))?;
            let value = if let Some(inner) = val_str.strip_prefix('"').and_then(|v| v.strip_suffix('"')) {
                let unescaped = inner.replace("\\\"", "\"").replace("\\\\", "\\");
                KeepValue::Inline(unescaped)
            } else if let Some(h) = val_str.strip_prefix("H:") {
                let (id, rest) = h
                    .split_once('(')
                    .ok_or_else(|| DslError::InvalidBatchReturn(line.to_string()))?;
                let lines_str = rest
                    .strip_suffix("L)")
                    .ok_or_else(|| DslError::InvalidBatchReturn(line.to_string()))?;
                let lines: u32 = lines_str
                    .parse()
                    .map_err(|_| DslError::InvalidBatchReturn(line.to_string()))?;
                KeepValue::Handle {
                    id: format!("H:{id}"),
                    lines,
                }
            } else {
                return Err(DslError::InvalidBatchReturn(line.to_string()));
            };
            entries.push(KeepEntry { step, value });
        }
        entries
    };

    Ok(BatchReturn {
        reason,
        at_step,
        ok,
        keep,
    })
}

fn split_top_level(s: &str, delim: char) -> Vec<&str> {
    let mut parts = Vec::new();
    let mut in_quotes = false;
    let mut escape = false;
    let mut start = 0;

    for (idx, ch) in s.char_indices() {
        if escape {
            escape = false;
            continue;
        }
        if ch == '\\' && in_quotes {
            escape = true;
            continue;
        }
        if ch == '"' {
            in_quotes = !in_quotes;
            continue;
        }
        if ch == delim && !in_quotes {
            parts.push(&s[start..idx]);
            start = idx + ch.len_utf8();
        }
    }
    parts.push(&s[start..]);
    parts
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parse_plan_example_batch() {
        let dsl = "\
B:max=8,t=30s
1 ls /var/log/nginx                       ?empty>R:no_logs
2 tail -n500 /var/log/nginx/error.log     ?rc!=0>R
3 grep -c upstream_timeout @2             ?eq(0)>R:no_timeout  ?gt(0)>4
4 grep -oE 'upstream: \"[^\"]+\"' @2 |sort|uniq -c  @keep
5 @215 Get-Service backend | % Status      ?ne(Running)>R:backend_down @keep
6 @h42 ss -ltn sport=:8080                 ?empty>R:port_closed @keep
R";

        let prog = parse_batch(dsl).unwrap();
        assert_eq!(prog.max_steps, 8);
        assert_eq!(prog.timeout_ms, 30_000);
        assert_eq!(prog.steps.len(), 6);

        assert_eq!(prog.steps[0].guards[0].action, GuardAction::Return(Some("no_logs".into())));
        assert_eq!(prog.steps[2].refs, vec![2]);
        assert_eq!(prog.steps[2].guards[1].action, GuardAction::Jump(4));
        assert_eq!(prog.steps[3].refs, vec![2]);
        assert!(prog.steps[3].keep);
        assert_eq!(prog.steps[4].target.as_deref(), Some("215"));
        assert!(prog.steps[4].refs.is_empty());
        assert_eq!(prog.steps[4].guards[0].cond, GuardCond::Ne("Running".into()));
        assert_eq!(prog.steps[5].target.as_deref(), Some("h42"));

        // Canonical roundtrip re-parses identically.
        let serialized = prog.to_dsl();
        let reparsed = parse_batch(&serialized).unwrap();
        assert_eq!(prog, reparsed);
    }

    #[test]
    fn reject_future_or_missing_output_ref() {
        let bad = "\
B:max=4,t=10s
1 ls /tmp
2 grep err @3
3 cat /etc/hosts
R";
        let err = parse_batch(bad).unwrap_err();
        assert!(matches!(
            err,
            DslError::InvalidOutputRef {
                step: 2,
                ref_step: 3
            }
        ));
    }

    #[test]
    fn reject_invalid_jump_target() {
        let bad = "\
B:max=4,t=10s
1 ls /tmp ?empty>99
R";
        let err = parse_batch(bad).unwrap_err();
        assert!(matches!(
            err,
            DslError::InvalidJumpTarget {
                step: 1,
                target: 99
            }
        ));
    }

    #[test]
    fn batch_return_roundtrip() {
        let raw = r#"BR:R:backend_down@5|ok:1-4|keep:4=H:m3(12L),5="Stopped""#;
        let parsed = parse_batch_return(raw).unwrap();
        assert_eq!(parsed.reason, ReturnReason::Return(Some("backend_down".into())));
        assert_eq!(parsed.at_step, 5);
        assert_eq!(parsed.ok, vec![OkRange { start: 1, end: 4 }]);
        assert_eq!(
            parsed.keep,
            vec![
                KeepEntry {
                    step: 4,
                    value: KeepValue::Handle {
                        id: "H:m3".into(),
                        lines: 12,
                    }
                },
                KeepEntry {
                    step: 5,
                    value: KeepValue::Inline("Stopped".into()),
                }
            ]
        );
        assert_eq!(format_batch_return(&parsed), raw);
    }
}
