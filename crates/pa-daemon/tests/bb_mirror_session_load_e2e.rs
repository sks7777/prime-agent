//! The bb mirror thread binds to the child's own session, not a second one.
//!
//! `spawn_bb_mirror_thread` runs in two phases: a pending thread whose
//! only turn is the marker line, then a registry entry, a keyed attach
//! record, and the dispatch of the pending row. A fake `bb` CLI records
//! every call and whether the attach record existed at that moment, so the
//! test proves the record is in place before the dispatch and that the
//! marker prompt carries no task. Red-first: the pre-fix flow (one
//! `bb thread spawn` carrying the whole task) produces no attach record
//! and dispatches the task in the first turn.

use std::path::{Path, PathBuf};

use serde_json::Value;

const NONCE: &str = "0123456789abcdef0123456789abcdef";

fn chmod_executable(path: &Path) {
    use std::os::unix::fs::PermissionsExt;
    let mut perms = std::fs::metadata(path).unwrap().permissions();
    perms.set_mode(0o755);
    std::fs::set_permissions(path, perms).unwrap();
}

/// The fake `bb` CLI: a Python script with a shebang. It logs each
/// subcommand together with the attach record's presence at that moment,
/// answers the spawn with a pending thread, the queue list with one
/// scheduled row, and the queue send with a delivered receipt.
fn write_fake_bb(dir: &Path) -> PathBuf {
    let script = r#"#!/usr/bin/env python3
import json, os, sys
# Paths come from a sidecar env file next to this script: the crate forbids
# `unsafe`, so the test cannot set environment variables in process.
ENV_PATH = os.path.join(os.path.dirname(os.path.abspath(__file__)), "fake-bb.env")
ENV = dict(line.rstrip("\n").split("=", 1) for line in open(ENV_PATH) if "=" in line)
LOG = ENV["FAKE_BB_LOG"]
RECORD = ENV["FAKE_BB_RECORD"]
argv = sys.argv[1:]
def log(entry):
    with open(LOG, "a") as fh:
        fh.write(json.dumps(entry) + "\n")
def emit(value):
    print(json.dumps(value))
if argv[:2] == ["thread", "spawn"]:
    prompt = sys.stdin.read()
    log({"step": "spawn", "prompt": prompt, "record_present": os.path.exists(RECORD)})
    emit({"id": "thr_fake1", "status": "pending"})
elif argv[:3] == ["thread", "queue", "list"]:
    log({"step": "queue_list", "record_present": os.path.exists(RECORD)})
    emit([{"id": "qmsg_fake1", "state": "scheduled"}])
elif argv[:3] == ["thread", "queue", "send"]:
    log({"step": "queue_send", "thread": argv[-2], "msg": argv[-1],
         "record_present": os.path.exists(RECORD)})
    emit({"ok": True, "delivery": "sent"})
else:
    sys.exit(2)
"#;
    let path = dir.join("fake-bb");
    std::fs::write(&path, script).unwrap();
    chmod_executable(&path);
    path
}

fn read_log(path: &Path) -> Vec<Value> {
    std::fs::read_to_string(path)
        .unwrap_or_default()
        .lines()
        .map(|line| serde_json::from_str(line).unwrap())
        .collect()
}

fn read_json_file(path: &Path) -> Value {
    serde_json::from_str(&std::fs::read_to_string(path).unwrap()).unwrap()
}

#[tokio::test]
async fn mirror_thread_dispatches_after_the_attach_record_exists() {
    let tmp = tempfile::tempdir().unwrap();
    let dir = tmp.path().to_path_buf();
    let fake_bb = write_fake_bb(&dir);
    let log_path = dir.join("fake-bb.log");
    let bb_data_dir = dir.join("bb-data");
    let sessions_dir = dir.join("sessions");
    std::fs::create_dir_all(&sessions_dir).unwrap();
    // The fake CLI reads the log and record paths from a sidecar file.
    let record_path = bb_data_dir.join("plugins/prime-agent-acp/bridge-data/pending-attach.json");
    std::fs::write(
        dir.join("fake-bb.env"),
        format!(
            "FAKE_BB_LOG={}
FAKE_BB_RECORD={}
",
            log_path.display(),
            record_path.display()
        ),
    )
    .unwrap();

    let outcome = pa_daemon::rlm_bb_mirror::spawn_bb_mirror_thread(
        pa_daemon::rlm_bb_mirror::BbMirrorSpawnOptions {
            project_id: "proj_x".into(),
            environment_id: None,
            title: "worker".into(),
            nonce: NONCE.to_string(),
            sessions_dir: sessions_dir.clone(),
            runtime_session_id: "01a2child".into(),
            session_file: None,
            cwd: dir.to_string_lossy().to_string(),
            bb_data_dir: Some(bb_data_dir.to_string_lossy().to_string()),
            bb_command: Some(fake_bb.to_string_lossy().to_string()),
            timeout_ms: Some(10_000),
            model: None,
            reasoning_level: None,
        },
    )
    .await
    .unwrap();
    assert_eq!(outcome.thread_id.as_deref(), Some("thr_fake1"));

    let log = read_log(&log_path);
    // 1. The marker prompt carried no task.
    assert_eq!(log[0]["step"], "spawn");
    assert_eq!(log[0]["prompt"], format!("[rlm-mirror:{NONCE}]"));
    // 2. The attach record existed before the dispatch, not before the
    //    spawn (the thread id is assigned by the spawn).
    assert_eq!(step_names(&log), vec!["spawn", "queue_list", "queue_send"]);
    assert_eq!(log[0]["record_present"], false);
    assert_eq!(log[1]["record_present"], true);
    assert_eq!(log[2]["record_present"], true);
    // 3. The record binds the thread to a fresh ACP id that resolves to the
    //    child's runtime session id in the registry.
    let record = read_json_file(&record_path);
    assert_eq!(record["threadId"], "thr_fake1");
    let acp_session_id = record["acpSessionId"].as_str().unwrap();
    let registry = read_json_file(&sessions_dir.join("acp-session-registry.json"));
    assert_eq!(registry[acp_session_id]["runtimeSessionId"], "01a2child");
}

fn step_names(log: &[Value]) -> Vec<String> {
    log.iter()
        .map(|entry| entry["step"].as_str().unwrap_or_default().to_string())
        .collect()
}
