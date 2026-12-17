pub mod chat;
pub mod identity;
pub mod media;
pub mod message;
pub mod protobuf;

use crate::config::{AppConfig, validated_chat_ids};
use crate::db::identity::IdentityIndex;
use anyhow::{Context, Result, bail};
use chrono::{DateTime, Utc};
use rusqlite::{Connection, OpenFlags};
use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::{Duration, SystemTime};
use tempfile::TempDir;

/// Apple Core Data epoch offset: 2001-01-01T00:00:00Z in Unix seconds.
pub const CORE_DATA_EPOCH_OFFSET: i64 = 978_307_200;

const SNAPSHOT_PREFIX_BASE: &str = "wa-mcp-snap-";
const MAX_SNAPSHOT_RETRIES: usize = 3;

/// Convert WhatsApp Core Data timestamp (seconds since 2001-01-01) to UTC DateTime.
pub fn core_data_to_datetime(ts: f64) -> Option<DateTime<Utc>> {
    if !ts.is_finite() || ts <= 0.0 {
        return None;
    }
    let unix_secs_f = ts + (CORE_DATA_EPOCH_OFFSET as f64);
    let secs = unix_secs_f.floor() as i64;
    let nanos = ((unix_secs_f - unix_secs_f.floor()) * 1_000_000_000.0).round() as u32;
    DateTime::from_timestamp(secs, nanos.min(999_999_999))
}

/// Convert a UTC DateTime to WhatsApp Core Data timestamp (seconds since 2001-01-01).
pub fn datetime_to_core_data(dt: DateTime<Utc>) -> f64 {
    (dt.timestamp() - CORE_DATA_EPOCH_OFFSET) as f64
        + (dt.timestamp_subsec_nanos() as f64 / 1_000_000_000.0)
}

/// Sweep stale `wa-mcp-snap-<pid>-*` directories in the OS temp dir whose owning PID is no longer running.
pub fn cleanup_stale_snapshots() {
    let tmp = std::env::temp_dir();
    let Ok(entries) = std::fs::read_dir(&tmp) else {
        return;
    };
    let my_pid = std::process::id();

    for entry in entries.flatten() {
        let name = entry.file_name();
        let Some(name_str) = name.to_str() else {
            continue;
        };
        let Some(rest) = name_str.strip_prefix(SNAPSHOT_PREFIX_BASE) else {
            continue;
        };
        let Some(pid_part) = rest.split('-').next() else {
            continue;
        };
        let Ok(pid) = pid_part.parse::<u32>() else {
            continue;
        };
        if pid == my_pid {
            continue;
        }
        if !is_pid_alive(pid) {
            let path = entry.path();
            if path.is_dir() {
                if let Err(e) = std::fs::remove_dir_all(&path) {
                    tracing::debug!(path = %path.display(), error = %e, "Failed to remove stale snapshot dir");
                } else {
                    tracing::info!(path = %path.display(), "Cleaned up stale snapshot directory from dead process");
                }
            }
        }
    }
}

