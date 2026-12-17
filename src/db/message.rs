use crate::db::chat::{resolve_chat_session, truncate_chars};
use crate::db::media::{MediaSummary, build_media_summary, message_type_name};
use crate::db::protobuf::parse_zmetadata;
use crate::db::{SnapshotView, core_data_to_datetime, datetime_to_core_data};
use anyhow::{Context, Result, bail};
use chrono::{DateTime, Utc};
use rusqlite::types::Value;
use serde::Serialize;
use std::collections::{HashMap, HashSet};

const BATCH_SIZE: usize = 500;
const MAX_SCAN_ROWS: usize = 50_000;

#[derive(Debug, Clone, Default)]
pub struct GetMessagesQuery {
    pub chat_id: Option<String>,
    pub since: Option<String>,
    pub until: Option<String>,
    pub after_message_id: Option<i64>,
    pub before_message_id: Option<i64>,
    pub before_cursor: Option<String>,
    pub around_message_id: Option<i64>,
    pub only_mentions_of_me: bool,
    pub only_replies_to_me: bool,
    pub include_system: bool,
    pub limit: usize,
}

#[derive(Debug, Clone, Default)]
pub struct SearchMessagesQuery {
    pub query: String,
    pub chat_id: Option<String>,
    pub sender: Option<String>,
    pub before_cursor: Option<String>,
    pub since: Option<String>,
    pub until: Option<String>,
    pub limit: usize,
}

#[derive(Debug, Clone, Serialize)]
pub struct MentionedUser {
    pub id: String,
    pub display_name: String,
    pub is_me: bool,
}

#[derive(Debug, Clone, Serialize)]
pub struct QuotedMessage {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub message_id: Option<i64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub stanza_id: Option<String>,
    pub sender_name: String,
    pub is_from_me: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub text_preview: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub timestamp: Option<String>,
}

#[derive(Debug, Clone, Serialize)]
pub struct MessageItem {
    pub message_id: i64,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub stanza_id: Option<String>,
    pub chat_id: String,
    pub chat_name: String,
    pub chat_type: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub timestamp: Option<String>,
    pub is_from_me: bool,
    pub sender_id: String,
    pub sender_name: String,
    pub sender_source: String,
    pub message_type: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub text: Option<String>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub mentions: Vec<MentionedUser>,
    pub mentions_me: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub reply_to: Option<QuotedMessage>,
    pub is_reply_to_me: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub media: Option<MediaSummary>,
}

#[derive(Debug, Clone, Serialize)]
pub struct MessagesResponse {
    pub total_returned: usize,
    pub has_more: bool,
    /// True if a filtered scan stopped early at the internal row scan cap before finding `limit` matches.
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    pub scan_truncated: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub oldest_message_id: Option<i64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub newest_message_id: Option<i64>,
    /// Use as `after_message_id` for incremental sync. On truncation this advances to the last scanned row.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub next_after_message_id: Option<i64>,
    /// Use as `before_cursor` for lossless backward history pagination (`<core_data_ts>:<z_pk>`).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub next_before_cursor: Option<String>,
    pub messages: Vec<MessageItem>,
}

struct RawRow {
    pk: i64,
    stanza_id: Option<String>,
    chat_pk: i64,
    chat_jid: String,
    chat_partner: Option<String>,
    chat_session_type: i64,
    msg_date: Option<f64>,
    is_from_me: bool,
    from_jid: Option<String>,
    group_member_jid: Option<String>,
    group_member_name: Option<String>,
    msg_push_name: Option<String>,
    msg_type: i64,
    text: Option<String>,
    media_local_path: Option<String>,
    media_thumb_path: Option<String>,
    media_file_size: Option<i64>,
    media_title: Option<String>,
    metadata_blob: Option<Vec<u8>>,
}

