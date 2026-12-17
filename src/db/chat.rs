use crate::db::identity::{ResolvedIdentity, is_person_jid, normalize_key};
use crate::db::media::{MediaCacheStatus, classify_media_cache, message_type_name};
use crate::db::{SnapshotView, core_data_to_datetime};
use anyhow::{Context, Result, bail};
use serde::Serialize;
use std::collections::{BTreeMap, HashSet};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ChatFilter {
    All,
    Unread,
    Groups,
    Dm,
}

impl ChatFilter {
    pub fn parse(raw: Option<&str>) -> Self {
        match raw.map(|s| s.trim().to_ascii_lowercase()).as_deref() {
            Some("unread") => Self::Unread,
            Some("groups") | Some("group") => Self::Groups,
            Some("dm") | Some("direct") | Some("private") => Self::Dm,
            _ => Self::All,
        }
    }
}

#[derive(Debug, Clone, Serialize)]
pub struct ChatSummary {
    pub chat_id: String,
    pub session_pk: i64,
    pub name: String,
    pub chat_type: String,
    pub unread_count: i64,
    pub archived: bool,
    pub message_count: i64,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub last_message_at: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub last_message_preview: Option<String>,
}

#[derive(Debug, Clone, Serialize)]
pub struct GroupMemberInfo {
    #[serde(flatten)]
    pub identity: ResolvedIdentity,
    pub is_admin: bool,
    pub is_active: bool,
}

#[derive(Debug, Clone, Serialize)]
pub struct MediaTypeCoverage {
    pub total: usize,
    pub downloaded: usize,
    pub thumbnail_only: usize,
    pub not_downloaded: usize,
}

#[derive(Debug, Clone, Serialize)]
pub struct ServerStatusReport {
    pub data_dir: String,
    pub last_snapshot_refresh: String,
    pub stale_snapshot: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub stale_reason: Option<String>,
    pub allowlist_active: bool,
    pub excluded_sessions: usize,
    pub databases: DatabasePresence,
    pub chats: ChatHealthStats,
    pub messages: MessageHealthStats,
    pub identity: IdentityHealthStats,
    pub media: MediaHealthStats,
}

#[derive(Debug, Clone, Serialize)]
pub struct DatabasePresence {
    pub chat_storage: bool,
    pub contacts_v2: bool,
    pub lid: bool,
}

#[derive(Debug, Clone, Serialize)]
pub struct ChatHealthStats {
    pub total_sessions: usize,
    pub dm_chats: usize,
    pub group_chats: usize,
    pub unread_chats: usize,
    pub total_unread_messages: i64,
}

#[derive(Debug, Clone, Serialize)]
pub struct MessageHealthStats {
    pub total_messages: i64,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub latest_message_at: Option<String>,
}

#[derive(Debug, Clone, Serialize)]
pub struct IdentityHealthStats {
    pub contacts_v2_rows: usize,
    pub lid_zwazaccount_rows: usize,
    pub lid_legacy_rows: usize,
    pub push_name_rows: usize,
    pub configured_aliases: usize,
    pub detected_my_ids: usize,
    pub sessions_named: usize,
    pub sessions_total: usize,
    pub group_members_named: usize,
    pub group_members_phone_only: usize,
    pub group_members_total: usize,
}

#[derive(Debug, Clone, Serialize)]
pub struct MediaHealthStats {
    pub total_media_messages: usize,
    pub downloaded: usize,
    pub thumbnail_only: usize,
    pub not_downloaded: usize,
    pub by_type: BTreeMap<String, MediaTypeCoverage>,
}

