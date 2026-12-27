//! bb mirror threads for RLM subagents (PRIME-11/PRIME-24).
//!
//! A depth-0 session inside bb (`BB_THREAD_ID`/`BB_PROJECT_ID` set) mirrors
//! every plain `rlm.spawn` by default: this module spawns a mirror bb thread
//! that loads the child's own session through a keyed attach record, so the
//! thread shows the child's live session instead of running the task a
//! second time. The thread's only first turn is a marker line the daemon
//! ACP handler consumes without a model turn.
//! Explicit `bb_mirror=True` keeps the PRIME-11 semantics (the caller
//! brings its own thread); `bb_mirror=False` forces a plain, invisible
//! child. Everything degrades locally: when the bb CLI is missing or the
//! thread spawn fails, the child falls back to a plain headless admission
//! turn.

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use anyhow::{anyhow, Context, Result};
use serde::Serialize;
use serde_json::Value;

#[cfg(test)]
use serde_json::json;
use tokio::process::Command;

/// How long the parent waits for the roster to expose the child's daemon
/// session before spawning the mirror thread.
pub const RLM_MIRROR_ROSTER_TIMEOUT_MS: u64 = 20_000;
const RLM_MIRROR_ROSTER_POLL_MS: u64 = 300;

/// How long `bb thread spawn` may take before it times out.
const RLM_MIRROR_SPAWN_TIMEOUT_MS: u64 = 30_000;

/// A keyed attach record must outlive the pending thread's safety-net
/// dispatch (`MIRROR_PENDING_SEND_AT`), or the fallback dispatch reads an
/// expired record and the thread silently binds a fresh empty session.
pub const MIRROR_ATTACH_RECORD_TTL_MS: u64 = 30 * 60_000;

/// How long a deferred-admission mirror child waits for its mirror
/// thread's first prompt before settling as failed (PRIME-11).
pub const BB_MIRROR_WAIT_TIMEOUT_MS: u64 = 10 * 60_000;

/// The bb mirror environment extracted from process env vars.
#[derive(Debug, Clone)]
pub struct BbMirrorEnv {
    pub thread_id: String,
    pub project_id: String,
    pub environment_id: Option<String>,
    /// bb binary override; falls back to "bb" on PATH.
    pub bb_cli: Option<String>,
}

/// The kind of bb spawn failure.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum BbSpawnFailureKind {
    /// `bb` could not be spawned (proven no thread exists).
    SpawnError,
    /// `bb` exited with a non-zero code (thread existence unknown).
    NonzeroExit,
    /// `bb` did not exit within the timeout (thread existence unknown).
    Timeout,
}

/// Error from `bb thread spawn`. The `kind` tells the caller whether
/// the thread provably does not exist (`SpawnError`) or existence is
/// ambiguous (`NonzeroExit` / `Timeout`).
#[derive(Debug, thiserror::Error)]
#[error("{message}")]
pub struct BbSpawnFailed {
    pub kind: BbSpawnFailureKind,
    pub message: String,
}

impl BbSpawnFailed {
    /// True only when bb definitely created no thread, so the caller may
    /// fall back to a plain headless child.
    pub fn definitive(&self) -> bool {
        self.kind == BbSpawnFailureKind::SpawnError
    }
}

/// A parsed mirror marker from a prompt's first post-wrapper text block.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RlmMirrorMarker {
    pub claim_nonce: String,
    pub remaining: String,
}

/// True when this session runs inside a bb thread (the ACP plugin injects
/// both ids).
pub fn is_inside_bb_thread_session(env: &HashMap<String, String>) -> bool {
    env.get("BB_THREAD_ID").is_some_and(|id| !id.is_empty())
        && env.get("BB_PROJECT_ID").is_some_and(|id| !id.is_empty())
}

/// Extract the bb mirror env from process env vars, or `None` outside bb.
pub fn bb_mirror_env_from_process(env: &HashMap<String, String>) -> Option<BbMirrorEnv> {
    let thread_id = env.get("BB_THREAD_ID").filter(|id| !id.is_empty())?;
    let project_id = env.get("BB_PROJECT_ID").filter(|id| !id.is_empty())?;
    let environment_id = env
        .get("BB_ENVIRONMENT_ID")
        .filter(|id| !id.is_empty())
        .cloned();
    let bb_cli = env.get("BB_CLI").filter(|s| !s.is_empty()).cloned();
    Some(BbMirrorEnv {
        thread_id: thread_id.clone(),
        project_id: project_id.clone(),
        environment_id,
        bb_cli,
    })
}

