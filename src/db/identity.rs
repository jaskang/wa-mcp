use super::SessionAccessPolicy;
use crate::db::protobuf::parse_zmetadata;
use rusqlite::Connection;
use serde::Serialize;
use std::collections::{HashMap, HashSet};

#[derive(Debug, Clone, Serialize)]
pub struct ResolvedIdentity {
    /// Primary identifier (canonical JID or input ID).
    pub id: String,
    /// Best human-readable display name.
    pub display_name: String,
    /// Where `display_name` came from: alias, contacts_v2, lid_db, chat_session, push_name,
    /// group_member, message_push_name, phone_number, or jid.
    pub source: String,
    /// Linked `@lid` identifier if known.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub lid: Option<String>,
    /// Linked `@s.whatsapp.net` JID if known.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub phone_jid: Option<String>,
    /// Linked digits-only phone number if known.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub phone_number: Option<String>,
    /// Whether this identity belongs to the local WhatsApp user.
    pub is_me: bool,
}

#[derive(Debug, Clone, Default)]
pub struct IdentityStats {
    pub contacts_v2_rows: usize,
    pub lid_account_rows: usize,
    pub lid_legacy_rows: usize,
    pub push_name_rows: usize,
    pub alias_entries: usize,
    pub detected_my_ids: usize,
}

/// In-memory bidirectional identity index built from:
/// 1. User-configured aliases (`config.toml` `[aliases]`)
/// 2. `ContactsV2.sqlite` (`ZWAADDRESSBOOKCONTACT`)
/// 3. `LID.sqlite` (`ZWAZACCOUNT`, plus legacy `ZWALIDPROPERTIES` / `ZWAPHONENUMBERLIDPAIR`)
/// 4. `ChatStorage.sqlite` (`ZWAPROFILEPUSHNAME`, `ZWACHATSESSION`, `ZWAGROUPMEMBER`, `ZWAMESSAGE`)
#[derive(Debug, Clone, Default)]
pub struct IdentityIndex {
    links: HashMap<String, HashSet<String>>,

    aliases: HashMap<String, String>,
    contacts_names: HashMap<String, String>,
    lid_names: HashMap<String, String>,
    dm_session_names: HashMap<String, String>,
    push_names: HashMap<String, String>,
    group_member_names: HashMap<String, String>,
    message_push_names: HashMap<String, String>,

    group_names: HashMap<String, String>,
    my_keys: HashSet<String>,
    digits_to_jid: HashMap<String, String>,
    known_person_jids: HashSet<String>,

    pub stats: IdentityStats,
}

impl IdentityIndex {
    pub fn build(
        chat_conn: &Connection,
        contacts_conn: Option<&Connection>,
        lid_conn: Option<&Connection>,
        aliases: &HashMap<String, String>,
        configured_my_jids: &[String],
        policy: &SessionAccessPolicy,
    ) -> Self {
        let mut idx = Self::default();

        // 1. User aliases (highest priority)
        for (k, v) in aliases {
            let k_norm = normalize_key(k);
            let v_trim = v.trim();
            if !k_norm.is_empty() && !v_trim.is_empty() {
                idx.aliases.insert(k_norm.clone(), v_trim.to_string());
                if let Some(d) = extract_digits(&k_norm) {
                    idx.aliases
                        .entry(d.clone())
                        .or_insert_with(|| v_trim.to_string());
                    idx.link_pair(&k_norm, &d);
                }
                idx.stats.alias_entries += 1;
            }
        }

        // 2. ContactsV2.sqlite -> ZWAADDRESSBOOKCONTACT
        if let Some(conn) = contacts_conn {
            idx.load_contacts_v2(conn);
        }

        // 3. LID.sqlite -> ZWAZACCOUNT + legacy tables
        if let Some(conn) = lid_conn {
            idx.load_lid_db(conn);
        }

        // 4. ChatStorage.sqlite tables
        idx.load_chat_storage(chat_conn, policy);

        // 5. Configured + auto-inferred local user IDs
        for raw in configured_my_jids {
            let norm = normalize_key(raw);
            if !norm.is_empty() {
                idx.mark_as_me(&norm);
            }
        }
        idx.infer_my_jids_from_replies(chat_conn, policy);
        idx.stats.detected_my_ids = idx.my_keys.len();

        idx
    }

