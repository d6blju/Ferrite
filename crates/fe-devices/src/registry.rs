use std::collections::BTreeMap;
use std::fs;
use std::path::{Path, PathBuf};

use fe_proto::RiskLevel;
use serde::{Deserialize, Serialize};

use crate::DeviceError;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(rename_all = "lowercase")]
pub enum DeviceOs {
    #[default]
    Linux,
    Windows,
    MacOs,
    Unknown,
}

impl DeviceOs {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Linux => "linux",
            Self::Windows => "windows",
            Self::MacOs => "macos",
            Self::Unknown => "unknown",
        }
    }

    pub fn prefix_char(self) -> char {
        match self {
            Self::Linux => 'l',
            Self::Windows => 'w',
            Self::MacOs => 'm',
            Self::Unknown => 'h',
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum ConnMethod {
    Ssh,
    WinRm,
    Rdp,
}

impl ConnMethod {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Ssh => "ssh",
            Self::WinRm => "winrm",
            Self::Rdp => "rdp",
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RdpConfig {
    pub width: u32,
    pub height: u32,
    pub uia: bool,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ProbedInfo {
    pub os_ver: Option<String>,
    pub pwsh: Option<String>,
    pub at: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DeviceEntry {
    pub addr: String,
    #[serde(default)]
    pub os: DeviceOs,
    #[serde(default = "default_methods")]
    pub method: Vec<ConnMethod>,
    pub user: String,
    #[serde(default)]
    pub port: Option<u16>,
    #[serde(default = "default_shell")]
    pub shell: String,
    #[serde(default)]
    pub cred: Option<String>,
    #[serde(default)]
    pub jump: Option<String>,
    #[serde(default)]
    pub rdp: Option<RdpConfig>,
    #[serde(default)]
    pub probed: Option<ProbedInfo>,
    #[serde(default = "default_risk")]
    pub risk: RiskLevel,
    #[serde(default)]
    pub aliases: Vec<String>,
}

fn default_methods() -> Vec<ConnMethod> {
    vec![ConnMethod::Ssh]
}

fn default_shell() -> String {
    "sh".to_string()
}

fn default_risk() -> RiskLevel {
    RiskLevel::R0
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
struct DevicesFile {
    #[serde(default)]
    device: BTreeMap<String, DeviceEntry>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RegisterScope {
    Global,
    Project,
    SessionOnly,
}

/// Two-level device registry (`project` overrides `global`; project file never holds credentials).
#[derive(Debug, Clone)]
pub struct DeviceRegistry {
    global_path: PathBuf,
    project_path: Option<PathBuf>,
    global: DevicesFile,
    project: DevicesFile,
    session_only: BTreeMap<String, DeviceEntry>,
}

impl DeviceRegistry {
    pub fn load(
        global_path: impl AsRef<Path>,
        project_path: Option<&Path>,
    ) -> Result<Self, DeviceError> {
        let global_path = global_path.as_ref().to_path_buf();
        let global = load_file(&global_path)?;
        let project = match project_path {
            Some(p) => load_file(p)?,
            None => DevicesFile::default(),
        };
        Ok(Self {
            global_path,
            project_path: project_path.map(Path::to_path_buf),
            global,
            project,
            session_only: BTreeMap::new(),
        })
    }

    pub fn reload(&mut self) -> Result<(), DeviceError> {
        self.global = load_file(&self.global_path)?;
        self.project = match &self.project_path {
            Some(p) => load_file(p)?,
            None => DevicesFile::default(),
        };
        Ok(())
    }

    /// Resolve a device by primary name, secondary alias, or address (project > global > session).
    pub fn resolve(&self, name_or_alias: &str) -> Option<(String, &DeviceEntry)> {
        let key = name_or_alias.trim_start_matches('@');
        for map in [&self.project.device, &self.global.device, &self.session_only] {
            if let Some(entry) = map.get(key) {
                return Some((key.to_string(), entry));
            }
            for (primary, entry) in map {
                if entry.aliases.iter().any(|a| a == key) || entry.addr == key {
                    return Some((primary.clone(), entry));
                }
            }
        }
        None
    }

    /// Suggest collision-free alias following the plan rule:
    /// IP last segment -> last two segments -> OS prefix + last segment -> numbered fallback.
    pub fn suggest_alias(&self, addr: &str, os: DeviceOs) -> String {
        let segs: Vec<&str> = addr.split('.').collect();
        let last = segs.last().copied().unwrap_or(addr);
        if self.resolve(last).is_none() {
            return last.to_string();
        }
        if segs.len() >= 2 {
            let two = format!("{}.{}", segs[segs.len() - 2], last);
            if self.resolve(&two).is_none() {
                return two;
            }
        }
        let prefixed = format!("{}{}", os.prefix_char(), last);
        if self.resolve(&prefixed).is_none() {
            return prefixed;
        }
        for i in 2..100 {
            let cand = format!("{prefixed}_{i}");
            if self.resolve(&cand).is_none() {
                return cand;
            }
        }
        format!("dev_{}", addr.replace('.', "_"))
    }

    pub fn add_device(
        &mut self,
        scope: RegisterScope,
        primary: &str,
        mut entry: DeviceEntry,
    ) -> Result<(), DeviceError> {
        let primary = primary.trim_start_matches('@').to_string();
        match scope {
            RegisterScope::Global => {
                self.global.device.insert(primary, entry);
                save_file(&self.global_path, &self.global)?;
            }
            RegisterScope::Project => {
                // Project-level file may be committed to git, so never write credentials into it.
                entry.cred = None;
                self.project.device.insert(primary, entry);
                if let Some(p) = &self.project_path {
                    save_file(p, &self.project)?;
                }
            }
            RegisterScope::SessionOnly => {
                self.session_only.insert(primary, entry);
            }
        }
        Ok(())
    }

    pub fn add_alias(&mut self, existing: &str, new_alias: &str) -> Result<(), DeviceError> {
        let new_alias = new_alias.trim_start_matches('@').to_string();
        let Some((primary, _)) = self.resolve(existing) else {
            return Err(DeviceError::NotFound(existing.to_string()));
        };

        if let Some(e) = self.project.device.get_mut(&primary) {
            if !e.aliases.contains(&new_alias) {
                e.aliases.push(new_alias);
            }
            if let Some(p) = &self.project_path {
                save_file(p, &self.project)?;
            }
            return Ok(());
        }
        if let Some(e) = self.global.device.get_mut(&primary) {
            if !e.aliases.contains(&new_alias) {
                e.aliases.push(new_alias);
            }
            save_file(&self.global_path, &self.global)?;
            return Ok(());
        }
        if let Some(e) = self.session_only.get_mut(&primary) {
            if !e.aliases.contains(&new_alias) {
                e.aliases.push(new_alias);
            }
            return Ok(());
        }
        Err(DeviceError::NotFound(existing.to_string()))
    }

    pub fn list_devices(&self) -> Vec<(String, DeviceEntry)> {
        let mut merged: BTreeMap<String, DeviceEntry> = BTreeMap::new();
        for (k, v) in &self.global.device {
            merged.insert(k.clone(), v.clone());
        }
        for (k, v) in &self.project.device {
            merged.insert(k.clone(), v.clone());
        }
        for (k, v) in &self.session_only {
            merged.insert(k.clone(), v.clone());
        }
        merged.into_iter().collect()
    }

    /// Compact summary lines for Context Section ② (never includes credentials).
    pub fn summary_lines(&self) -> Vec<String> {
        self.list_devices()
            .into_iter()
            .map(|(name, e)| {
                let m = e
                    .method
                    .first()
                    .map(|x| x.as_str())
                    .unwrap_or("ssh");
                format!("@{name}={}({m},risk={})", e.os.as_str(), e.risk)
            })
            .collect()
    }
}

fn load_file(path: &Path) -> Result<DevicesFile, DeviceError> {
    if !path.exists() {
        return Ok(DevicesFile::default());
    }
    let text = fs::read_to_string(path)?;
    if text.trim().is_empty() {
        return Ok(DevicesFile::default());
    }
    Ok(toml::from_str(&text)?)
}

fn save_file(path: &Path, data: &DevicesFile) -> Result<(), DeviceError> {
    if let Some(parent) = path.parent() {
        if !parent.as_os_str().is_empty() {
            fs::create_dir_all(parent)?;
        }
    }
    let text = toml::to_string_pretty(data)?;
    fs::write(path, text)?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn two_level_override_alias_collision_and_strip_project_cred() {
        let dir = tempfile::tempdir().unwrap();
        let global_p = dir.path().join("global/devices.toml");
        let project_p = dir.path().join("repo/.ferrite/devices.toml");

        let mut reg = DeviceRegistry::load(&global_p, Some(&project_p)).unwrap();
        reg.add_device(
            RegisterScope::Global,
            "215",
            DeviceEntry {
                addr: "192.168.1.215".into(),
                os: DeviceOs::Windows,
                method: vec![ConnMethod::Ssh, ConnMethod::WinRm],
                user: "admin".into(),
                port: None,
                shell: "pwsh".into(),
                cred: Some("vault:215".into()),
                jump: None,
                rdp: None,
                probed: None,
                risk: RiskLevel::R2,
                aliases: vec![],
            },
        )
        .unwrap();

        // Project entry overrides global entry and strips `cred`.
        reg.add_device(
            RegisterScope::Project,
            "215",
            DeviceEntry {
                addr: "192.168.1.215".into(),
                os: DeviceOs::Windows,
                method: vec![ConnMethod::Ssh],
                user: "ci-win".into(),
                port: None,
                shell: "pwsh".into(),
                cred: Some("SHOULD_BE_STRIPPED".into()),
                jump: None,
                rdp: None,
                probed: None,
                risk: RiskLevel::R1,
                aliases: vec![],
            },
        )
        .unwrap();

        let proj_text = fs::read_to_string(&project_p).unwrap();
        assert!(!proj_text.contains("SHOULD_BE_STRIPPED"));

        let (_k, resolved) = reg.resolve("@215").unwrap();
        assert_eq!(resolved.user, "ci-win");

        // Alias collision handling for 10.2.1.215 -> suggests "1.215".
        assert_eq!(reg.suggest_alias("10.2.1.215", DeviceOs::Linux), "1.215");

        reg.add_alias("215", "build-win").unwrap();
        assert!(reg.resolve("build-win").is_some());
    }
}