/// Auto-mirror default: plain `rlm.spawn` in a depth-0 bb session mirrors
/// the child into the thread list. `PRIME_AGENT_AUTO_MIRROR=0|false|off`
/// disables it.
pub fn should_auto_mirror_rlm_child(depth: u32, env: &HashMap<String, String>) -> bool {
    if depth != 0 {
        return false;
    }
    if !is_inside_bb_thread_session(env) {
        return false;
    }
    let override_val = env
        .get("PRIME_AGENT_AUTO_MIRROR")
        .map(|s| s.trim().to_lowercase());
    !matches!(override_val.as_deref(), Some("0" | "false" | "off"))
}

/// Generate a new 32-char hex marker nonce for the mirror thread prompt.
pub fn new_mirror_claim_nonce() -> String {
    uuid::Uuid::new_v4().simple().to_string()
}

/// Map a daemon thinking-level wire name to the bb `--reasoning-level` value.
///
/// bb accepts `low`, `medium`, `high`, `xhigh`, `max` (and provider-specific ids).
/// `off` and `minimal` have no bb equivalent: return `None` so the flag is
/// omitted and bb falls back to its default (no reasoning).
pub fn bb_reasoning_level_from_thinking(thinking: Option<&str>) -> Option<String> {
    match thinking? {
        "off" | "minimal" => None,
        level @ ("low" | "medium" | "high" | "xhigh" | "max") => Some(level.to_string()),
        // A provider-specific id passes through unchanged.
        other => Some(other.to_string()),
    }
}

/// The id part of a resolved `provider/id` model selector, or the full
/// selector when it has no `/`. Used as the bb `--model` value (the
/// `--provider` flag carries the bridge id, not the LLM provider).
pub fn bb_model_id_from_selector(selector: &str) -> String {
    selector
        .split_once('/')
        .map(|(_, id)| id)
        .unwrap_or(selector)
        .to_string()
}

/// Strip leading bb tell attribution lines from the head text (TS
/// `headWithoutTellAttribution`): bb prepends an attribution block
/// before steered prompts.
pub fn head_without_tell_attribution(head: &str) -> String {
    // bb tell attribution: a leading block of lines that start with `>` or
    // are blank, ending at the first non-attribution line. Keep it simple:
    // strip leading lines that start with `>` (quoted attribution).
    let mut lines = head.lines();
    let mut result = Vec::new();
    let mut past_attribution = false;
    for line in &mut lines {
        if !past_attribution && (line.trim().is_empty() || line.trim_start().starts_with('>')) {
            continue;
        }
        past_attribution = true;
        result.push(line);
    }
    result.join("\n").trim().to_string()
}

/// Parse a mirror marker from the text. Returns the nonce and the
/// remaining text (after the marker line). bb tell attribution may
/// precede the marker.
pub fn parse_rlm_mirror_marker(text: &str) -> Option<RlmMirrorMarker> {
    let stripped = head_without_tell_attribution(text);
    let first_break = stripped.find('\n');
    let head = match first_break {
        None => stripped.as_str(),
        Some(idx) => &stripped[..idx],
    }
    .trim();
    // Manual regex-free match: `[rlm-mirror:<32 hex>]`
    let prefix = "[rlm-mirror:";
    let suffix = "]";
    if !head.starts_with(prefix) || !head.ends_with(suffix) {
        return None;
    }
    let nonce = &head[prefix.len()..head.len() - suffix.len()];
    if nonce.len() != 32 || !nonce.chars().all(|c| matches!(c, '0'..='9' | 'a'..='f')) {
        return None;
    }
    let remaining = match first_break {
        None => String::new(),
        Some(idx) => stripped[idx + 1..].trim().to_string(),
    };
    Some(RlmMirrorMarker {
        claim_nonce: nonce.to_string(),
        remaining,
    })
}

/// Mirror thread titles read `<name> · <task summary>` (60-char summary).
pub fn mirror_thread_title(name: &str, task: &str) -> String {
    let summary: String = task
        .split_whitespace()
        .collect::<Vec<_>>()
        .join(" ")
        .chars()
        .take(60)
        .collect();
    if summary.is_empty() {
        name.to_string()
    } else {
        format!("{name} · {summary}")
    }
}

