//! ACP `session/list` and `session/load` over the daemon's saved-session
//! catalog. The ACP session id is the prime-agent session id, so the ids
//! `session/new`, `session/list` and `session/load` report round-trip.

use std::path::{Path, PathBuf};
use std::sync::Arc;

use pa_types::daemon::{DaemonCommand, DaemonErrorInfo, DaemonSessionLifecycle};
use serde_json::{json, Map, Value};
use tokio::sync::Mutex;

use super::daemon::{
    admit_session, attach_daemon_session, detach_daemon_session, replace_connection_servers,
    reserve_session_slot, resolve_attached_daemon_session, resolve_session_mcp_servers,
    summary_str, DaemonAcpOptions, DaemonAcpState, DaemonBinding, DaemonLink,
};
use super::jsonrpc;
use super::producer::FrameSink;
use super::types::{self, AcpSessionUpdate, TextBlock};
use super::wire_config::fetch_connection_state;
use super::wire_events::{wire_updates, WireMappingState};

/// The most session files one `session/list` page folds.
const LIST_PAGE_FILES: u64 = 100;

fn trace_load(id: &Value, session_id: &str, stage: &str) {
    eprintln!("acp.session_load request_id={id} acp_session_id={session_id} stage={stage}");
}

/// `session/list`: one page of the saved catalog as ACP `SessionInfo`
/// rows. The cursor is the catalog's own `nextCursor`.
pub(super) async fn handle_session_list(
    id: Value,
    params: Value,
    link: &Arc<DaemonLink>,
    state: &Arc<Mutex<DaemonAcpState>>,
    tx: FrameSink,
) {
    let active_session_id = state.lock().await.binding.active_session_id.clone();
    let cursor = params.get("cursor").and_then(Value::as_str);
    let page = match saved_sessions(link, &active_session_id, Some(LIST_PAGE_FILES), cursor).await {
        Ok(page) => page,
        Err(error) => {
            let _ = tx.send(super::internal_error(&id, &error.to_string()));
            return;
        }
    };
    let cwd = params.get("cwd").and_then(Value::as_str);
    let sessions: Vec<Value> = page["sessions"]
        .as_array()
        .into_iter()
        .flatten()
        .filter(|row| {
            cwd.is_none_or(|cwd| {
                row["cwd"]
                    .as_str()
                    .is_some_and(|row_cwd| super::same_cwd(Path::new(cwd), Path::new(row_cwd)))
            })
        })
        .filter_map(session_info)
        .collect();
    let mut result = json!({ "sessions": sessions });
    if let Some(next_cursor) = page.get("nextCursor") {
        result["nextCursor"] = next_cursor.clone();
    }
    let _ = tx.send(jsonrpc::response(&id, &result));
}

/// One catalog row as an ACP `SessionInfo`; subagent sessions and sessions
/// without messages are not listed.
fn session_info(row: &Value) -> Option<Value> {
    if row["rlmDepth"].as_u64().unwrap_or(0) != 0 || row["messageCount"].as_u64().unwrap_or(0) == 0
    {
        return None;
    }
    let mut info = json!({ "sessionId": row["id"], "cwd": row["cwd"] });
    if let Some(title) = row["name"].as_str().or(row["firstMessage"].as_str()) {
        info["title"] = json!(title);
    }
    if let Some(modified) = row["modified"]
        .as_str()
        .filter(|modified| !modified.is_empty())
    {
        info["updatedAt"] = json!(modified);
    }
    Some(info)
}