const BASE_SELECT: &str = "SELECT m.Z_PK, m.ZSTANZAID, s.Z_PK, s.ZCONTACTJID, s.ZPARTNERNAME, s.ZSESSIONTYPE, \
        m.ZMESSAGEDATE, COALESCE(m.ZISFROMME, 0), m.ZFROMJID, gm.ZMEMBERJID, \
        COALESCE(NULLIF(gm.ZCONTACTNAME, ''), gm.ZFIRSTNAME), m.ZPUSHNAME, \
        COALESCE(m.ZMESSAGETYPE, 0), m.ZTEXT, mi.ZMEDIALOCALPATH, \
        COALESCE(NULLIF(mi.ZXMPPTHUMBPATH, ''), mi.ZTHUMBNAILLOCALPATH), \
        mi.ZFILESIZE, mi.ZTITLE, mi.ZMETADATA \
 FROM ZWAMESSAGE m \
 JOIN ZWACHATSESSION s ON m.ZCHATSESSION = s.Z_PK \
 LEFT JOIN ZWAGROUPMEMBER gm ON m.ZGROUPMEMBER = gm.Z_PK \
 LEFT JOIN ZWAMEDIAITEM mi ON m.ZMEDIAITEM = mi.Z_PK";

const ACCESSIBLE_SESSION_SQL: &str =
    "s.ZSESSIONTYPE IN (0, 1) AND COALESCE(s.ZREMOVED, 0) = 0 AND COALESCE(s.ZHIDDEN, 0) = 0";

pub fn encode_history_cursor(msg_date: f64, pk: i64) -> String {
    format!("{msg_date}:{pk}")
}

pub fn parse_history_cursor(raw: &str) -> Result<(f64, i64)> {
    let trimmed = raw.trim();
    let Some((ts_str, pk_str)) = trimmed.rsplit_once(':') else {
        bail!("Invalid before_cursor '{raw}': expected format '<timestamp>:<message_id>'");
    };
    let ts: f64 = ts_str
        .parse()
        .with_context(|| format!("Invalid timestamp in before_cursor '{raw}'"))?;
    let pk: i64 = pk_str
        .parse()
        .with_context(|| format!("Invalid message_id in before_cursor '{raw}'"))?;
    if !ts.is_finite() {
        bail!("Invalid non-finite timestamp in before_cursor '{raw}'");
    }
    Ok((ts, pk))
}

pub fn get_messages(view: &SnapshotView, q: &GetMessagesQuery) -> Result<MessagesResponse> {
    let limit = q.limit.clamp(1, 100);

    // Special mode: context window around a specific message ID
    if let Some(target_pk) = q.around_message_id {
        if q.since.is_some()
            || q.until.is_some()
            || q.after_message_id.is_some()
            || q.before_message_id.is_some()
            || q.before_cursor.is_some()
            || q.only_mentions_of_me
            || q.only_replies_to_me
        {
            bail!(
                "around_message_id cannot be combined with since, until, after_message_id, before_message_id, before_cursor, only_mentions_of_me, or only_replies_to_me"
            );
        }
        return get_messages_around(
            view,
            target_pk,
            q.chat_id.as_deref(),
            limit,
            q.include_system,
        );
    }

    if q.after_message_id.is_some() && (q.before_message_id.is_some() || q.before_cursor.is_some())
    {
        bail!(
            "after_message_id (incremental sync mode) cannot be combined with before_message_id or before_cursor (history mode)"
        );
    }
    if q.before_message_id.is_some() && q.before_cursor.is_some() {
        bail!("Specify either before_cursor or before_message_id, not both");
    }

    let mut base_clauses = vec![ACCESSIBLE_SESSION_SQL.to_string()];
    let mut base_params: Vec<Value> = Vec::new();

    if let Some(ref chat_ref) = q.chat_id {
        let (session_pk, _, _, _) = resolve_chat_session(view, chat_ref)?;
        base_clauses.push("m.ZCHATSESSION = ?".to_string());
        base_params.push(Value::Integer(session_pk));
    }

    if !q.include_system {
        base_clauses.push("COALESCE(m.ZMESSAGETYPE, 0) NOT IN (6, 10)".to_string());
    }

    if let Some(ref since_str) = q.since {
        let dt = parse_iso8601(since_str).context("Invalid 'since' timestamp")?;
        base_clauses.push("m.ZMESSAGEDATE >= ?".to_string());
        base_params.push(Value::Real(datetime_to_core_data(dt)));
    }

    if let Some(ref until_str) = q.until {
        let dt = parse_iso8601(until_str).context("Invalid 'until' timestamp")?;
        base_clauses.push("m.ZMESSAGEDATE <= ?".to_string());
        base_params.push(Value::Real(datetime_to_core_data(dt)));
    }

    // Mode 1: Incremental sync mode (strictly monotonic by Z_PK so out-of-order ZMESSAGEDATE never skips rows!)
    if let Some(after_id) = q.after_message_id {
        return query_incremental_by_pk(view, &base_clauses, &base_params, after_id, q, limit);
    }

    // Mode 2: History pagination mode ordered by (COALESCE(ZMESSAGEDATE, 0) DESC, Z_PK DESC)
    let initial_before: Option<(f64, i64)> = if let Some(ref cur) = q.before_cursor {
        Some(parse_history_cursor(cur)?)
    } else if let Some(before_id) = q.before_message_id {
        Some(lookup_message_sort_key(view, before_id)?)
    } else {
        None
    };

    query_history_batched(
        view,
        &base_clauses,
        &base_params,
        initial_before,
        HistoryMode::Messages(q),
        limit,
    )
}