/// Whether a target session summary is a valid RLM mirror target: it must
/// be an RLM subagent session (rlmDepth > 0) of the same cwd.
pub fn is_rlm_mirror_target_summary(summary: &Value, requested_cwd: &Path) -> bool {
    let summary_cwd = match summary.get("cwd").and_then(Value::as_str) {
        Some(cwd) => Path::new(cwd),
        None => return false,
    };
    if !crate::acp::same_cwd(summary_cwd, requested_cwd) {
        return false;
    }
    // Daemon RLM subagent sessions always carry rlmDepth > 0.
    summary
        .get("rlmDepth")
        .and_then(Value::as_u64)
        .is_some_and(|depth| depth > 0)
}

/// The outcome of a bb mirror thread spawn.
#[derive(Debug, Clone)]
pub struct BbMirrorSpawnOutcome {
    /// Thread id when bb reported it; a created-but-unreported thread
    /// stays `None`.
    pub thread_id: Option<String>,
    pub thread_created: bool,
}

/// The options for spawning a bb mirror thread.
#[derive(Debug, Clone)]
pub struct BbMirrorSpawnOptions {
    pub project_id: String,
    pub environment_id: Option<String>,
    pub title: String,
    /// The mirror control marker nonce (32 hex). The thread's only first
    /// turn is `[rlm-mirror:<nonce>]`, consumed by the daemon ACP handler
    /// without a model turn; the child already has the task.
    pub nonce: String,
    /// The agent sessions directory that holds `acp-session-registry.json`.
    pub sessions_dir: PathBuf,
    /// The child's runtime session id; the mirror ACP id resolves to it.
    pub runtime_session_id: String,
    /// The child's session file (recorded in the registry entry).
    pub session_file: Option<String>,
    /// The child's cwd; `session/load` requires the thread cwd to match.
    pub cwd: String,
    /// bb data dir (`BB_DATA_DIR`, default `~/.bb`); the bridge reads its
    /// pending-attach record from `<data>/plugins/prime-agent-acp/bridge-data`.
    pub bb_data_dir: Option<String>,
    /// bb binary override; defaults to `BB_CLI` or "bb".
    pub bb_command: Option<String>,
    pub timeout_ms: Option<u64>,
    /// Model id for the bb thread's `--model` flag (id part only, not
    /// `provider/id`); `None` falls back to the project's default.
    pub model: Option<String>,
    /// Reasoning level wire name (`low`/`medium`/`high`/`xhigh`/`max`)
    /// for the bb thread's `--reasoning-level` flag; `None` (or an
    /// unsupported level like `off`/`minimal`) omits the flag.
    pub reasoning_level: Option<String>,
}

/// Serializes the mirror sequence across concurrent spawns: the bridge's
/// pending-attach record is a single file, and the record must exist
/// between the pending thread's creation and its dispatch.
static MIRROR_SEQUENCE: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());

/// The keyed attach record the bb plugin bridge consumes on `thread/start`
/// (same schema as `bb prime-agent attach`, version 1).
#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct MirrorAttachRecord {
    version: u8,
    thread_id: String,
    acp_session_id: String,
    session_file: String,
    cwd: Option<String>,
    mode: String,
    created_at: u64,
    ttl_ms: u64,
}

/// `--send-at` value that parks the mirror thread long enough to write the
/// attach record before the dispatch; the dispatch itself is explicit.
const MIRROR_PENDING_SEND_AT: &str = "10m";

/// The bridge's attach-record directory under the bb data dir.
fn mirror_attach_record_path(bb_data_dir: Option<&str>) -> PathBuf {
    let base = bb_data_dir
        .map(str::trim)
        .filter(|dir| !dir.is_empty())
        .unwrap_or("~/.bb");
    PathBuf::from(base).join("plugins/prime-agent-acp/bridge-data/pending-attach.json")
}

fn resolve_bb_command(bb_command: Option<&str>) -> String {
    bb_command
        .map(str::trim)
        .filter(|command| !command.is_empty())
        .unwrap_or("bb")
        .to_string()
}

