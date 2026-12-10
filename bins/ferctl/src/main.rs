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
    Timeline { task_id: String },
    /// Manage registered remote devices and encrypted credentials
    Dev {
        #[command(subcommand)]
        sub: DevCmd,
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
        Command::Timeline { task_id } => {
            match send_request(&cli.socket, DaemonRequest::GetTimeline { task_id }).await? {
                DaemonResponse::Timeline { task_id, events } => {
                    println!("timeline for {task_id} ({} events):", events.len());
                    for ev in events {
                        println!("[{}] {} {}", ev.seq, ev.kind, ev.detail);
                    }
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
    }

    Ok(())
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
