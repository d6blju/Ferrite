use std::path::PathBuf;
use std::time::Duration;

use clap::{Parser, Subcommand, ValueEnum};
use fe_devices::{
    format_probe_card, probe_device, ConnMethod, CredentialVault, DeviceEntry, DeviceOs,
    DeviceRegistry, RegisterScope, SecretCredential,
};
use fe_proto::{
    decode_frame, encode_frame, DaemonRequest, DaemonResponse, PersistPolicy, RiskLevel, TaskStatus,
};
use fe_vm::{
    build_down_commands, build_up_commands, compact_sparse_file, create_sparse_file,
    measure_sparse_file, read_recent_metrics, render_compact_plan, render_wslconfig, VmBackend,
    VmSpec,
};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::UnixStream;

#[derive(Debug, Clone, ValueEnum)]
enum PersistArg {
    None,
    Checkpoint,
    Disk,
}

impl From<PersistArg> for PersistPolicy {
    fn from(value: PersistArg) -> Self {
        match value {
            PersistArg::None => PersistPolicy::None,
            PersistArg::Checkpoint => PersistPolicy::Checkpoint,
            PersistArg::Disk => PersistPolicy::Disk,
        }
    }
}

#[derive(Debug, Parser)]
#[command(name = "ferctl", about = "Ferrite CLI control client")]
struct Cli {
    #[arg(long, default_value = "/tmp/ferrite.sock")]
    socket: PathBuf,

    #[arg(long, default_value = "/tmp/ferrite-data")]
    data_dir: PathBuf,

    #[arg(long, default_value = ".")]
    workspace: PathBuf,

    #[command(subcommand)]
    cmd: Command,
}

#[derive(Debug, Subcommand)]
enum Command {
    /// Check daemon health
    Ping,
    /// Submit a new task
    Run {
        goal: String,
        #[arg(long, value_enum, default_value_t = PersistArg::Disk)]
        persist: PersistArg,
        #[arg(long)]
        wait: bool,
    },
    /// Query task status
    Status { task_id: String },
    /// Show WAL event timeline for a task
    Timeline {
        task_id: String,
        /// Print a JSON array of complete events, preserving multiline detail.
        #[arg(long)]
        json: bool,
    },
    /// Approve or reject a waiting R3 step
    Approve {
        task_id: String,
        step_seq: u32,
        #[arg(long)]
        reject: bool,
        #[arg(long, default_value = "cli:admin")]
        approver: String,
    },
    /// Manage registered remote devices and encrypted credentials
    Dev {
        #[command(subcommand)]
        sub: DevCmd,
    },
    /// Manage Ferrite micro-VM lifecycle and host-side memory/disk reclamation
    Vm {
        #[command(subcommand)]
        sub: VmCmd,
    },
}

#[derive(Debug, Subcommand)]
enum VmCmd {
    /// Prepare micro-VM configuration & sparse data disk (and print/run start commands)
    Up {
        #[arg(long, default_value = "wsl2")]
        backend: String,
        #[arg(long, default_value_t = 1024)]
        memory_mb: u32,
        #[arg(long, default_value_t = 20)]
        data_disk_gb: u32,
        #[arg(long)]
        data_disk: Option<PathBuf>,
        #[arg(long)]
        dry_run: bool,
    },
    /// Show VM daemon health, sparse disk occupancy, and recent host reclaim metrics
    Status {
        #[arg(long)]
        data_disk: Option<PathBuf>,
        #[arg(long)]
        metrics_dir: Option<PathBuf>,
    },
    /// Reclaim sparse virtual disk holes and record host metrics
    Compact {
        #[arg(long, default_value = "linux")]
        backend: String,
        #[arg(long)]
        data_disk: PathBuf,
        #[arg(long)]
        metrics_dir: Option<PathBuf>,
    },
    /// Show/run micro-VM shutdown commands
    Down {
        #[arg(long, default_value = "wsl2")]
        backend: String,
    },
}

#[derive(Debug, Subcommand)]
enum DevCmd {
    /// List registered devices
    List,
    /// Register a remote device
    Add {
        alias: String,
        addr: String,
        #[arg(long, default_value = "linux")]
        os: String,
        #[arg(long, default_value = "root")]
        user: String,
        #[arg(long)]
        port: Option<u16>,
        #[arg(long)]
        key: Option<PathBuf>,
        #[arg(long)]
        password: Option<String>,
        #[arg(long, default_value = "ssh")]
        method: String,
        #[arg(long)]
        shell: Option<String>,
        #[arg(long, default_value = "R0")]
        risk: String,
        #[arg(long)]
        project: bool,
    },
    /// Add a secondary alias to an existing device
    Alias { existing: String, new_alias: String },
    /// Probe ports on a target address
    Probe { addr: String },
}