/// The `list_saved_sessions` response data, addressed by the bound
/// session (its session dir).
async fn saved_sessions(
    link: &Arc<DaemonLink>,
    active_session_id: &str,
    limit: Option<u64>,
    cursor: Option<&str>,
) -> anyhow::Result<Value> {
    let response = link
        .request(DaemonCommand::ListSavedSessions {
            id: None,
            active_session_id: Some(active_session_id.to_string()),
            cwd: None,
            session_dir: None,
            scope: Value::Null,
            limit,
            cursor: cursor.map(str::to_string),
            rest: Map::default(),
        })
        .await?;
    if !response.success {
        anyhow::bail!(response
            .error
            .unwrap_or_else(|| "unknown error".to_string()));
    }
    Ok(response.data.unwrap_or(Value::Null))
}

/// `session/load`: open the saved session the id names, bind the
/// connection to it, and host it like `session/new`. The whole operation
/// shares the normal
/// daemon request budget so a stuck catalog, create, attach, or admission
/// cannot leave the ACP request pending indefinitely.
pub(super) async fn handle_session_load(
    id: Value,
    params: Value,
    link: &Arc<DaemonLink>,
    state: &Arc<Mutex<DaemonAcpState>>,
    options: &DaemonAcpOptions,
    tx: FrameSink,
) {
    let session_id = params
        .get("sessionId")
        .and_then(Value::as_str)
        .unwrap_or_default()
        .to_string();
    let (previous_binding, previous_mcp_names, previous_closed_pause) = {
        let guard = state.lock().await;
        (
            guard.binding.clone(),
            guard.mcp_server_names.clone(),
            (
                guard.closed_input_pause_key.clone(),
                guard.closed_input_pause_id.clone(),
            ),
        )
    };
    let load = handle_session_load_inner(
        id.clone(),
        params,
        &session_id,
        link,
        state,
        options,
        tx.clone(),
    );
    tokio::pin!(load);
    let result = tokio::select! {
        biased;
        () = tokio::time::sleep(super::daemon::REQUEST_TIMEOUT) => Err(()),
        () = &mut load => Ok(()),
    };
    if let Ok(()) = result {
        trace_load(&id, &session_id, "finished");
    } else {
        let timeout_ms = super::daemon::REQUEST_TIMEOUT.as_millis();
        trace_load(&id, &session_id, "timeout_cleanup");
        let (candidate, candidate_owner, candidate_lease, candidate_has_mcp) = {
            let mut guard = state.lock().await;
            let candidate = guard
                .pending_load_active_session_id
                .clone()
                .or_else(|| {
                    guard
                        .session
                        .as_ref()
                        .map(|hosted| hosted.daemon_active_session_id.clone())
                })
                .or_else(|| {
                    (guard.binding.active_session_id != previous_binding.active_session_id)
                        .then(|| guard.binding.active_session_id.clone())
                });
            let candidate_owner = guard.pending_load_mcp_owner_id.clone().unwrap_or_default();
            let candidate_lease = guard.pending_load_mcp_lease_id.clone().unwrap_or_default();
            // An adopted configuration records no names but holds a lease
            // the rollback must release. Only an adoption-holding candidate
            // can have a worker lease without recorded names.
            let candidate_has_mcp = !guard.mcp_server_names.is_empty()
                || (guard.pending_load_mcp_adopt && guard.pending_load_mcp_lease_id.is_some());
            if let Some(candidate) = candidate
                .as_ref()
                .filter(|candidate| candidate.as_str() != previous_binding.active_session_id)
            {
                guard.cancel_load_candidate(candidate);
            }
            guard.session = None;
            guard.binding = previous_binding.clone();
            guard.pending_load_active_session_id.clone_from(&candidate);
            (
                candidate,
                candidate_owner,
                candidate_lease,
                candidate_has_mcp,
            )
        };
        if let Some(candidate) = candidate {
            if candidate != previous_binding.active_session_id
                && !candidate_owner.is_empty()
                && candidate_has_mcp
            {
                trace_load(&id, &session_id, "timeout_mcp_clear");
                let _ = replace_connection_servers(
                    link,
                    &candidate,
                    &candidate_owner,
                    &candidate_lease,
                    super::daemon::McpInstall::Replace,
                    &[],
                )
                .await;
            }
            cleanup_failed_pending_load(link, state, &candidate, false).await;
        } else {
            let mut guard = state.lock().await;
            guard.pending_load_active_session_id = None;
            guard.pending_load_mcp_owner_id = None;
            guard.pending_load_mcp_lease_id = None;
            guard.pending_load_mcp_adopt = false;
        }
        let mut guard = state.lock().await;
        guard.session_new_in_flight = false;
        guard.mcp_server_names = previous_mcp_names;
        guard.closed_input_pause_key = previous_closed_pause.0;
        guard.closed_input_pause_id = previous_closed_pause.1;
        drop(guard);
        trace_load(&id, &session_id, "timeout");
        let _ = tx.send(super::internal_error(
            &id,
            &format!("prime-agent ACP session/load timed out after {timeout_ms} ms"),
        ));
    }
}

