use fe_dsl::GuardCond;
use regex::Regex;

/// Evaluate a batch step guard condition against the step's exit code, cleaned output,
/// and timeout status.
pub fn eval_guard(cond: &GuardCond, rc: Option<i32>, output: &str, timed_out: bool) -> bool {
    let trimmed = output.trim();
    match cond {
        GuardCond::RcNeZero => rc != Some(0),
        GuardCond::RcEq(expected) => rc == Some(*expected),
        GuardCond::Empty => trimmed.is_empty(),
        GuardCond::NonEmpty => !trimmed.is_empty(),
        GuardCond::Match(pat) => match Regex::new(pat) {
            Ok(re) => re.is_match(output),
            Err(_) => output.contains(pat),
        },
        GuardCond::NoMatch(pat) => match Regex::new(pat) {
            Ok(re) => !re.is_match(output),
            Err(_) => !output.contains(pat),
        },
        GuardCond::Eq(n) => parse_leading_i64(trimmed) == Some(*n),
        GuardCond::Gt(n) => parse_leading_i64(trimmed).is_some_and(|v| v > *n),
        GuardCond::Lt(n) => parse_leading_i64(trimmed).is_some_and(|v| v < *n),
        GuardCond::Ne(expected) => trimmed != expected,
        GuardCond::Timeout => timed_out,
    }
}

fn parse_leading_i64(s: &str) -> Option<i64> {
    let first = s.split_whitespace().next()?;
    first.parse::<i64>().ok()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn guard_conditions_evaluate_accurately() {
        assert!(eval_guard(&GuardCond::RcNeZero, Some(1), "", false));
        assert!(!eval_guard(&GuardCond::RcNeZero, Some(0), "", false));
        assert!(eval_guard(&GuardCond::RcEq(2), Some(2), "", false));
        assert!(eval_guard(&GuardCond::Empty, Some(0), "  \n ", false));
        assert!(eval_guard(&GuardCond::NonEmpty, Some(0), "ok", false));
        assert!(eval_guard(&GuardCond::Match("err.*502".into()), Some(0), "error 502", false));
        assert!(eval_guard(&GuardCond::NoMatch("fatal".into()), Some(0), "warn", false));
        assert!(eval_guard(&GuardCond::Eq(0), Some(1), "0\n", false));
        assert!(eval_guard(&GuardCond::Gt(3), Some(0), "12\n", false));
        assert!(eval_guard(&GuardCond::Lt(5), Some(0), "2", false));
        assert!(eval_guard(&GuardCond::Ne("Running".into()), Some(0), "Stopped\n", false));
        assert!(eval_guard(&GuardCond::Timeout, None, "", true));
    }
}
