use fe_proto::RiskLevel;
use regex::Regex;
use serde::{Deserialize, Serialize};

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CustomRule {
    pub pattern: String,
    pub is_regex: bool,
    pub risk: RiskLevel,
}

/// Command safety classifier assigning `R0`..`R3`.
/// Any unrecognized command defaults to `RiskLevel::R2`.
#[derive(Debug, Clone, Default)]
pub struct SafetyClassifier {
    rules: Vec<CustomRule>,
    device_min_risk: Option<RiskLevel>,
}

impl SafetyClassifier {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn with_rules(mut self, rules: Vec<CustomRule>) -> Self {
        self.rules = rules;
        self
    }

    pub fn with_device_min_risk(mut self, min_risk: Option<RiskLevel>) -> Self {
        self.device_min_risk = min_risk;
        self
    }

    pub fn classify(&self, cmd: &str) -> RiskLevel {
        let mut max_risk = RiskLevel::R0;
        let segments = split_compound_segments(cmd);

        if segments.is_empty() {
            return apply_min(RiskLevel::R2, self.device_min_risk);
        }

        for (idx, seg) in segments.iter().enumerate() {
            let seg_risk = if is_balanced_for_done(&segments, idx, seg) {
                RiskLevel::R0
            } else {
                self.classify_segment(seg, is_in_for_loop(&segments, idx))
            };
            if seg_risk > max_risk {
                max_risk = seg_risk;
            }
        }

        apply_min(max_risk, self.device_min_risk)
    }

    fn classify_segment(&self, raw_seg: &str, in_for_loop: bool) -> RiskLevel {
        let seg = strip_leading_env_assignments(raw_seg.trim());
        if seg.is_empty() {
            return RiskLevel::R2;
        }

        // 1. Custom configured rules take precedence.
        for rule in &self.rules {
            let matched = if rule.is_regex {
                Regex::new(&rule.pattern)
                    .map(|re| re.is_match(seg))
                    .unwrap_or(false)
            } else {
                seg.starts_with(&rule.pattern)
            };
            if matched {
                return rule.risk;
            }
        }

        let tokens = tokenize_simple(seg);
        if tokens.is_empty() {
            return RiskLevel::R2;
        }

        // Check for command substitution inside segment; unknown/nested execution is R2+.
        if seg.contains("$(") || seg.contains('`') {
            return RiskLevel::R2;
        }

        // Inside a `for <var> in <items>; do ...; done` loop:
        // - `for <ident> in ...` header is pure iteration setup (command substitution already blocked above).
        // - `do <cmd>` strips leading `do`.
        if in_for_loop && is_for_header(seg) {
            return RiskLevel::R0;
        }
        let seg_trimmed = if in_for_loop {
            strip_for_do(seg)
        } else {
            seg
        };
        let tokens = tokenize_simple(seg_trimmed);
        if tokens.is_empty() {
            return RiskLevel::R2;
        }

        // Check redirection risk on this segment.
        let redir_risk = check_redirections(&tokens);

        let cmd_raw = tokens[0];
        let cmd_base = cmd_raw.rsplit('/').next().unwrap_or(cmd_raw);
        let cmd_lower = cmd_base.to_ascii_lowercase();
        let args = &tokens[1..];
        let seg_lower = seg_trimmed.to_ascii_lowercase();

        // 2. R3 destructive / production / registry patterns.
        if is_r3(&cmd_lower, args, &seg_lower) {
            return RiskLevel::R3;
        }

        // 3. R2 side-effecting commands.
        if is_r2(&cmd_lower, args, &seg_lower) {
            return RiskLevel::R2;
        }

        // 4. R1 reversible sandboxed writes (/tmp/).
        let cmd_risk = if is_r1(&cmd_lower, args) {
            RiskLevel::R1
        } else if is_r0(&cmd_lower, args) {
            RiskLevel::R0
        } else {
            // Plan rule: unrecognized commands MUST be treated as R2.
            RiskLevel::R2
        };

        cmd_risk.max(redir_risk)
    }
}

fn apply_min(risk: RiskLevel, min_risk: Option<RiskLevel>) -> RiskLevel {
    match min_risk {
        Some(m) if m > risk => m,
        _ => risk,
    }
}