async fn handle_session_load_inner(
    id: Value,
    params: Value,
    session_id: &str,
    link: &Arc<DaemonLink>,
    state: &Arc<Mutex<DaemonAcpState>>,
    options: &DaemonAcpOptions,
    tx: FrameSink,
) {
    trace_load(&id, session_id, "reserve");
    if !reserve_session_slot(&id, state, &tx).await {
        return;
    }
    let params = types::NewSessionParams::parse(&params);
    trace_load(&id, session_id, "open");
    match open_saved_session(&id, session_id, &params, link, state, options).await {
        Ok((binding, history, install)) => {
            trace_load(&id, session_id, "admit");
            admit_session(
                id,
                params,
                binding,
                Some(history),
                Some(session_id),
                install,
                link,
                state,
                tx,
            )
            .await;
        }
        Err(error_response) => {
            let mut guard = state.lock().await;
            guard.session_new_in_flight = false;
            guard.pending_load_active_session_id = None;
            drop(guard);
            let _ = tx.send(error_response);
        }
    }
}

/// Check the requested MCP servers against the saved session's cwd, open
/// the session through the daemon's create (which reuses the live worker
/// already serving the file), attach it, and read its stored conversation.
/// Returns the session's binding and how `admit_session` installs the ACP
/// MCP servers; the connection rebinds once the admission succeeded.
/// `Err` is the request's error response.
/// True when the file is a session persisted under the agent's artifacts
/// tree, where RLM children live; the mirror attach binds only those.
fn is_mirror_artifacts_file(session_file: &Path) -> bool {
    session_file.is_file()
        && crate::paths::agent_dir()
            .ok()
            .and_then(|agent_dir| {
                crate::paths::sessions_dir(&agent_dir)
                    .ok()
                    .and_then(|sessions_dir| sessions_dir.parent().map(|p| p.to_path_buf()))
            })
            .is_some_and(|agent_root| {
                session_file.starts_with(agent_root.join("session-artifacts"))
            })
}

