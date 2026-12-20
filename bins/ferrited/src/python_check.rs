use fe_dsl::{status::is_python_script_command, DslError, PrimitiveCall};

pub(super) fn complete_test(line: &str) -> bool {
    if line.contains(['\r', '\n']) {
        return false;
    }
    let Some(cmd) = line.strip_prefix("check test cmd=") else { return false };
    let Some(args) = python_args(cmd) else { return false };
    let mut words = args.split_ascii_whitespace();
    let unittest = words.next() == Some("-m")
        && words.next() == Some("unittest")
        && words.all(|arg| {
            arg.bytes().all(|b| b.is_ascii_alphanumeric() || matches!(b, b'_' | b'.' | b'-'))
        });
    unittest || is_python_script_command(cmd)
}

/// A multiline verification is one quoted Python -c argument, executed by check.
pub(super) fn parse(reply: &str) -> Option<Result<PrimitiveCall, DslError>> {
    // Remove at most one observed suffix, only after validating the entire
    // remaining action. Never trim inside a script or retry an arbitrary shell.
    if let Some(body) = reply.strip_suffix("\nR").or_else(|| reply.strip_suffix("</br>")) {
        let body = body.trim_end_matches([' ', '\t', '\r', '\n']);
        if complete_test(body) {
            return Some(fe_dsl::parse_primitive(body));
        }
        if body.starts_with("check test cmd=") || body.starts_with("exec ") {
            if let Some(action) = parse_multiline(body) {
                return Some(action);
            }
            if body.starts_with("check test cmd=python") {
                return Some(Err(invalid_check()));
            }
        }
    }
    parse_multiline(reply)
}

fn parse_multiline(reply: &str) -> Option<Result<PrimitiveCall, DslError>> {
    if !reply.contains('\n') {
        return None;
    }
    let (verb, rest) = reply.split_once(char::is_whitespace)?;
    let rest = rest.trim_start();
    let (kind, cmd) = match verb {
        "check" => {
            let Some((kind, args)) = rest.split_once(char::is_whitespace) else {
                return Some(Err(invalid_check()));
            };
            let Some(cmd) = args.trim_start().strip_prefix("cmd=") else {
                return Some(Err(invalid_check()));
            };
            if !matches!(kind, "test" | "build" | "lint") {
                return Some(Err(invalid_check()));
            }
            (kind, cmd.trim_start())
        }
        "exec" => {
            let cmd = local_r0_command(rest);
            python_args(cmd)?;
            ("test", cmd)
        }
        _ => return None,
    };
    Some(if is_python_script_command(cmd) {
        Ok(PrimitiveCall::CheckCode {
            kind: kind.into(),
            cmd: Some(cmd.into()),
        })
    } else {
        Err(invalid_check())
    })
}

fn invalid_check() -> DslError {
    DslError::InvalidPrimitive(
        "multiline Python verification requires check test cmd=python3 -c with one quoted script"
            .into(),
    )
}

fn local_r0_command(rest: &str) -> &str {
    if let Some((label, cmd)) = rest.split_once(char::is_whitespace) {
        if matches!(label, "R0" | "r0" | "[R0]" | "[r0]") {
            return cmd.trim_start();
        }
    }
    rest
}

pub(super) fn is_python_step(command: &str) -> bool {
    let cmd = match command.split_once(char::is_whitespace) {
        Some(("exec", rest)) => local_r0_command(rest.trim_start()),
        _ => command,
    };
    python_args(cmd).is_some()
}

pub(super) fn is_blocked_python(command: &str) -> bool {
    is_python_step(command) || matches!(
        fe_dsl::parse_primitive(command),
        Ok(PrimitiveCall::CheckCode { cmd: Some(cmd), .. }) if python_args(cmd.trim_start()).is_some()
    )
}

fn python_args(command: &str) -> Option<&str> {
    let (program, args) = command.split_once(char::is_whitespace)?;
    matches!(program, "python" | "python3").then(|| args.trim_start())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_a_standalone_python_test_can_drop_one_stray_terminator() {
        for cmd in [
            "python3 -m unittest -v test_regression",
            "python -m unittest test_regression.Regression",
            "python3 -c \"import unittest; unittest.main()\"",
        ] {
            let line = format!("check test cmd={cmd}");
            for suffix in ["\nR", "\r\nR", "\n\nR", "\r\n \r\nR", "</br>"] {
                assert_eq!(parse(&format!("{line}{suffix}")).unwrap(), fe_dsl::parse_primitive(&line));
            }
        }
        for bad in [
            "check test cmd=python3 -m unittest; echo other\nR",
            "check test cmd=python3 -m unittest\nR\nR",
            "check test cmd=python3 -m unittest\nR</br>",
            "check test cmd=python3 -c 'print(1)'; echo x</br>",
            "check test cmd=python3 -m unittest\nexec R0 id\nR",
            "check test cmd=python3 -c \"print('hi')\"\nR\nmore",
            "check test cmd=python3 -c \"print($VALUE)\"\nR",
            "check test cmd=echo hi\nR",
        ] {
            assert!(parse(bad).unwrap().is_err());
        }
        assert!(parse("B:max=1,t=20s\n1 python3 -m unittest\nR").is_none());
    }

    #[test]
    fn routes_local_multiline_exec_and_explicit_check_to_the_same_action() {
        let command = "python3 -c \"import units\ntry:\n    units.mib_to_bytes(-1)\nexcept ValueError:\n    print('ok')\"";
        let check = parse(&format!("check test cmd={command}")).unwrap().unwrap();
        for suffix in ["\n\nR", "</br>"] {
            for prefix in ["exec R0 ", "check test cmd="] {
                assert_eq!(parse(&format!("{prefix}{command}{suffix}")).unwrap().unwrap(), check);
            }
            assert!(parse(&format!("exec R2 {command}{suffix}")).is_none());
        }
        assert_eq!(parse(&format!("exec R0 {command}")).unwrap().unwrap(), check);
        assert_eq!(
            check,
            PrimitiveCall::CheckCode {
                kind: "test".into(),
                cmd: Some(command.into()),
            }
        );

        for prefix in ["exec R2 ", "exec R3 ", "exec R0 @host "] {
            assert!(parse(&format!("{prefix}{command}")).is_none());
        }
    }

    #[test]
    fn multiline_check_preserves_one_quoted_argument() {
        let valid = "check test cmd=python3 -c 'import units\nassert units.mib_to_bytes(0) == 0'";
        assert!(parse(valid).unwrap().is_ok());
        assert!(parse(&format!("{valid}; echo other")).unwrap().is_err());
        assert!(parse("check test cmd=python3 -c \"print('ok')\nprint($VALUE)\"").unwrap().is_err());
        assert!(parse("check test cmd=printf 'ok\n'").unwrap().is_err());
    }
}