    fn load_contacts_v2(&mut self, conn: &Connection) {
        let sql = "SELECT ZLID, ZWHATSAPPID, ZPHONENUMBER, ZFULLNAME, ZBUSINESSNAME, ZGIVENNAME, ZLASTNAME \
                   FROM ZWAADDRESSBOOKCONTACT";
        let Ok(mut stmt) = conn.prepare(sql) else {
            return;
        };
        let Ok(rows) = stmt.query_map([], |row| {
            Ok((
                row.get::<_, Option<String>>(0)?,
                row.get::<_, Option<String>>(1)?,
                row.get::<_, Option<String>>(2)?,
                row.get::<_, Option<String>>(3)?,
                row.get::<_, Option<String>>(4)?,
                row.get::<_, Option<String>>(5)?,
                row.get::<_, Option<String>>(6)?,
            ))
        }) else {
            return;
        };

        for row in rows.flatten() {
            self.stats.contacts_v2_rows += 1;
            let (lid, wa_id, phone, full_name, biz_name, given, last) = row;

            let best_name = pick_non_empty(&[full_name.as_deref(), biz_name.as_deref()])
                .or_else(|| combine_names(given.as_deref(), last.as_deref()));

            let mut keys = Vec::new();
            if let Some(l) = lid.as_deref().map(normalize_key).filter(|s| !s.is_empty()) {
                self.register_person_jid(&l);
                keys.push(l);
            }
            if let Some(w) = wa_id
                .as_deref()
                .map(normalize_key)
                .filter(|s| !s.is_empty())
            {
                let w_jid = if w.contains('@') {
                    w
                } else {
                    format!("{w}@s.whatsapp.net")
                };
                self.register_person_jid(&w_jid);
                keys.push(w_jid);
            }
            if let Some(p) = phone.as_deref().and_then(digits_only) {
                let p_jid = format!("{p}@s.whatsapp.net");
                self.register_person_jid(&p_jid);
                keys.push(p_jid);
                keys.push(p);
            }

            self.link_all(&keys);
            if let Some(name) = best_name {
                for k in &keys {
                    self.contacts_names
                        .entry(k.clone())
                        .or_insert_with(|| name.clone());
                }
            }
        }
    }

    fn load_lid_db(&mut self, conn: &Connection) {
        // Modern macOS WhatsApp (27.x+): ZWAZACCOUNT
        if let Ok(mut stmt) = conn
            .prepare("SELECT ZIDENTIFIER, ZPHONENUMBER, ZDISPLAYNAME, ZUSERNAME FROM ZWAZACCOUNT")
            && let Ok(rows) = stmt.query_map([], |row| {
                Ok((
                    row.get::<_, Option<String>>(0)?,
                    row.get::<_, Option<String>>(1)?,
                    row.get::<_, Option<String>>(2)?,
                    row.get::<_, Option<String>>(3)?,
                ))
            })
        {
            for row in rows.flatten() {
                self.stats.lid_account_rows += 1;
                let (zid, phone, display_name, username) = row;
                let mut keys = Vec::new();
                if let Some(z) = zid.as_deref().map(normalize_key).filter(|s| !s.is_empty()) {
                    self.register_person_jid(&z);
                    keys.push(z);
                }
                if let Some(p) = phone.as_deref().and_then(digits_only) {
                    let p_jid = format!("{p}@s.whatsapp.net");
                    self.register_person_jid(&p_jid);
                    keys.push(p_jid);
                    keys.push(p);
                }
                self.link_all(&keys);

                if let Some(name) = pick_non_empty(&[display_name.as_deref(), username.as_deref()])
                {
                    for k in &keys {
                        self.lid_names
                            .entry(k.clone())
                            .or_insert_with(|| name.clone());
                    }
                }
            }
        }

        // Legacy fallback: ZWALIDPROPERTIES
        if let Ok(mut stmt) =
            conn.prepare("SELECT ZLID, ZDISPLAYNAME, ZUSERNAME FROM ZWALIDPROPERTIES")
            && let Ok(rows) = stmt.query_map([], |row| {
                Ok((
                    row.get::<_, Option<String>>(0)?,
                    row.get::<_, Option<String>>(1)?,
                    row.get::<_, Option<String>>(2)?,
                ))
            })
        {
            for row in rows.flatten() {
                self.stats.lid_legacy_rows += 1;
                let (lid, display_name, username) = row;
                if let Some(l) = lid.as_deref().map(normalize_key).filter(|s| !s.is_empty()) {
                    self.register_person_jid(&l);
                    if let Some(name) =
                        pick_non_empty(&[display_name.as_deref(), username.as_deref()])
                    {
                        self.lid_names.entry(l).or_insert(name);
                    }
                }
            }
        }

        // Legacy fallback: ZWAPHONENUMBERLIDPAIR
        if let Ok(mut stmt) = conn.prepare("SELECT ZLID, ZPHONENUMBER FROM ZWAPHONENUMBERLIDPAIR")
            && let Ok(rows) = stmt.query_map([], |row| {
                Ok((
                    row.get::<_, Option<String>>(0)?,
                    row.get::<_, Option<String>>(1)?,
                ))
            })
        {
            for row in rows.flatten() {
                self.stats.lid_legacy_rows += 1;
                let (lid, phone) = row;
                let mut keys = Vec::new();
                if let Some(l) = lid.as_deref().map(normalize_key).filter(|s| !s.is_empty()) {
                    self.register_person_jid(&l);
                    keys.push(l);
                }
                if let Some(p) = phone.as_deref().and_then(digits_only) {
                    let p_jid = format!("{p}@s.whatsapp.net");
                    self.register_person_jid(&p_jid);
                    keys.push(p_jid);
                    keys.push(p);
                }
                self.link_all(&keys);
            }
        }
    }