/// Run a bb CLI subcommand that prints one JSON value, with stdin for
/// `--prompt-file -`. `step` names the operation in error messages.
async fn run_bb_json(
    bb_command: &str,
    args: &[&str],
    stdin_text: Option<&str>,
    timeout_ms: u64,
    step: &str,
) -> Result<String> {
    let mut cmd = Command::new(bb_command);
    cmd.args(args);
    cmd.stdout(std::process::Stdio::piped());
    cmd.stderr(std::process::Stdio::piped());
    cmd.kill_on_drop(true);
    if stdin_text.is_some() {
        cmd.stdin(std::process::Stdio::piped());
    }
    let mut child = cmd.spawn().map_err(|error| BbSpawnFailed {
        kind: BbSpawnFailureKind::SpawnError,
        message: format!("bb {step} failed: {error}"),
    })?;
    if let Some(text) = stdin_text {
        if let Some(mut stdin) = child.stdin.take() {
            use tokio::io::AsyncWriteExt;
            let _ = stdin.write_all(text.as_bytes()).await;
        }
    }
    let wait_future = child.wait_with_output();
    let result = tokio::time::timeout(Duration::from_millis(timeout_ms), async {
        let output = wait_future.await.map_err(|error| BbSpawnFailed {
            kind: BbSpawnFailureKind::SpawnError,
            message: format!("bb {step} failed: {error}"),
        })?;
        if !output.status.success() {
            let stderr = String::from_utf8_lossy(&output.stderr);
            let stdout = String::from_utf8_lossy(&output.stdout);
            return Err(BbSpawnFailed {
                kind: BbSpawnFailureKind::NonzeroExit,
                message: format!(
                    "bb {step} failed with exit code {:?}: {}",
                    output.status.code(),
                    if stderr.trim().is_empty() {
                        stdout.trim().to_string()
                    } else {
                        stderr.trim().to_string()
                    }
                ),
            });
        }
        Ok(String::from_utf8_lossy(&output.stdout).to_string())
    })
    .await;
    match result {
        Ok(Ok(stdout)) => Ok(stdout),
        Ok(Err(error)) => Err(anyhow!(error)),
        Err(_) => Err(anyhow!(BbSpawnFailed {
            kind: BbSpawnFailureKind::Timeout,
            message: format!("bb {step} timed out after {timeout_ms}ms"),
        })),
    }
}