pub(super) async fn open_saved_session(
    id: &Value,
    session_id: &str,
    params: &types::NewSessionParams,
    link: &Arc<DaemonLink>,
    state: &Arc<Mutex<DaemonAcpState>>,
    options: &DaemonAcpOptions,
) -> Result<(DaemonBinding, Vec<Value>, super::daemon::McpInstall), Value> {
    let internal = |error: anyhow::Error| super::internal_error(id, &format!("{error:#}"));
    let bound = state.lock().await.binding.clone();
    trace_load(id, session_id, "catalog");
    let catalog = match saved_sessions(link, &bound.active_session_id, None, None).await {
        Ok(c) => c,
        Err(e) => {
            trace_load(id, session_id, "catalog_failed");
            return Err(internal(e));
        }
    };
    let sessions = catalog["sessions"].as_array();
    // None: no registry identity; Some(None): legacy entry; Some(Some): the
    // prior ACP connection's MCP owner was recorded for safe handoff.
    let mut registry_mcp_owner = None;
    let requested_id = sessions
        .into_iter()
        .flatten()
        .find(|row| row["id"].as_str() == Some(session_id));
    // bb resumes with the ACP session id from `session/new`, which is not the
    // runtime session id the catalog rows carry. Resolve it through the
    // cross-process registry before treating the id as unknown.
    let row: Option<Value> = if let Some(row) = requested_id {
        Some(row.clone())
    } else {
        // The registry lives in the bound session's session directory, the
        // same source the fork handler reads it from.
        let process_state = fetch_connection_state(link, &bound.active_session_id).await;
        let session_dir = process_state
            .as_ref()
            .and_then(|s| s.get("sessionDir"))
            .and_then(Value::as_str)
            .map(Path::new);
        let resolved = session_dir.and_then(|session_dir| {
            super::session_registry::resolve_session(session_dir, session_id)
        });
        // A connection bound to a session that has not persisted yet
        // reports no session dir (bb's mirror thread is created this way).
        // The mirror ACP id is registered in the default sessions dir, the
        // same registry `bb prime-agent attach` writes, so resolve there.
        let resolved = match resolved {
            Some(resolved) => Some(resolved),
            None => crate::paths::agent_dir()
                .ok()
                .and_then(|agent_dir| crate::paths::sessions_dir(&agent_dir).ok())
                .and_then(|session_dir| {
                    super::session_registry::resolve_session(&session_dir, session_id)
                }),
        };
        registry_mcp_owner = resolved
            .as_ref()
            .map(|resolved| resolved.entry.mcp_owner_id.clone());
        let runtime_session_id = resolved
            .as_ref()
            .and_then(|resolved| resolved.entry.runtime_session_id.clone());
        let catalog_row = sessions
            .into_iter()
            .flatten()
            .find(|row| row["id"].as_str() == runtime_session_id.as_deref());
        match (catalog_row, resolved) {
            (Some(row), _) => Some(row.clone()),
            // A registered session file the catalog page does not carry
            // (an RLM child persisted under session-artifacts, as the bb
            // mirror thread binds): the registry entry names the file and
            // the cwd, which is all the load needs. Scoped to the agent's
            // own artifacts tree and to the requesting workspace, so a
            // foreign client's registry id cannot pull another project's
            // session here.
            (None, Some(resolved)) => resolved
                .entry
                .session_file
                .as_deref()
                .filter(|file| is_mirror_artifacts_file(Path::new(file)))
                .filter(|_| match params.cwd.as_deref() {
                    // No requested cwd: the client sent no workspace to
                    // check against; the mirror flow always sends one.
                    None => true,
                    Some(requested) => super::same_cwd(
                        Path::new(requested),
                        Path::new(resolved.entry.cwd.as_str()),
                    ),
                })
                .map(|session_file| {
                    json!({
                        "id": resolved.entry.runtime_session_id.clone(),
                        "cwd": resolved.entry.cwd,
                        "path": session_file,
                    })
                }),
            (None, None) => None,
        }
    };
    let Some(row) = row else {
        trace_load(id, session_id, "not_found");
        return Err(jsonrpc::error_response(
            id,
            jsonrpc::INVALID_PARAMS,
            "Invalid params",
            Some(&json!({ "reason": format!("Unknown session: {session_id}") })),
        ));
    };
    let cwd = row["cwd"].as_str().unwrap_or_default();
    if let Err(e) = resolve_session_mcp_servers(id, &params.mcp_servers, Path::new(cwd)) {
        trace_load(id, session_id, "mcp_failed");
        return Err(e);
    }
    let mut create = options.create.clone();
    if let DaemonCommand::Create {
        session_path,
        no_session,
        lifecycle,
        config,
        ..
    } = &mut create
    {
        *session_path = row["path"].as_str().map(str::to_string);
        *no_session = None;
        *lifecycle = Some(DaemonSessionLifecycle::Resident);
        if let Some(config) = config.as_mut() {
            config["cwd"] = json!(cwd);
        }
    }
    // When the previous ACP process was killed (bb idle reap), its worker
    // may still hold the session-file lease. The create-reuse logic waits
    // up to 20 s for a stopping worker, but a live holder returns
    // `SessionAlreadyActive` with the holder's `active_session_id` in the
    // typed `error_info`. TS parity: reattach to the live holder instead of
    // trying to kill it — a live holder keeps the full session history, and
    // reattach streams the snapshot from the already-active session so the
    // load preserves it. Without this, session/load fails and the bridge
    // falls back to session/new (the "could not restore" split).
    trace_load(id, session_id, "create");
    let mut attempt = 0u32;
    let mut existing_holder = false;
    let mut last_error: String;
    let summary = loop {
        trace_load(id, session_id, "create");
        let response = match link.request(create.clone()).await {
            Ok(response) => response,
            Err(error) => return Err(internal(error)),
        };
        if response.success {
            break response.data.unwrap_or(Value::Null);
        }
        trace_load(id, session_id, "create_rejected");
        last_error = response.error.clone().unwrap_or_default();
        let holder_id = response.error_info.as_ref().and_then(|info| match info {
            DaemonErrorInfo::SessionAlreadyActive {
                active_session_id, ..
            } => active_session_id.clone(),
            _ => None,
        });
        match holder_id {
            Some(holder_id) if holder_id == bound.active_session_id => {
                // Self-hosted: this worker already hosts the target file.
                // Re-request the connection state as the summary.
                trace_load(id, session_id, "reuse");
                existing_holder = true;
                break fetch_connection_state(link, &bound.active_session_id)
                    .await
                    .unwrap_or(Value::Null);
            }
            Some(holder_id) => {
                // Foreign live holder: Create/reuse remains primary; Reattach
                // is the compatibility fallback. A failed reattach may be a
                // stale holder, so it enters the bounded recovery below.
                // Only reattach when the holder serves the loaded file: a
                // holder of another file (a mismatched registry id or an
                // unrelated live session) must fail the load instead of
                // silently switching to a foreign session.
                let serves_same_file = response
                    .error_info
                    .as_ref()
                    .and_then(|info| match info {
                        DaemonErrorInfo::SessionAlreadyActive { session_path, .. } => {
                            Some(session_path.clone())
                        }
                        _ => None,
                    })
                    .is_some_and(|session_path| {
                        let Some(loaded) = row["path"].as_str().map(Path::new) else {
                            return false;
                        };
                        match std::fs::canonicalize(loaded) {
                            Ok(loaded) => std::fs::canonicalize(&session_path)
                                .map(|holder| holder == loaded)
                                .unwrap_or(false),
                            Err(_) => Path::new(&session_path) == loaded,
                        }
                    });
                if !serves_same_file {
                    trace_load(id, session_id, "foreign_file_holder");
                } else {
                    trace_load(id, session_id, "reattach_compatibility_fallback");
                    let reattach = link
                        .request(DaemonCommand::Reattach {
                            id: None,
                            active_session_id: bound.active_session_id.clone(),
                            target_active_session_id: holder_id.clone(),
                            client_id: None,
                            capabilities: None,
                            resume_cursor: None,
                            telemetry_disabled: None,
                            recovery_config: None,
                            env: None,
                            launch_env: None,
                            rest: Map::default(),
                        })
                        .await;
                    match reattach {
                        Ok(response) if response.success => {
                            if let Some(summary) = response.data.filter(|data| {
                                data.get("sessionId").and_then(Value::as_str).is_some()
                            }) {
                                existing_holder = true;
                                break summary;
                            }
                            let summary = fetch_connection_state(link, &holder_id)
                                .await
                                .unwrap_or(Value::Null);
                            if summary.get("sessionId").and_then(Value::as_str).is_none() {
                                return Err(internal(anyhow::anyhow!(
                                    "reattached holder returned no runtime session identity"
                                )));
                            }
                            existing_holder = true;
                            break summary;
                        }
                        Ok(response) => {
                            last_error = response.error.unwrap_or_else(|| {
                                "reattach to the previous session holder failed".to_string()
                            });
                        }
                        Err(error) => last_error = error.to_string(),
                    }
                    trace_load(id, session_id, "reattach_failed");
                }
            }
            None => trace_load(id, session_id, "create_failed_untyped"),
        }

        // A dead ACP process can leave an orphan lease even when the error is
        // untyped. Match the old fork recovery: sweep once, retry, then target
        // only an unattended holder and retry once more. No retry sleeps: the
        // surrounding session/load deadline bounds all three attempts.
        match attempt {
            0 => {
                trace_load(id, session_id, "orphan_sweep");
                let _ = link
                    .request(DaemonCommand::TriggerOrphanSweep {
                        id: None,
                        rest: Map::default(),
                    })
                    .await;
            }
            1 => {
                trace_load(id, session_id, "passivate_stale_holder");
                let _ = link
                    .request(DaemonCommand::PassivateFileHolder {
                        id: None,
                        session_path: row["path"].as_str().map(str::to_string),
                        rest: Map::default(),
                    })
                    .await;
            }
            _ => return Err(internal(anyhow::anyhow!(last_error))),
        }
        attempt += 1;
    };
    let active_session_id = summary_str(&summary, "activeSessionId");
    // A typed Create/Reattach proof (`existing_holder`) shows the live
    // resident serves this runtime; a registry-resolved load then installs
    // under adoption semantics and never trusts the (possibly stale or
    // lost) recorded owner as a replacement owner. Without the proof the
    // recorded owner still fences the handoff, like v0.10.7.
    let mcp_adopt = registry_mcp_owner.is_some() && existing_holder;
    let mcp_owner_id = match registry_mcp_owner {
        Some(Some(owner)) => {
            trace_load(id, session_id, "mcp_owner_handoff");
            owner
        }
        Some(None) if existing_holder => {
            // Upgrade path: the registry predates owner handoff, but typed
            // Create/Reattach proved this is the existing resident. Install
            // under the connection's own owner with adoption semantics: an
            // equal foreign config is attached non-owning, a competing one
            // is rejected instead of silently replaced.
            trace_load(id, session_id, "mcp_legacy_adopt");
            bound.mcp_owner_id.clone()
        }
        _ => bound.mcp_owner_id.clone(),
    };
    let install = if mcp_adopt {
        super::daemon::McpInstall::Adopt
    } else {
        super::daemon::McpInstall::Replace
    };
    // Loading the session this connection already hosts keeps the binding.
    if active_session_id == bound.active_session_id {
        let history = fetch_history(link, &active_session_id)
            .await
            .map_err(internal)?;
        let mut resumed = bound;
        resumed.mcp_owner_id = mcp_owner_id;
        return Ok((resumed, history, install));
    }
    let mut loaded = DaemonBinding {
        active_session_id,
        session_id: summary_str(&summary, "sessionId"),
        cwd: PathBuf::from(summary_str(&summary, "cwd")),
        client_owned: false,
        mcp_owner_id,
        mcp_lease_id: uuid::Uuid::new_v4().to_string(),
    };
    {
        let mut guard = state.lock().await;
        guard.pending_load_active_session_id = Some(loaded.active_session_id.clone());
        guard.pending_load_mcp_owner_id = Some(loaded.mcp_owner_id.clone());
        guard.pending_load_mcp_lease_id = Some(loaded.mcp_lease_id.clone());
        guard.pending_load_mcp_adopt = install == super::daemon::McpInstall::Adopt;
    }
    trace_load(id, session_id, "attach");
    if let Err(error) = attach_daemon_session(link, &loaded.active_session_id).await {
        trace_load(id, session_id, "attach_failed");
        cleanup_failed_pending_load(link, state, &loaded.active_session_id, true).await;
        return Err(internal(error));
    }
    let live_loaded_id = state
        .lock()
        .await
        .pending_load_active_session_id
        .clone()
        .unwrap_or_else(|| loaded.active_session_id.clone());
    match fetch_history(link, &live_loaded_id).await {
        Ok(history) => {
            if let Some(current) = state.lock().await.pending_load_active_session_id.clone() {
                loaded.active_session_id = current;
            }
            Ok((loaded, history, install))
        }
        Err(error) => {
            trace_load(id, session_id, "history_failed");
            cleanup_failed_pending_load(link, state, &loaded.active_session_id, false).await;
            Err(internal(error))
        }
    }
}