fn query_incremental_by_pk(
    view: &SnapshotView,
    base_clauses: &[String],
    base_params: &[Value],
    start_after_pk: i64,
    q: &GetMessagesQuery,
    limit: usize,
) -> Result<MessagesResponse> {
    let post_filtered = q.only_mentions_of_me || q.only_replies_to_me;
    let batch_fetch = if post_filtered || view.access_policy.allowlist_active {
        BATCH_SIZE
    } else {
        limit + 1
    };

    let mut collected: Vec<(MessageItem, f64)> = Vec::new();
    let mut cursor_pk = start_after_pk;
    let mut scanned = 0usize;
    let mut has_more = false;
    let mut scan_truncated = false;

    loop {
        let mut clauses = base_clauses.to_vec();
        let mut params = base_params.to_vec();
        clauses.push("m.Z_PK > ?".to_string());
        params.push(Value::Integer(cursor_pk));

        let sql = format!(
            "{BASE_SELECT} WHERE {} ORDER BY m.Z_PK ASC LIMIT ?",
            clauses.join(" AND ")
        );
        params.push(Value::Integer(batch_fetch as i64));

        let raw_rows = query_raw_rows(view, &sql, &params)?;
        let fetched_count = raw_rows.len();
        if fetched_count == 0 {
            break;
        }
        scanned += fetched_count;
        cursor_pk = raw_rows.last().unwrap().pk;

        let accessible_rows: Vec<RawRow> = raw_rows
            .into_iter()
            .filter(|r| view.access_policy.is_pk_allowed(r.chat_pk))
            .collect();

        let hydrated = hydrate_rows(view, accessible_rows)?;
        for (item, ts) in hydrated {
            if post_filtered {
                let ok_mention = !q.only_mentions_of_me || item.mentions_me;
                let ok_reply = !q.only_replies_to_me || item.is_reply_to_me;
                if !(ok_mention && ok_reply) {
                    continue;
                }
            }
            if collected.len() >= limit {
                has_more = true;
                break;
            }
            collected.push((item, ts));
        }

        if has_more || fetched_count < batch_fetch {
            break;
        }
        if scanned >= MAX_SCAN_ROWS {
            scan_truncated = true;
            has_more = true;
            break;
        }
    }

    let next_after = if scan_truncated {
        Some(cursor_pk)
    } else {
        collected.last().map(|(m, _)| m.message_id)
    };
    let next_before = collected
        .first()
        .map(|(m, ts)| encode_history_cursor(*ts, m.message_id));
    let items: Vec<MessageItem> = collected.into_iter().map(|(m, _)| m).collect();

    Ok(build_messages_response(
        items,
        has_more,
        scan_truncated,
        next_after,
        next_before,
    ))
}