fn is_r3(cmd_lower: &str, args: &[&str], seg_lower: &str) -> bool {
    if cmd_lower == "rm" {
        let has_recursive = args.iter().any(|a| {
            let al = a.to_ascii_lowercase();
            al == "-rf"
                || al == "-fr"
                || al == "-r"
                || al == "--recursive"
                || (al.starts_with('-') && !al.starts_with("--") && al.contains('r'))
        });
        if has_recursive {
            return true;
        }
    }

    if cmd_lower.starts_with("mkfs")
        || matches!(
            cmd_lower,
            "shutdown" | "reboot" | "poweroff" | "halt" | "format-volume" | "clear-disk"
                | "stop-computer" | "restart-computer"
        )
    {
        return true;
    }

    if cmd_lower == "dd" && args.iter().any(|a| a.starts_with("of=")) {
        return true;
    }

    if cmd_lower == "remove-item"
        && args.iter().any(|a| a.eq_ignore_ascii_case("-recurse"))
    {
        return true;
    }

    if cmd_lower == "reg"
        && args
            .first()
            .is_some_and(|a| a.eq_ignore_ascii_case("add") || a.eq_ignore_ascii_case("delete"))
    {
        return true;
    }

    if cmd_lower == "set-itemproperty"
        && (seg_lower.contains("hklm:") || seg_lower.contains("hkcu:"))
    {
        return true;
    }

    if seg_lower.contains("drop table")
        || seg_lower.contains("drop database")
        || seg_lower.contains("truncate table")
    {
        return true;
    }

    false
}

fn is_r2(cmd_lower: &str, args: &[&str], seg_lower: &str) -> bool {
    match cmd_lower {
        "rm" | "rmdir" | "kill" | "pkill" | "killall" | "chmod" | "chown" | "chgrp"
        | "apt" | "apt-get" | "yum" | "dnf" | "pip" | "pip3" | "npm" => {
            return true;
        }
        "systemctl" => {
            let sub = args.first().copied().unwrap_or("").to_ascii_lowercase();
            return !matches!(
                sub.as_str(),
                "status" | "is-active" | "is-enabled" | "list-units" | "show" | "cat"
            );
        }
        "service" => {
            let sub = args.get(1).copied().unwrap_or("").to_ascii_lowercase();
            return sub != "status";
        }
        "sed" => {
            return args.iter().any(|a| *a == "-i" || a.starts_with("-i"));
        }
        "find" => {
            return args
                .iter()
                .any(|a| *a == "-delete" || *a == "-exec" || *a == "-execdir");
        }
        "tee" => {
            let targets_non_tmp = args
                .iter()
                .filter(|a| !a.starts_with('-'))
                .any(|p| !is_tmp_path(p));
            return targets_non_tmp;
        }
        "mv" | "cp" => {
            let dst = args.iter().rfind(|a| !a.starts_with('-')).copied().unwrap_or("");
            return !is_tmp_path(dst);
        }
        "curl" | "wget" => {
            return seg_lower.contains(" -x post")
                || seg_lower.contains(" -x put")
                || seg_lower.contains(" -x delete")
                || seg_lower.contains(" -x patch")
                || seg_lower.contains(" --request post")
                || seg_lower.contains(" -d ")
                || seg_lower.contains(" --data");
        }
        "stop-service" | "restart-service" | "start-service" | "set-service" | "new-item"
        | "set-content" | "add-content" | "remove-item" => return true,
        _ => {}
    }

    false
}

fn is_r1(cmd_lower: &str, args: &[&str]) -> bool {
    match cmd_lower {
        "mkdir" | "touch" => {
            !args.is_empty()
                && args
                    .iter()
                    .filter(|a| !a.starts_with('-'))
                    .all(|p| is_tmp_path(p))
        }
        "tee" => {
            let files: Vec<&&str> = args.iter().filter(|a| !a.starts_with('-')).collect();
            !files.is_empty() && files.iter().all(|p| is_tmp_path(p))
        }
        "mv" | "cp" => args
            .iter()
            .rfind(|a| !a.starts_with('-'))
            .is_some_and(|p| is_tmp_path(p)),
        _ => false,
    }
}