    fn load_chat_storage(&mut self, conn: &Connection, policy: &SessionAccessPolicy) {
        // ZWAPROFILEPUSHNAME
        if let Ok(mut stmt) = conn.prepare("SELECT ZJID, ZPUSHNAME FROM ZWAPROFILEPUSHNAME")
            && let Ok(rows) = stmt.query_map([], |row| {
                Ok((
                    row.get::<_, Option<String>>(0)?,
                    row.get::<_, Option<String>>(1)?,
                ))
            })
        {
            for row in rows.flatten() {
                let (jid, pname) = row;
                if let Some(j) = jid.as_deref().map(normalize_key).filter(|s| !s.is_empty()) {
                    self.stats.push_name_rows += 1;
                    if is_person_jid(&j) {
                        self.register_person_jid(&j);
                    }
                    if let Some(name) = pick_non_empty(&[pname.as_deref()]) {
                        self.push_names.entry(j).or_insert(name);
                    }
                }
            }
        }

        // ZWACHATSESSION (skip hidden/removed chats so they don't populate contact index)
        if let Ok(mut stmt) = conn.prepare(
            "SELECT ZCONTACTJID, ZPARTNERNAME, ZSESSIONTYPE, Z_PK \
             FROM ZWACHATSESSION \
             WHERE COALESCE(ZREMOVED, 0) = 0 AND COALESCE(ZHIDDEN, 0) = 0",
        ) && let Ok(rows) = stmt.query_map([], |row| {
            Ok((
                row.get::<_, Option<String>>(0)?,
                row.get::<_, Option<String>>(1)?,
                row.get::<_, Option<i64>>(2)?,
                row.get::<_, i64>(3)?,
            ))
        }) {
            for row in rows.flatten() {
                let (jid, partner, stype, chat_pk) = row;
                if !policy.is_pk_allowed(chat_pk) {
                    continue;
                }
                if let Some(j) = jid.as_deref().map(normalize_key).filter(|s| !s.is_empty()) {
                    let name = pick_non_empty(&[partner.as_deref()]);
                    match stype.unwrap_or(0) {
                        0 => {
                            if is_person_jid(&j) {
                                self.register_person_jid(&j);
                            }
                            if let Some(n) = name {
                                self.dm_session_names.entry(j).or_insert(n);
                            }
                        }
                        1 => {
                            if let Some(n) = name {
                                self.group_names.entry(j).or_insert(n);
                            }
                        }
                        _ => {}
                    }
                }
            }
        }

        // ZWAGROUPMEMBER (only from non-hidden, non-removed group sessions)
        if let Ok(mut stmt) = conn.prepare(
            "SELECT gm.ZMEMBERJID, gm.ZCONTACTNAME, gm.ZFIRSTNAME, s.Z_PK \
             FROM ZWAGROUPMEMBER gm \
             JOIN ZWACHATSESSION s ON gm.ZCHATSESSION = s.Z_PK \
             WHERE COALESCE(s.ZREMOVED, 0) = 0 AND COALESCE(s.ZHIDDEN, 0) = 0",
        ) && let Ok(rows) = stmt.query_map([], |row| {
            Ok((
                row.get::<_, Option<String>>(0)?,
                row.get::<_, Option<String>>(1)?,
                row.get::<_, Option<String>>(2)?,
                row.get::<_, i64>(3)?,
            ))
        }) {
            for row in rows.flatten() {
                let (jid, cname, fname, chat_pk) = row;
                if !policy.is_pk_allowed(chat_pk) {
                    continue;
                }
                if let Some(j) = jid.as_deref().map(normalize_key).filter(|s| !s.is_empty()) {
                    if is_person_jid(&j) {
                        self.register_person_jid(&j);
                    }
                    if let Some(name) = pick_non_empty(&[cname.as_deref(), fname.as_deref()]) {
                        self.group_member_names.entry(j).or_insert(name);
                    }
                }
            }
        }

        // ZWAMESSAGE latest push names per sender (non-hidden, non-removed chats)
        if let Ok(mut stmt) = conn.prepare(
            "SELECT COALESCE(gm.ZMEMBERJID, m.ZFROMJID) AS sender_jid, m.ZPUSHNAME, s.Z_PK \
             FROM ZWAMESSAGE m \
             JOIN ZWACHATSESSION s ON m.ZCHATSESSION = s.Z_PK \
             LEFT JOIN ZWAGROUPMEMBER gm ON m.ZGROUPMEMBER = gm.Z_PK \
             WHERE COALESCE(s.ZREMOVED, 0) = 0 AND COALESCE(s.ZHIDDEN, 0) = 0 \
               AND m.ZISFROMME = 0 AND m.ZPUSHNAME IS NOT NULL AND m.ZPUSHNAME != '' \
             ORDER BY m.Z_PK DESC",
        ) && let Ok(rows) = stmt.query_map([], |row| {
            Ok((
                row.get::<_, Option<String>>(0)?,
                row.get::<_, Option<String>>(1)?,
                row.get::<_, i64>(2)?,
            ))
        }) {
            for row in rows.flatten() {
                let (jid, pname, chat_pk) = row;
                if !policy.is_pk_allowed(chat_pk) {
                    continue;
                }
                if let Some(j) = jid.as_deref().map(normalize_key).filter(|s| !s.is_empty())
                    && is_person_jid(&j)
                {
                    self.register_person_jid(&j);
                    if let Some(name) = pick_non_empty(&[pname.as_deref()]) {
                        self.message_push_names.entry(j).or_insert(name);
                    }
                }
            }
        }
    }