enum HistoryMode<'a> {
    Messages(&'a GetMessagesQuery),
    Search(Option<&'a str>),
}

fn query_history_batched(
    view: &SnapshotView,
    base_clauses: &[String],
    base_params: &[Value],
    initial_before: Option<(f64, i64)>,
    mode: HistoryMode<'_>,
    limit: usize,
) -> Result<MessagesResponse> {
    let post_filtered = match mode {
        HistoryMode::Messages(q) => q.only_mentions_of_me || q.only_replies_to_me,
        HistoryMode::Search(sender) => sender.is_some(),
    };
    let batch_fetch = if post_filtered || view.access_policy.allowlist_active {
        BATCH_SIZE
    } else {
        limit + 1
    };

    let mut collected_desc: Vec<(MessageItem, f64)> = Vec::new();
    let mut cursor = initial_before;
    let mut scanned = 0usize;
    let mut has_more = false;
    let mut scan_truncated = false;

    loop {
        let mut clauses = base_clauses.to_vec();
        let mut params = base_params.to_vec();
        if let Some((cur_ts, cur_pk)) = cursor {
            clauses.push(
                "(COALESCE(m.ZMESSAGEDATE, 0) < ? OR (COALESCE(m.ZMESSAGEDATE, 0) = ? AND m.Z_PK < ?))"
                    .to_string(),
            );
            params.push(Value::Real(cur_ts));
            params.push(Value::Real(cur_ts));
            params.push(Value::Integer(cur_pk));
        }

        let sql = format!(
            "{BASE_SELECT} WHERE {} ORDER BY COALESCE(m.ZMESSAGEDATE, 0) DESC, m.Z_PK DESC LIMIT ?",
            clauses.join(" AND ")
        );
        params.push(Value::Integer(batch_fetch as i64));

        let raw_rows = query_raw_rows(view, &sql, &params)?;
        let fetched_count = raw_rows.len();
        if fetched_count == 0 {
            break;
        }
        scanned += fetched_count;
        let last_row = raw_rows.last().unwrap();
        let last_sort_key = (last_row.msg_date.unwrap_or(0.0), last_row.pk);
        cursor = Some(last_sort_key);

        let accessible_rows: Vec<RawRow> = raw_rows
            .into_iter()
            .filter(|r| view.access_policy.is_pk_allowed(r.chat_pk))
            .collect();

        let hydrated = hydrate_rows(view, accessible_rows)?;
        for (item, ts) in hydrated {
            let matches = match mode {
                HistoryMode::Messages(q) => {
                    (!q.only_mentions_of_me || item.mentions_me)
                        && (!q.only_replies_to_me || item.is_reply_to_me)
                }
                HistoryMode::Search(None) => true,
                HistoryMode::Search(Some("me")) => item.is_from_me,
                HistoryMode::Search(Some(sender)) => {
                    item.sender_name.to_lowercase().contains(sender)
                        || item.sender_id.to_lowercase().contains(sender)
                }
            };
            if !matches {
                continue;
            }
            if collected_desc.len() >= limit {
                has_more = true;
                break;
            }
            collected_desc.push((item, ts));
        }

        if has_more || fetched_count < batch_fetch {
            break;
        }
        if scanned >= MAX_SCAN_ROWS {
            scan_truncated = true;
            has_more = true;
            break;
        }
    }

    // Advance past all scanned rows on truncation, including an empty filtered page.
    // On normal pages the extra match used to detect has_more must remain unread.
    let next_before = if scan_truncated {
        cursor.map(|(ts, pk)| encode_history_cursor(ts, pk))
    } else {
        collected_desc
            .last()
            .map(|(m, ts)| encode_history_cursor(*ts, m.message_id))
    };
    if matches!(mode, HistoryMode::Messages(_)) {
        collected_desc.reverse();
    }
    let next_after = collected_desc.iter().map(|(m, _)| m.message_id).max();
    let items: Vec<MessageItem> = collected_desc.into_iter().map(|(m, _)| m).collect();

    Ok(build_messages_response(
        items,
        has_more,
        scan_truncated,
        next_after,
        next_before,
    ))
}

fn lookup_message_sort_key(view: &SnapshotView, message_id: i64) -> Result<(f64, i64)> {
    let row = view.chat.query_row(
        "SELECT m.ZCHATSESSION, COALESCE(m.ZMESSAGEDATE, 0), m.Z_PK \
         FROM ZWAMESSAGE m \
         JOIN ZWACHATSESSION s ON m.ZCHATSESSION = s.Z_PK \
         WHERE m.Z_PK = ?1 AND s.ZSESSIONTYPE IN (0, 1) \
           AND COALESCE(s.ZREMOVED, 0) = 0 AND COALESCE(s.ZHIDDEN, 0) = 0",
        [message_id],
        |r| {
            Ok((
                r.get::<_, i64>(0)?,
                r.get::<_, f64>(1)?,
                r.get::<_, i64>(2)?,
            ))
        },
    );

    match row {
        Ok((chat_pk, ts, pk)) => {
            if !view.access_policy.is_pk_allowed(chat_pk) {
                bail!("Accessible message not found for before_message_id={message_id}");
            }
            Ok((ts, pk))
        }
        Err(rusqlite::Error::QueryReturnedNoRows) => {
            bail!("Accessible message not found for before_message_id={message_id}");
        }
        Err(e) => Err(e.into()),
    }
}

fn get_messages_around(
    view: &SnapshotView,
    target_pk: i64,
    chat_id_filter: Option<&str>,
    limit: usize,
    include_system: bool,
) -> Result<MessagesResponse> {
    let target_info = view.chat.query_row(
        "SELECT m.ZCHATSESSION, COALESCE(m.ZMESSAGEDATE, 0) \
         FROM ZWAMESSAGE m \
         JOIN ZWACHATSESSION s ON m.ZCHATSESSION = s.Z_PK \
         WHERE m.Z_PK = ?1 AND s.ZSESSIONTYPE IN (0, 1) \
           AND COALESCE(s.ZREMOVED, 0) = 0 AND COALESCE(s.ZHIDDEN, 0) = 0",
        [target_pk],
        |r| Ok((r.get::<_, i64>(0)?, r.get::<_, f64>(1)?)),
    );

    let (chat_pk, target_ts) = match target_info {
        Ok(v) => v,
        Err(rusqlite::Error::QueryReturnedNoRows) => {
            bail!("Accessible message not found for around_message_id={target_pk}");
        }
        Err(e) => return Err(e.into()),
    };

    if !view.access_policy.is_pk_allowed(chat_pk) {
        bail!("Accessible message not found for around_message_id={target_pk}");
    }

    if let Some(chat_ref) = chat_id_filter {
        let (expected_pk, expected_jid, expected_name, _) = resolve_chat_session(view, chat_ref)?;
        if expected_pk != chat_pk {
            bail!(
                "Message {target_pk} does not belong to chat '{expected_name}' ({expected_jid})."
            );
        }
    }

    let half_before = (limit.saturating_sub(1)) / 2;
    let half_after = limit.saturating_sub(1) - half_before;
    let sys_filter = if include_system {
        ""
    } else {
        "AND COALESCE(m.ZMESSAGETYPE, 0) NOT IN (6, 10)"
    };

    let before_sql = format!(
        "{BASE_SELECT} WHERE {ACCESSIBLE_SESSION_SQL} AND m.ZCHATSESSION = ? \
         AND (COALESCE(m.ZMESSAGEDATE, 0) < ? OR (COALESCE(m.ZMESSAGEDATE, 0) = ? AND m.Z_PK < ?)) \
         {sys_filter} ORDER BY COALESCE(m.ZMESSAGEDATE, 0) DESC, m.Z_PK DESC LIMIT ?"
    );
    let mut before_rows = query_raw_rows(
        view,
        &before_sql,
        &[
            Value::Integer(chat_pk),
            Value::Real(target_ts),
            Value::Real(target_ts),
            Value::Integer(target_pk),
            Value::Integer(half_before as i64),
        ],
    )?;
    before_rows.reverse();

    let target_sql = format!("{BASE_SELECT} WHERE {ACCESSIBLE_SESSION_SQL} AND m.Z_PK = ?");
    let target_rows = query_raw_rows(view, &target_sql, &[Value::Integer(target_pk)])?;

    let after_sql = format!(
        "{BASE_SELECT} WHERE {ACCESSIBLE_SESSION_SQL} AND m.ZCHATSESSION = ? \
         AND (COALESCE(m.ZMESSAGEDATE, 0) > ? OR (COALESCE(m.ZMESSAGEDATE, 0) = ? AND m.Z_PK > ?)) \
         {sys_filter} ORDER BY COALESCE(m.ZMESSAGEDATE, 0) ASC, m.Z_PK ASC LIMIT ?"
    );
    let after_rows = query_raw_rows(
        view,
        &after_sql,
        &[
            Value::Integer(chat_pk),
            Value::Real(target_ts),
            Value::Real(target_ts),
            Value::Integer(target_pk),
            Value::Integer(half_after as i64),
        ],
    )?;

    let mut combined = Vec::with_capacity(before_rows.len() + target_rows.len() + after_rows.len());
    combined.extend(before_rows);
    combined.extend(target_rows);
    combined.extend(after_rows);

    let hydrated = hydrate_rows(view, combined)?;
    let next_after = hydrated.iter().map(|(m, _)| m.message_id).max();
    let next_before = hydrated
        .first()
        .map(|(m, ts)| encode_history_cursor(*ts, m.message_id));
    let items: Vec<MessageItem> = hydrated.into_iter().map(|(m, _)| m).collect();

    Ok(build_messages_response(
        items,
        false,
        false,
        next_after,
        next_before,
    ))
}

pub fn search_messages(view: &SnapshotView, q: &SearchMessagesQuery) -> Result<MessagesResponse> {
    let needle = q.query.trim();
    if needle.is_empty() {
        bail!("Search query cannot be empty");
    }
    let limit = q.limit.clamp(1, 100);

    let mut base_clauses = vec![
        ACCESSIBLE_SESSION_SQL.to_string(),
        "COALESCE(m.ZMESSAGETYPE, 0) NOT IN (6, 10)".to_string(),
    ];
    let mut base_params: Vec<Value> = Vec::new();

    if let Some(ref chat_ref) = q.chat_id {
        let (session_pk, _, _, _) = resolve_chat_session(view, chat_ref)?;
        base_clauses.push("m.ZCHATSESSION = ?".to_string());
        base_params.push(Value::Integer(session_pk));
    }

    if let Some(ref since_str) = q.since {
        let dt = parse_iso8601(since_str).context("Invalid 'since' timestamp")?;
        base_clauses.push("m.ZMESSAGEDATE >= ?".to_string());
        base_params.push(Value::Real(datetime_to_core_data(dt)));
    }

    if let Some(ref until_str) = q.until {
        let dt = parse_iso8601(until_str).context("Invalid 'until' timestamp")?;
        base_clauses.push("m.ZMESSAGEDATE <= ?".to_string());
        base_params.push(Value::Real(datetime_to_core_data(dt)));
    }

    let escaped = escape_like(needle);
    let like_pattern = format!("%{escaped}%");
    base_clauses.push(
        "(LOWER(COALESCE(m.ZTEXT, '')) LIKE LOWER(?) ESCAPE '\\' \
          OR LOWER(COALESCE(mi.ZTITLE, '')) LIKE LOWER(?) ESCAPE '\\')"
            .to_string(),
    );
    base_params.push(Value::Text(like_pattern.clone()));
    base_params.push(Value::Text(like_pattern));

    let sender_filter = q
        .sender
        .as_deref()
        .map(|s| s.trim().to_lowercase())
        .filter(|s| !s.is_empty());

    let before = q
        .before_cursor
        .as_deref()
        .map(parse_history_cursor)
        .transpose()?;
    query_history_batched(
        view,
        &base_clauses,
        &base_params,
        before,
        HistoryMode::Search(sender_filter.as_deref()),
        limit,
    )
}

fn query_raw_rows(view: &SnapshotView, sql: &str, params: &[Value]) -> Result<Vec<RawRow>> {
    let mut stmt = view.chat.prepare(sql)?;
    let rows = stmt.query_map(rusqlite::params_from_iter(params.iter()), |r| {
        Ok(RawRow {
            pk: r.get(0)?,
            stanza_id: r.get(1)?,
            chat_pk: r.get(2)?,
            chat_jid: r.get::<_, Option<String>>(3)?.unwrap_or_default(),
            chat_partner: r.get(4)?,
            chat_session_type: r.get(5)?,
            msg_date: r.get(6)?,
            is_from_me: r.get::<_, i64>(7)? != 0,
            from_jid: r.get(8)?,
            group_member_jid: r.get(9)?,
            group_member_name: r.get(10)?,
            msg_push_name: r.get(11)?,
            msg_type: r.get(12)?,
            text: r.get(13)?,
            media_local_path: r.get(14)?,
            media_thumb_path: r.get(15)?,
            media_file_size: r.get(16)?,
            media_title: r.get(17)?,
            metadata_blob: r.get(18)?,
        })
    })?;

    let mut out = Vec::new();
    for r in rows {
        out.push(r?);
    }
    Ok(out)
}

fn hydrate_rows(view: &SnapshotView, raw_rows: Vec<RawRow>) -> Result<Vec<(MessageItem, f64)>> {
    let parsed_metas: Vec<_> = raw_rows
        .iter()
        .map(|r| {
            r.metadata_blob
                .as_deref()
                .map(parse_zmetadata)
                .unwrap_or_default()
        })
        .collect();

    let stanza_ids: HashSet<(i64, String)> = parsed_metas
        .iter()
        .zip(&raw_rows)
        .filter_map(|(m, row)| m.reply_stanza_id.clone().map(|id| (row.chat_pk, id)))
        .collect();
    let quoted_map = batch_lookup_stanzas(view, &stanza_ids)?;

    let mut items = Vec::with_capacity(raw_rows.len());
    for (row, meta) in raw_rows.into_iter().zip(parsed_metas) {
        let sort_ts = row.msg_date.unwrap_or(0.0);
        let is_group = row.chat_session_type == 1;
        let chat_name =
            view.identity
                .resolve_chat_name(&row.chat_jid, row.chat_partner.as_deref(), is_group);

        let (sender_id, sender_name, sender_source) = if row.is_from_me {
            ("me".to_string(), "Me".to_string(), "self".to_string())
        } else {
            let raw_sender = if is_group {
                row.group_member_jid
                    .as_deref()
                    .filter(|s| !s.is_empty())
                    .or(row.from_jid.as_deref())
                    .unwrap_or("")
            } else {
                row.from_jid
                    .as_deref()
                    .filter(|s| !s.is_empty())
                    .unwrap_or(&row.chat_jid)
            };
            let hint = row
                .group_member_name
                .as_deref()
                .filter(|s| !s.trim().is_empty())
                .or_else(|| {
                    row.msg_push_name
                        .as_deref()
                        .filter(|s| !s.trim().is_empty())
                });
            let resolved = view.identity.resolve_person(raw_sender, hint);
            (resolved.id, resolved.display_name, resolved.source)
        };

        let resolved_text = row
            .text
            .as_deref()
            .map(|t| view.identity.resolve_mentions_in_text(t));

        let mentions: Vec<MentionedUser> = meta
            .mentioned_jids
            .iter()
            .map(|jid| {
                let id = view.identity.resolve_person(jid, None);
                MentionedUser {
                    id: id.id,
                    display_name: id.display_name,
                    is_me: id.is_me,
                }
            })
            .collect();
        let mentions_me = mentions.iter().any(|m| m.is_me);

        let reply_to = if let Some(ref parent_stanza) = meta.reply_stanza_id {
            if let Some(parent) = quoted_map.get(&(row.chat_pk, parent_stanza.clone())) {
                Some(parent.clone())
            } else {
                let fallback_sender = meta
                    .reply_sender_jid
                    .as_deref()
                    .map(|j| {
                        let r = view.identity.resolve_person(j, None);
                        (r.display_name, r.is_me)
                    })
                    .unwrap_or_else(|| ("Unknown".to_string(), false));
                Some(QuotedMessage {
                    message_id: None,
                    stanza_id: Some(parent_stanza.clone()),
                    sender_name: fallback_sender.0,
                    is_from_me: fallback_sender.1,
                    text_preview: None,
                    timestamp: None,
                })
            }
        } else {
            None
        };
        let is_reply_to_me = reply_to.as_ref().is_some_and(|q| q.is_from_me);

        let media = build_media_summary(
            view.data_dir,
            row.msg_type,
            row.media_local_path.as_deref(),
            row.media_thumb_path.as_deref(),
            row.media_file_size,
            row.media_title,
        );

        items.push((
            MessageItem {
                message_id: row.pk,
                stanza_id: row.stanza_id,
                chat_id: row.chat_jid,
                chat_name,
                chat_type: if is_group { "group" } else { "dm" }.to_string(),
                timestamp: row
                    .msg_date
                    .and_then(core_data_to_datetime)
                    .map(|dt| dt.to_rfc3339()),
                is_from_me: row.is_from_me,
                sender_id,
                sender_name,
                sender_source,
                message_type: message_type_name(row.msg_type).to_string(),
                text: resolved_text,
                mentions,
                mentions_me,
                reply_to,
                is_reply_to_me,
                media,
            },
            sort_ts,
        ));
    }

    Ok(items)
}

fn batch_lookup_stanzas(
    view: &SnapshotView,
    stanza_ids: &HashSet<(i64, String)>,
) -> Result<HashMap<(i64, String), QuotedMessage>> {
    let mut map = HashMap::new();
    if stanza_ids.is_empty() {
        return Ok(map);
    }

    let ids_vec: Vec<_> = stanza_ids.iter().collect();
    for chunk in ids_vec.chunks(200) {
        let placeholders = vec!["(?, ?)"; chunk.len()].join(", ");
        let sql = format!(
            "SELECT m.Z_PK, m.ZCHATSESSION, m.ZSTANZAID, COALESCE(m.ZISFROMME, 0), m.ZFROMJID, \
                    gm.ZMEMBERJID, m.ZPUSHNAME, m.ZTEXT, m.ZMESSAGEDATE, s.ZSESSIONTYPE, s.ZCONTACTJID, \
                    COALESCE(m.ZMESSAGETYPE, 0) \
             FROM ZWAMESSAGE m \
             JOIN ZWACHATSESSION s ON m.ZCHATSESSION = s.Z_PK \
             LEFT JOIN ZWAGROUPMEMBER gm ON m.ZGROUPMEMBER = gm.Z_PK \
             WHERE {ACCESSIBLE_SESSION_SQL} AND (m.ZCHATSESSION,m.ZSTANZAID) IN (VALUES {placeholders})"
        );
        let params: Vec<Value> = chunk
            .iter()
            .flat_map(|(pk, s)| [Value::Integer(*pk), Value::Text(s.clone())])
            .collect();
        let mut stmt = view.chat.prepare(&sql)?;
        let rows = stmt.query_map(rusqlite::params_from_iter(params.iter()), |r| {
            Ok((
                r.get::<_, i64>(0)?,
                r.get::<_, i64>(1)?,
                r.get::<_, String>(2)?,
                r.get::<_, i64>(3)? != 0,
                r.get::<_, Option<String>>(4)?,
                r.get::<_, Option<String>>(5)?,
                r.get::<_, Option<String>>(6)?,
                r.get::<_, Option<String>>(7)?,
                r.get::<_, Option<f64>>(8)?,
                r.get::<_, i64>(9)?,
                r.get::<_, Option<String>>(10)?,
                r.get::<_, i64>(11)?,
            ))
        })?;

        for row in rows.flatten() {
            let (
                pk,
                chat_pk,
                stanza,
                is_me,
                from_jid,
                gm_jid,
                push,
                text,
                date,
                stype,
                cjid,
                mtype,
            ) = row;
            if !view.access_policy.is_pk_allowed(chat_pk) {
                continue;
            }
            let sender_name = if is_me {
                "Me".to_string()
            } else {
                let raw = if stype == 1 {
                    gm_jid.as_deref().or(from_jid.as_deref()).unwrap_or("")
                } else {
                    from_jid.as_deref().or(cjid.as_deref()).unwrap_or("")
                };
                view.identity
                    .resolve_person(raw, push.as_deref())
                    .display_name
            };
            let text_preview = text
                .as_deref()
                .map(|t| view.identity.resolve_mentions_in_text(t))
                .map(|t| truncate_chars(&t, 140))
                .filter(|s| !s.is_empty())
                .or_else(|| {
                    if mtype != 0 {
                        Some(format!("[{}]", message_type_name(mtype)))
                    } else {
                        None
                    }
                });

            map.insert(
                (chat_pk, stanza.clone()),
                QuotedMessage {
                    message_id: Some(pk),
                    stanza_id: Some(stanza),
                    sender_name,
                    is_from_me: is_me,
                    text_preview,
                    timestamp: date.and_then(core_data_to_datetime).map(|d| d.to_rfc3339()),
                },
            );
        }
    }

    Ok(map)
}

fn build_messages_response(
    messages: Vec<MessageItem>,
    has_more: bool,
    scan_truncated: bool,
    next_after_message_id: Option<i64>,
    next_before_cursor: Option<String>,
) -> MessagesResponse {
    let oldest_message_id = messages.first().map(|m| m.message_id);
    let newest_message_id = messages.last().map(|m| m.message_id);
    let total_returned = messages.len();
    MessagesResponse {
        total_returned,
        has_more,
        scan_truncated,
        oldest_message_id,
        newest_message_id,
        next_after_message_id,
        next_before_cursor,
        messages,
    }
}

fn parse_iso8601(raw: &str) -> Result<DateTime<Utc>> {
    let s = raw.trim();
    if let Ok(dt) = DateTime::parse_from_rfc3339(s) {
        return Ok(dt.with_timezone(&Utc));
    }
    if let Ok(naive) = chrono::NaiveDate::parse_from_str(s, "%Y-%m-%d") {
        let dt = naive
            .and_hms_opt(0, 0, 0)
            .expect("valid midnight")
            .and_utc();
        return Ok(dt);
    }
    bail!("Expected RFC3339 timestamp (e.g. 2026-12-17T08:00:00Z) or YYYY-MM-DD, got '{raw}'")
}

fn escape_like(input: &str) -> String {
    let mut out = String::with_capacity(input.len());
    for ch in input.chars() {
        match ch {
            '\\' | '%' | '_' => {
                out.push('\\');
                out.push(ch);
            }
            _ => out.push(ch),
        }
    }
    out
}