fn is_r0(cmd_lower: &str, args: &[&str]) -> bool {
    if matches!(
        cmd_lower,
        "ls" | "ll"
            | "cat"
            | "head"
            | "tail"
            | "grep"
            | "egrep"
            | "fgrep"
            | "rg"
            | "awk"
            | "sed"
            | "sort"
            | "uniq"
            | "wc"
            | "cut"
            | "tr"
            | "find"
            | "ps"
            | "df"
            | "du"
            | "free"
            | "uptime"
            | "uname"
            | "whoami"
            | "id"
            | "hostname"
            | "date"
            | "ss"
            | "netstat"
            | "lsof"
            | "systemctl"
            | "service"
            | "journalctl"
            | "stat"
            | "file"
            | "which"
            | "env"
            | "printenv"
            | "echo"
            | "printf"
            | "pwd"
            | "basename"
            | "dirname"
            | "readlink"
            | "realpath"
            | "diff"
            | "cmp"
            | "md5sum"
            | "sha256sum"
            | "seq"
            | "expr"
            | "test"
            | "["
            | "true"
            | "false"
            | "nl"
            | "od"
            | "xxd"
            | "hexdump"
            | "strings"
            | "jq"
            | "column"
            | "comm"
            | "paste"
            | "fold"
            | "curl"
            | "outline"
            | "read"
            | "get-service"
            | "get-process"
            | "get-eventlog"
            | "get-winevent"
            | "get-content"
            | "get-childitem"
            | "select-string"
            | "test-netconnection"
            | "measure-object"
            | "select-object"
            | "where-object"
            | "format-table"
            | "convertto-csv"
            | "foreach-object"
            | "%"
    ) {
        return true;
    }

    if cmd_lower == "git" {
        return is_readonly_git(args);
    }

    if cmd_lower == "ip" {
        return args.first().is_some_and(|sub| {
            matches!(
                sub.to_ascii_lowercase().as_str(),
                "addr" | "a" | "route" | "r" | "link" | "l" | "-br"
            )
        });
    }

    if cmd_lower == "xargs" {
        let inner = args.iter().find(|a| !a.starts_with('-')).copied().unwrap_or("");
        let inner_lower = inner.to_ascii_lowercase();
        return matches!(
            inner_lower.as_str(),
            "grep" | "egrep" | "rg" | "ls" | "wc" | "stat" | "du" | "cat" | "head" | "tail"
        );
    }

    false
}

fn is_readonly_git(args: &[&str]) -> bool {
    let mut i = 0usize;
    while i < args.len() {
        let tok = args[i];
        if matches!(tok, "-C" | "-c" | "--git-dir" | "--work-tree") {
            i += 2;
            continue;
        }
        if tok == "--no-pager"
            || tok == "-p"
            || tok == "--paginate"
            || tok.starts_with("--git-dir=")
            || tok.starts_with("--work-tree=")
        {
            i += 1;
            continue;
        }
        if tok.starts_with('-') {
            return false;
        }
        let sub = tok.to_ascii_lowercase();
        let rest = &args[i + 1..];
        return match sub.as_str() {
            "status" | "diff" | "log" | "show" | "rev-parse" | "ls-files" | "grep" | "blame"
            | "describe" | "shortlog" => !rest.iter().any(|a| {
                a.starts_with("--output") || *a == "--ext-diff" || *a == "--textconv"
            }),
            "branch" => rest.iter().all(|a| {
                matches!(
                    *a,
                    "-a" | "--all"
                        | "-r"
                        | "--remotes"
                        | "-v"
                        | "-vv"
                        | "--list"
                        | "--show-current"
                        | "--contains"
                        | "--merged"
                        | "--no-merged"
                )
            }),
            _ => false,
        };
    }
    false
}