    fn infer_my_jids_from_replies(&mut self, conn: &Connection, policy: &SessionAccessPolicy) {
        let mut my_stanzas = HashSet::new();
        if let Ok(mut stmt) = conn.prepare(
            "SELECT ZCHATSESSION, ZSTANZAID FROM ZWAMESSAGE WHERE ZISFROMME = 1 AND ZSTANZAID IS NOT NULL",
        ) && let Ok(rows) = stmt.query_map([], |row| Ok((row.get::<_,i64>(0)?,row.get::<_,String>(1)?)))
        {
            for (chat_pk, stanza) in rows.flatten() {
                if policy.is_pk_allowed(chat_pk) && !stanza.is_empty() {
                    my_stanzas.insert((chat_pk,stanza));
                }
            }
        }
        if my_stanzas.is_empty() {
            return;
        }

        if let Ok(mut stmt) = conn.prepare(
            "SELECT m.ZCHATSESSION, mi.ZMETADATA FROM ZWAMESSAGE m
             JOIN ZWAMEDIAITEM mi ON m.ZMEDIAITEM = mi.Z_PK WHERE mi.ZMETADATA IS NOT NULL",
        ) && let Ok(rows) = stmt.query_map([], |row| {
            Ok((row.get::<_, i64>(0)?, row.get::<_, Vec<u8>>(1)?))
        }) {
            for (chat_pk, blob) in rows.flatten() {
                if !policy.is_pk_allowed(chat_pk) {
                    continue;
                }
                let meta = parse_zmetadata(&blob);
                if let (Some(stanza), Some(sender)) = (meta.reply_stanza_id, meta.reply_sender_jid)
                    && my_stanzas.contains(&(chat_pk, stanza))
                {
                    self.mark_as_me(&normalize_key(&sender));
                }
            }
        }
    }

