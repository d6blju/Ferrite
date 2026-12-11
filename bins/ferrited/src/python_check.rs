use fe_dsl::{status::is_python_script_command, DslError, PrimitiveCall};

/// A multiline verification is one quoted Python -c argument, executed by check.
pub(super) fn parse(reply: &str) -> Option<Result<PrimitiveCall, DslError>> {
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

fn python_args(command: &str) -> Option<&str> {
    let (program, args) = command.split_once(char::is_whitespace)?;
    matches!(program, "python" | "python3").then(|| args.trim_start())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn routes_local_multiline_exec_and_explicit_check_to_the_same_action() {
        let command = "python3 -c \"import units\ntry:\n    units.mib_to_bytes(-1)\nexcept ValueError:\n    print('ok')\"";
        let check = parse(&format!("check test cmd={command}")).unwrap().unwrap();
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