/// Wait for any in-flight (including chained B -> C) re-host attaches for a
/// failed `session/load` while keeping `pending_load_active_session_id` tracked
/// so concurrent `session_binding` frames keep updating it, then clear the slot
/// and detach the settled worker unless it is the connection's live bound
/// worker (or, when `skip_if_unchanged`, the initial unattached worker).
pub(super) async fn cleanup_failed_pending_load(
    link: &Arc<DaemonLink>,
    state: &Arc<Mutex<DaemonAcpState>>,
    initial_active_session_id: &str,
    skip_if_unchanged: bool,
) {
    loop {
        let Some((detached, ())) = resolve_attached_daemon_session(state, |guard| {
            let current = guard
                .pending_load_active_session_id
                .clone()
                .unwrap_or_else(|| initial_active_session_id.to_string());
            if (skip_if_unchanged && current == initial_active_session_id)
                || current == guard.binding.active_session_id
            {
                guard.pending_load_active_session_id = None;
                guard.pending_load_mcp_owner_id = None;
                guard.pending_load_mcp_lease_id = None;
                guard.pending_load_mcp_adopt = false;
                guard.pending_load_mcp_adopt = false;
                return None;
            }
            // Keep `pending_load_active_session_id` tracked across `detach`
            // so any concurrent supersede (`B -> C`) while detaching is
            // observed on re-check rather than dropped.
            Some((current, ()))
        })
        .await
        else {
            return;
        };
        detach_daemon_session(link, &detached).await;
        let mut guard = state.lock().await;
        let unchanged = guard
            .pending_load_active_session_id
            .as_deref()
            .is_none_or(|id| id == detached);
        if unchanged {
            guard.pending_load_active_session_id = None;
            guard.pending_load_mcp_owner_id = None;
            guard.pending_load_mcp_lease_id = None;
            guard.pending_load_mcp_adopt = false;
            return;
        }
    }
}

