use std::sync::OnceLock;

use regex::Regex;

#[derive(Debug, Clone)]
pub struct SanitizeConfig {
    pub strip_timestamps: bool,
    pub collapse_threshold: usize,
}

impl Default for SanitizeConfig {
    fn default() -> Self {
        Self {
            strip_timestamps: false,
            collapse_threshold: 3,
        }
    }
}

fn ansi_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| {
        // Matches CSI sequences (\x1b[...cmd), OSC sequences (\x1b]...BEL/ST), and 2-byte ESC codes.
        Regex::new(r"\x1b\[[0-9;?]*[ -/]*[@-~]|\x1b\][^\x07\x1b]*(?:\x07|\x1b\\)|\x1b[@-Z\\-_]")
            .expect("valid ansi regex")
    })
}

fn timestamp_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| {
        Regex::new(r"^\d{4}-\d{2}-\d{2}[T ]\d{2}:\d{2}:\d{2}(?:\.\d+)?(?:Z|[+-]\d{2}:?\d{2})?\s+")
            .expect("valid timestamp regex")
    })
}

/// Strip ANSI escapes, resolve `\r` progress overwrites, optionally strip leading ISO timestamps,
/// and collapse runs of identical consecutive lines.
pub fn sanitize_output(raw: &str, cfg: &SanitizeConfig) -> String {
    let no_ansi = ansi_re().replace_all(raw, "");
    let normalized = no_ansi.replace("\r\n", "\n");

    let mut cleaned_lines: Vec<String> = Vec::new();
    for raw_line in normalized.split('\n') {
        let resolved = if raw_line.contains('\r') {
            raw_line
                .split('\r')
                .rev()
                .find(|seg| !seg.is_empty())
                .unwrap_or("")
        } else {
            raw_line
        };

        let line = if cfg.strip_timestamps {
            timestamp_re().replace(resolved, "").into_owned()
        } else {
            resolved.to_string()
        };
        cleaned_lines.push(line);
    }

    // Trim single trailing empty element produced by final '\n' while preserving explicit empty output.
    if cleaned_lines.len() > 1 && cleaned_lines.last().is_some_and(|l| l.is_empty()) {
        cleaned_lines.pop();
    }

    if cfg.collapse_threshold <= 1 {
        return cleaned_lines.join("\n");
    }

    let mut out: Vec<String> = Vec::with_capacity(cleaned_lines.len());
    let mut i = 0;
    while i < cleaned_lines.len() {
        let cur = &cleaned_lines[i];
        let mut run = 1;
        while i + run < cleaned_lines.len() && cleaned_lines[i + run] == *cur {
            run += 1;
        }
        if run >= cfg.collapse_threshold {
            out.push(cur.clone());
            out.push(format!("... (repeated {} times)", run - 1));
        } else {
            for k in 0..run {
                out.push(cleaned_lines[i + k].clone());
            }
        }
        i += run;
    }

    out.join("\n")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn strip_ansi_cr_and_collapse_repeats() {
        let raw = "\x1b[32mStarting...\x1b[0m\n10%\r50%\r100% done\nwarn: retrying\nwarn: retrying\nwarn: retrying\nwarn: retrying\nok\n";
        let out = sanitize_output(raw, &SanitizeConfig::default());
        assert_eq!(
            out,
            "Starting...\n100% done\nwarn: retrying\n... (repeated 3 times)\nok"
        );
    }

    #[test]
    fn strip_iso_timestamps_when_enabled() {
        let raw = "2026-12-10T11:02:01.123Z ERROR failed to bind\n";
        let cfg = SanitizeConfig {
            strip_timestamps: true,
            collapse_threshold: 3,
        };
        assert_eq!(sanitize_output(raw, &cfg), "ERROR failed to bind");
    }
}
