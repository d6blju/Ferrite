use std::sync::OnceLock;

use regex::Regex;

/// Wrap a PowerShell snippet for non-interactive UTF-8 execution without profile/progress noise.
pub fn wrap_pwsh_command(cmd: &str) -> String {
    let inner = format!(
        "$ProgressPreference='SilentlyContinue'; [Console]::OutputEncoding=[System.Text.Encoding]::UTF8; {cmd}"
    );
    let escaped = inner.replace('"', "\\\"");
    format!("pwsh -NoProfile -NonInteractive -Command \"{escaped}\"")
}

fn table_rule_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| Regex::new(r"^[-\s]{3,}$").expect("valid pwsh rule regex"))
}

fn multi_space_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| Regex::new(r"\s{2,}").expect("valid multi-space regex"))
}

/// Strip PowerShell progress/table-divider noise and collapse wide padded columns
/// into compact single-space lines.
pub fn sanitize_pwsh_output(raw: &str) -> String {
    let mut out = Vec::new();
    for line in raw.replace("\r\n", "\n").lines() {
        let trimmed = line.trim();
        if trimmed.is_empty() || table_rule_re().is_match(trimmed) {
            continue;
        }
        let compact = multi_space_re().replace_all(trimmed, " | ").into_owned();
        out.push(compact);
    }
    out.join("\n")
}

/// Wrap a long-running Windows command via `Start-Process` with `%TEMP%\fe\<id>.log` and `.rc`.
pub fn wrap_detached_windows(id: &str, cmd: &str) -> String {
    let escaped = cmd.replace('\'', "''");
    let script = format!(
        "New-Item -ItemType Directory -Force \"$env:TEMP\\fe\" | Out-Null; \
         $p = Start-Process -FilePath pwsh -ArgumentList '-NoProfile','-NonInteractive','-Command','{escaped} > \"$env:TEMP\\fe\\{id}.log\" 2>&1; $LASTEXITCODE | Out-File -Encoding ascii \"$env:TEMP\\fe\\{id}.rc\"' -PassThru -WindowStyle Hidden; \
         \"DETACHED:fe-{id}:$($p.Id)\""
    );
    wrap_pwsh_command(&script)
}

pub fn poll_detached_windows_cmd(id: &str) -> String {
    let script = format!(
        "$rcf=\"$env:TEMP\\fe\\{id}.rc\"; $logf=\"$env:TEMP\\fe\\{id}.log\"; \
         if (Test-Path $rcf) {{ \"RC=$(Get-Content $rcf -Raw)\"; if (Test-Path $logf) {{ Get-Content $logf -Raw }} }} \
         else {{ \"RUNNING\"; if (Test-Path $logf) {{ Get-Content $logf -Tail 20 }} }}"
    );
    wrap_pwsh_command(&script)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn pwsh_wrapping_and_table_sanitization() {
        let wrapped = wrap_pwsh_command("Get-Service backend | % Status");
        assert!(wrapped.contains("pwsh -NoProfile -NonInteractive"));
        assert!(wrapped.contains("ProgressPreference='SilentlyContinue'"));

        let table = "\r\nStatus   Name               DisplayName\r\n------   ----               -----------\r\nStopped  backend            Backend API Service\r\nRunning  w3svc              IIS\r\n\r\n";
        let cleaned = sanitize_pwsh_output(table);
        assert_eq!(
            cleaned,
            "Status | Name | DisplayName\nStopped | backend | Backend API Service\nRunning | w3svc | IIS"
        );
    }

    #[test]
    fn detached_windows_wrappers_use_temp_fe() {
        let w = wrap_detached_windows("win1", "Get-Process");
        assert!(w.contains("Start-Process"));
        assert!(w.contains("win1.rc"));
        let p = poll_detached_windows_cmd("win1");
        assert!(p.contains("Test-Path"));
    }
}