fn is_pid_alive(pid: u32) -> bool {
    #[cfg(unix)]
    {
        std::process::Command::new("kill")
            .args(["-0", &pid.to_string()])
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .status()
            .is_ok_and(|s| s.success())
    }
    #[cfg(not(unix))]
    {
        let _ = pid;
        false
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct FileStamp {
    mtime: SystemTime,
    #[cfg(unix)]
    inode: u64,
    #[cfg(unix)]
    changed: (i64, i64),
    len: u64,
}

#[derive(Debug, Clone, PartialEq, Eq, Default)]
struct DbFingerprint {
    stamps: Vec<(String, Option<FileStamp>)>,
}

/// Unified session access policy built for every snapshot.
/// Enforces:
/// - `ZSESSIONTYPE IN (0, 1)` (only DM and group chats, never broadcasts)
/// - `COALESCE(ZREMOVED, 0) = 0 AND COALESCE(ZHIDDEN, 0) = 0`
/// - Optional `config.whatsapp.allowed_chats` allowlist (exact JIDs only)
#[derive(Debug, Clone, Default)]
pub struct SessionAccessPolicy {
    /// Set of `ZWACHATSESSION.Z_PK` that are accessible to MCP tools.
    pub accessible_pks: HashSet<i64>,
    /// Set of lowercase `ZWACHATSESSION.ZCONTACTJID` that are accessible.
    pub accessible_jids: HashSet<String>,
    /// Number of non-broadcast chats hidden/removed or excluded by `allowed_chats`.
    pub excluded_sessions: usize,
    /// Whether an explicit `allowed_chats` allowlist is active.
    pub allowlist_active: bool,
}

impl SessionAccessPolicy {
    pub fn is_pk_allowed(&self, pk: i64) -> bool {
        self.accessible_pks.contains(&pk)
    }

    pub fn is_jid_allowed(&self, jid: &str) -> bool {
        self.accessible_jids
            .contains(&jid.trim().to_ascii_lowercase())
    }
}

struct SnapshotState {
    _temp_dir: TempDir,
    fingerprint: DbFingerprint,
    chat_db_copy: PathBuf,
    contacts_db_copy: Option<PathBuf>,
    lid_db_copy: Option<PathBuf>,
    identity: Arc<IdentityIndex>,
    access_policy: Arc<SessionAccessPolicy>,
    last_refreshed_at: DateTime<Utc>,
    allowed_chats: HashSet<String>,
    created_at: std::time::Instant,
}

/// Thread-safe, strictly read-only WhatsApp local store.
///
/// Never opens WhatsApp's live `.sqlite` files directly with SQLite. Instead, it watches
/// `.sqlite` / `-wal` mtime+size fingerprints lazily on demand, performs consistency-verified
/// snapshot copies into an isolated `0700` temp directory, holds each snapshot behind an `Arc`
/// so concurrent queries never observe a deleted temp dir, and executes all SQLite queries
/// with `PRAGMA query_only = ON`.
pub struct WhatsAppStore {
    pub data_dir: PathBuf,
    pub config: AppConfig,
    state: Mutex<Option<Arc<SnapshotState>>>,
}

impl WhatsAppStore {
    pub fn new(config: AppConfig) -> Result<Self> {
        let data_dir = config.whatsapp_data_dir()?;
        Ok(Self {
            data_dir,
            config,
            state: Mutex::new(None),
        })
    }

    pub fn with_data_dir(data_dir: PathBuf, config: AppConfig) -> Self {
        Self {
            data_dir,
            config,
            state: Mutex::new(None),
        }
    }

    /// Explicitly drop the cached snapshot state (removing its temp directory cleanly on shutdown).
    pub fn clear_snapshot(&self) {
        if let Ok(mut guard) = self.state.lock() {
            *guard = None;
        }
    }

    /// Execute a read-only closure while holding an `Arc<SnapshotState>` alive for the full query.
    pub fn with_snapshot<F, T>(&self, f: F) -> Result<T>
    where
        F: FnOnce(&SnapshotView) -> Result<T>,
    {
        self.with_snapshot_inner(false, f)
    }

    /// Only aggregate diagnostics may fall back to an older snapshot.
    pub fn status(&self) -> Result<chat::ServerStatusReport> {
        self.with_snapshot_inner(true, chat::get_status)
    }

    fn with_snapshot_inner<F, T>(&self, diagnostics: bool, f: F) -> Result<T>
    where
        F: FnOnce(&SnapshotView) -> Result<T>,
    {
        let allowed = validated_chat_ids(&self.config.whatsapp.allowed_chats)?;
        let snap: Arc<SnapshotState> = {
            let mut guard = self.state.lock().expect("snapshot mutex poisoned");
            if guard.as_ref().is_some_and(|s| s.allowed_chats != allowed) {
                *guard = None;
            }
            let current_fp = compute_fingerprint(&self.data_dir)?;

            let needs_refresh = match guard.as_ref() {
                None => true,
                Some(s) => s.fingerprint != current_fp,
            };

            if needs_refresh {
                match build_consistent_snapshot(
                    &self.data_dir,
                    &self.config.aliases,
                    &self.config.whatsapp.my_jids,
                    &allowed,
                ) {
                    Ok(new_state) => {
                        *guard = Some(Arc::new(new_state));
                    }
                    Err(err) => {
                        if guard
                            .as_ref()
                            .is_some_and(|s| s.created_at.elapsed() > Duration::from_secs(60))
                        {
                            *guard = None;
                        }
                        if diagnostics && let Some(prev) = guard.clone() {
                            drop(guard);
                            return self.run_with_state(&prev, true, Some(format!("{err:#}")), f);
                        }
                        return Err(err.context("Snapshot refresh failed; refusing to serve potentially stale WhatsApp data"));
                    }
                }
            }

            Arc::clone(guard.as_ref().expect("snapshot initialized"))
        };

        self.run_with_state(&snap, false, None, f)
    }

    fn run_with_state<F, T>(
        &self,
        snap: &Arc<SnapshotState>,
        stale_snapshot: bool,
        stale_reason: Option<String>,
        f: F,
    ) -> Result<T>
    where
        F: FnOnce(&SnapshotView) -> Result<T>,
    {
        // `snap` stays alive for the entire duration of `f`, keeping `_temp_dir` intact
        // even if another thread refreshes `self.state` concurrently.
        let chat_conn = open_snapshot_readonly(&snap.chat_db_copy)?;
        let contacts_conn = snap
            .contacts_db_copy
            .as_deref()
            .and_then(|p| open_snapshot_readonly(p).ok());
        let lid_conn = snap
            .lid_db_copy
            .as_deref()
            .and_then(|p| open_snapshot_readonly(p).ok());

        let view = SnapshotView {
            data_dir: &self.data_dir,
            chat: &chat_conn,
            contacts: contacts_conn.as_ref(),
            lid: lid_conn.as_ref(),
            identity: &snap.identity,
            access_policy: &snap.access_policy,
            last_refreshed_at: snap.last_refreshed_at,
            stale_snapshot,
            stale_reason,
        };
        f(&view)
    }

    /// Check basic container accessibility without copying everything.
    pub fn check_access(&self) -> Result<()> {
        let chat_db = self.data_dir.join("ChatStorage.sqlite");
        if !self.data_dir.exists() {
            bail!(
                "WhatsApp data directory not found: {}. Make sure native WhatsApp for macOS is installed.",
                self.data_dir.display()
            );
        }
        std::fs::read_dir(&self.data_dir).with_context(|| {
            format!(
                "Permission denied reading {}. Grant macOS Full Disk Access to this binary or terminal in System Settings -> Privacy & Security -> Full Disk Access.",
                self.data_dir.display()
            )
        })?;
        if !chat_db.exists() {
            bail!(
                "ChatStorage.sqlite not found in {}.",
                self.data_dir.display()
            );
        }
        Ok(())
    }
}

pub struct SnapshotView<'a> {
    pub data_dir: &'a Path,
    pub chat: &'a Connection,
    pub contacts: Option<&'a Connection>,
    pub lid: Option<&'a Connection>,
    pub identity: &'a IdentityIndex,
    pub access_policy: &'a SessionAccessPolicy,
    pub last_refreshed_at: DateTime<Utc>,
    pub stale_snapshot: bool,
    pub stale_reason: Option<String>,
}

fn compute_fingerprint(data_dir: &Path) -> Result<DbFingerprint> {
    #[cfg(unix)]
    use std::os::unix::fs::MetadataExt;
    let tracked = [
        "ChatStorage.sqlite",
        "ChatStorage.sqlite-wal",
        "ContactsV2.sqlite",
        "ContactsV2.sqlite-wal",
        "LID.sqlite",
        "LID.sqlite-wal",
    ];
    let stamps = tracked
        .iter()
        .map(|name| {
            let p = data_dir.join(name);
            let stamp = match std::fs::metadata(&p) {
                Ok(m) => Some(FileStamp {
                    mtime: m.modified()?,
                    len: m.len(),
                    #[cfg(unix)]
                    inode: m.ino(),
                    #[cfg(unix)]
                    changed: (m.ctime(), m.ctime_nsec()),
                }),
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => None,
                Err(e) => return Err(e).with_context(|| format!("Cannot inspect {}", p.display())),
            };
            Ok(((*name).to_string(), stamp))
        })
        .collect::<Result<_>>()?;
    Ok(DbFingerprint { stamps })
}

fn build_consistent_snapshot(
    data_dir: &Path,
    aliases: &HashMap<String, String>,
    my_jids: &[String],
    allowed_chats: &HashSet<String>,
) -> Result<SnapshotState> {
    let mut last_err: Option<anyhow::Error> = None;

    for attempt in 1..=MAX_SNAPSHOT_RETRIES {
        let fp_before = compute_fingerprint(data_dir)?;
        match try_build_snapshot_once(data_dir, &fp_before, aliases, my_jids, allowed_chats) {
            Ok(state) => {
                let fp_after = compute_fingerprint(data_dir)?;
                if fp_before == fp_after {
                    return Ok(state);
                }
                tracing::debug!(
                    attempt,
                    "WhatsApp SQLite files changed mid-snapshot; retrying for consistent copy"
                );
                last_err = Some(anyhow::anyhow!(
                    "WhatsApp SQLite files changed concurrently during snapshot copy"
                ));
            }
            Err(e) => {
                tracing::debug!(attempt, error = %format!("{e:#}"), "Snapshot attempt failed");
                last_err = Some(e);
            }
        }
        if attempt < MAX_SNAPSHOT_RETRIES {
            std::thread::sleep(Duration::from_millis(50 * attempt as u64));
        }
    }

    Err(last_err.unwrap_or_else(|| anyhow::anyhow!("Failed to build consistent SQLite snapshot")))
}

fn try_build_snapshot_once(
    data_dir: &Path,
    fingerprint: &DbFingerprint,
    aliases: &HashMap<String, String>,
    my_jids: &[String],
    allowed_chats: &HashSet<String>,
) -> Result<SnapshotState> {
    let pid_prefix = format!("{SNAPSHOT_PREFIX_BASE}{}-", std::process::id());
    let temp_dir = tempfile::Builder::new()
        .prefix(&pid_prefix)
        .tempdir()
        .context("Failed to create temporary snapshot directory")?;

    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(temp_dir.path(), std::fs::Permissions::from_mode(0o700))
            .context("Failed to set 0700 permissions on snapshot directory")?;
    }

    let temp_path = temp_dir.path();

    let chat_db_copy = copy_sqlite_bundle(data_dir, temp_path, "ChatStorage.sqlite", true)?
        .context("ChatStorage.sqlite does not exist in WhatsApp data directory")?;
    let contacts_db_copy = copy_sqlite_bundle(data_dir, temp_path, "ContactsV2.sqlite", false)?;
    let lid_db_copy = copy_sqlite_bundle(data_dir, temp_path, "LID.sqlite", false)?;

    // Open copied snapshots with read-only enforcement & verify SQLite readability/integrity
    let chat_conn = open_snapshot_readonly(&chat_db_copy)?;
    verify_sqlite_integrity(&chat_conn, "ChatStorage.sqlite")?;

    let contacts_conn = match contacts_db_copy.as_deref() {
        Some(p) => {
            let c = open_snapshot_readonly(p)?;
            verify_sqlite_integrity(&c, "ContactsV2.sqlite")?;
            Some(c)
        }
        None => None,
    };
    let lid_conn = match lid_db_copy.as_deref() {
        Some(p) => {
            let c = open_snapshot_readonly(p)?;
            verify_sqlite_integrity(&c, "LID.sqlite")?;
            Some(c)
        }
        None => None,
    };

    let access_policy = Arc::new(build_session_access_policy(&chat_conn, allowed_chats)?);
    let identity = Arc::new(IdentityIndex::build(
        &chat_conn,
        contacts_conn.as_ref(),
        lid_conn.as_ref(),
        aliases,
        my_jids,
        &access_policy,
    ));

    Ok(SnapshotState {
        _temp_dir: temp_dir,
        fingerprint: fingerprint.clone(),
        chat_db_copy,
        contacts_db_copy,
        lid_db_copy,
        identity,
        access_policy,
        last_refreshed_at: Utc::now(),
        allowed_chats: allowed_chats.clone(),
        created_at: std::time::Instant::now(),
    })
}