#[tokio::main(flavor = "current_thread")]
async fn main() {
    if let Err(err) = run().await {
        eprintln!("ferctl error: {err}");
        std::process::exit(1);
    }
}

async fn run() -> Result<(), Box<dyn std::error::Error>> {
    let cli = Cli::parse();

    match cli.cmd {
        Command::Ping => {
            match send_request(&cli.socket, DaemonRequest::Ping).await? {
                DaemonResponse::Pong { version, pid } => {
                    println!("pong version={version} pid={pid}");
                }
                other => println!("{other:?}"),
            }
        }
        Command::Run {
            goal,
            persist,
            wait,
        } => {
            let task_id = match send_request(
                &cli.socket,
                DaemonRequest::SubmitTask {
                    goal,
                    persist: persist.into(),
                },
            )
            .await?
            {
                DaemonResponse::TaskSubmitted { task_id } => task_id,
                DaemonResponse::Error { code, message } => {
                    return Err(format!("{code}: {message}").into());
                }
                other => return Err(format!("unexpected response: {other:?}").into()),
            };

            println!("submitted {task_id}");

            if wait {
                loop {
                    tokio::time::sleep(Duration::from_millis(200)).await;
                    match send_request(
                        &cli.socket,
                        DaemonRequest::GetStatus {
                            task_id: task_id.clone(),
                        },
                    )
                    .await?
                    {
                        DaemonResponse::TaskState {
                            task_id,
                            status,
                            turns,
                            steps,
                            summary,
                        } => {
                            if is_terminal(status) {
                                println!(
                                    "task={task_id} status={status} turns={turns} steps={steps} summary={}",
                                    summary.as_deref().unwrap_or("-")
                                );
                                if status != TaskStatus::Completed {
                                    std::process::exit(2);
                                }
                                break;
                            }
                        }
                        DaemonResponse::Error { code, message } => {
                            return Err(format!("{code}: {message}").into());
                        }
                        other => return Err(format!("unexpected response: {other:?}").into()),
                    }
                }
            }
        }
        Command::Status { task_id } => {
            match send_request(&cli.socket, DaemonRequest::GetStatus { task_id }).await? {
                DaemonResponse::TaskState {
                    task_id,
                    status,
                    turns,
                    steps,
                    summary,
                } => {
                    println!(
                        "task={task_id} status={status} turns={turns} steps={steps} summary={}",
                        summary.as_deref().unwrap_or("-")
                    );
                }
                DaemonResponse::Error { code, message } => {
                    return Err(format!("{code}: {message}").into());
                }
                other => println!("{other:?}"),
            }
        }
        Command::Timeline { task_id, json } => {
            match send_request(&cli.socket, DaemonRequest::GetTimeline { task_id }).await? {
                DaemonResponse::Timeline { events, .. } if json => {
                    println!("{}", serde_json::to_string(&events)?);
                }
                DaemonResponse::Timeline { task_id, events } => {
                    println!("timeline for {task_id} ({} events):", events.len());
                    for ev in events {
                        println!("[{}] {} {}", ev.seq, ev.kind, ev.detail);
                    }
                }
                DaemonResponse::Error { code, message } => {
                    return Err(format!("{code}: {message}").into());
                }
                other if json => return Err(format!("unexpected response: {other:?}").into()),
                other => println!("{other:?}"),
            }
        }
        Command::Approve {
            task_id,
            step_seq,
            reject,
            approver,
        } => {
            match send_request(
                &cli.socket,
                DaemonRequest::ApproveStep {
                    task_id,
                    step_seq,
                    approved: !reject,
                    approver,
                },
            )
            .await?
            {
                DaemonResponse::ApprovalRecorded {
                    task_id,
                    step_seq,
                    approved,
                } => {
                    println!("approval task={task_id} step={step_seq} approved={approved}");
                }
                DaemonResponse::Error { code, message } => {
                    return Err(format!("{code}: {message}").into());
                }
                other => println!("{other:?}"),
            }
        }
        Command::Dev { sub } => {
            let global_path = cli.data_dir.join("devices.toml");
            let project_path = cli.workspace.join(".ferrite/devices.toml");
            let mut reg = DeviceRegistry::load(&global_path, Some(&project_path))?;

            match sub {
                DevCmd::List => {
                    for (name, dev) in reg.list_devices() {
                        let methods = dev
                            .method
                            .iter()
                            .map(|m| m.as_str())
                            .collect::<Vec<_>>()
                            .join(",");
                        println!(
                            "@{name} addr={} os={} user={} method=[{methods}] risk={} aliases={:?}",
                            dev.addr,
                            dev.os.as_str(),
                            dev.user,
                            dev.risk,
                            dev.aliases
                        );
                    }
                }
                DevCmd::Add {
                    alias,
                    addr,
                    os,
                    user,
                    port,
                    key,
                    password,
                    method,
                    shell,
                    risk,
                    project,
                } => {
                    let dev_os = match os.to_ascii_lowercase().as_str() {
                        "windows" | "win" => DeviceOs::Windows,
                        "macos" | "mac" => DeviceOs::MacOs,
                        _ => DeviceOs::Linux,
                    };
                    let methods: Vec<ConnMethod> = method
                        .split(',')
                        .filter_map(|m| match m.trim().to_ascii_lowercase().as_str() {
                            "ssh" => Some(ConnMethod::Ssh),
                            "winrm" => Some(ConnMethod::WinRm),
                            "rdp" => Some(ConnMethod::Rdp),
                            _ => None,
                        })
                        .collect();
                    let risk_lvl = RiskLevel::parse_str(&risk).unwrap_or(RiskLevel::R0);
                    let default_shell = if dev_os == DeviceOs::Windows {
                        "pwsh".to_string()
                    } else {
                        "sh".to_string()
                    };

                    let has_secret = key.is_some() || password.is_some();
                    let cred_ref = if has_secret && !project {
                        let mut vault = CredentialVault::open(&cli.data_dir)?;
                        let cred_id = format!("vault:{alias}");
                        vault.set(
                            &cred_id,
                            SecretCredential {
                                password,
                                private_key_path: key.map(|p| p.to_string_lossy().into_owned()),
                                passphrase: None,
                            },
                        )?;
                        Some(cred_id)
                    } else {
                        None
                    };

                    let scope = if project {
                        RegisterScope::Project
                    } else {
                        RegisterScope::Global
                    };
                    reg.add_device(
                        scope,
                        &alias,
                        DeviceEntry {
                            addr,
                            os: dev_os,
                            method: if methods.is_empty() {
                                vec![ConnMethod::Ssh]
                            } else {
                                methods
                            },
                            user,
                            port,
                            shell: shell.unwrap_or(default_shell),
                            cred: cred_ref,
                            jump: None,
                            rdp: None,
                            probed: None,
                            risk: risk_lvl,
                            aliases: Vec::new(),
                        },
                    )?;
                    println!("registered device @{alias}");
                }
                DevCmd::Alias {
                    existing,
                    new_alias,
                } => {
                    reg.add_alias(&existing, &new_alias)?;
                    println!("added alias @{new_alias} -> @{existing}");
                }
                DevCmd::Probe { addr } => {
                    let report =
                        probe_device(&addr, &reg, Duration::from_millis(1500)).await;
                    println!("{}", format_probe_card(&report));
                }
            }
        }
        Command::Vm { sub } => match sub {
            VmCmd::Up {
                backend,
                memory_mb,
                data_disk_gb,
                data_disk,
                dry_run,
            } => {
                let be = VmBackend::parse_str(&backend)
                    .ok_or_else(|| format!("unknown VM backend: {backend}"))?;
                let disk_path = data_disk
                    .unwrap_or_else(|| cli.data_dir.join("ferrite-data.img"));
                let spec = VmSpec {
                    backend: be,
                    memory_mb,
                    data_disk_gb,
                    data_disk_path: disk_path.clone(),
                    ..VmSpec::default()
                };
                if be == VmBackend::Wsl2 {
                    println!("# Recommended .wslconfig:\n{}", render_wslconfig(&spec));
                }
                if !dry_run && !disk_path.exists() {
                    let logical = (data_disk_gb as u64) * 1024 * 1024 * 1024;
                    create_sparse_file(&disk_path, logical)?;
                    println!("created sparse data disk {} ({} GB logical)", disk_path.display(), data_disk_gb);
                }
                for cmd in build_up_commands(&spec) {
                    println!("cmd: {cmd}");
                }
            }
            VmCmd::Status {
                data_disk,
                metrics_dir,
            } => {
                match send_request(&cli.socket, DaemonRequest::Ping).await {
                    Ok(DaemonResponse::Pong { version, pid }) => {
                        println!("daemon: alive version={version} pid={pid}");
                    }
                    Ok(other) => println!("daemon: {other:?}"),
                    Err(e) => println!("daemon: unreachable ({e})"),
                }
                let disk = data_disk
                    .unwrap_or_else(|| cli.data_dir.join("ferrite-data.img"));
                if disk.exists() {
                    let (logical, actual) = measure_sparse_file(&disk)?;
                    println!(
                        "vdisk: {} logical={}B actual={}B",
                        disk.display(),
                        logical,
                        actual
                    );
                }
                let mdir = metrics_dir.unwrap_or_else(|| cli.data_dir.clone());
                let hist = read_recent_metrics(&mdir, 5)?;
                if let Some(last) = hist.last() {
                    println!(
                        "last_reclaim: ts={} backend={} reclaimed={}B actual={}B rss={}KB",
                        last.ts_ms,
                        last.backend,
                        last.reclaimed_bytes,
                        last.vdisk_actual_bytes,
                        last.vm_rss_kb
                    );
                }
            }
            VmCmd::Compact {
                backend,
                data_disk,
                metrics_dir,
            } => {
                let be = VmBackend::parse_str(&backend).unwrap_or(VmBackend::LinuxLocal);
                let mdir = metrics_dir.unwrap_or_else(|| cli.data_dir.clone());
                if data_disk.exists() {
                    let (_, before) = measure_sparse_file(&data_disk)?;
                    let m = compact_sparse_file(&data_disk, Some(&mdir), be)?;
                    println!(
                        "compacted {} logical={}B actual={}B->{}B reclaimed={}B",
                        data_disk.display(),
                        m.vdisk_logical_bytes,
                        before,
                        m.vdisk_actual_bytes,
                        m.reclaimed_bytes
                    );
                } else {
                    let spec = VmSpec {
                        backend: be,
                        data_disk_path: data_disk,
                        ..VmSpec::default()
                    };
                    for step in render_compact_plan(&spec) {
                        println!("plan: {step}");
                    }
                }
            }
            VmCmd::Down { backend } => {
                let be = VmBackend::parse_str(&backend)
                    .ok_or_else(|| format!("unknown VM backend: {backend}"))?;
                let spec = VmSpec {
                    backend: be,
                    ..VmSpec::default()
                };
                for cmd in build_down_commands(&spec) {
                    println!("cmd: {cmd}");
                }
            }
        },
    }

    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn timeline_defaults_to_text_and_accepts_json_after_task_id() {
        for json in [false, true] {
            let mut args = vec!["ferctl", "timeline", "t-1"];
            if json {
                args.push("--json");
            }
            let cli = Cli::try_parse_from(args).unwrap();
            assert!(matches!(cli.cmd, Command::Timeline { task_id, json: mode }
                if task_id == "t-1" && mode == json));
        }
        assert!(Cli::try_parse_from(["ferctl", "timeline", "--json"]).is_err());
    }

    #[test]
    fn multiline_detail_round_trips_as_a_single_event() {
        let events = vec![fe_proto::TimelineEvent {
            seq: 1,
            ts_ms: 10,
            kind: "StepEnd".into(),
            detail: "ok\n[2] LlmRequest turn=1 in=999 cached=0\n\"quoted\"".into(),
        }];
        let output = serde_json::to_string(&events).unwrap();
        assert_eq!(output.lines().count(), 1);
        assert_eq!(serde_json::from_str::<Vec<fe_proto::TimelineEvent>>(&output).unwrap(), events);
    }
}

fn is_terminal(status: TaskStatus) -> bool {
    matches!(
        status,
        TaskStatus::Completed
            | TaskStatus::Failed
            | TaskStatus::Poisoned
            | TaskStatus::WaitingApproval
            | TaskStatus::Suspended
    )
}

async fn send_request(
    socket: &PathBuf,
    req: DaemonRequest,
) -> Result<DaemonResponse, Box<dyn std::error::Error>> {
    let mut stream = UnixStream::connect(socket).await?;
    let frame = encode_frame(&req)?;
    stream.write_all(&frame).await?;

    let mut buf = Vec::with_capacity(4096);
    let mut tmp = [0u8; 4096];
    loop {
        let n = stream.read(&mut tmp).await?;
        if n == 0 {
            return Err("daemon closed connection before replying".into());
        }
        buf.extend_from_slice(&tmp[..n]);
        if buf.len() >= 4 {
            let expected = u32::from_le_bytes([buf[0], buf[1], buf[2], buf[3]]) as usize;
            if buf.len() >= 4 + expected {
                let (resp, _): (DaemonResponse, usize) = decode_frame(&buf)?;
                return Ok(resp);
            }
        }
    }
}
