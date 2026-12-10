use std::path::PathBuf;
use std::time::Duration;

use clap::{Parser, Subcommand, ValueEnum};
use fe_proto::{
    decode_frame, encode_frame, DaemonRequest, DaemonResponse, PersistPolicy, TaskStatus,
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