    fn mark_as_me(&mut self, key: &str) {
        if key.is_empty() {
            return;
        }
        let eq = self.equivalent_keys(key);
        for k in eq {
            self.my_keys.insert(k);
        }
    }

    fn register_person_jid(&mut self, jid: &str) {
        if is_person_jid(jid) {
            self.known_person_jids.insert(jid.to_string());
        }
        if let Some(d) = extract_digits(jid) {
            self.digits_to_jid
                .entry(d.clone())
                .or_insert_with(|| jid.to_string());
            self.link_pair(jid, &d);
        }
    }

    fn link_all(&mut self, keys: &[String]) {
        for i in 0..keys.len() {
            for j in (i + 1)..keys.len() {
                self.link_pair(&keys[i], &keys[j]);
            }
        }
    }

    fn link_pair(&mut self, a: &str, b: &str) {
        if a.is_empty() || b.is_empty() || a == b {
            return;
        }
        self.links
            .entry(a.to_string())
            .or_default()
            .insert(b.to_string());
        self.links
            .entry(b.to_string())
            .or_default()
            .insert(a.to_string());
    }

    /// BFS across equivalence links to gather all equivalent keys (LID, phone JID, digits).
    pub fn equivalent_keys(&self, key: &str) -> Vec<String> {
        let start = normalize_key(key);
        if start.is_empty() {
            return Vec::new();
        }
        let mut visited = HashSet::new();
        let mut queue = std::collections::VecDeque::new();
        let mut out = Vec::new();

        visited.insert(start.clone());
        queue.push_back(start.clone());

        if let Some(d) = extract_digits(&start)
            && visited.insert(d.clone())
        {
            queue.push_back(d);
        }

        while let Some(cur) = queue.pop_front() {
            out.push(cur.clone());
            if let Some(neighbors) = self.links.get(&cur) {
                for n in neighbors {
                    if visited.insert(n.clone()) {
                        queue.push_back(n.clone());
                    }
                }
            }
        }
        out
    }

    pub fn is_me(&self, jid_or_id: &str) -> bool {
        let norm = normalize_key(jid_or_id);
        if self.my_keys.contains(&norm) {
            return true;
        }
        if let Some(d) = extract_digits(&norm)
            && self.my_keys.contains(&d)
        {
            return true;
        }
        false
    }

    pub fn resolve_chat_name(
        &self,
        chat_jid: &str,
        partner_name: Option<&str>,
        is_group: bool,
    ) -> String {
        let norm = normalize_key(chat_jid);
        if let Some(alias) = self.aliases.get(&norm) {
            return alias.clone();
        }
        if is_group {
            if let Some(p) = pick_non_empty(&[partner_name]) {
                return p;
            }
            if let Some(g) = self.group_names.get(&norm) {
                return g.clone();
            }
            return chat_jid.to_string();
        }
        self.resolve_person(&norm, partner_name).display_name
    }