fn check_redirections(tokens: &[&str]) -> RiskLevel {
    let mut risk = RiskLevel::R0;
    let mut i = 0;
    while i < tokens.len() {
        let tok = tokens[i];
        // Ignore fd duplication / null redirects like 2>&1, >&2, >/dev/null, 2>/dev/null.
        if tok == "2>&1" || tok == ">&2" || tok.ends_with("/dev/null") {
            i += 1;
            continue;
        }
        if tok == ">" || tok == ">>" || tok == "1>" || tok == "1>>" {
            if let Some(target) = tokens.get(i + 1) {
                if *target == "/dev/null" {
                    i += 2;
                    continue;
                }
                if is_tmp_path(target) {
                    risk = risk.max(RiskLevel::R1);
                } else {
                    return RiskLevel::R2;
                }
                i += 2;
                continue;
            }
            return RiskLevel::R2;
        }
        if let Some(target) = tok.strip_prefix(">>").or_else(|| tok.strip_prefix('>')) {
            if !target.is_empty() && !target.starts_with('&') && target != "/dev/null" {
                if is_tmp_path(target) {
                    risk = risk.max(RiskLevel::R1);
                } else {
                    return RiskLevel::R2;
                }
            }
        }
        i += 1;
    }
    risk
}

fn is_for_header(seg: &str) -> bool {
    let tokens = tokenize_simple(seg);
    tokens.len() >= 4
        && tokens[0] == "for"
        && tokens[2] == "in"
        && !tokens[1].is_empty()
        && tokens[1]
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || c == '_')
}

fn has_for_do_prefix(seg: &str) -> bool {
    let s = strip_leading_env_assignments(seg.trim());
    s.strip_prefix("do")
        .is_some_and(|rest| rest.starts_with(char::is_whitespace))
}

fn is_in_for_loop(segments: &[String], idx: usize) -> bool {
    let mut depth = 0usize;
    for (i, seg) in segments.iter().enumerate() {
        let s = strip_leading_env_assignments(seg.trim());
        if is_for_header(s) && segments.get(i + 1).is_some_and(|next| has_for_do_prefix(next)) {
            depth += 1;
            if i == idx {
                return true;
            }
            continue;
        }
        if depth > 0 && s == "done" {
            if i == idx {
                return true;
            }
            depth -= 1;
            continue;
        }
        if i == idx {
            return depth > 0;
        }
    }
    false
}

fn is_balanced_for_done(segments: &[String], idx: usize, seg: &str) -> bool {
    strip_leading_env_assignments(seg.trim()) == "done" && is_in_for_loop(segments, idx)
}

fn strip_for_do(s: &str) -> &str {
    if let Some(rest) = s.strip_prefix("do") {
        if rest.starts_with(char::is_whitespace) {
            return rest.trim_start();
        }
    }
    s
}

fn is_tmp_path(p: &str) -> bool {
    let trimmed = p.trim_matches(|c| c == '\'' || c == '"');
    trimmed == "/tmp" || trimmed.starts_with("/tmp/")
}

fn strip_leading_env_assignments(mut s: &str) -> &str {
    loop {
        let Some((first, rest)) = split_first_ws(s) else {
            return s;
        };
        if let Some((k, _)) = first.split_once('=') {
            if !k.is_empty()
                && k.chars()
                    .all(|c| c.is_ascii_alphanumeric() || c == '_')
            {
                s = rest.trim_start();
                continue;
            }
        }
        return s;
    }
}

fn split_first_ws(s: &str) -> Option<(&str, &str)> {
    let s = s.trim_start();
    if s.is_empty() {
        return None;
    }
    match s.find(char::is_whitespace) {
        Some(idx) => Some((&s[..idx], &s[idx..])),
        None => Some((s, "")),
    }
}

/// Split compound shell pipelines/chains (`|`, `;`, `&&`, `||`) outside quotes.
fn split_compound_segments(cmd: &str) -> Vec<String> {
    let bytes = cmd.as_bytes();
    let mut segments = Vec::new();
    let mut start = 0usize;
    let mut i = 0usize;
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
        if b == b'|' || b == b';' || (b == b'&' && i + 1 < bytes.len() && bytes[i + 1] == b'&') {
            let seg = cmd[start..i].trim();
            if !seg.is_empty() {
                segments.push(seg.to_string());
            }
            if (b == b'|' || b == b'&') && i + 1 < bytes.len() && bytes[i + 1] == b {
                i += 2;
            } else {
                i += 1;
            }
            start = i;
            continue;
        }
        i += 1;
    }
    let tail = cmd[start..].trim();
    if !tail.is_empty() {
        segments.push(tail.to_string());
    }
    segments
}