/// Spawn the mirror bb thread and bind it to the child's session.
///
/// Two phases, because the keyed attach record must exist before bb
/// dispatches `thread/start`, and only bb assigns the thread id:
/// 1. `bb thread spawn --send-at <future>` creates a `pending` thread (no
///    `thread/start`, one queued row carrying the marker prompt).
/// 2. Register the mirror ACP id and write the attach record, then
///    `bb thread queue send` dispatches the thread. The bridge loads the
///    child's session instead of creating a new one.
///
/// A zero exit with unparsable output still created a thread, so it is
/// reported as created without an id and the caller must not retry
/// blindly. A timeout or a late nonzero exit leaves thread existence
/// unknown (`kind != SpawnError`), so the caller parks instead of
/// falling back.
///
/// # Errors
///
/// `bb` could not run or timed out, the thread was created without an id,
/// the pending row is missing, or the dispatch was not delivered.
pub async fn spawn_bb_mirror_thread(options: BbMirrorSpawnOptions) -> Result<BbMirrorSpawnOutcome> {
    let _sequence = MIRROR_SEQUENCE.lock().await;
    let timeout_ms = options.timeout_ms.unwrap_or(RLM_MIRROR_SPAWN_TIMEOUT_MS);
    let bb_command = resolve_bb_command(options.bb_command.as_deref());

    // Phase 1: the pending thread. Its only turn is the marker line, which
    // the daemon ACP handler consumes without a model turn.
    let marker_prompt = format!("[rlm-mirror:{}]", options.nonce);
    let mut spawn_args: Vec<&str> = vec![
        "thread",
        "spawn",
        "--json",
        "--project",
        &options.project_id,
        "--parent-self",
        "--provider",
        "acp-prime-agent-rust",
        "--title",
        &options.title,
        "--parent-notifications",
        "off",
        "--send-at",
        MIRROR_PENDING_SEND_AT,
        "--prompt-file",
        "-",
    ];
    if let Some(model) = &options.model {
        spawn_args.extend(["--model", model]);
    }
    if let Some(level) = &options.reasoning_level {
        spawn_args.extend(["--reasoning-level", level]);
    }
    if let Some(env_id) = &options.environment_id {
        spawn_args.extend(["--environment", env_id]);
    }
    let spawn_stdout = run_bb_json(
        &bb_command,
        &spawn_args,
        Some(&marker_prompt),
        timeout_ms,
        "thread spawn",
    )
    .await?;
    let outcome = parse_bb_spawn_outcome(&spawn_stdout);
    let Some(thread_id) = outcome.thread_id.clone() else {
        // Created without an id: nothing to bind, and the pending thread
        // is harmless (no dispatch). Report the ambiguous state.
        return Ok(outcome);
    };

    // Phase 2: bind. Register the mirror ACP id for the child's session,
    // write the keyed attach record, then dispatch the pending row. Every
    // failure past the thread creation cleans up what phase 2 already
    // wrote, so no orphan pending thread dispatches against a stale record.
    let mirror_acp_id = uuid::Uuid::new_v4().to_string();
    let record_path = mirror_attach_record_path(options.bb_data_dir.as_deref());
    let bind = tokio::task::spawn_blocking({
        let sessions_dir = options.sessions_dir.clone();
        let runtime_session_id = options.runtime_session_id.clone();
        let session_file = options.session_file.clone();
        let cwd = options.cwd.clone();
        let acp_id = mirror_acp_id.clone();
        let record_path = record_path.clone();
        let thread_id = thread_id.clone();
        move || {
            crate::acp::session_registry::register_session(
                &sessions_dir,
                &acp_id,
                Some(runtime_session_id),
                session_file.clone(),
                &cwd,
            );
            let record = MirrorAttachRecord {
                version: 1,
                thread_id: thread_id.clone(),
                acp_session_id: acp_id,
                session_file: session_file.clone().unwrap_or_default(),
                cwd: Some(cwd),
                mode: "load".to_string(),
                created_at: crate::util::now_ms(),
                ttl_ms: MIRROR_ATTACH_RECORD_TTL_MS,
            };
            let record_text =
                serde_json::to_string(&record).context("serialize mirror attach record")?;
            if let Some(dir) = record_path.parent() {
                std::fs::create_dir_all(dir)
                    .with_context(|| format!("create bb bridge data dir {}", dir.display()))?;
            }
            // Atomic cross-process publish: the bridge claims the record by
            // rename, so a partial write must never be observable under the
            // shared path.
            let temp = record_path.with_extension(format!("tmp-{}", std::process::id()));
            std::fs::write(&temp, &record_text)
                .with_context(|| format!("write mirror attach record {}", temp.display()))?;
            std::fs::rename(&temp, &record_path).with_context(|| {
                format!("publish mirror attach record {}", record_path.display())
            })?;
            anyhow::Ok(())
        }
    });
    if let Err(error) = bind
        .await
        .context("mirror bind task join failed")
        .and_then(|inner| inner)
    {
        cleanup_failed_mirror_thread(&bb_command, timeout_ms, &thread_id, Some(&record_path)).await;
        return Err(error);
    }

    // The queued row id is listed by the thread; it is the row the pending
    // spawn created (the only one at this point).
    let queue_list = async {
        let queue_stdout = run_bb_json(
            &bb_command,
            &["thread", "queue", "list", "--json", &thread_id],
            None,
            timeout_ms,
            "thread queue list",
        )
        .await?;
        parse_first_queued_message_id(&queue_stdout)
            .ok_or_else(|| anyhow!("mirror thread {thread_id} has no queued marker row"))
    };
    let queued_id = match queue_list.await {
        Ok(queued_id) => queued_id,
        Err(error) => {
            cleanup_failed_mirror_thread(&bb_command, timeout_ms, &thread_id, Some(&record_path))
                .await;
            return Err(error);
        }
    };
    let dispatch = run_bb_json(
        &bb_command,
        &["thread", "queue", "send", "--json", &thread_id, &queued_id],
        None,
        timeout_ms,
        "thread queue send",
    )
    .await;
    match dispatch {
        Ok(send_stdout) if queue_send_delivered(&send_stdout) => {}
        Ok(send_stdout) => {
            let error =
                anyhow!("mirror thread {thread_id} dispatch was not delivered: {send_stdout}");
            cleanup_failed_mirror_thread(&bb_command, timeout_ms, &thread_id, Some(&record_path))
                .await;
            return Err(error);
        }
        Err(error) => {
            cleanup_failed_mirror_thread(&bb_command, timeout_ms, &thread_id, Some(&record_path))
                .await;
            return Err(error.context("mirror thread dispatch failed"));
        }
    }
    Ok(outcome)
}

