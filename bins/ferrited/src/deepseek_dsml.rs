//! Decode the single-call text envelopes observed from the DeepSeek backend.

use std::collections::HashMap;

use fe_dsl::{parse_primitive, DslError, PrimitiveCall};
use fe_proto::Target;

const MARKER: &str = "<｜｜DSML｜｜";
const CALLS_OPEN: &str = "<｜｜DSML｜｜ calls>";
const CALLS_CLOSE: &str = "</｜｜DSML｜｜ calls>";
const INVOKE_OPEN: &str = "<｜｜DSML｜｜ invoke name=\"";
const INVOKE_CLOSE: &str = "</｜｜DSML｜｜ invoke>";
const PARAM_OPEN: &str = "<｜｜DSML｜｜ parameter name=\"";
const PARAM_CLOSE: &str = "</｜｜DSML｜｜ parameter>";

pub(super) fn is_envelope(reply: &str) -> bool {
    reply.starts_with(MARKER)
}

pub(super) fn parse(reply: &str) -> Result<PrimitiveCall, DslError> {
    decode(reply).ok_or_else(|| {
        DslError::InvalidPrimitive(
            "expected one supported DeepSeek call; use a single-line exec or a native DSL action"
                .into(),
        )
    })
}

fn decode(reply: &str) -> Option<PrimitiveCall> {
    let invoke = reply
        .strip_prefix(CALLS_OPEN)?
        .strip_suffix(CALLS_CLOSE)?
        .trim();
    let (name, body) = invoke.strip_prefix(INVOKE_OPEN)?.split_once("\">")?;
    let mut body = body.strip_suffix(INVOKE_CLOSE)?.trim();
    let mut args = HashMap::new();
    while !body.is_empty() {
        let (key, value, rest) = parameter(body)?;
        if args.len() == 5 || args.insert(key, value).is_some() {
            return None;
        }
        body = rest;
    }

    match (name, args.len()) {
        ("exec", 1) => {
            let command = args.remove("command").or_else(|| args.remove("cmd"))?;
            let native = format!("exec {command}");
            if command.contains('\n') {
                return super::python_check::parse(&native)?.ok();
            }
            single_line(command)?;
            let action = parse_primitive(&native).ok()?;
            matches!(&action, PrimitiveCall::Exec { target: Target::Local, .. }).then_some(action)
        }
        ("check", 2) => {
            let kind = args.remove("kind")?;
            let command = args.remove("cmd")?;
            if !matches!(kind, "build" | "test" | "lint")
                || !super::python_check::is_python_step(command)
            {
                return None;
            }
            let native = format!("check {kind} cmd={command}");
            if let Some(multiline) = super::python_check::parse(&native) {
                return multiline.ok();
            }
            parse_primitive(&native).ok()
        }
        ("read", 1) => Some(PrimitiveCall::ReadCode {
            path: single_line(args.remove("path")?)?.into(),
            sym: None,
            range: None,
        }),
        ("read", 2) => {
            let path = args.remove("path")?;
            let (key, value) = args.into_iter().next()?;
            if !matches!(key, "sym" | "range")
                || path.contains(char::is_whitespace)
                || value.contains(char::is_whitespace)
            {
                return None;
            }
            parse_primitive(&format!("read {path} {key}={value}")).ok()
        }
        ("find", 2) => {
            let pattern = single_line(args.remove("pattern").or_else(|| args.remove("pat"))?)?;
            let kind = args.remove("kind")?;
            if !matches!(kind, "def" | "ref" | "text") {
                return None;
            }
            // The definition search operates on symbol names, not source lines.
            let pattern = if kind == "def" {
                pattern
                    .strip_prefix("def ")
                    .filter(|name| {
                        !name.is_empty() && name.chars().all(|c| c.is_alphanumeric() || c == '_')
                    })
                    .unwrap_or(pattern)
            } else {
                pattern
            };
            Some(PrimitiveCall::FindCode {
                pattern: pattern.into(),
                kind: kind.into(),
                path: None,
            })
        }
        ("patch", 3..=5) => patch(args),
        ("done", 1) => Some(PrimitiveCall::Done {
            summary: args.remove("summary")?.into(),
        }),
        _ => None,
    }
}

fn patch(mut args: HashMap<&str, &str>) -> Option<PrimitiveCall> {
    let path = args.remove("path")?;
    if path.chars().any(char::is_whitespace) {
        return None;
    }
    let base = args.remove("base")?;
    let base: u32 = base.strip_prefix('v').unwrap_or(base).parse().ok()?;
    let content = args.remove("content")?;
    if content.lines().next() != Some("<<<SEARCH") || content.lines().last() != Some(">>>END") {
        return None;
    }
    let check = args.remove("check");
    let cmd = args.remove("cmd");
    if !args.is_empty() || (cmd.is_some() && check.is_none()) {
        return None;
    }

    let mut header = format!("patch {path} base=v{base}");
    if let Some(check) = check {
        if !matches!(check, "build" | "test" | "lint") {
            return None;
        }
        header.push_str(&format!(" check={check}"));
    }
    if let Some(cmd) = cmd {
        header.push_str(&format!(" cmd={}", single_line(cmd)?));
    }
    parse_primitive(&format!("{header}\n{content}")).ok()
}

