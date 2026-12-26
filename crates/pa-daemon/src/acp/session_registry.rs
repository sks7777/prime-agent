//! Cross-process ACP session registry.
//!
//! bb forks/resumes an ACP provider by spawning a fresh agent process and
//! sending it `session/fork` or `session/load` with the source session's
//! ACP id, so the forked process must be able to map that id back to a
//! session file on disk. ACP session ids are per-process random UUIDs, so
//! `session/new` publishes `{ACP sessionId -> runtime session id + session
//! file}` into a small JSON registry inside the session directory; the fork
//! and load handlers read it back. The source and fork processes share the
//! session directory because bb reuses the source thread's environment.

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::time::{SystemTime, UNIX_EPOCH};

use crate::session_store::session_file_name;

use serde::{Deserialize, Serialize};

/// The registry file name, placed inside the session directory.
const ACP_SESSION_REGISTRY_FILENAME: &str = "acp-session-registry.json";
/// Entries older than this are pruned on every read/write (7 days).
const ACP_SESSION_REGISTRY_MAX_AGE_MS: u64 = 30 * 24 * 60 * 60 * 1000;

/// One registered ACP session: the protocol-level id (registry map key),
/// the runtime session id, the session file at registration time, the cwd,
/// and the creation timestamp.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct AcpSessionRegistryEntry {
    /// The runtime session id; `None` before the first persist.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub runtime_session_id: Option<String>,
    /// Session file path at registration time; `None` before the first persist.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub session_file: Option<String>,
    /// ACP connection that owns this session's MCP configuration. Missing in
    /// registries written before the cross-process ownership handoff.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub mcp_owner_id: Option<String>,
    pub cwd: String,
    pub created_at: u64,
}

/// The registry map: `{ ACP sessionId -> entry }`.
type AcpSessionRegistry = HashMap<String, AcpSessionRegistryEntry>;

/// The registry file path inside `session_dir`.
fn registry_path(session_dir: &Path) -> PathBuf {
    session_dir.join(ACP_SESSION_REGISTRY_FILENAME)
}

/// Current time in milliseconds since the UNIX epoch.
fn now_millis() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis() as u64)
        .unwrap_or_default()
}

/// Read the registry from disk; an empty map on any failure (missing file,
/// invalid JSON, non-object).
fn read_registry(session_dir: &Path) -> AcpSessionRegistry {
    let path = registry_path(session_dir);
    let read_once = || -> Option<AcpSessionRegistry> {
        let content = std::fs::read_to_string(&path).ok()?;
        if content.is_empty() {
            return None;
        }
        serde_json::from_str::<AcpSessionRegistry>(&content).ok()
    };
    // Retry once after a brief delay to handle a concurrent atomic rename.
    if let Some(registry) = read_once() {
        return registry;
    }
    std::thread::sleep(std::time::Duration::from_millis(10));
    read_once().unwrap_or_default()
}

/// Write the registry to disk as pretty-printed JSON; best-effort (a
/// failed write only degrades fork/load support).
fn write_registry(session_dir: &Path, registry: &AcpSessionRegistry) {
    let _ = std::fs::create_dir_all(session_dir);
    let path = registry_path(session_dir);
    let mut content = serde_json::to_string_pretty(registry).unwrap_or_default();
    content.push('\n');
    // Atomic write: write to a temp file, then rename. This prevents
    // concurrent readers from seeing a partially-written (empty) file.
    let temp = path.with_extension("json.tmp");
    if std::fs::write(&temp, &content).is_ok() {
        let _ = std::fs::rename(&temp, &path);
    }
}

/// Drop entries older than the max age.
fn prune_registry(registry: &mut AcpSessionRegistry, now: u64) {
    registry
        .retain(|_, entry| now.saturating_sub(entry.created_at) <= ACP_SESSION_REGISTRY_MAX_AGE_MS);
}