/// Best-effort rollback after a failed phase-2 bind: drop the attach
/// record and the pending thread, so the scheduled fallback dispatch
/// cannot bind a fresh empty session against a stale record.
async fn cleanup_failed_mirror_thread(
    bb_command: &str,
    timeout_ms: u64,
    thread_id: &str,
    record_path: Option<&Path>,
) {
    if let Some(path) = record_path {
        let _ = tokio::fs::remove_file(path).await;
    }
    if let Some(queued_id) = run_bb_json(
        bb_command,
        &["thread", "queue", "list", "--json", thread_id],
        None,
        timeout_ms,
        "thread queue list",
    )
    .await
    .ok()
    .and_then(|stdout| parse_first_queued_message_id(&stdout))
    {
        let _ = run_bb_json(
            bb_command,
            &["thread", "queue", "delete", "--json", thread_id, &queued_id],
            None,
            timeout_ms,
            "thread queue delete",
        )
        .await;
    }
    let _ = run_bb_json(
        bb_command,
        &["thread", "delete", "--yes", "--json", thread_id],
        None,
        timeout_ms,
        "thread delete",
    )
    .await;
}

/// The id of the first queued message row in `bb thread queue list --json`.
fn parse_first_queued_message_id(stdout_text: &str) -> Option<String> {
    let parsed = serde_json::from_str::<Value>(stdout_text).ok()?;
    parsed
        .as_array()?
        .first()?
        .get("id")?
        .as_str()
        .map(str::to_string)
}

/// `bb thread queue send --json` reports `{"ok": true, "delivery": "sent"}`.
fn queue_send_delivered(stdout_text: &str) -> bool {
    let Ok(parsed) = serde_json::from_str::<Value>(stdout_text) else {
        return false;
    };
    parsed.get("ok").and_then(Value::as_bool) == Some(true)
}

/// Parse the bb thread spawn JSON output.
fn parse_bb_spawn_outcome(stdout_text: &str) -> BbMirrorSpawnOutcome {
    if let Ok(parsed) = serde_json::from_str::<Value>(stdout_text) {
        if let Some(id) = parsed.get("id").and_then(Value::as_str) {
            if is_valid_thread_id(id) {
                return BbMirrorSpawnOutcome {
                    thread_id: Some(id.to_string()),
                    thread_created: true,
                };
            }
        }
    }
    // Unparseable output: treat as ambiguous failure (no thread id, not
    // confirmed created) so the caller parks instead of assuming success.
    BbMirrorSpawnOutcome {
        thread_id: None,
        thread_created: false,
    }
}

/// Check whether a string matches the bb thread id pattern.
fn is_valid_thread_id(id: &str) -> bool {
    // Simple check: starts with "thr_" and has at least one more alphanumeric char.
    id.starts_with("thr_") && id.len() > 4 && id[4..].chars().all(|c| c.is_ascii_alphanumeric())
}