pub fn list_chats(
    view: &SnapshotView,
    filter: ChatFilter,
    limit: usize,
    include_archived: bool,
) -> Result<Vec<ChatSummary>> {
    let sql = "SELECT Z_PK, ZCONTACTJID, ZPARTNERNAME, ZSESSIONTYPE, \
                      COALESCE(ZUNREADCOUNT, 0), COALESCE(ZARCHIVED, 0), \
                      COALESCE(ZMESSAGECOUNTER, 0), ZLASTMESSAGEDATE, ZLASTMESSAGETEXT \
               FROM ZWACHATSESSION \
               WHERE ZSESSIONTYPE IN (0, 1) \
                 AND COALESCE(ZREMOVED, 0) = 0 \
                 AND COALESCE(ZHIDDEN, 0) = 0 \
               ORDER BY COALESCE(ZLASTMESSAGEDATE, 0) DESC";

    let mut stmt = view
        .chat
        .prepare(sql)
        .context("Failed to prepare list_chats")?;
    let rows = stmt.query_map([], |r| {
        Ok((
            r.get::<_, i64>(0)?,
            r.get::<_, Option<String>>(1)?,
            r.get::<_, Option<String>>(2)?,
            r.get::<_, i64>(3)?,
            r.get::<_, i64>(4)?,
            r.get::<_, i64>(5)? != 0,
            r.get::<_, i64>(6)?,
            r.get::<_, Option<f64>>(7)?,
            r.get::<_, Option<String>>(8)?,
        ))
    })?;

    let mut out = Vec::new();
    for row in rows {
        let (pk, jid_opt, partner, stype, unread, archived, msg_count, last_date, last_text) = row?;
        if !view.access_policy.is_pk_allowed(pk) {
            continue;
        }
        let Some(jid) = jid_opt.filter(|s| !s.trim().is_empty()) else {
            continue;
        };
        if archived && !include_archived {
            continue;
        }
        let is_group = stype == 1;
        match filter {
            ChatFilter::All => {}
            ChatFilter::Unread => {
                if unread <= 0 {
                    continue;
                }
            }
            ChatFilter::Groups => {
                if !is_group {
                    continue;
                }
            }
            ChatFilter::Dm => {
                if is_group {
                    continue;
                }
            }
        }

        let name = view
            .identity
            .resolve_chat_name(&jid, partner.as_deref(), is_group);
        let last_message_at = last_date
            .and_then(core_data_to_datetime)
            .map(|dt| dt.to_rfc3339());
        let last_message_preview = last_text
            .map(|t| view.identity.resolve_mentions_in_text(&t))
            .map(|t| truncate_chars(&t, 160))
            .filter(|s| !s.is_empty());

        out.push(ChatSummary {
            chat_id: jid,
            session_pk: pk,
            name,
            chat_type: if is_group { "group" } else { "dm" }.to_string(),
            unread_count: unread,
            archived,
            message_count: msg_count,
            last_message_at,
            last_message_preview,
        });

        if out.len() >= limit {
            break;
        }
    }

    Ok(out)
}

/// Resolve a user-supplied `chat_id` (exact JID, numeric `session_pk`, or unique name match)
/// strictly within accessible (non-hidden, non-removed, allowlist-permitted) sessions.
pub fn resolve_chat_session(
    view: &SnapshotView,
    chat_ref: &str,
) -> Result<(i64, String, String, bool)> {
    let needle = chat_ref.trim();
    if needle.is_empty() {
        bail!("chat_id cannot be empty");
    }

    let sql = "SELECT Z_PK, ZCONTACTJID, ZPARTNERNAME, ZSESSIONTYPE \
               FROM ZWACHATSESSION \
               WHERE ZSESSIONTYPE IN (0, 1) \
                 AND COALESCE(ZREMOVED, 0) = 0 \
                 AND COALESCE(ZHIDDEN, 0) = 0";
    let mut stmt = view.chat.prepare(sql)?;
    let rows = stmt.query_map([], |r| {
        Ok((
            r.get::<_, i64>(0)?,
            r.get::<_, Option<String>>(1)?,
            r.get::<_, Option<String>>(2)?,
            r.get::<_, i64>(3)?,
        ))
    })?;

    let mut sessions = Vec::new();
    for row in rows.flatten() {
        if !view.access_policy.is_pk_allowed(row.0) {
            continue;
        }
        if let Some(jid) = row.1.filter(|s| !s.is_empty()) {
            let is_group = row.3 == 1;
            let name = view
                .identity
                .resolve_chat_name(&jid, row.2.as_deref(), is_group);
            sessions.push((row.0, jid, name, is_group));
        }
    }

    // 1. Exact JID match (case-insensitive)
    if let Some(found) = sessions
        .iter()
        .find(|(_, jid, _, _)| jid.eq_ignore_ascii_case(needle))
    {
        return Ok(found.clone());
    }

    // 2. Exact session_pk match
    if let Ok(pk) = needle.parse::<i64>()
        && let Some(found) = sessions.iter().find(|(p, _, _, _)| *p == pk)
    {
        return Ok(found.clone());
    }

    // 3. Equivalent LID/phone JID match for DMs
    let needle_eq = view.identity.equivalent_keys(needle);
    if let Some(found) = sessions
        .iter()
        .find(|(_, jid, _, _)| needle_eq.iter().any(|k| k.eq_ignore_ascii_case(jid)))
    {
        return Ok(found.clone());
    }

    // 4. Case-insensitive chat name match
    let needle_lower = needle.to_lowercase();
    let name_matches: Vec<_> = sessions
        .iter()
        .filter(|(_, _, name, _)| name.to_lowercase().contains(&needle_lower))
        .collect();
    if name_matches.len() == 1 {
        return Ok(name_matches[0].clone());
    } else if name_matches.len() > 1 {
        let candidates: Vec<String> = name_matches
            .iter()
            .take(5)
            .map(|(_, jid, name, _)| format!("{name} ({jid})"))
            .collect();
        bail!(
            "Ambiguous chat_id '{}'; matched multiple chats: {}. Pass an exact chat_id JID from list_chats.",
            chat_ref,
            candidates.join(", ")
        );
    }

    bail!(
        "Accessible chat not found for chat_id '{}'. Use list_chats to inspect available chat IDs.",
        chat_ref
    )
}

