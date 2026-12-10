use serde::{Deserialize, Serialize};

const MAX_UIA_ELEMENTS: usize = 40;

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct UiaNode {
    pub control_type: String,
    #[serde(default)]
    pub name: String,
    #[serde(default)]
    pub value: Option<String>,
    #[serde(default)]
    pub rect: Option<(i32, i32, i32, i32)>,
    #[serde(default)]
    pub children: Vec<UiaNode>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PrunedUiaElement {
    pub short_id: u32,
    pub control_type: String,
    pub name: String,
    pub value: Option<String>,
    pub rect: Option<(i32, i32, i32, i32)>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct FallbackRect {
    pub control_type: String,
    pub x: i32,
    pub y: i32,
    pub w: i32,
    pub h: i32,
}

fn is_interactive_uia(control_type: &str) -> bool {
    matches!(
        control_type.to_ascii_lowercase().as_str(),
        "button"
            | "edit"
            | "combobox"
            | "checkbox"
            | "radiobutton"
            | "menuitem"
            | "tabitem"
            | "listitem"
            | "hyperlink"
            | "slider"
    )
}

fn is_self_drawn(control_type: &str) -> bool {
    matches!(
        control_type.to_ascii_lowercase().as_str(),
        "canvas" | "custom" | "pane"
    )
}

/// Prune UIA tree into short-ID interactive controls (`[7] Button "确定"`)
/// plus bounding boxes for self-drawn Canvas/Custom controls needing local screenshot fallback.
pub fn prune_uia_tree(root: &UiaNode) -> (Vec<PrunedUiaElement>, Vec<FallbackRect>) {
    let mut elements = Vec::new();
    let mut fallbacks = Vec::new();
    let mut next_id = 1u32;
    walk_uia(root, &mut next_id, &mut elements, &mut fallbacks);
    (elements, fallbacks)
}

fn walk_uia(
    node: &UiaNode,
    next_id: &mut u32,
    elements: &mut Vec<PrunedUiaElement>,
    fallbacks: &mut Vec<FallbackRect>,
) {
    if elements.len() >= MAX_UIA_ELEMENTS {
        return;
    }
    if is_interactive_uia(&node.control_type) {
        elements.push(PrunedUiaElement {
            short_id: *next_id,
            control_type: node.control_type.clone(),
            name: node.name.clone(),
            value: node.value.clone(),
            rect: node.rect,
        });
        *next_id += 1;
    } else if is_self_drawn(&node.control_type) && node.children.is_empty() {
        if let Some((x, y, w, h)) = node.rect {
            if w > 0 && h > 0 {
                fallbacks.push(FallbackRect {
                    control_type: node.control_type.clone(),
                    x,
                    y,
                    w,
                    h,
                });
            }
        }
    }
    for ch in &node.children {
        walk_uia(ch, next_id, elements, fallbacks);
    }
}

pub fn format_uia_tree(elements: &[PrunedUiaElement], fallbacks: &[FallbackRect]) -> String {
    let mut lines = Vec::new();
    for el in elements {
        let mut line = format!("[{}] {} \"{}\"", el.short_id, el.control_type, el.name);
        if let Some(val) = &el.value {
            if !val.is_empty() {
                line.push_str(&format!(" val=\"{val}\""));
            }
        }
        lines.push(line);
    }
    for fb in fallbacks {
        lines.push(format!(
            "FALLBACK_ROI {} rect=({},{},{},{})",
            fb.control_type, fb.x, fb.y, fb.w, fb.h
        ));
    }
    if lines.is_empty() {
        "empty UIA tree".to_string()
    } else {
        lines.join("\n")
    }
}

pub fn default_windows_dialog_tree() -> UiaNode {
    UiaNode {
        control_type: "Window".into(),
        name: "Server Manager Login".into(),
        value: None,
        rect: Some((0, 0, 1280, 800)),
        children: vec![
            UiaNode {
                control_type: "Text".into(),
                name: "decorative label".into(),
                value: None,
                rect: None,
                children: Vec::new(),
            },
            UiaNode {
                control_type: "Edit".into(),
                name: "用户名".into(),
                value: Some(String::new()),
                rect: Some((120, 140, 240, 28)),
                children: Vec::new(),
            },
            UiaNode {
                control_type: "Button".into(),
                name: "确定".into(),
                value: None,
                rect: Some((260, 200, 90, 32)),
                children: Vec::new(),
            },
        ],
    }
}

/// Interactive UIA session state used by `fe-uia` and `ferrited` `gui` primitive.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct UiaSession {
    pub elements: Vec<PrunedUiaElement>,
    pub fallbacks: Vec<FallbackRect>,
}

impl UiaSession {
    pub fn from_tree(root: &UiaNode) -> Self {
        let (elements, fallbacks) = prune_uia_tree(root);
        Self {
            elements,
            fallbacks,
        }
    }

    pub fn dump(&self) -> String {
        format_uia_tree(&self.elements, &self.fallbacks)
    }

    pub fn type_text(&mut self, target: &str, text: &str) -> Result<String, String> {
        let bare = target.trim_start_matches('[').trim_end_matches(']');
        let el = if let Ok(id) = bare.parse::<u32>() {
            self.elements.iter_mut().find(|e| e.short_id == id)
        } else {
            self.elements
                .iter_mut()
                .find(|e| e.name.eq_ignore_ascii_case(bare))
        }
        .ok_or_else(|| format!("E:UIA_NOT_FOUND {target}"))?;

        el.value = Some(text.to_string());
        Ok(format!(
            "ok typed [{}] {} \"{}\" = \"{}\"",
            el.short_id, el.control_type, el.name, text
        ))
    }

    pub fn click(&mut self, target: &str) -> Result<String, String> {
        let bare = target.trim_start_matches('[').trim_end_matches(']');
        let el = if let Ok(id) = bare.parse::<u32>() {
            self.elements.iter().find(|e| e.short_id == id)
        } else {
            self.elements
                .iter()
                .find(|e| e.name.eq_ignore_ascii_case(bare))
        }
        .ok_or_else(|| format!("E:UIA_NOT_FOUND {target}"))?;

        Ok(format!(
            "ok clicked [{}] {} \"{}\"",
            el.short_id, el.control_type, el.name
        ))
    }
}

/// Build FreeRDP non-interactive desktop session command.
pub fn build_rdp_session_cmd(addr: &str, user: &str, width: u32, height: u32) -> String {
    format!(
        "xfreerdp /v:{addr} /u:{user} /size:{width}x{height} /cert:ignore +clipboard /gfx:AVC444"
    )
}

/// Commands to stage `fe-uia.exe` in `%TEMP%`, run it, and remove it afterwards.
pub fn uia_deploy_and_cleanup_cmds(local_bin: &str) -> (String, String) {
    let upload = format!(
        "scp -o BatchMode=yes {local_bin} %TARGET%:%TEMP%\\fe-uia.exe"
    );
    let cleanup = "Remove-Item -Force \"$env:TEMP\\fe-uia.exe\" -ErrorAction SilentlyContinue".to_string();
    (upload, cleanup)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn uia_pruning_under_500_tokens_canvas_fallback_and_two_gui_actions() {
        let mut root = default_windows_dialog_tree();
        // Add 60 decorative labels + 1 self-drawn Canvas control.
        for i in 0..60 {
            root.children.push(UiaNode {
                control_type: "Text".into(),
                name: format!("noisy label {i}"),
                value: None,
                rect: None,
                children: Vec::new(),
            });
        }
        root.children.push(UiaNode {
            control_type: "Canvas".into(),
            name: "CustomChart".into(),
            value: None,
            rect: Some((400, 120, 300, 180)),
            children: Vec::new(),
        });

        let mut sess = UiaSession::from_tree(&root);
        let dump = sess.dump();
        assert!(dump.len() / 4 < 500);
        assert!(!dump.contains("noisy label"));
        assert!(dump.contains("[1] Edit \"用户名\""));
        assert!(dump.contains("[2] Button \"确定\""));
        assert!(dump.contains("FALLBACK_ROI Canvas rect=(400,120,300,180)"));

        // 2 GUI actions
        assert!(sess.type_text("1", "Administrator").unwrap().contains("Administrator"));
        assert!(sess.click("2").unwrap().contains("确定"));
    }
}