/// The session's stored conversation (`get_messages`).
#[allow(dead_code)] // only called by the superseded open_saved_session above
async fn fetch_history(
    link: &Arc<DaemonLink>,
    active_session_id: &str,
) -> anyhow::Result<Vec<Value>> {
    let response = link
        .request(DaemonCommand::GetMessages {
            id: None,
            active_session_id: active_session_id.to_string(),
            page: None,
            capabilities: None,
            rest: Map::default(),
        })
        .await?;
    if !response.success {
        anyhow::bail!(response
            .error
            .unwrap_or_else(|| "unknown error".to_string()));
    }
    Ok(response
        .data
        .and_then(|data| data.get("messages").and_then(Value::as_array).cloned())
        .unwrap_or_default())
}

/// The stored conversation as `session/update`s, in order. User text is
/// a `user_message_chunk`; assistant and tool-result messages go through
/// the live event mapping as the events their live turn streamed.
#[allow(dead_code)] // test-only helper for fetch_history's update stream
pub(super) fn history_updates(
    messages: &[Value],
    mapping: &mut WireMappingState,
) -> Vec<AcpSessionUpdate> {
    let mut updates = Vec::new();
    for message in messages {
        let events = match message["role"].as_str() {
            Some("user") => {
                let text =
                    serde_json::from_value::<pa_types::ai::UserContent>(message["content"].clone())
                        .map(|content| content.text())
                        .unwrap_or_default();
                if !text.is_empty() {
                    updates.push(AcpSessionUpdate::UserMessageChunk {
                        content: TextBlock::new(text),
                    });
                }
                continue;
            }
            Some("assistant") => assistant_events(message),
            Some("toolResult") => vec![json!({
                "type": "tool_execution_end",
                "toolCallId": message["toolCallId"],
                "result": { "content": message["content"], "details": message["details"] },
                "isError": message["isError"],
            })],
            _ => continue,
        };
        for event in &events {
            updates.extend(wire_updates(event, mapping));
        }
    }
    updates
}