fn build_session_access_policy(
    chat_conn: &Connection,
    allowed_chats: &HashSet<String>,
) -> Result<SessionAccessPolicy> {
    let mut policy = SessionAccessPolicy {
        allowlist_active: !allowed_chats.is_empty(),
        ..Default::default()
    };
    let mut stmt = chat_conn.prepare(
        "SELECT Z_PK, ZCONTACTJID, COALESCE(ZREMOVED, 0), COALESCE(ZHIDDEN, 0)
         FROM ZWACHATSESSION WHERE ZSESSIONTYPE IN (0, 1)",
    )?;
    let mut rows = stmt.query([])?;
    while let Some(row) = rows.next()? {
        let jid = row
            .get::<_, Option<String>>(1)?
            .unwrap_or_default()
            .trim()
            .to_ascii_lowercase();
        if jid.is_empty()
            || row.get::<_, i64>(2)? != 0
            || row.get::<_, i64>(3)? != 0
            || (policy.allowlist_active && !allowed_chats.contains(&jid))
        {
            policy.excluded_sessions += 1;
            continue;
        }
        policy.accessible_pks.insert(row.get(0)?);
        policy.accessible_jids.insert(jid);
    }

    Ok(policy)
}

/// Copy `<name>`, `<name>-wal`, and `<name>-shm` into the isolated temp directory,
/// materialize WAL into our private copy, and verify checkpoint completion.
fn copy_sqlite_bundle(
    src_dir: &Path,
    dst_dir: &Path,
    filename: &str,
    required: bool,
) -> Result<Option<PathBuf>> {
    let src_main = src_dir.join(filename);
    if !src_main.try_exists()? {
        if required {
            bail!("Required SQLite database not found: {}", src_main.display());
        }
        return Ok(None);
    }

    let dst_main = dst_dir.join(filename);
    std::fs::copy(&src_main, &dst_main).with_context(|| {
        format!(
            "Failed to snapshot {} (check macOS Full Disk Access permissions)",
            src_main.display()
        )
    })?;

    let src_wal = src_dir.join(format!("{filename}-wal"));
    let dst_wal = dst_dir.join(format!("{filename}-wal"));
    let mut copied_wal = false;
    if src_wal.try_exists()? {
        std::fs::copy(&src_wal, &dst_wal)
            .with_context(|| format!("Failed to snapshot WAL sidecar {}", src_wal.display()))?;
        copied_wal = true;
    }

    let src_shm = src_dir.join(format!("{filename}-shm"));
    if src_shm.exists() {
        let dst_shm = dst_dir.join(format!("{filename}-shm"));
        // -shm can be recreated by SQLite during WAL recovery, so ignore benign disappearance
        let _ = std::fs::copy(&src_shm, &dst_shm);
    }

    if copied_wal {
        let conn = Connection::open_with_flags(
            &dst_main,
            OpenFlags::SQLITE_OPEN_READ_WRITE | OpenFlags::SQLITE_OPEN_NO_MUTEX,
        )
        .with_context(|| {
            format!("Failed to open private snapshot copy for WAL recovery: {filename}")
        })?;
        let (busy, _log, _checkpointed): (i64, i64, i64) = conn
            .query_row("PRAGMA wal_checkpoint(TRUNCATE);", [], |r| {
                Ok((r.get(0)?, r.get(1)?, r.get(2)?))
            })
            .with_context(|| format!("WAL checkpoint failed on snapshot copy: {filename}"))?;
        if busy != 0 {
            bail!("WAL checkpoint reported busy={busy} on private snapshot copy: {filename}");
        }
    }

    Ok(Some(dst_main))
}

fn verify_sqlite_integrity(conn: &Connection, name: &str) -> Result<()> {
    let check: String = conn
        .query_row("PRAGMA quick_check(1);", [], |r| r.get(0))
        .with_context(|| format!("PRAGMA quick_check failed on snapshot {name}"))?;
    if !check.eq_ignore_ascii_case("ok") {
        bail!("SQLite snapshot {name} failed integrity quick_check: {check}");
    }
    Ok(())
}

fn open_snapshot_readonly(path: &Path) -> Result<Connection> {
    let conn = Connection::open_with_flags(
        path,
        OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_NO_MUTEX,
    )
    .with_context(|| format!("Failed to open snapshot SQLite DB: {}", path.display()))?;
    conn.execute_batch("PRAGMA query_only = ON;")
        .context("Failed to enforce PRAGMA query_only = ON")?;
    Ok(conn)
}
