use crate::db::WhatsAppStore;
use anyhow::Result;

pub fn run_doctor(store: &WhatsAppStore, as_json: bool) -> Result<()> {
    store.check_access()?;
    let report = store.status()?;

    if as_json {
        println!("{}", serde_json::to_string_pretty(&report)?);
        return Ok(());
    }

    println!("wa-mcp doctor (strictly read-only, no message content read)");
    println!("===========================================================");
    println!("Data directory : {}", report.data_dir);
    println!(
        "Databases      : ChatStorage={} | ContactsV2={} | LID={}",
        yes_no(report.databases.chat_storage),
        yes_no(report.databases.contacts_v2),
        yes_no(report.databases.lid)
    );
    println!(
        "Access policy  : allowlist={} | excluded_sessions={}",
        if report.allowlist_active { "ON" } else { "OFF" },
        report.excluded_sessions
    );
    if report.stale_snapshot {
        println!(
            "WARNING        : serving stale snapshot ({})",
            report.stale_reason.as_deref().unwrap_or("refresh failed")
        );
    }
    println!();
    println!("Chats & Messages:");
    println!(
        "  Sessions     : {} total ({} DM, {} groups)",
        report.chats.total_sessions, report.chats.dm_chats, report.chats.group_chats
    );
    println!(
        "  Unread       : {} chats ({} unread messages)",
        report.chats.unread_chats, report.chats.total_unread_messages
    );
    println!("  Messages     : {}", report.messages.total_messages);
    println!(
        "  Latest msg   : {}",
        report
            .messages
            .latest_message_at
            .as_deref()
            .unwrap_or("(none)")
    );
    println!();
    println!("3-DB Identity Resolution:");
    println!(
        "  Named chats  : {}/{} ({:.1}%)",
        report.identity.sessions_named,
        report.identity.sessions_total,
        pct(
            report.identity.sessions_named,
            report.identity.sessions_total
        )
    );
    println!(
        "  Group members: {}/{} named ({:.1}%), +{} resolved to phone",
        report.identity.group_members_named,
        report.identity.group_members_total,
        pct(
            report.identity.group_members_named,
            report.identity.group_members_total
        ),
        report.identity.group_members_phone_only
    );
    println!(
        "  Sources      : ContactsV2={} | LID.ZWAZACCOUNT={} | LID.legacy={} | PushNames={} | Aliases={}",
        report.identity.contacts_v2_rows,
        report.identity.lid_zwazaccount_rows,
        report.identity.lid_legacy_rows,
        report.identity.push_name_rows,
        report.identity.configured_aliases
    );
    println!(
        "  Self IDs     : {} detected/configured (used for @mention-of-me detection)",
        report.identity.detected_my_ids
    );
    println!();
    println!("Local Media Cache (3-State):");
    println!(
        "  Total media  : {} (downloaded={}, thumbnail_only={}, not_downloaded={})",
        report.media.total_media_messages,
        report.media.downloaded,
        report.media.thumbnail_only,
        report.media.not_downloaded
    );
    for (kind, stats) in &report.media.by_type {
        println!(
            "    - {:<10}: total={:<4} downloaded={:<4} thumb_only={:<4} not_downloaded={}",
            kind, stats.total, stats.downloaded, stats.thumbnail_only, stats.not_downloaded
        );
    }

    Ok(())
}

fn yes_no(b: bool) -> &'static str {
    if b { "OK" } else { "MISSING" }
}

fn pct(num: usize, den: usize) -> f64 {
    if den == 0 {
        100.0
    } else {
        (num as f64 / den as f64) * 100.0
    }
}
