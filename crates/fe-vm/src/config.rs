use std::path::PathBuf;

use serde::{Deserialize, Serialize};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum VmBackend {
    Wsl2,
    HyperV,
    MacVz,
    LinuxLocal,
}

impl VmBackend {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Wsl2 => "wsl2",
            Self::HyperV => "hyperv",
            Self::MacVz => "macvz",
            Self::LinuxLocal => "linux",
        }
    }

    pub fn parse_str(s: &str) -> Option<Self> {
        match s.trim().to_ascii_lowercase().as_str() {
            "wsl2" | "wsl" => Some(Self::Wsl2),
            "hyperv" | "hyper-v" => Some(Self::HyperV),
            "macvz" | "vz" | "mac" => Some(Self::MacVz),
            "linux" | "local" => Some(Self::LinuxLocal),
            _ => None,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct VmSpec {
    pub name: String,
    pub backend: VmBackend,
    pub memory_mb: u32,
    pub data_disk_gb: u32,
    pub data_disk_path: PathBuf,
    pub rootfs_path: PathBuf,
    pub auto_reclaim: bool,
}

impl Default for VmSpec {
    fn default() -> Self {
        Self {
            name: "ferrite-vm".to_string(),
            backend: VmBackend::Wsl2,
            memory_mb: 1024,
            data_disk_gb: 20,
            data_disk_path: PathBuf::from("ferrite-data.img"),
            rootfs_path: PathBuf::from("ferrite-rootfs.squashfs"),
            auto_reclaim: true,
        }
    }
}

/// Generate a Windows `.wslconfig` snippet enforcing hard memory cap, page-cache reclaim,
/// and sparse virtual disk shrink support.
pub fn render_wslconfig(spec: &VmSpec) -> String {
    let reclaim_mode = if spec.auto_reclaim {
        "dropcache"
    } else {
        "disabled"
    };
    format!(
        "[wsl2]\n\
         memory={}MB\n\
         swap=0\n\
         pageReporting=true\n\
         [experimental]\n\
         autoMemoryReclaim={reclaim_mode}\n\
         sparseVhd=true\n",
        spec.memory_mb
    )
}

pub fn build_up_commands(spec: &VmSpec) -> Vec<String> {
    let data = spec.data_disk_path.display();
    let rootfs = spec.rootfs_path.display();
    match spec.backend {
        VmBackend::Wsl2 => vec![
            format!("wsl --manage {} --set-sparse true", spec.name),
            format!("wsl -d {} -- /sbin/ferrite-init --ferrited /usr/local/bin/ferrited -- --data-dir /data --socket /data/ferrite.sock", spec.name),
        ],
        VmBackend::HyperV => vec![
            format!("Set-VMMemory -VMName {} -DynamicMemoryEnabled $true -MaximumBytes {}MB", spec.name, spec.memory_mb),
            format!("Start-VM -Name {}", spec.name),
        ],
        VmBackend::MacVz => vec![
            format!("ferrite-vz --name {} --memory-mb {} --rootfs {} --data-disk {} --balloon", spec.name, spec.memory_mb, rootfs, data),
        ],
        VmBackend::LinuxLocal => vec![
            format!("ferrite-init --ferrited ferrited -- --data-dir {} --socket /tmp/ferrite.sock", data),
        ],
    }
}

pub fn build_down_commands(spec: &VmSpec) -> Vec<String> {
    match spec.backend {
        VmBackend::Wsl2 => vec![format!("wsl --terminate {}", spec.name)],
        VmBackend::HyperV => vec![format!("Stop-VM -Name {} -Force:$false", spec.name)],
        VmBackend::MacVz => vec![format!("pkill -TERM -f 'ferrite-vz --name {}'", spec.name)],
        VmBackend::LinuxLocal => vec!["pkill -TERM ferrited".to_string()],
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn wslconfig_contains_reclaim_and_sparse_vhd() {
        let spec = VmSpec {
            memory_mb: 768,
            auto_reclaim: true,
            ..VmSpec::default()
        };
        let cfg = render_wslconfig(&spec);
        assert!(cfg.contains("memory=768MB"));
        assert!(cfg.contains("autoMemoryReclaim=dropcache"));
        assert!(cfg.contains("sparseVhd=true"));
    }
}