/// Collect the set of person JIDs participating in accessible sessions (DMs + group members).
/// Used to enforce session access control in `list_contacts` when allowlist or hidden chats exist.
pub fn collect_accessible_person_jids(view: &SnapshotView) -> Result<HashSet<String>> {
    let mut allowed = HashSet::new();

    // Accessible DM JIDs
    for jid in &view.access_policy.accessible_jids {
        if !is_person_jid(jid) {
            continue;
        }
        for eq in view.identity.equivalent_keys(jid) {
            allowed.insert(eq);
        }
    }

    // Members of accessible group chats
    let mut stmt = view.chat.prepare(
        "SELECT gm.ZCHATSESSION, gm.ZMEMBERJID \
         FROM ZWAGROUPMEMBER gm \
         WHERE gm.ZMEMBERJID IS NOT NULL AND gm.ZMEMBERJID != ''",
    )?;
    let rows = stmt.query_map([], |r| Ok((r.get::<_, i64>(0)?, r.get::<_, String>(1)?)))?;
    for row in rows.flatten() {
        if view.access_policy.is_pk_allowed(row.0) {
            let norm = normalize_key(&row.1);
            for eq in view.identity.equivalent_keys(&norm) {
                allowed.insert(eq);
            }
        }
    }

    Ok(allowed)
}

pub fn list_group_members(
    view: &SnapshotView,
    group_chat_id: &str,
    query: Option<&str>,
) -> Result<Vec<GroupMemberInfo>> {
    let (session_pk, _, _, is_group) = resolve_chat_session(view, group_chat_id)?;
    if !is_group {
        bail!(
            "Chat '{}' is a direct message, not a group chat.",
            group_chat_id
        );
    }

    let q = query
        .map(|s| s.trim().to_lowercase())
        .filter(|s| !s.is_empty());

    let sql = "SELECT ZMEMBERJID, ZCONTACTNAME, ZFIRSTNAME, COALESCE(ZISADMIN, 0), COALESCE(ZISACTIVE, 1) \
         FROM ZWAGROUPMEMBER \
         WHERE ZCHATSESSION = ?1";
    let mut stmt = view.chat.prepare(sql)?;
    let rows = stmt.query_map([session_pk], |r| {
        Ok((
            r.get::<_, Option<String>>(0)?,
            r.get::<_, Option<String>>(1)?,
            r.get::<_, Option<String>>(2)?,
            r.get::<_, i64>(3)? != 0,
            r.get::<_, i64>(4)? != 0,
        ))
    })?;

    let mut members = Vec::new();
    for row in rows {
        let (jid_opt, cname, fname, is_admin, is_active) = row?;
        let Some(jid) = jid_opt.filter(|s| !s.trim().is_empty()) else {
            continue;
        };
        let hint = cname
            .as_deref()
            .filter(|s| !s.trim().is_empty())
            .or_else(|| fname.as_deref().filter(|s| !s.trim().is_empty()));
        let identity = view.identity.resolve_person(&jid, hint);

        if let Some(ref qs) = q {
            let matches = identity.display_name.to_lowercase().contains(qs)
                || identity.id.to_lowercase().contains(qs)
                || identity
                    .phone_number
                    .as_deref()
                    .is_some_and(|p| p.contains(qs));
            if !matches {
                continue;
            }
        }

        members.push(GroupMemberInfo {
            identity,
            is_admin,
            is_active,
        });
    }

    members.sort_by(|a, b| {
        b.is_admin.cmp(&a.is_admin).then_with(|| {
            a.identity
                .display_name
                .to_lowercase()
                .cmp(&b.identity.display_name.to_lowercase())
        })
    });

    Ok(members)
}