/// Register or update one ACP session in the registry.
///
/// Best-effort: a failed write only degrades fork/load support for this
/// session; `session/new` must not fail because of it.
pub fn register_session(
    session_dir: &Path,
    session_id: &str,
    runtime_session_id: Option<String>,
    session_file: Option<String>,
    cwd: &str,
) {
    let mut registry = read_registry(session_dir);
    prune_registry(&mut registry, now_millis());
    registry.insert(
        session_id.to_string(),
        AcpSessionRegistryEntry {
            runtime_session_id,
            session_file,
            mcp_owner_id: None,
            cwd: cwd.to_string(),
            created_at: now_millis(),
        },
    );
    write_registry(session_dir, &registry);
}

/// Record one successful session admission in a single read-modify-write:
/// register the ACP id (unless a live entry already exists) and record the
/// connection's MCP owner.
///
/// An existing entry whose recorded session file still exists is kept, so
/// a repeated `session/new` (e.g. bb reconnecting) cannot overwrite a valid
/// entry with a stale one; only its owner is refreshed when it changed.
/// The registry is written at most once, and only when something changed.
pub fn register_admission(
    session_dir: &Path,
    session_id: &str,
    runtime_session_id: Option<String>,
    session_file: Option<String>,
    cwd: &str,
    mcp_owner_id: &str,
) {
    let mut registry = read_registry(session_dir);
    prune_registry(&mut registry, now_millis());
    let owner = (!mcp_owner_id.is_empty()).then(|| mcp_owner_id.to_string());
    let mut changed = false;
    match registry.get(session_id) {
        Some(existing)
            if existing
                .session_file
                .as_deref()
                .is_some_and(|file_path| PathBuf::from(file_path).exists()) =>
        {
            // An empty owner must not erase a recorded handoff: the legacy
            // record_mcp_owner skipped empty owners, and clearing the
            // recorded owner makes a later loader treat the session as
            // unowned instead of reusing the incumbent's MCP owner.
            if owner.is_some() && existing.mcp_owner_id != owner {
                if let Some(entry) = registry.get_mut(session_id) {
                    entry.mcp_owner_id = owner;
                }
                changed = true;
            }
        }
        _ => {
            registry.insert(
                session_id.to_string(),
                AcpSessionRegistryEntry {
                    runtime_session_id,
                    session_file,
                    mcp_owner_id: owner,
                    cwd: cwd.to_string(),
                    created_at: now_millis(),
                },
            );
            changed = true;
        }
    }
    if changed {
        write_registry(session_dir, &registry);
    }
}

/// Search the registry for an entry whose `cwd` matches `cwd` and whose
/// `session_file` (if recorded) still exists on disk, or whose
/// `runtime_session_id` resolves to a file via a directory scan.
///
/// Used by `session/new` to make reconnections idempotent: when bb
/// reconnects with the same cwd, the existing session is reused instead
/// of creating a new one.
#[must_use]

/// A session file path that exists and parses into a header this build
/// reads (`None` versions are v1 files). Guards the cwd-reuse adoption:
/// a same-id file from an incompatible schema must not be switched onto.
fn validated_session_file(path: &Path) -> Option<PathBuf> {
    let header = pa_core::session::manager::read_session_header(path)?;
    if header
        .version
        .is_some_and(|version| version > pa_core::session::CURRENT_SESSION_VERSION)
    {
        return None;
    }
    Some(path.to_path_buf())
}

/// Restore one runtime session file from the sessions archive (the
/// periodic sweep moves idle files there) into `session_dir`, mirroring
/// `resolve_session`'s archive fallback.
fn restore_archived_session_file(session_dir: &Path, runtime_session_id: &str) -> Option<PathBuf> {
    let archive_dir = session_dir.parent()?.join("sessions-archive");
    let archive_file = archive_dir.join(session_file_name(runtime_session_id));
    if !archive_file.is_file() {
        return None;
    }
    let dest = session_dir.join(session_file_name(runtime_session_id));
    if dest.exists() {
        return validated_session_file(&dest);
    }
    std::fs::rename(&archive_file, &dest).ok()?;
    validated_session_file(&dest)
}