/// Poll the parent-scoped roster until the admitted child has a live
/// daemon session. The exact child id wins over a same-named passive row.
///
/// `list_fn` returns the current child roster snapshots (each a JSON
/// object with `id`, `activeSessionId`, `sessionName`).
pub async fn resolve_child_active_session_id(
    list_fn: impl AsyncFn() -> Result<Vec<Value>>,
    child_id: &str,
    session_name: &str,
    timeout_ms: u64,
) -> Result<String> {
    let deadline = Instant::now() + Duration::from_millis(timeout_ms);
    let mut last_error = "roster never listed the child".to_string();
    while Instant::now() < deadline {
        match list_fn().await {
            Ok(children) => {
                let by_id = children.iter().find(|child| {
                    child.get("id").and_then(Value::as_str) == Some(child_id)
                        && child
                            .get("activeSessionId")
                            .and_then(Value::as_str)
                            .is_some_and(|id| !id.is_empty())
                });
                let by_name = children.iter().find(|child| {
                    child.get("sessionName").and_then(Value::as_str) == Some(session_name)
                        && child
                            .get("activeSessionId")
                            .and_then(Value::as_str)
                            .is_some_and(|id| !id.is_empty())
                });
                if let Some(matched) = by_id.or(by_name) {
                    if let Some(id) = matched.get("activeSessionId").and_then(Value::as_str) {
                        return Ok(id.to_string());
                    }
                }
                last_error = format!("child {session_name} ({child_id}) has no active session yet");
            }
            Err(error) => {
                last_error = error.to_string();
            }
        }
        tokio::time::sleep(Duration::from_millis(RLM_MIRROR_ROSTER_POLL_MS)).await;
    }
    Err(anyhow!(
        "bb mirror spawn failed: {last_error} after {}s",
        timeout_ms / 1000
    ))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn marker_parsing_extracts_nonce_and_remaining() {
        let text = "[rlm-mirror:0123456789abcdef0123456789abcdef]\n[task from parent]\n\nDo work";
        let marker = parse_rlm_mirror_marker(text).unwrap();
        assert_eq!(marker.claim_nonce, "0123456789abcdef0123456789abcdef");
        assert_eq!(marker.remaining, "[task from parent]\n\nDo work");
    }

    #[test]
    fn marker_parsing_rejects_non_hex_nonce() {
        let text = "[rlm-mirror:GGGG456789abcdef0123456789abcdef]\nbody";
        assert!(parse_rlm_mirror_marker(text).is_none());
    }

    #[test]
    fn marker_parsing_rejects_wrong_length() {
        let text = "[rlm-mirror:abc]\nbody";
        assert!(parse_rlm_mirror_marker(text).is_none());
    }

    #[test]
    fn marker_only_prompt_has_empty_remaining() {
        let text = "[rlm-mirror:0123456789abcdef0123456789abcdef]";
        let marker = parse_rlm_mirror_marker(text).unwrap();
        assert_eq!(marker.claim_nonce, "0123456789abcdef0123456789abcdef");
        assert_eq!(marker.remaining, "");
    }

    #[test]
    fn attach_record_matches_the_bridge_schema() {
        // The vendored bridge (`prime-agent-acp` PendingAttachRecord) reads
        // these camelCase keys and refuses a load record without a thread
        // id; drift here silently breaks the mirror attach.
        let record = MirrorAttachRecord {
            version: 1,
            thread_id: "thr_1".to_string(),
            acp_session_id: "acp-1".to_string(),
            session_file: "/tmp/s.jsonl".to_string(),
            cwd: Some("/tmp".to_string()),
            mode: "load".to_string(),
            created_at: 1,
            ttl_ms: MIRROR_ATTACH_RECORD_TTL_MS,
        };
        let json = serde_json::to_value(&record).unwrap();
        for key in [
            "version",
            "threadId",
            "acpSessionId",
            "sessionFile",
            "cwd",
            "mode",
            "createdAt",
            "ttlMs",
        ] {
            assert!(json.get(key).is_some(), "missing key {key}");
        }
        assert_eq!(json["mode"], "load");
        assert_eq!(json["threadId"], "thr_1");
    }

    #[test]
    fn attach_record_ttl_outlives_the_pending_dispatch() {
        // The `--send-at` schedule is the dispatch fallback; a record that
        // expires at the same instant makes the fallback read an expired
        // record and bind a fresh empty session.
        let send_at_ms = 10 * 60_000;
        assert!(MIRROR_ATTACH_RECORD_TTL_MS > send_at_ms + 60_000);
    }

    #[test]
    fn queued_message_id_parses_from_queue_list() {
        let stdout = r#"[{"id":"qmsg_1","threadId":"thr_1","state":"scheduled"}]"#;
        assert_eq!(
            parse_first_queued_message_id(stdout).as_deref(),
            Some("qmsg_1")
        );
        assert_eq!(parse_first_queued_message_id("[]"), None);
    }

    #[test]
    fn queue_send_requires_ok_true() {
        assert!(queue_send_delivered(r#"{"ok":true,"delivery":"sent"}"#));
        assert!(!queue_send_delivered(r#"{"ok":false}"#));
    }

    #[test]
    fn attach_record_path_defaults_to_home_bb() {
        let path = mirror_attach_record_path(None);
        assert!(path.ends_with("plugins/prime-agent-acp/bridge-data/pending-attach.json"));
        let path = mirror_attach_record_path(Some("/tmp/bbdata"));
        assert!(path.starts_with("/tmp/bbdata/"));
    }

    #[test]
    fn mirror_thread_title_formats_name_and_summary() {
        let title = mirror_thread_title("worker", "Analyze files and write report");
        assert_eq!(title, "worker · Analyze files and write report");
    }

    #[test]
    fn mirror_thread_title_truncates_long_summary() {
        let long_task = "word ".repeat(50);
        let title = mirror_thread_title("worker", &long_task);
        assert!(title.starts_with("worker · "));
        // Summary is at most 60 chars.
        let summary = &title["worker · ".len()..];
        assert!(summary.len() <= 60);
    }

    #[test]
    fn mirror_thread_title_empty_task_uses_name_only() {
        let title = mirror_thread_title("worker", "   ");
        assert_eq!(title, "worker");
    }

    #[test]
    fn auto_mirror_detection() {
        let mut env = HashMap::new();
        env.insert("BB_THREAD_ID".to_string(), "thr_abc".to_string());
        env.insert("BB_PROJECT_ID".to_string(), "proj1".to_string());
        assert!(should_auto_mirror_rlm_child(0, &env));
        assert!(!should_auto_mirror_rlm_child(1, &env));

        env.insert("PRIME_AGENT_AUTO_MIRROR".to_string(), "0".to_string());
        assert!(!should_auto_mirror_rlm_child(0, &env));

        env.insert("PRIME_AGENT_AUTO_MIRROR".to_string(), "false".to_string());
        assert!(!should_auto_mirror_rlm_child(0, &env));

        env.insert("PRIME_AGENT_AUTO_MIRROR".to_string(), "off".to_string());
        assert!(!should_auto_mirror_rlm_child(0, &env));

        env.remove("PRIME_AGENT_AUTO_MIRROR");
        env.remove("BB_THREAD_ID");
        assert!(!should_auto_mirror_rlm_child(0, &env));
    }

    #[test]
    fn is_inside_bb_thread_session_checks_both_vars() {
        let mut env = HashMap::new();
        assert!(!is_inside_bb_thread_session(&env));
        env.insert("BB_THREAD_ID".to_string(), "thr_abc".to_string());
        assert!(!is_inside_bb_thread_session(&env));
        env.insert("BB_PROJECT_ID".to_string(), "proj1".to_string());
        assert!(is_inside_bb_thread_session(&env));
    }

    #[test]
    fn is_rlm_mirror_target_summary_validates_cwd_and_depth() {
        let summary = json!({"cwd": "/some/path", "rlmDepth": 1});
        assert!(is_rlm_mirror_target_summary(
            &summary,
            Path::new("/some/path")
        ));

        let summary = json!({"cwd": "/other/path", "rlmDepth": 1});
        assert!(!is_rlm_mirror_target_summary(
            &summary,
            Path::new("/some/path")
        ));

        let summary = json!({"cwd": "/some/path", "rlmDepth": 0});
        assert!(!is_rlm_mirror_target_summary(
            &summary,
            Path::new("/some/path")
        ));

        let summary = json!({"cwd": "/some/path"});
        assert!(!is_rlm_mirror_target_summary(
            &summary,
            Path::new("/some/path")
        ));
    }

    #[test]
    fn bb_model_id_from_selector_returns_id_part() {
        assert_eq!(
            bb_model_id_from_selector("anthropic/claude-sonnet-4"),
            "claude-sonnet-4"
        );
        assert_eq!(
            bb_model_id_from_selector("claude-sonnet-4"),
            "claude-sonnet-4"
        );
    }

    #[test]
    fn bb_reasoning_level_from_thinking_maps_levels() {
        assert_eq!(bb_reasoning_level_from_thinking(Some("off")), None);
        assert_eq!(bb_reasoning_level_from_thinking(Some("minimal")), None);
        assert_eq!(bb_reasoning_level_from_thinking(None), None);
        assert_eq!(
            bb_reasoning_level_from_thinking(Some("low")),
            Some("low".to_string())
        );
        assert_eq!(
            bb_reasoning_level_from_thinking(Some("medium")),
            Some("medium".to_string())
        );
        assert_eq!(
            bb_reasoning_level_from_thinking(Some("high")),
            Some("high".to_string())
        );
        assert_eq!(
            bb_reasoning_level_from_thinking(Some("xhigh")),
            Some("xhigh".to_string())
        );
        assert_eq!(
            bb_reasoning_level_from_thinking(Some("max")),
            Some("max".to_string())
        );
        // A provider-specific id passes through unchanged.
        assert_eq!(
            bb_reasoning_level_from_thinking(Some("acp-level-3")),
            Some("acp-level-3".to_string())
        );
    }

    #[test]
    fn head_without_tell_attribution_strips_leading_quotes() {
        let text = "> steered by user\n\n[rlm-mirror:abc]\nbody";
        let stripped = head_without_tell_attribution(text);
        assert!(stripped.starts_with("[rlm-mirror:abc]"));
    }

    #[test]
    fn head_without_tell_attribution_preserves_no_attribution() {
        let text = "[rlm-mirror:abc]\nbody";
        let stripped = head_without_tell_attribution(text);
        assert_eq!(stripped, text);
    }
}