    pub fn resolve_person(&self, jid_or_id: &str, inline_hint: Option<&str>) -> ResolvedIdentity {
        let norm = normalize_key(jid_or_id);
        let eq = self.equivalent_keys(&norm);

        let mut lid: Option<String> = None;
        let mut phone_jid: Option<String> = None;
        let mut phone_number: Option<String> = None;
        let mut is_me = false;

        for k in &eq {
            if k.ends_with("@lid") && lid.is_none() {
                lid = Some(k.clone());
            } else if k.ends_with("@s.whatsapp.net") && phone_jid.is_none() {
                phone_jid = Some(k.clone());
                if let Some(d) = extract_digits(k) {
                    phone_number = Some(d);
                }
            }
            if self.my_keys.contains(k) {
                is_me = true;
            }
        }

        let (display_name, source) = self
            .lookup_layer(&eq, &self.aliases)
            .map(|n| (n, "alias"))
            .or_else(|| {
                self.lookup_layer(&eq, &self.contacts_names)
                    .map(|n| (n, "contacts_v2"))
            })
            .or_else(|| {
                self.lookup_layer(&eq, &self.lid_names)
                    .map(|n| (n, "lid_db"))
            })
            .or_else(|| {
                self.lookup_layer(&eq, &self.dm_session_names)
                    .map(|n| (n, "chat_session"))
            })
            .or_else(|| {
                self.lookup_layer(&eq, &self.push_names)
                    .map(|n| (n, "push_name"))
            })
            .or_else(|| {
                self.lookup_layer(&eq, &self.group_member_names)
                    .map(|n| (n, "group_member"))
            })
            .or_else(|| pick_non_empty(&[inline_hint]).map(|n| (n, "message_push_name")))
            .or_else(|| {
                self.lookup_layer(&eq, &self.message_push_names)
                    .map(|n| (n, "message_push_name"))
            })
            .or_else(|| {
                phone_number
                    .as_ref()
                    .map(|p| (format!("+{p}"), "phone_number"))
            })
            .unwrap_or_else(|| (norm.clone(), "jid"));

        ResolvedIdentity {
            id: norm,
            display_name,
            source: source.to_string(),
            lid,
            phone_jid,
            phone_number,
            is_me,
        }
    }

    /// Replace `@<7..20 digits>` WhatsApp mention tokens in message text with `@<DisplayName>`.
    pub fn resolve_mentions_in_text(&self, text: &str) -> String {
        if !text.contains('@') {
            return text.to_string();
        }
        let bytes = text.as_bytes();
        let mut out = String::with_capacity(text.len());
        let mut i = 0usize;

        while i < bytes.len() {
            if bytes[i] == b'@' {
                let prev_is_alnum = i > 0 && bytes[i - 1].is_ascii_alphanumeric();
                if !prev_is_alnum {
                    let start = i + 1;
                    let mut end = start;
                    while end < bytes.len() && bytes[end].is_ascii_digit() {
                        end += 1;
                    }
                    let digit_len = end - start;
                    if (7..=20).contains(&digit_len) {
                        let digits = &text[start..end];
                        let lookup_key = self
                            .digits_to_jid
                            .get(digits)
                            .map(String::as_str)
                            .unwrap_or(digits);
                        let resolved = self.resolve_person(lookup_key, None);
                        if resolved.source != "jid" {
                            out.push('@');
                            out.push_str(&resolved.display_name);
                            i = end;
                            continue;
                        }
                    }
                }
            }
            let ch = text[i..].chars().next().unwrap();
            out.push(ch);
            i += ch.len_utf8();
        }

        out
    }