/// The resolution result: the registered ACP session id (the registry map
/// key), the registry entry, and the resolved session file path (if one
/// exists on disk).
pub struct ResolvedSession {
    pub acp_session_id: String,
    pub entry: AcpSessionRegistryEntry,
    pub session_file: Option<PathBuf>,
}

/// Record the MCP owner after a session is admitted. An empty owner denotes
/// legacy adoption of an already-installed configuration and is not a handoff.
pub fn record_mcp_owner(session_dir: &Path, acp_session_id: &str, mcp_owner_id: &str) {
    if mcp_owner_id.is_empty() {
        return;
    }
    let mut registry = read_registry(session_dir);
    if let Some(entry) = registry.get_mut(acp_session_id) {
        entry.mcp_owner_id = Some(mcp_owner_id.to_string());
        write_registry(session_dir, &registry);
    }
}

/// Resolve a registered ACP session id to its session file.
///
/// Prefers the file recorded at registration time; falls back to scanning
/// the session directory for the runtime session id, which covers sessions
/// whose file only appeared after the first persist. Returns `None` when
/// the id is not in the registry.
pub fn resolve_session(session_dir: &Path, session_id: &str) -> Option<ResolvedSession> {
    let mut registry = read_registry(session_dir);
    prune_registry(&mut registry, now_millis());
    let entry = registry.get(session_id)?.clone();
    // Prefer the recorded file if it still exists and passes the
    // schema version guard.
    if let Some(file_path) = entry.session_file.as_deref() {
        let path = PathBuf::from(file_path);
        if let Some(validated) = validated_session_file(&path) {
            return Some(ResolvedSession {
                acp_session_id: session_id.to_string(),
                entry,
                session_file: Some(validated),
            });
        }
    }
    // Fall back to scanning the session directory for the runtime session id.
    if let Some(runtime_id) = entry.runtime_session_id.as_deref() {
        if let Some(found) = scan_session_dir(session_dir, runtime_id) {
            return Some(ResolvedSession {
                acp_session_id: session_id.to_string(),
                entry,
                session_file: Some(found),
            });
        }
        // The session may have been archived (moved to sessions-archive/ by
        // the daemon's periodic sweep). Restore it from the archive before
        // giving up.
        if let Some(restored) = restore_archived_session_file(session_dir, runtime_id) {
            return Some(ResolvedSession {
                acp_session_id: session_id.to_string(),
                entry,
                session_file: Some(restored),
            });
        }
    }
    Some(ResolvedSession {
        acp_session_id: session_id.to_string(),
        entry,
        session_file: None,
    })
}

