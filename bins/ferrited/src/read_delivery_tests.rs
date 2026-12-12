//! Replay through the same submit, drive and timeline handlers as ferctl. No
//! external provider, remote device, VM or listener is required.
use super::*;
use fe_proto::PersistPolicy;

async fn replay(files: &[(&str, &str)], actions: &[&str]) -> Vec<String> {
    let tmp = tempfile::tempdir().unwrap();
    let ws = tmp.path().join("ws");
    let data = tmp.path().join("data");
    std::fs::create_dir_all(&ws).unwrap();
    std::fs::create_dir_all(&data).unwrap();
    for (path, text) in files {
        std::fs::write(ws.join(path), text).unwrap();
    }
    let replies = actions.iter().copied().chain(["done checked fixture"])
        .map(str::to_owned).collect();
    let app = AppContext {
        state: Arc::new(Mutex::new(RuntimeState {
            wal: WalLog::open(&data.join("ferrite.wal")).unwrap(),
            pool: HandlePool::open(data.join("handles")).unwrap(),
            playbooks: PlaybookStore::open(data.join("playbooks.json")).unwrap(),
            devices: DeviceRegistry::load(data.join("devices.toml"), None).unwrap(),
            ssh_pool: SshPool::new(data.join("ssh_mux")).unwrap(),
            data_dir: data, workspace: ws, classifier: SafetyClassifier::new(),
            tasks: HashMap::new(), contexts: HashMap::new(), winrm: WinRmClient::default(),
            file_versions: HashMap::new(), work_layers: HashMap::new(),
            uia_sessions: HashMap::new(), next_task_num: 1, max_event_tokens: 6000,
            cmd_timeout_secs: 5,
        })),
        llm: Arc::new(MockClient::from_replies(replies)), repeat_limit: None, allow_dsml: false,
    };
    let DaemonResponse::TaskSubmitted { task_id } = process_request(&app, DaemonRequest::SubmitTask {
        goal: "Verify read delivery".into(), persist: PersistPolicy::None,
    }).await else { panic!("task was not submitted") };
    tokio::time::timeout(Duration::from_secs(8), async {
        loop {
            let state = app.state.lock().await.tasks[&task_id].status.clone();
            if state != TaskStatus::Running {
                assert_eq!(state, TaskStatus::Completed);
                break;
            }
            tokio::task::yield_now().await;
        }
    }).await.expect("script timed out");
    let DaemonResponse::Timeline { events, .. } =
        process_request(&app, DaemonRequest::GetTimeline { task_id }).await
    else { panic!("timeline not returned") };
    events.into_iter().filter(|e| e.kind == "StepEnd").map(|e| e.detail).collect()
}

#[tokio::test]
async fn unkept_batch_source_is_not_seen_but_retained_inline_is() {
    let steps = replay(&[("one.py", "a = 1\n"), ("two.py", "b = 2\n")], &[
        "B:max=2,t=5s\n1 read one.py\n2 read two.py @keep\nR",
        "read one.py", "read two.py", "read one.py",
    ]).await;
    assert!(steps[0].contains("F:two.py#v1") && !steps[0].contains("F:one.py"));
    assert!(steps[1].contains("1:a = 1"), "unkept source suppressed: {}", steps[1]);
    assert!(steps[2].contains("=same F:two.py#v1"));
    assert!(steps[3].contains("=same F:one.py#v1"));
}

#[tokio::test]
async fn paged_batch_keeps_prior_inline_range_without_claiming_rest() {
    let body: String = (0..120).map(|i| format!("# line {i}: {}\n", "x".repeat(80))).collect();
    let steps = replay(&[("big.py", &body)], &[
        "read big.py range=1-1", "B:max=1,t=5s\n1 read big.py @keep\nR",
        "read big.py range=1-1", "read big.py range=2-2",
    ]).await;
    assert!(steps[1].contains("1=H:m"));
    assert!(steps[2].contains("=same F:big.py#v1 L1-1"), "previously delivered range forgotten: {}", steps[2]);
    assert!(steps[3].contains("2:# line 1:"));
}

#[tokio::test]
async fn paged_change_never_restores_old_version_coverage() {
    let next = format!("v = 2\n{}", (0..120).map(|i| format!("# changed {i}: {}\n", "x".repeat(90))).collect::<String>());
    let steps = replay(&[("mod.py", "v = 1\n"), ("future.py", &next)], &[
        "read mod.py range=1-1", "check test cmd=cp future.py mod.py",
        "read mod.py", "read mod.py range=1-1", "read mod.py range=1-1",
    ]).await;
    assert!(steps[2].contains("H:m"));
    assert!(steps[3].contains("F:mod.py#v2 L1-1\n1:v = 2"), "new version suppressed: {}", steps[3]);
    assert!(steps[4].contains("=same F:mod.py#v2 L1-1"));
}