    /// Return deduplicated list of person identities.
    /// If `scoped_jids` is `Some(set)`, restrict output only to identities whose equivalent keys intersect `set`.
    pub fn list_contacts_filtered(
        &self,
        query: Option<&str>,
        scoped_jids: Option<&HashSet<String>>,
        limit: usize,
    ) -> Vec<ResolvedIdentity> {
        let q = query
            .map(|s| s.trim().to_lowercase())
            .filter(|s| !s.is_empty());

        let mut seen = HashSet::new();
        let mut results = Vec::new();

        let mut all_jids: Vec<&String> = self.known_person_jids.iter().collect();
        all_jids.sort();

        for jid in all_jids {
            if seen.contains(jid) {
                continue;
            }
            let eq = self.equivalent_keys(jid);
            for k in &eq {
                seen.insert(k.clone());
            }

            if let Some(allowed) = scoped_jids
                && !eq.iter().any(|k| allowed.contains(k))
            {
                continue;
            }

            let canonical = eq
                .iter()
                .find(|k| k.ends_with("@lid"))
                .or_else(|| eq.iter().find(|k| k.ends_with("@s.whatsapp.net")))
                .map(String::as_str)
                .unwrap_or(jid.as_str());

            let identity = self.resolve_person(canonical, None);
            if let Some(ref q_str) = q {
                let matches = identity.display_name.to_lowercase().contains(q_str)
                    || identity.id.to_lowercase().contains(q_str)
                    || identity
                        .lid
                        .as_deref()
                        .is_some_and(|s| s.to_lowercase().contains(q_str))
                    || identity
                        .phone_jid
                        .as_deref()
                        .is_some_and(|s| s.to_lowercase().contains(q_str))
                    || identity
                        .phone_number
                        .as_deref()
                        .is_some_and(|s| s.contains(q_str));
                if !matches {
                    continue;
                }
            }
            results.push(identity);
        }

        results.sort_by(|a, b| {
            let a_named = a.source != "jid" && a.source != "phone_number";
            let b_named = b.source != "jid" && b.source != "phone_number";
            b_named.cmp(&a_named).then_with(|| {
                a.display_name
                    .to_lowercase()
                    .cmp(&b.display_name.to_lowercase())
            })
        });
        results.truncate(limit);
        results
    }

    fn lookup_layer(&self, keys: &[String], map: &HashMap<String, String>) -> Option<String> {
        for k in keys {
            if let Some(v) = map.get(k)
                && !v.trim().is_empty()
            {
                return Some(v.clone());
            }
        }
        None
    }
}

pub fn normalize_key(raw: &str) -> String {
    raw.trim().to_lowercase()
}

pub fn is_person_jid(jid: &str) -> bool {
    jid.ends_with("@lid") || jid.ends_with("@s.whatsapp.net")
}

pub fn extract_digits(jid_or_phone: &str) -> Option<String> {
    let head = jid_or_phone.split('@').next().unwrap_or(jid_or_phone);
    digits_only(head)
}

pub fn digits_only(raw: &str) -> Option<String> {
    let d: String = raw.chars().filter(|c| c.is_ascii_digit()).collect();
    if d.len() >= 5 { Some(d) } else { None }
}

fn pick_non_empty(candidates: &[Option<&str>]) -> Option<String> {
    for s in candidates.iter().flatten() {
        let trimmed = s.trim();
        if !trimmed.is_empty() {
            return Some(trimmed.to_string());
        }
    }
    None
}