/// Scan `session_dir` for a `.jsonl` file whose header session id matches
/// `runtime_session_id`. Returns the first match.
fn scan_session_dir(session_dir: &Path, runtime_session_id: &str) -> Option<PathBuf> {
    let Ok(entries) = std::fs::read_dir(session_dir) else {
        return None;
    };
    for entry in entries.flatten() {
        let path = entry.path();
        if path.extension().is_none_or(|ext| ext != "jsonl") {
            continue;
        }
        let Some(header) = pa_core::session::manager::read_session_header(&path) else {
            continue;
        };
        if header
            .version
            .is_some_and(|version| version > pa_core::session::CURRENT_SESSION_VERSION)
        {
            continue;
        }
        if header.id == runtime_session_id {
            return Some(path);
        }
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn write_read_resolve_round_trip() {
        let dir = tempfile::tempdir().unwrap();
        let session_dir = dir.path().join("sessions");
        std::fs::create_dir_all(&session_dir).unwrap();

        register_session(
            &session_dir,
            "acp-1",
            Some("runtime-1".to_string()),
            Some("/tmp/session-1.jsonl".to_string()),
            "/tmp",
        );
        // The recorded file doesn't exist; resolve falls back to a scan.
        let resolved = resolve_session(&session_dir, "acp-1");
        assert!(resolved.is_some());
        let resolved = resolved.unwrap();
        assert_eq!(resolved.entry.cwd, "/tmp");
        assert_eq!(
            resolved.entry.runtime_session_id.as_deref(),
            Some("runtime-1")
        );
        // No matching file on disk.
        assert!(resolved.session_file.is_none());
    }

    #[test]
    fn resolve_returns_none_for_unknown_session() {
        let dir = tempfile::tempdir().unwrap();
        assert!(resolve_session(dir.path(), "unknown").is_none());
    }

    #[test]
    fn prune_drops_expired_entries() {
        let dir = tempfile::tempdir().unwrap();
        let session_dir = dir.path().join("sessions");
        std::fs::create_dir_all(&session_dir).unwrap();

        // Insert an entry, then manually backdate it.
        register_session(&session_dir, "old-session", None, None, "/tmp");
        {
            let mut registry = read_registry(&session_dir);
            let entry = registry.get_mut("old-session").unwrap();
            entry.created_at = now_millis() - ACP_SESSION_REGISTRY_MAX_AGE_MS - 1000;
            write_registry(&session_dir, &registry);
        }
        // A subsequent read prunes the expired entry.
        assert!(resolve_session(&session_dir, "old-session").is_none());
    }

    #[test]
    fn register_updates_existing_entry() {
        let dir = tempfile::tempdir().unwrap();
        let session_dir = dir.path().join("sessions");
        std::fs::create_dir_all(&session_dir).unwrap();

        register_session(&session_dir, "acp-1", None, None, "/tmp");
        register_session(
            &session_dir,
            "acp-1",
            Some("runtime-1".to_string()),
            Some("/tmp/session-1.jsonl".to_string()),
            "/tmp",
        );
        let resolved = resolve_session(&session_dir, "acp-1").unwrap();
        assert_eq!(
            resolved.entry.runtime_session_id.as_deref(),
            Some("runtime-1")
        );
        assert_eq!(
            resolved.entry.session_file.as_deref(),
            Some("/tmp/session-1.jsonl")
        );
    }

    #[test]
    fn resolve_prefers_existing_recorded_file() {
        let dir = tempfile::tempdir().unwrap();
        let session_dir = dir.path().join("sessions");
        std::fs::create_dir_all(&session_dir).unwrap();

        // Create a real session file.
        let session_file = session_dir.join("real-session.jsonl");
        std::fs::write(
            &session_file,
            format!(
                "{{\"type\":\"session\",\"id\":\"runtime-1\",\"timestamp\":\"2026-09-20T00:00:00.000Z\",\"cwd\":\"{}\"}}\n",
                dir.path().to_string_lossy()
            ),
        )
        .unwrap();

        register_session(
            &session_dir,
            "acp-1",
            Some("runtime-1".to_string()),
            Some(session_file.to_string_lossy().to_string()),
            &dir.path().to_string_lossy(),
        );
        let resolved = resolve_session(&session_dir, "acp-1").unwrap();
        assert_eq!(resolved.session_file, Some(session_file));
    }

    #[test]
    fn resolve_falls_back_to_dir_scan_for_runtime_id() {
        let dir = tempfile::tempdir().unwrap();
        let session_dir = dir.path().join("sessions");
        std::fs::create_dir_all(&session_dir).unwrap();

        // Create a real session file with a known runtime id.
        let session_file = session_dir.join("discovered.jsonl");
        std::fs::write(
            &session_file,
            format!(
                "{{\"type\":\"session\",\"id\":\"runtime-42\",\"timestamp\":\"2026-09-20T00:00:00.000Z\",\"cwd\":\"{}\"}}\n",
                dir.path().to_string_lossy()
            ),
        )
        .unwrap();

        // Register without a session_file path — the scan should find it.
        register_session(
            &session_dir,
            "acp-1",
            Some("runtime-42".to_string()),
            None,
            &dir.path().to_string_lossy(),
        );
        let resolved = resolve_session(&session_dir, "acp-1").unwrap();
        assert_eq!(resolved.session_file, Some(session_file));
    }

    #[test]
    fn register_if_absent_preserves_existing_with_valid_file() {
        let dir = tempfile::tempdir().unwrap();
        let session_dir = dir.path().join("sessions");
        std::fs::create_dir_all(&session_dir).unwrap();

        let session_file = session_dir.join("existing.jsonl");
        std::fs::write(
            &session_file,
            format!(
                r#"{{"type":"session","id":"runtime-1","timestamp":"2026-09-20T00:00:00.000Z","cwd":"{}"}}"#,
                dir.path().to_string_lossy()
            ),
        )
        .unwrap();

        // Register the original entry with a valid session file.
        register_session(
            &session_dir,
            "acp-1",
            Some("runtime-1".to_string()),
            Some(session_file.to_string_lossy().to_string()),
            &dir.path().to_string_lossy(),
        );

        // Attempt to re-register with different runtime data — the live
        // entry is kept because its session file still exists.
        register_admission(
            &session_dir,
            "acp-1",
            Some("runtime-NEW".to_string()),
            Some("/tmp/other.jsonl".to_string()),
            &dir.path().to_string_lossy(),
            "",
        );

        // The original entry is preserved.
        let resolved = resolve_session(&session_dir, "acp-1").unwrap();
        assert_eq!(
            resolved.entry.runtime_session_id.as_deref(),
            Some("runtime-1")
        );
    }

    #[test]
    fn register_if_absent_overwrites_when_file_missing() {
        let dir = tempfile::tempdir().unwrap();
        let session_dir = dir.path().join("sessions");
        std::fs::create_dir_all(&session_dir).unwrap();

        // Register with a session_file that doesn't exist on disk.
        register_session(
            &session_dir,
            "acp-1",
            Some("runtime-1".to_string()),
            Some("/tmp/nonexistent.jsonl".to_string()),
            "/tmp",
        );

        // The entry is overwritten because its file is gone.
        register_admission(
            &session_dir,
            "acp-1",
            Some("runtime-2".to_string()),
            Some("/tmp/new.jsonl".to_string()),
            "/tmp",
            "",
        );

        let resolved = resolve_session(&session_dir, "acp-1").unwrap();
        assert_eq!(
            resolved.entry.runtime_session_id.as_deref(),
            Some("runtime-2")
        );
    }

    #[test]
    fn register_if_absent_inserts_new_entry() {
        let dir = tempfile::tempdir().unwrap();
        let session_dir = dir.path().join("sessions");
        std::fs::create_dir_all(&session_dir).unwrap();

        register_admission(
            &session_dir,
            "acp-1",
            Some("runtime-1".to_string()),
            Some("/tmp/session.jsonl".to_string()),
            "/tmp",
            "owner-1",
        );
        let entry = resolve_session(&session_dir, "acp-1").unwrap().entry;
        assert_eq!(entry.mcp_owner_id.as_deref(), Some("owner-1"));
    }

    #[test]
    fn register_admission_with_empty_owner_preserves_existing_owner() {
        let dir = tempfile::tempdir().unwrap();
        let session_dir = dir.path().join("sessions");
        std::fs::create_dir_all(&session_dir).unwrap();

        let session_file = session_dir.join("existing.jsonl");
        std::fs::write(&session_file, r#"{"type":"session","id":"runtime-1"}"#).unwrap();

        register_admission(
            &session_dir,
            "acp-1",
            Some("runtime-1".to_string()),
            Some(session_file.to_string_lossy().to_string()),
            &dir.path().to_string_lossy(),
            "recorded-owner",
        );
        // An empty owner must not erase the recorded handoff.
        register_admission(
            &session_dir,
            "acp-1",
            Some("runtime-NEW".to_string()),
            Some(session_file.to_string_lossy().to_string()),
            &dir.path().to_string_lossy(),
            "",
        );
        let entry = resolve_session(&session_dir, "acp-1").unwrap().entry;
        assert_eq!(entry.mcp_owner_id.as_deref(), Some("recorded-owner"));
    }
}