fn single_line(value: &str) -> Option<&str> {
    (!value.contains(['\r', '\n'])).then_some(value)
}

fn parameter(input: &str) -> Option<(&str, &str, &str)> {
    let (name, tail) = input.strip_prefix(PARAM_OPEN)?.split_once("\" string=\"true\">")?;
    let (value, rest) = tail.split_once(PARAM_CLOSE)?;
    let value = value.trim();
    if value.is_empty() || value.contains('\0') || value.contains("｜｜DSML｜｜") {
        return None;
    }
    Some((name, value, rest.trim_start()))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn invocation(name: &str, args: &[(&str, &str)]) -> String {
        let args: String = args
            .iter()
            .map(|(key, value)| format!("{PARAM_OPEN}{key}\" string=\"true\">{value}{PARAM_CLOSE}"))
            .collect();
        format!("{INVOKE_OPEN}{name}\">\n{args}\n{INVOKE_CLOSE}")
    }

    #[test]
    fn decodes_observed_calls_without_changing_exec_risk() {
        for (name, params, native) in [
            (
                "exec",
                vec![("command", "R0 ls -la && cat calc.py")],
                "exec R0 ls -la && cat calc.py",
            ),
            (
                "exec",
                vec![("command", "[R2] cat file.py 2>&1")],
                "exec R2 cat file.py 2>&1",
            ),
            ("read", vec![("path", "main.rs")], "read main.rs"),
            ("read", vec![("path", "main.rs"), ("sym", "parse")], "read main.rs sym=parse"),
            ("read", vec![("range", "1-30"), ("path", "main.rs")], "read main.rs range=1-30"),
            ("exec", vec![("cmd", "grep -n render main.rs")], "exec R0 grep -n render main.rs"),
            ("exec", vec![("cmd", "[R2] cat f")], "exec R2 cat f"),
            ("find", vec![("pat", "render"), ("kind", "def")], "find render kind=def"),
            (
                "find",
                vec![("kind", "def"), ("pattern", "def render")],
                "find render kind=def",
            ),
            ("done", vec![("summary", "verified")], "done verified"),
        ] {
            let wrapped = format!("{CALLS_OPEN}\n{}\n{CALLS_CLOSE}", invocation(name, &params));
            assert_eq!(parse(&wrapped).unwrap(), parse_primitive(native).unwrap());
        }
    }

    #[test]
    fn preserves_patch_indentation_and_native_check() {
        let content = "<<<SEARCH\n    return 0\n===REPLACE\n    return 1\n>>>END";
        let expected = format!("patch fixture.py base=v1 check=test cmd=python3 -m unittest\n{content}");
        let call = invocation("patch", &[
            ("path", "fixture.py"), ("base", "v1"), ("content", content),
            ("cmd", "python3 -m unittest"), ("check", "test"),
        ]);
        assert_eq!(
            parse(&format!("{CALLS_OPEN}{call}{CALLS_CLOSE}")),
            parse_primitive(&expected),
        );
    }

    #[test]
    fn multiline_python_uses_the_same_check_from_both_envelopes() {
        let script = "python3 -c \"import units\nassert units.mib_to_bytes(0) == 0\"";
        let exec = invocation("exec", &[("command", script)]);
        let check = invocation("check", &[("kind", "test"), ("cmd", script)]);
        let action = parse(&format!("{CALLS_OPEN}{check}{CALLS_CLOSE}")).unwrap();
        assert_eq!(
            parse(&format!("{CALLS_OPEN}{exec}{CALLS_CLOSE}")).unwrap(),
            action,
        );
        assert!(matches!(action, PrimitiveCall::CheckCode { .. }));
    }

    #[test]
    fn rejects_ambiguous_or_unsupported_envelopes() {
        let read = invocation("read", &[("path", "calc.py")]);
        for call in [
            format!("{read}\n{read}"),
            invocation("read", &[("path", "calc.py"), ("path", "other.py")]),
            invocation("read", &[("path", "calc.py"), ("range", "bad")]),
            invocation("read", &[("path", "calc.py"), ("sym", "calc range=1-30")]),
            invocation("read", &[("path", "calc.py"), ("sym", "calc"), ("range", "1-30")]),
            invocation("exec", &[("command", "R0 cat calc.py\ncat other.py")]),
            invocation("exec", &[("command", "R0 @remote ls")]),
            invocation("exec", &[("cmd", "R0 @remote ls")]),
            invocation("exec", &[("cmd", "ls"), ("command", "ls")]),
            invocation("exec", &[("cmd", "ls"), ("risk", "R2")]),
            invocation("find", &[("pat", "a"), ("pattern", "b"), ("kind", "def")]),
            invocation("patch", &[("path", "calc.py")]),
        ] {
            assert!(parse(&format!("{CALLS_OPEN}\n{call}\n{CALLS_CLOSE}")).is_err(), "{call}");
        }
        assert!(parse(&format!("prose{CALLS_OPEN}{read}{CALLS_CLOSE}")).is_err());
        assert!(parse(&format!("{CALLS_OPEN}{read}{CALLS_CLOSE}extra")).is_err());
    }
}