pub fn get_status(view: &SnapshotView) -> Result<ServerStatusReport> {
    let mut dm_chats = 0usize;
    let mut group_chats = 0usize;
    let mut unread_chats = 0usize;
    let mut total_unread_messages = 0i64;
    let mut sessions_named = 0usize;
    let mut sessions_total = 0usize;

    {
        let mut stmt = view.chat.prepare(
            "SELECT Z_PK, ZCONTACTJID, ZPARTNERNAME, ZSESSIONTYPE, COALESCE(ZUNREADCOUNT, 0) \
             FROM ZWACHATSESSION \
             WHERE ZSESSIONTYPE IN (0, 1) \
               AND COALESCE(ZREMOVED, 0) = 0 \
               AND COALESCE(ZHIDDEN, 0) = 0",
        )?;
        let rows = stmt.query_map([], |r| {
            Ok((
                r.get::<_, i64>(0)?,
                r.get::<_, Option<String>>(1)?,
                r.get::<_, Option<String>>(2)?,
                r.get::<_, i64>(3)?,
                r.get::<_, i64>(4)?,
            ))
        })?;
        for row in rows.flatten() {
            let (pk, jid_opt, partner, stype, unread) = row;
            if !view.access_policy.is_pk_allowed(pk) {
                continue;
            }
            sessions_total += 1;
            let is_group = stype == 1;
            if is_group {
                group_chats += 1;
            } else {
                dm_chats += 1;
            }
            if unread > 0 {
                unread_chats += 1;
                total_unread_messages += unread;
            }
            if let Some(jid) = jid_opt {
                let resolved = view
                    .identity
                    .resolve_chat_name(&jid, partner.as_deref(), is_group);
                if !resolved.is_empty() && !resolved.eq_ignore_ascii_case(&jid) {
                    sessions_named += 1;
                }
            }
        }
    }

    // Message stats scoped to accessible sessions
    let mut total_messages = 0i64;
    let mut max_ts: Option<f64> = None;
    {
        let mut stmt = view.chat.prepare(
            "SELECT m.ZCHATSESSION, COUNT(*), MAX(m.ZMESSAGEDATE) \
             FROM ZWAMESSAGE m \
             GROUP BY m.ZCHATSESSION",
        )?;
        let rows = stmt.query_map([], |r| {
            Ok((
                r.get::<_, i64>(0)?,
                r.get::<_, i64>(1)?,
                r.get::<_, Option<f64>>(2)?,
            ))
        })?;
        for row in rows.flatten() {
            if !view.access_policy.is_pk_allowed(row.0) {
                continue;
            }
            total_messages += row.1;
            if let Some(ts) = row.2 {
                max_ts = Some(match max_ts {
                    Some(cur) if cur >= ts => cur,
                    _ => ts,
                });
            }
        }
    }
    let latest_message_at = max_ts
        .and_then(core_data_to_datetime)
        .map(|dt| dt.to_rfc3339());

    // Group member name coverage scoped to accessible groups
    let mut group_members_total = 0usize;
    let mut group_members_named = 0usize;
    let mut group_members_phone_only = 0usize;
    {
        let mut stmt = view.chat.prepare(
            "SELECT ZCHATSESSION, ZMEMBERJID, ZCONTACTNAME, ZFIRSTNAME FROM ZWAGROUPMEMBER",
        )?;
        let rows = stmt.query_map([], |r| {
            Ok((
                r.get::<_, i64>(0)?,
                r.get::<_, Option<String>>(1)?,
                r.get::<_, Option<String>>(2)?,
                r.get::<_, Option<String>>(3)?,
            ))
        })?;
        for row in rows.flatten() {
            if !view.access_policy.is_pk_allowed(row.0) {
                continue;
            }
            group_members_total += 1;
            if let Some(jid) = row.1 {
                let hint = row
                    .2
                    .as_deref()
                    .filter(|s| !s.trim().is_empty())
                    .or_else(|| row.3.as_deref().filter(|s| !s.trim().is_empty()));
                let res = view.identity.resolve_person(&jid, hint);
                if res.source == "phone_number" {
                    group_members_phone_only += 1;
                } else if res.source != "jid" {
                    group_members_named += 1;
                }
            }
        }
    }

    // Media coverage across accessible sessions
    let mut total_media_messages = 0usize;
    let mut downloaded = 0usize;
    let mut thumbnail_only = 0usize;
    let mut not_downloaded = 0usize;
    let mut by_type: BTreeMap<String, MediaTypeCoverage> = BTreeMap::new();

    {
        let mut stmt = view.chat.prepare(
            "SELECT m.ZCHATSESSION, m.ZMESSAGETYPE, mi.ZMEDIALOCALPATH, \
                    COALESCE(NULLIF(mi.ZXMPPTHUMBPATH, ''), mi.ZTHUMBNAILLOCALPATH) \
             FROM ZWAMESSAGE m \
             LEFT JOIN ZWAMEDIAITEM mi ON m.ZMEDIAITEM = mi.Z_PK \
             WHERE m.ZMESSAGETYPE IN (1, 2, 3, 8, 11, 15)",
        )?;
        let rows = stmt.query_map([], |r| {
            Ok((
                r.get::<_, i64>(0)?,
                r.get::<_, i64>(1)?,
                r.get::<_, Option<String>>(2)?,
                r.get::<_, Option<String>>(3)?,
            ))
        })?;

        for row in rows.flatten() {
            let (chat_pk, mtype, local_rel, thumb_rel) = row;
            if !view.access_policy.is_pk_allowed(chat_pk) {
                continue;
            }
            total_media_messages += 1;
            let (status, _, _) =
                classify_media_cache(view.data_dir, local_rel.as_deref(), thumb_rel.as_deref());
            let entry = by_type
                .entry(message_type_name(mtype).to_string())
                .or_insert(MediaTypeCoverage {
                    total: 0,
                    downloaded: 0,
                    thumbnail_only: 0,
                    not_downloaded: 0,
                });
            entry.total += 1;
            match status {
                MediaCacheStatus::Downloaded => {
                    downloaded += 1;
                    entry.downloaded += 1;
                }
                MediaCacheStatus::ThumbnailOnly => {
                    thumbnail_only += 1;
                    entry.thumbnail_only += 1;
                }
                MediaCacheStatus::NotDownloaded => {
                    not_downloaded += 1;
                    entry.not_downloaded += 1;
                }
            }
        }
    }

    Ok(ServerStatusReport {
        data_dir: view.data_dir.display().to_string(),
        last_snapshot_refresh: view.last_refreshed_at.to_rfc3339(),
        stale_snapshot: view.stale_snapshot,
        stale_reason: view.stale_reason.clone(),
        allowlist_active: view.access_policy.allowlist_active,
        excluded_sessions: view.access_policy.excluded_sessions,
        databases: DatabasePresence {
            chat_storage: true,
            contacts_v2: view.contacts.is_some(),
            lid: view.lid.is_some(),
        },
        chats: ChatHealthStats {
            total_sessions: sessions_total,
            dm_chats,
            group_chats,
            unread_chats,
            total_unread_messages,
        },
        messages: MessageHealthStats {
            total_messages,
            latest_message_at,
        },
        identity: IdentityHealthStats {
            contacts_v2_rows: view.identity.stats.contacts_v2_rows,
            lid_zwazaccount_rows: view.identity.stats.lid_account_rows,
            lid_legacy_rows: view.identity.stats.lid_legacy_rows,
            push_name_rows: view.identity.stats.push_name_rows,
            configured_aliases: view.identity.stats.alias_entries,
            detected_my_ids: view.identity.stats.detected_my_ids,
            sessions_named,
            sessions_total,
            group_members_named,
            group_members_phone_only,
            group_members_total,
        },
        media: MediaHealthStats {
            total_media_messages,
            downloaded,
            thumbnail_only,
            not_downloaded,
            by_type,
        },
    })
}

pub fn truncate_chars(s: &str, max_chars: usize) -> String {
    let mut iter = s.chars();
    let collected: String = iter.by_ref().take(max_chars).collect();
    if iter.next().is_some() {
        format!("{collected}…")
    } else {
        collected
    }
}