fn combine_names(given: Option<&str>, last: Option<&str>) -> Option<String> {
    let g = given.map(str::trim).unwrap_or("");
    let l = last.map(str::trim).unwrap_or("");
    match (g.is_empty(), l.is_empty()) {
        (true, true) => None,
        (false, true) => Some(g.to_string()),
        (true, false) => Some(l.to_string()),
        (false, false) => Some(format!("{g} {l}")),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn setup_mock_dbs() -> (Connection, Connection, Connection) {
        let chat = Connection::open_in_memory().unwrap();
        chat.execute_batch(
            "CREATE TABLE ZWAPROFILEPUSHNAME (Z_PK INTEGER PRIMARY KEY, ZJID VARCHAR, ZPUSHNAME VARCHAR);
             CREATE TABLE ZWACHATSESSION (Z_PK INTEGER PRIMARY KEY, ZCONTACTJID VARCHAR, ZPARTNERNAME VARCHAR, ZSESSIONTYPE INTEGER, ZREMOVED INTEGER DEFAULT 0, ZHIDDEN INTEGER DEFAULT 0);
             CREATE TABLE ZWAGROUPMEMBER (Z_PK INTEGER PRIMARY KEY, ZCHATSESSION INTEGER, ZMEMBERJID VARCHAR, ZCONTACTNAME VARCHAR, ZFIRSTNAME VARCHAR);
             CREATE TABLE ZWAMESSAGE (Z_PK INTEGER PRIMARY KEY, ZCHATSESSION INTEGER, ZGROUPMEMBER INTEGER, ZISFROMME INTEGER, ZFROMJID VARCHAR, ZPUSHNAME VARCHAR, ZSTANZAID VARCHAR);
             CREATE TABLE ZWAMEDIAITEM (Z_PK INTEGER PRIMARY KEY, ZMETADATA BLOB);
             INSERT INTO ZWAPROFILEPUSHNAME VALUES (1, '14155551234@s.whatsapp.net', 'Alice Push');
             INSERT INTO ZWACHATSESSION VALUES (1, '111222333444@lid', 'Bob Session', 0, 0, 0);
             INSERT INTO ZWACHATSESSION VALUES (2, '120363000001@g.us', 'Team', 1, 0, 0);
             INSERT INTO ZWAGROUPMEMBER VALUES (1, 2, '111222333444@lid', NULL, NULL);
             INSERT INTO ZWAGROUPMEMBER VALUES (2, 2, '999888777666@lid', NULL, NULL);",
        )
        .unwrap();

        let contacts = Connection::open_in_memory().unwrap();
        contacts
            .execute_batch(
                "CREATE TABLE ZWAADDRESSBOOKCONTACT (Z_PK INTEGER PRIMARY KEY, ZLID VARCHAR, ZWHATSAPPID VARCHAR, ZPHONENUMBER VARCHAR, ZFULLNAME VARCHAR, ZBUSINESSNAME VARCHAR, ZGIVENNAME VARCHAR, ZLASTNAME VARCHAR);
                 INSERT INTO ZWAADDRESSBOOKCONTACT VALUES (1, NULL, '14155551234@s.whatsapp.net', '+1 415 555 1234', 'Alice Work', NULL, 'Alice', 'Work');",
            )
            .unwrap();

        let lid = Connection::open_in_memory().unwrap();
        lid.execute_batch(
            "CREATE TABLE ZWAZACCOUNT (Z_PK INTEGER PRIMARY KEY, ZIDENTIFIER VARCHAR, ZPHONENUMBER VARCHAR, ZDISPLAYNAME VARCHAR, ZUSERNAME VARCHAR);
             CREATE TABLE ZWALIDPROPERTIES (Z_PK INTEGER PRIMARY KEY, ZLID VARCHAR, ZDISPLAYNAME VARCHAR, ZUSERNAME VARCHAR);
             CREATE TABLE ZWAPHONENUMBERLIDPAIR (Z_PK INTEGER PRIMARY KEY, ZLID VARCHAR, ZPHONENUMBER VARCHAR);
             INSERT INTO ZWAZACCOUNT VALUES (1, '999888777666@lid', '14155551234', NULL, NULL);",
        )
        .unwrap();

        (chat, contacts, lid)
    }

    #[test]
    fn resolves_lid_via_zwazaccount_to_contacts_v2() {
        let (chat, contacts, lid) = setup_mock_dbs();
        let idx = IdentityIndex::build(
            &chat,
            Some(&contacts),
            Some(&lid),
            &HashMap::new(),
            &[],
            &SessionAccessPolicy {
                accessible_pks: HashSet::from([1, 2]),
                ..Default::default()
            },
        );

        let res = idx.resolve_person("999888777666@lid", None);
        assert_eq!(res.display_name, "Alice Work");
        assert_eq!(res.source, "contacts_v2");
        assert_eq!(res.phone_number.as_deref(), Some("14155551234"));
    }

    #[test]
    fn alias_overrides_all_sources_and_rewrites_mentions() {
        let (chat, contacts, lid) = setup_mock_dbs();
        let mut aliases = HashMap::new();
        aliases.insert("111222333444@lid".to_string(), "Boss Bob".to_string());
        let idx = IdentityIndex::build(
            &chat,
            Some(&contacts),
            Some(&lid),
            &aliases,
            &[],
            &SessionAccessPolicy {
                accessible_pks: HashSet::from([1, 2]),
                ..Default::default()
            },
        );

        let res = idx.resolve_person("111222333444@lid", None);
        assert_eq!(res.display_name, "Boss Bob");
        assert_eq!(res.source, "alias");

        let rewritten =
            idx.resolve_mentions_in_text("Hi @999888777666 and @111222333444, mail me@example.com");
        assert_eq!(
            rewritten,
            "Hi @Alice Work and @Boss Bob, mail me@example.com"
        );
    }
}