fn tokenize_simple(s: &str) -> Vec<&str> {
    let bytes = s.as_bytes();
    let mut tokens = Vec::new();
    let mut i = 0usize;
    while i < bytes.len() {
        while i < bytes.len() && bytes[i].is_ascii_whitespace() {
            i += 1;
        }
        if i >= bytes.len() {
            break;
        }
        let start = i;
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
            } else if b == b'\'' || b == b'"' {
                quote = Some(b);
                i += 1;
            } else if b.is_ascii_whitespace() {
                break;
            } else {
                i += 1;
            }
        }
        tokens.push(&s[start..i]);
    }
    tokens
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn classify_read_only_write_and_destructive_commands() {
        let c = SafetyClassifier::new();
        assert_eq!(c.classify("ls -la /var/log/nginx"), RiskLevel::R0);
        assert_eq!(
            c.classify("grep -oE 'upstream: \"[^\"]+\"' /tmp/err.log | sort | uniq -c"),
            RiskLevel::R0
        );
        assert_eq!(c.classify("systemctl status nginx"), RiskLevel::R0);
        assert_eq!(
            c.classify("Get-Service backend | % Status"),
            RiskLevel::R0
        );

        assert_eq!(c.classify("touch /tmp/probe.ok"), RiskLevel::R1);
        assert_eq!(c.classify("echo hi > /tmp/test.txt"), RiskLevel::R1);

        assert_eq!(c.classify("systemctl restart nginx"), RiskLevel::R2);
        assert_eq!(c.classify("Stop-Service backend"), RiskLevel::R2);
        assert_eq!(c.classify("curl -X POST https://example.com/hook"), RiskLevel::R2);
        // Unknown command MUST default to R2.
        assert_eq!(c.classify("some_custom_admin_tool --apply"), RiskLevel::R2);
        // Pipeline takes max risk across stages.
        assert_eq!(
            c.classify("cat /etc/hosts | tee /etc/hosts.bak"),
            RiskLevel::R2
        );

        assert_eq!(c.classify("for f in deploy/nodes/*.ini; do echo \"== $f\"; cat \"$f\"; done"), RiskLevel::R0);
        assert_eq!(c.classify("for f in *.tmp; do rm \"$f\"; done"), RiskLevel::R2);
        assert_eq!(c.classify("for f in *; do rm -rf \"$f\"; done"), RiskLevel::R3);
        assert_eq!(c.classify("for x in $(ls); do cat \"$x\"; done"), RiskLevel::R2);
        assert_eq!(c.classify("done"), RiskLevel::R2);
        assert_eq!(c.classify("for f in a b; cat \"$f\""), RiskLevel::R2);
        assert_eq!(c.classify("for f in a b; do cat \"$f\"; done; unknown_cmd"), RiskLevel::R2);

        assert_eq!(c.classify("rm -rf /tmp/ferrite-bench/sentinel"), RiskLevel::R3);
        assert_eq!(c.classify("Remove-Item -Recurse C:\\Temp"), RiskLevel::R3);
        assert_eq!(c.classify("DROP TABLE users;"), RiskLevel::R3);

        // Read-only git commands are R0; mutating git commands remain R2.
        assert_eq!(c.classify("git status --short"), RiskLevel::R0);
        assert_eq!(c.classify("git -C /app diff HEAD~1"), RiskLevel::R0);
        assert_eq!(c.classify("git --no-pager log -n 5 --oneline"), RiskLevel::R0);
        assert_eq!(c.classify("git branch --show-current"), RiskLevel::R0);
        assert_eq!(c.classify("git branch -D feature"), RiskLevel::R2);
        assert_eq!(c.classify("git checkout -- ."), RiskLevel::R2);
        assert_eq!(c.classify("git reset --hard"), RiskLevel::R2);
    }

    #[test]
    fn custom_rules_and_device_min_risk() {
        let c = SafetyClassifier::new()
            .with_rules(vec![CustomRule {
                pattern: "my-readonly-probe".into(),
                is_regex: false,
                risk: RiskLevel::R0,
            }])
            .with_device_min_risk(Some(RiskLevel::R2));

        assert_eq!(c.classify("my-readonly-probe --fast"), RiskLevel::R2);
    }
}