/// The live events of one stored assistant message: its text and thinking
/// as deltas, then a tool start per tool call.
#[allow(dead_code)] // only called by the superseded fetch_history above
fn assistant_events(message: &Value) -> Vec<Value> {
    let role = json!({ "role": "assistant" });
    let blocks = message["content"].as_array().map_or(&[][..], Vec::as_slice);
    let mut events = vec![json!({ "type": "message_start", "message": role })];
    for block in blocks {
        let delta = match block["type"].as_str() {
            Some("text") => json!({ "type": "text_delta", "delta": block["text"] }),
            Some("thinking") => json!({ "type": "thinking_delta", "delta": block["thinking"] }),
            _ => continue,
        };
        events.push(json!({
            "type": "message_update",
            "message": role,
            "assistantMessageEvent": delta,
        }));
    }
    events.push(json!({ "type": "message_end", "message": role }));
    for block in blocks.iter().filter(|block| block["type"] == "toolCall") {
        events.push(json!({
            "type": "tool_execution_start",
            "toolCallId": block["id"],
            "toolName": block["name"],
            "args": block["arguments"],
        }));
    }
    events
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn history_replays_user_text_assistant_output_and_settled_tool_calls_in_order() {
        let messages = vec![
            json!({ "role": "user", "content": [{ "type": "text", "text": "Run it." }], "timestamp": 1 }),
            json!({
                "role": "assistant",
                "content": [
                    { "type": "thinking", "thinking": "plan" },
                    { "type": "text", "text": "Running." },
                    { "type": "toolCall", "id": "call-1", "name": "python_repl", "arguments": { "code": "1+1" } },
                ],
                "timestamp": 2,
            }),
            json!({
                "role": "toolResult",
                "toolCallId": "call-1",
                "toolName": "python_repl",
                "content": [{ "type": "text", "text": "2" }],
                "isError": false,
                "timestamp": 3,
            }),
            json!({ "role": "compactionSummary", "summary": "s", "tokensBefore": 1, "timestamp": 4 }),
        ];
        let updates: Vec<Value> = history_updates(&messages, &mut WireMappingState::default())
            .iter()
            .map(AcpSessionUpdate::to_bare_value)
            .collect();
        let kinds: Vec<&str> = updates
            .iter()
            .map(|update| update["sessionUpdate"].as_str().unwrap())
            .collect();
        assert_eq!(
            kinds,
            [
                "user_message_chunk",
                "agent_thought_chunk",
                "agent_message_chunk",
                "tool_call",
                "tool_call_update",
            ]
        );
        assert_eq!(updates[0]["content"]["text"], "Run it.");
        assert_eq!(updates[1]["messageId"], updates[2]["messageId"]);
        assert_eq!(updates[2]["content"]["text"], "Running.");
        assert_eq!(updates[3]["toolCallId"], "call-1");
        assert_eq!(updates[3]["rawInput"], json!({ "code": "1+1" }));
        assert_eq!(updates[4]["status"], "completed");
        assert_eq!(updates[4]["content"][0]["content"]["text"], "2");
    }
}
