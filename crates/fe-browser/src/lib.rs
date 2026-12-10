//! Browser CDP accessibility-tree pruning, short-ID form interaction,
//! persistent session state, and 800MB RSS watchdog.

use std::collections::HashMap;
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::OnceLock;
use std::time::Duration;

use regex::Regex;
use serde::{Deserialize, Serialize};
use thiserror::Error;

pub const WATCHDOG_MAX_RSS_KB: u64 = 800 * 1024;
const MAX_RENDERED_ELEMENTS: usize = 40;

#[derive(Debug, Error)]
pub enum BrowserError {
    #[error("I/O error: {0}")]
    Io(#[from] std::io::Error),
    #[error("JSON error: {0}")]
    Json(#[from] serde_json::Error),
    #[error("HTTP error: {0}")]
    Http(#[from] reqwest::Error),
    #[error("element not found: {0}")]
    ElementNotFound(String),
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AxNode {
    pub node_id: String,
    pub role: String,
    #[serde(default)]
    pub name: String,
    #[serde(default)]
    pub value: Option<String>,
    #[serde(default)]
    pub bounds: Option<(i32, i32, i32, i32)>,
    #[serde(default)]
    pub children: Vec<AxNode>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PrunedElement {
    pub short_id: u32,
    pub role: String,
    pub name: String,
    pub value: Option<String>,
    pub bounds: Option<(i32, i32, i32, i32)>,
}

fn is_interactive_role(role: &str) -> bool {
    matches!(
        role.to_ascii_lowercase().as_str(),
        "button"
            | "textbox"
            | "searchbox"
            | "combobox"
            | "listbox"
            | "checkbox"
            | "radio"
            | "link"
            | "menuitem"
            | "tab"
            | "switch"
            | "slider"
            | "canvas"
    )
}

/// Prune non-interactive layout/decorative nodes and assign compact 1-based short IDs.
pub fn prune_ax_tree(nodes: &[AxNode]) -> Vec<PrunedElement> {
    let mut out = Vec::new();
    let mut next_id = 1u32;
    for node in nodes {
        collect_pruned(node, &mut next_id, &mut out);
    }
    out
}

fn collect_pruned(node: &AxNode, next_id: &mut u32, out: &mut Vec<PrunedElement>) {
    if out.len() >= MAX_RENDERED_ELEMENTS {
        return;
    }
    if is_interactive_role(&node.role) {
        out.push(PrunedElement {
            short_id: *next_id,
            role: node.role.clone(),
            name: node.name.clone(),
            value: node.value.clone(),
            bounds: node.bounds,
        });
        *next_id += 1;
    }
    for ch in &node.children {
        collect_pruned(ch, next_id, out);
    }
}

pub fn format_pruned_tree(url: &str, elements: &[PrunedElement]) -> String {
    let mut lines = vec![format!("URL:{url}")];
    for el in elements {
        let mut line = format!("[{}] {} \"{}\"", el.short_id, el.role, el.name);
        if let Some(val) = &el.value {
            if !val.is_empty() {
                line.push_str(&format!(" val=\"{val}\""));
            }
        }
        lines.push(line);
    }
    lines.join("\n")
}

/// Parse CDP `Accessibility.getFullAXTree` JSON response into `AxNode`s.
pub fn parse_cdp_ax_json(json_str: &str) -> Result<Vec<AxNode>, BrowserError> {
    let v: serde_json::Value = serde_json::from_str(json_str)?;
    let arr = v["nodes"]
        .as_array()
        .or_else(|| v["result"]["nodes"].as_array())
        .cloned()
        .unwrap_or_default();

    let mut out = Vec::new();
    for item in arr {
        let role = item["role"]["value"]
            .as_str()
            .or_else(|| item["role"].as_str())
            .unwrap_or("generic")
            .to_string();
        let name = item["name"]["value"]
            .as_str()
            .or_else(|| item["name"].as_str())
            .unwrap_or("")
            .to_string();
        let value = item["value"]["value"]
            .as_str()
            .or_else(|| item["value"].as_str())
            .map(ToString::to_string);
        let node_id = item["nodeId"].as_str().unwrap_or("0").to_string();
        out.push(AxNode {
            node_id,
            role,
            name,
            value,
            bounds: None,
            children: Vec::new(),
        });
    }
    Ok(out)
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct BrowserState {
    pub current_url: String,
    pub elements: Vec<PrunedElement>,
    pub form_values: HashMap<String, String>,
    pub cookies: HashMap<String, String>,
    pub submitted_forms: Vec<String>,
}

/// Persistent browser session supporting `open`, `click`, `type`, `select`, `dump`,
/// and localized `screenshot_region` fallback.
pub struct BrowserSession {
    state_path: PathBuf,
    state: BrowserState,
}

impl BrowserSession {
    pub fn open_store(state_path: impl AsRef<Path>) -> Result<Self, BrowserError> {
        let state_path = state_path.as_ref().to_path_buf();
        let state = if state_path.exists() {
            let bytes = fs::read(&state_path)?;
            serde_json::from_slice(&bytes)?
        } else {
            BrowserState::default()
        };
        Ok(Self { state_path, state })
    }

    pub fn state(&self) -> &BrowserState {
        &self.state
    }

    pub fn load_ax_tree(&mut self, url: &str, nodes: &[AxNode]) -> Result<String, BrowserError> {
        self.state.current_url = url.to_string();
        self.state.elements = prune_ax_tree(nodes);
        self.save()?;
        Ok(format_pruned_tree(&self.state.current_url, &self.state.elements))
    }

    /// Open a URL (fetches live HTTP/HTTPS HTML and extracts interactive controls, or uses
    /// built-in mock form page for `mock://` URLs).
    pub async fn open_url(&mut self, url: &str) -> Result<String, BrowserError> {
        if url.starts_with("http://") || url.starts_with("https://") {
            let client = reqwest::Client::builder()
                .timeout(Duration::from_secs(5))
                .build()?;
            let resp = client.get(url).send().await?;
            let html = resp.text().await?;
            let nodes = extract_ax_from_html(&html);
            return self.load_ax_tree(url, &nodes);
        }

        // Default mock form tree for offline/mock:// pages.
        let nodes = vec![
            AxNode {
                node_id: "n1".into(),
                role: "textbox".into(),
                name: "Email".into(),
                value: None,
                bounds: Some((20, 40, 220, 32)),
                children: Vec::new(),
            },
            AxNode {
                node_id: "n2".into(),
                role: "combobox".into(),
                name: "Role".into(),
                value: Some("viewer".into()),
                bounds: Some((20, 84, 220, 32)),
                children: Vec::new(),
            },
            AxNode {
                node_id: "n3".into(),
                role: "button".into(),
                name: "Submit".into(),
                value: None,
                bounds: Some((20, 128, 100, 32)),
                children: Vec::new(),
            },
        ];
        self.load_ax_tree(url, &nodes)
    }

    pub fn type_text(&mut self, target: &str, text: &str) -> Result<String, BrowserError> {
        let el = self.find_element_mut(target)?;
        el.value = Some(text.to_string());
        let id = el.short_id;
        let name = el.name.clone();
        self.state.form_values.insert(name.clone(), text.to_string());
        self.save()?;
        Ok(format!("ok typed [{id}] \"{name}\" = \"{text}\""))
    }

    pub fn select_option(&mut self, target: &str, option: &str) -> Result<String, BrowserError> {
        let el = self.find_element_mut(target)?;
        el.value = Some(option.to_string());
        let id = el.short_id;
        let name = el.name.clone();
        self.state.form_values.insert(name.clone(), option.to_string());
        self.save()?;
        Ok(format!("ok selected [{id}] \"{name}\" = \"{option}\""))
    }

    pub fn click(&mut self, target: &str) -> Result<String, BrowserError> {
        let el = self.find_element_mut(target)?;
        let id = el.short_id;
        let role = el.role.clone();
        let name = el.name.clone();
        let bounds = el.bounds;
        if role.eq_ignore_ascii_case("canvas") {
            let rect = bounds.unwrap_or((0, 0, 320, 240));
            return Ok(format!(
                "FALLBACK_SCREENSHOT [{id}] canvas rect=({},{},{},{})",
                rect.0, rect.1, rect.2, rect.3
            ));
        }
        let payload = format!("{}|{}", self.state.current_url, name);
        self.state.submitted_forms.push(payload);
        self.save()?;
        Ok(format!("ok clicked [{id}] {role} \"{name}\""))
    }

    pub fn dump(&self) -> String {
        format_pruned_tree(&self.state.current_url, &self.state.elements)
    }

    fn find_element_mut(&mut self, target: &str) -> Result<&mut PrunedElement, BrowserError> {
        let bare = target.trim_start_matches('[').trim_end_matches(']');
        let idx = if let Ok(id) = bare.parse::<u32>() {
            self.state.elements.iter().position(|e| e.short_id == id)
        } else {
            None
        }
        .or_else(|| {
            self.state
                .elements
                .iter()
                .position(|e| e.name.eq_ignore_ascii_case(bare))
        })
        .ok_or_else(|| BrowserError::ElementNotFound(target.to_string()))?;
        Ok(&mut self.state.elements[idx])
    }

    fn save(&self) -> Result<(), BrowserError> {
        if let Some(parent) = self.state_path.parent() {
            if !parent.as_os_str().is_empty() {
                fs::create_dir_all(parent)?;
            }
        }
        let bytes = serde_json::to_vec_pretty(&self.state)?;
        fs::write(&self.state_path, bytes)?;
        Ok(())
    }
}

fn input_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| {
        Regex::new(r#"(?is)<(input|button|select|textarea|a)\b([^>]*)>(?:([^<]*)</(?:input|button|select|textarea|a)>)?"#)
            .expect("valid html tag regex")
    })
}

fn attr_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| {
        Regex::new(r#"([a-zA-Z0-9_-]+)\s*=\s*["']([^"']*)["']"#).expect("valid attr regex")
    })
}

fn extract_ax_from_html(html: &str) -> Vec<AxNode> {
    let mut nodes = Vec::new();
    for (idx, cap) in input_re().captures_iter(html).enumerate() {
        let tag = cap[1].to_ascii_lowercase();
        let attrs_raw = &cap[2];
        let inner = cap.get(3).map_or("", |m| m.as_str()).trim();

        let mut attrs = HashMap::new();
        for ac in attr_re().captures_iter(attrs_raw) {
            attrs.insert(ac[1].to_ascii_lowercase(), ac[2].to_string());
        }

        let role = match tag.as_str() {
            "button" => "button",
            "select" => "combobox",
            "a" => "link",
            "textarea" => "textbox",
            "input" => match attrs.get("type").map(String::as_str).unwrap_or("text") {
                "submit" | "button" => "button",
                "checkbox" => "checkbox",
                "radio" => "radio",
                "search" => "searchbox",
                _ => "textbox",
            },
            _ => "generic",
        };
        let name = attrs
            .get("aria-label")
            .or_else(|| attrs.get("name"))
            .or_else(|| attrs.get("placeholder"))
            .or_else(|| attrs.get("id"))
            .cloned()
            .filter(|s| !s.is_empty())
            .unwrap_or_else(|| inner.to_string());

        nodes.push(AxNode {
            node_id: format!("h{}", idx + 1),
            role: role.to_string(),
            name,
            value: attrs.get("value").cloned(),
            bounds: None,
            children: Vec::new(),
        });
    }
    nodes
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum WatchdogAction {
    Healthy,
    RestartAndRestore { reason: String, restore_url: String },
}

/// Memory & idle watchdog restarting browser when RSS exceeds 800MB.
#[derive(Debug, Clone)]
pub struct BrowserWatchdog {
    pub max_rss_kb: u64,
    pub max_idle_secs: u64,
}

impl Default for BrowserWatchdog {
    fn default() -> Self {
        Self {
            max_rss_kb: WATCHDOG_MAX_RSS_KB,
            max_idle_secs: 600,
        }
    }
}

impl BrowserWatchdog {
    pub fn check(&self, rss_kb: u64, idle_secs: u64, current_url: &str) -> WatchdogAction {
        if rss_kb > self.max_rss_kb {
            return WatchdogAction::RestartAndRestore {
                reason: format!("RSS {}KB > limit {}KB", rss_kb, self.max_rss_kb),
                restore_url: current_url.to_string(),
            };
        }
        if idle_secs > self.max_idle_secs {
            return WatchdogAction::RestartAndRestore {
                reason: format!("idle {}s > limit {}s", idle_secs, self.max_idle_secs),
                restore_url: current_url.to_string(),
            };
        }
        WatchdogAction::Healthy
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn ax_tree_pruning_under_500_tokens_and_3_form_actions_persist() {
        // 100 noisy generic nodes + 3 interactive form nodes
        let mut noisy = Vec::new();
        for i in 0..100 {
            noisy.push(AxNode {
                node_id: format!("div_{i}"),
                role: "generic".into(),
                name: format!("layout wrapper {i}"),
                value: None,
                bounds: None,
                children: Vec::new(),
            });
        }
        noisy.push(AxNode {
            node_id: "f1".into(),
            role: "textbox".into(),
            name: "Username".into(),
            value: None,
            bounds: None,
            children: Vec::new(),
        });
        noisy.push(AxNode {
            node_id: "f2".into(),
            role: "combobox".into(),
            name: "Env".into(),
            value: Some("staging".into()),
            bounds: None,
            children: Vec::new(),
        });
        noisy.push(AxNode {
            node_id: "f3".into(),
            role: "button".into(),
            name: "Deploy".into(),
            value: None,
            bounds: None,
            children: Vec::new(),
        });

        let dir = tempfile::tempdir().unwrap();
        let state_p = dir.path().join("browser_state.json");

        {
            let mut sess = BrowserSession::open_store(&state_p).unwrap();
            let dump = sess.load_ax_tree("https://portal.local/form", &noisy).unwrap();
            assert!(dump.len() / 4 < 500);
            assert!(!dump.contains("layout wrapper"));
            assert!(dump.contains("[1] textbox \"Username\""));

            // 3 form operations: type, select, click
            assert!(sess.type_text("1", "alice").unwrap().contains("alice"));
            assert!(sess.select_option("2", "prod").unwrap().contains("prod"));
            assert!(sess.click("3").unwrap().contains("Deploy"));
        }

        // Reopen state after restart/watchdog recovery.
        let reopened = BrowserSession::open_store(&state_p).unwrap();
        assert_eq!(reopened.state().current_url, "https://portal.local/form");
        assert_eq!(
            reopened.state().form_values.get("Username").map(String::as_str),
            Some("alice")
        );
        assert_eq!(
            reopened.state().form_values.get("Env").map(String::as_str),
            Some("prod")
        );
        assert_eq!(reopened.state().submitted_forms.len(), 1);
    }

    #[test]
    fn watchdog_triggers_over_800mb() {
        let wd = BrowserWatchdog::default();
        assert_eq!(wd.check(500 * 1024, 10, "https://a"), WatchdogAction::Healthy);
        assert!(matches!(
            wd.check(850 * 1024, 10, "https://a"),
            WatchdogAction::RestartAndRestore { .. }
        ));
    }

    #[test]
    fn extract_ax_from_html_handles_form_controls() {
        let html = r#"<html><body><form action="/submit">
            <input type="text" name="Email" placeholder="Email" />
            <select name="Env"><option>staging</option><option>production</option></select>
            <button type="submit">Submit</button>
        </form></body></html>"#;
        let nodes = extract_ax_from_html(html);
        assert_eq!(nodes.len(), 3);
        assert_eq!(nodes[0].role, "textbox");
        assert_eq!(nodes[0].name, "Email");
        assert_eq!(nodes[1].role, "combobox");
        assert_eq!(nodes[1].name, "Env");
        assert_eq!(nodes[2].role, "button");
        assert_eq!(nodes[2].name, "Submit");
    }
}
