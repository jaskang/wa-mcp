use image::{Rgb, RgbImage};
use rusqlite::Connection;
use std::collections::HashMap;
use std::path::Path;
use std::sync::Arc;
use tempfile::TempDir;
use wa_mcp::cli::install::render_plist;
use wa_mcp::config::AppConfig;
use wa_mcp::db::WhatsAppStore;
use wa_mcp::db::chat::{
    ChatFilter, collect_accessible_person_jids, get_status, list_chats, list_group_members,
};
use wa_mcp::db::media::{MediaCacheStatus, get_image, get_media_info};
use wa_mcp::db::message::{GetMessagesQuery, SearchMessagesQuery, get_messages, search_messages};

fn encode_pb_string(field_num: u64, value: &str) -> Vec<u8> {
    let mut out = Vec::new();
    let mut tag = (field_num << 3) | 2;
    loop {
        let mut b = (tag & 0x7F) as u8;
        tag >>= 7;
        if tag != 0 {
            b |= 0x80;
        }
        out.push(b);
        if tag == 0 {
            break;
        }
    }
    let bytes = value.as_bytes();
    let mut l = bytes.len() as u64;
    loop {
        let mut b = (l & 0x7F) as u8;
        l >>= 7;
        if l != 0 {
            b |= 0x80;
        }
        out.push(b);
        if l == 0 {
            break;
        }
    }
    out.extend_from_slice(bytes);
    out
}

fn build_fixture() -> (TempDir, WhatsAppStore) {
    let dir = TempDir::new().unwrap();
    let root = dir.path();

    let img_dir = root.join("Message/Media/chat1");
    std::fs::create_dir_all(&img_dir).unwrap();
    let mut img = RgbImage::new(2000, 1000);
    for px in img.pixels_mut() {
        *px = Rgb([40, 120, 200]);
    }
    img.save(img_dir.join("screenshot.png")).unwrap();

    let mut thumb = RgbImage::new(100, 100);
    for px in thumb.pixels_mut() {
        *px = Rgb([200, 80, 60]);
    }
    thumb.save(img_dir.join("preview.jpg")).unwrap();

    // 1. ContactsV2.sqlite
    let contacts = Connection::open(root.join("ContactsV2.sqlite")).unwrap();
    contacts
        .execute_batch(
            "CREATE TABLE ZWAADDRESSBOOKCONTACT (
                Z_PK INTEGER PRIMARY KEY, ZLID VARCHAR, ZWHATSAPPID VARCHAR,
                ZPHONENUMBER VARCHAR, ZFULLNAME VARCHAR, ZBUSINESSNAME VARCHAR,
                ZGIVENNAME VARCHAR, ZLASTNAME VARCHAR
            );
            INSERT INTO ZWAADDRESSBOOKCONTACT VALUES
                (1, NULL, '14155550101@s.whatsapp.net', '+1 415 555 0101', 'Alice Chen', NULL, 'Alice', 'Chen');",
        )
        .unwrap();

    // 2. LID.sqlite (macOS WhatsApp 27.x ZWAZACCOUNT schema with NULL ZDISPLAYNAME)
    let lid = Connection::open(root.join("LID.sqlite")).unwrap();
    lid.execute_batch(
        "CREATE TABLE ZWAZACCOUNT (
            Z_PK INTEGER PRIMARY KEY, ZIDENTIFIER VARCHAR, ZPHONENUMBER VARCHAR,
            ZDISPLAYNAME VARCHAR, ZUSERNAME VARCHAR
        );
        CREATE TABLE ZWALIDPROPERTIES (
            Z_PK INTEGER PRIMARY KEY, ZLID VARCHAR, ZDISPLAYNAME VARCHAR, ZUSERNAME VARCHAR
        );
        CREATE TABLE ZWAPHONENUMBERLIDPAIR (
            Z_PK INTEGER PRIMARY KEY, ZLID VARCHAR, ZPHONENUMBER VARCHAR
        );
        INSERT INTO ZWAZACCOUNT VALUES
            (1, '100000000001@lid', '14155550101', NULL, NULL),
            (2, '100000000002@lid', '14155550202', NULL, NULL),
            (3, '999999999999@lid', '8613800138000', NULL, NULL);",
    )
    .unwrap();

    // 3. ChatStorage.sqlite in WAL mode
    let chat = Connection::open(root.join("ChatStorage.sqlite")).unwrap();
    chat.execute_batch(
        "PRAGMA journal_mode = WAL;
        CREATE TABLE ZWAPROFILEPUSHNAME (Z_PK INTEGER PRIMARY KEY, ZJID VARCHAR, ZPUSHNAME VARCHAR);
        CREATE TABLE ZWACHATSESSION (
            Z_PK INTEGER PRIMARY KEY, ZCONTACTJID VARCHAR, ZPARTNERNAME VARCHAR,
            ZSESSIONTYPE INTEGER, ZUNREADCOUNT INTEGER, ZARCHIVED INTEGER,
            ZREMOVED INTEGER, ZHIDDEN INTEGER, ZMESSAGECOUNTER INTEGER,
            ZLASTMESSAGEDATE TIMESTAMP, ZLASTMESSAGETEXT VARCHAR
        );
        CREATE TABLE ZWAGROUPMEMBER (
            Z_PK INTEGER PRIMARY KEY, ZCHATSESSION INTEGER, ZMEMBERJID VARCHAR,
            ZCONTACTNAME VARCHAR, ZFIRSTNAME VARCHAR, ZISADMIN INTEGER, ZISACTIVE INTEGER
        );
        CREATE TABLE ZWAMEDIAITEM (
            Z_PK INTEGER PRIMARY KEY, ZFILESIZE INTEGER, ZMOVIEDURATION INTEGER,
            ZTITLE VARCHAR, ZMEDIALOCALPATH VARCHAR, ZXMPPTHUMBPATH VARCHAR,
            ZTHUMBNAILLOCALPATH VARCHAR, ZMETADATA BLOB
        );
        CREATE TABLE ZWAMESSAGE (
            Z_PK INTEGER PRIMARY KEY, ZSTANZAID VARCHAR, ZCHATSESSION INTEGER,
            ZGROUPMEMBER INTEGER, ZMEDIAITEM INTEGER, ZMESSAGEDATE TIMESTAMP,
            ZISFROMME INTEGER, ZFROMJID VARCHAR, ZPUSHNAME VARCHAR,
            ZMESSAGETYPE INTEGER, ZTEXT VARCHAR
        );

        INSERT INTO ZWAPROFILEPUSHNAME VALUES (1, '14155550202@s.whatsapp.net', 'Bob PM');

        INSERT INTO ZWACHATSESSION VALUES
            (1, '120363000001@g.us', 'Engineering Sync', 1, 2, 0, 0, 0, 5, 819100500.0, 'Please check @999999999999'),
            (2, '100000000001@lid', NULL, 0, 0, 0, 0, 0, 1, 819000100.0, 'Hey!'),
            (3, '777777777777@lid', 'Secret Hidden Chat', 0, 1, 0, 0, 1, 1, 819100600.0, 'topsecret');

        INSERT INTO ZWAGROUPMEMBER VALUES
            (10, 1, '100000000001@lid', NULL, NULL, 1, 1),
            (11, 1, '100000000002@lid', NULL, NULL, 0, 1);

        -- Msg 1: sent by me in chat 1
        INSERT INTO ZWAMESSAGE VALUES
            (1, 'STANZA_ME_1', 1, NULL, NULL, 819100100.0, 1, NULL, NULL, 0, 'Deploy is scheduled for Friday.');

        -- Msg 2: Alice replies to my message and @mentions me!
        INSERT INTO ZWAMEDIAITEM VALUES (100, 0, 0, NULL, NULL, NULL, NULL, NULL);
        INSERT INTO ZWAMESSAGE VALUES
            (2, 'STANZA_ALICE_2', 1, 10, 100, 819100200.0, 0, '120363000001@g.us', 'Alice', 0, 'Sounds good @999999999999, cc @100000000002');

        -- Msg 3: Bob sends downloaded screenshot
        INSERT INTO ZWAMEDIAITEM VALUES (101, 45000, 0, 'error.png', 'Media/chat1/screenshot.png', 'Media/chat1/preview.jpg', NULL, NULL);
        INSERT INTO ZWAMESSAGE VALUES
            (3, 'STANZA_BOB_3', 1, 11, 101, 819100300.0, 0, '120363000001@g.us', 'Bob', 1, 'See this error screenshot');

        -- Msg 4: Bob sends image with thumbnail only
        INSERT INTO ZWAMEDIAITEM VALUES (102, 120000, 0, NULL, NULL, 'Media/chat1/preview.jpg', NULL, NULL);
        INSERT INTO ZWAMESSAGE VALUES
            (4, 'STANZA_BOB_4', 1, 11, 102, 819100400.0, 0, '120363000001@g.us', 'Bob', 1, NULL);

        -- Msg 5: Video not downloaded
        INSERT INTO ZWAMEDIAITEM VALUES (103, 999999, 15, NULL, NULL, NULL, NULL, NULL);
        INSERT INTO ZWAMESSAGE VALUES
            (5, 'STANZA_ALICE_5', 1, 10, 103, 819100500.0, 0, '120363000001@g.us', 'Alice', 2, NULL);

        -- Msg 6: DM in chat 2
        INSERT INTO ZWAMESSAGE VALUES
            (6, 'STANZA_DM_6', 2, NULL, NULL, 819000100.0, 0, '100000000001@lid', 'Alice', 0, 'Private DM hello');

        -- Msg 7: Hidden chat 3 message with media (must NEVER be accessible!)
        INSERT INTO ZWAMEDIAITEM VALUES (104, 45000, 0, 'secret.png', 'Media/chat1/screenshot.png', 'Media/chat1/preview.jpg', NULL, NULL);
        INSERT INTO ZWAMESSAGE VALUES
            (7, 'STANZA_HIDDEN_7', 3, NULL, 104, 819100600.0, 0, '777777777777@lid', 'HiddenPerson', 1, 'topsecret hidden keyword');",
    )
    .unwrap();

    let mut meta_blob = Vec::new();
    meta_blob.extend_from_slice(&encode_pb_string(5, "STANZA_ME_1"));
    meta_blob.extend_from_slice(&encode_pb_string(6, "999999999999@lid"));
    meta_blob.extend_from_slice(&encode_pb_string(8, "999999999999@lid"));
    meta_blob.extend_from_slice(&encode_pb_string(8, "100000000002@lid"));
    chat.execute(
        "UPDATE ZWAMEDIAITEM SET ZMETADATA = ?1 WHERE Z_PK = 100",
        [meta_blob],
    )
    .unwrap();

    let mut cfg = AppConfig::default();
    let mut aliases = HashMap::new();
    aliases.insert("999999999999@lid".to_string(), "Jarax".to_string());
    cfg.aliases = aliases;

    let store = WhatsAppStore::with_data_dir(root.to_path_buf(), cfg);
    (dir, store)
}

#[test]
fn end_to_end_queries_and_identity_resolution() {
    let (_dir, store) = build_fixture();

    store
        .with_snapshot(|view| {
            // 1. list_chats excludes hidden chat 3
            let unread = list_chats(view, ChatFilter::Unread, 10, false)?;
            assert_eq!(unread.len(), 1);
            assert_eq!(unread[0].name, "Engineering Sync");
            assert_eq!(unread[0].unread_count, 2);
            assert_eq!(
                unread[0].last_message_preview.as_deref(),
                Some("Please check @Jarax")
            );

            let dms = list_chats(view, ChatFilter::Dm, 10, false)?;
            assert_eq!(dms.len(), 1);
            assert_eq!(dms[0].name, "Alice Chen");

            // 2. list_group_members
            let members = list_group_members(view, "120363000001@g.us", None)?;
            assert_eq!(members.len(), 2);
            assert_eq!(members[0].identity.display_name, "Alice Chen");
            assert!(members[0].is_admin);
            assert_eq!(members[1].identity.display_name, "Bob PM");

            // 3. get_messages: reply resolution, mention rewriting, auto-inferred is_me
            let res = get_messages(
                view,
                &GetMessagesQuery {
                    chat_id: Some("Engineering Sync".to_string()),
                    limit: 20,
                    ..Default::default()
                },
            )?;
            assert_eq!(res.total_returned, 5);
            let msg2 = &res.messages[1];
            assert_eq!(msg2.sender_name, "Alice Chen");
            assert_eq!(msg2.text.as_deref(), Some("Sounds good @Jarax, cc @Bob PM"));
            assert!(msg2.mentions_me);
            assert!(msg2.is_reply_to_me);
            let reply = msg2.reply_to.as_ref().unwrap();
            assert_eq!(reply.message_id, Some(1));
            assert!(reply.is_from_me);

            // 4. around_message_id within matching chat succeeds
            let ctx = get_messages(
                view,
                &GetMessagesQuery {
                    chat_id: Some("1".to_string()),
                    around_message_id: Some(3),
                    limit: 3,
                    ..Default::default()
                },
            )?;
            let ids: Vec<i64> = ctx.messages.iter().map(|m| m.message_id).collect();
            assert_eq!(ids, vec![2, 3, 4]);

            // 5. search_messages
            let found = search_messages(
                view,
                &SearchMessagesQuery {
                    query: "error".to_string(),
                    sender: Some("Bob".to_string()),
                    limit: 10,
                    ..Default::default()
                },
            )?;
            assert_eq!(found.total_returned, 1);
            assert_eq!(found.messages[0].message_id, 3);

            // 6. 3-state media info & image resizing
            let m3 = get_media_info(view, 3)?;
            assert_eq!(m3.cache_status, MediaCacheStatus::Downloaded);
            let m4 = get_media_info(view, 4)?;
            assert_eq!(m4.cache_status, MediaCacheStatus::ThumbnailOnly);
            let m5 = get_media_info(view, 5)?;
            assert_eq!(m5.cache_status, MediaCacheStatus::NotDownloaded);

            let img3 = get_image(view, 3, &store.config.media, true, Some(640))?;
            assert_eq!(img3.source_kind, "original");
            assert_eq!(img3.width, 640);
            assert_eq!(img3.height, 320);

            let img4 = get_image(view, 4, &store.config.media, true, None)?;
            assert_eq!(img4.source_kind, "thumbnail");
            assert_eq!(img4.width, 100);

            // 7. get_status reports excluded hidden session
            let st = get_status(view)?;
            assert_eq!(st.chats.total_sessions, 2);
            assert_eq!(st.excluded_sessions, 1);
            assert!(!st.stale_snapshot);
            Ok(())
        })
        .unwrap();
}

#[test]
fn regression_hidden_chat_and_cross_chat_isolation() {
    let (_dir, store) = build_fixture();

    store
        .with_snapshot(|view| {
            // Hidden chat 3 must NOT appear in search_messages
            let s = search_messages(
                view,
                &SearchMessagesQuery {
                    query: "topsecret".to_string(),
                    limit: 10,
                    ..Default::default()
                },
            )?;
            assert_eq!(s.total_returned, 0);

            // Hidden chat 3 must NOT appear in global get_messages
            let all = get_messages(
                view,
                &GetMessagesQuery {
                    limit: 50,
                    ..Default::default()
                },
            )?;
            assert!(all.messages.iter().all(|m| m.message_id != 7));

            // Hidden chat 3 media/image/around_message_id must fail
            assert!(get_media_info(view, 7).is_err());
            assert!(get_image(view, 7, &store.config.media, true, None).is_err());
            assert!(
                get_messages(
                    view,
                    &GetMessagesQuery {
                        around_message_id: Some(7),
                        limit: 5,
                        ..Default::default()
                    },
                )
                .is_err()
            );

            // Hidden chat contact must NOT leak in scoped contact list
            let scoped = collect_accessible_person_jids(view)?;
            let contacts =
                view.identity
                    .list_contacts_filtered(Some("HiddenPerson"), Some(&scoped), 10);
            assert!(contacts.is_empty());

            // Cross-chat leak regression: chat_id=1 + around_message_id=6 (belongs to chat 2) MUST error
            let cross = get_messages(
                view,
                &GetMessagesQuery {
                    chat_id: Some("1".to_string()),
                    around_message_id: Some(6),
                    limit: 5,
                    ..Default::default()
                },
            );
            assert!(cross.is_err());

            // Incompatible params with around_message_id MUST error
            let bad = get_messages(
                view,
                &GetMessagesQuery {
                    around_message_id: Some(3),
                    since: Some("2026-01-01".to_string()),
                    limit: 5,
                    ..Default::default()
                },
            );
            assert!(bad.is_err());

            Ok(())
        })
        .unwrap();
}

#[test]
fn regression_out_of_order_incremental_and_history_pagination() {
    let dir = TempDir::new().unwrap();
    let chat = Connection::open(dir.path().join("ChatStorage.sqlite")).unwrap();
    chat.execute_batch(
        "CREATE TABLE ZWAPROFILEPUSHNAME (Z_PK INTEGER PRIMARY KEY, ZJID VARCHAR, ZPUSHNAME VARCHAR);
         CREATE TABLE ZWACHATSESSION (
             Z_PK INTEGER PRIMARY KEY, ZCONTACTJID VARCHAR, ZPARTNERNAME VARCHAR,
             ZSESSIONTYPE INTEGER, ZUNREADCOUNT INTEGER, ZARCHIVED INTEGER,
             ZREMOVED INTEGER, ZHIDDEN INTEGER, ZMESSAGECOUNTER INTEGER,
             ZLASTMESSAGEDATE TIMESTAMP, ZLASTMESSAGETEXT VARCHAR
         );
         CREATE TABLE ZWAGROUPMEMBER (
             Z_PK INTEGER PRIMARY KEY, ZCHATSESSION INTEGER, ZMEMBERJID VARCHAR,
             ZCONTACTNAME VARCHAR, ZFIRSTNAME VARCHAR, ZISADMIN INTEGER, ZISACTIVE INTEGER
         );
         CREATE TABLE ZWAMEDIAITEM (
             Z_PK INTEGER PRIMARY KEY, ZFILESIZE INTEGER, ZMOVIEDURATION INTEGER,
             ZTITLE VARCHAR, ZMEDIALOCALPATH VARCHAR, ZXMPPTHUMBPATH VARCHAR,
             ZTHUMBNAILLOCALPATH VARCHAR, ZMETADATA BLOB
         );
         CREATE TABLE ZWAMESSAGE (
             Z_PK INTEGER PRIMARY KEY, ZSTANZAID VARCHAR, ZCHATSESSION INTEGER,
             ZGROUPMEMBER INTEGER, ZMEDIAITEM INTEGER, ZMESSAGEDATE TIMESTAMP,
             ZISFROMME INTEGER, ZFROMJID VARCHAR, ZPUSHNAME VARCHAR,
             ZMESSAGETYPE INTEGER, ZTEXT VARCHAR
         );
         INSERT INTO ZWACHATSESSION VALUES (1, '120363000001@g.us', 'Sync Group', 1, 0, 0, 0, 0, 3, 819100500.0, 'hi');
         -- Out-of-order timestamps vs Z_PK (exact review reproduction: 5@10:00, 6@10:05, 7@10:02)
         INSERT INTO ZWAMESSAGE VALUES
             (5, 'S5', 1, NULL, NULL, 819100000.0, 0, '1@lid', 'A', 0, 'msg 5 (10:00)'),
             (6, 'S6', 1, NULL, NULL, 819100300.0, 0, '1@lid', 'A', 0, 'msg 6 (10:05)'),
             (7, 'S7', 1, NULL, NULL, 819100120.0, 0, '1@lid', 'A', 0, 'msg 7 (10:02)');",
    )
    .unwrap();

    let store = WhatsAppStore::with_data_dir(dir.path().to_path_buf(), AppConfig::default());
    store
        .with_snapshot(|view| {
            // Incremental sync: after_message_id=5, limit=1 -> MUST return [6] then [7] with zero skipped messages!
            let p1 = get_messages(
                view,
                &GetMessagesQuery {
                    after_message_id: Some(5),
                    limit: 1,
                    ..Default::default()
                },
            )?;
            assert_eq!(p1.messages.len(), 1);
            assert_eq!(p1.messages[0].message_id, 6);
            assert!(p1.has_more);
            assert_eq!(p1.next_after_message_id, Some(6));

            let p2 = get_messages(
                view,
                &GetMessagesQuery {
                    after_message_id: p1.next_after_message_id,
                    limit: 1,
                    ..Default::default()
                },
            )?;
            assert_eq!(p2.messages.len(), 1);
            assert_eq!(p2.messages[0].message_id, 7);
            assert!(!p2.has_more);

            // Backward history paging with composite before_cursor: 10:05 (6) -> 10:02 (7) -> 10:00 (5)
            let h1 = get_messages(
                view,
                &GetMessagesQuery {
                    limit: 1,
                    ..Default::default()
                },
            )?;
            assert_eq!(h1.messages[0].message_id, 6);
            assert!(h1.has_more);

            let h2 = get_messages(
                view,
                &GetMessagesQuery {
                    before_cursor: h1.next_before_cursor,
                    limit: 1,
                    ..Default::default()
                },
            )?;
            assert_eq!(h2.messages[0].message_id, 7);
            assert!(h2.has_more);

            let h3 = get_messages(
                view,
                &GetMessagesQuery {
                    before_cursor: h2.next_before_cursor,
                    limit: 1,
                    ..Default::default()
                },
            )?;
            assert_eq!(h3.messages[0].message_id, 5);
            assert!(!h3.has_more);

            Ok(())
        })
        .unwrap();
}

#[test]
fn regression_historical_mentions_and_sender_search_beyond_2000_rows() {
    let dir = TempDir::new().unwrap();
    let mut chat = Connection::open(dir.path().join("ChatStorage.sqlite")).unwrap();
    chat.execute_batch(
        "CREATE TABLE ZWAPROFILEPUSHNAME (Z_PK INTEGER PRIMARY KEY, ZJID VARCHAR, ZPUSHNAME VARCHAR);
         CREATE TABLE ZWACHATSESSION (
             Z_PK INTEGER PRIMARY KEY, ZCONTACTJID VARCHAR, ZPARTNERNAME VARCHAR,
             ZSESSIONTYPE INTEGER, ZUNREADCOUNT INTEGER, ZARCHIVED INTEGER,
             ZREMOVED INTEGER, ZHIDDEN INTEGER, ZMESSAGECOUNTER INTEGER,
             ZLASTMESSAGEDATE TIMESTAMP, ZLASTMESSAGETEXT VARCHAR
         );
         CREATE TABLE ZWAGROUPMEMBER (
             Z_PK INTEGER PRIMARY KEY, ZCHATSESSION INTEGER, ZMEMBERJID VARCHAR,
             ZCONTACTNAME VARCHAR, ZFIRSTNAME VARCHAR, ZISADMIN INTEGER, ZISACTIVE INTEGER
         );
         CREATE TABLE ZWAMEDIAITEM (
             Z_PK INTEGER PRIMARY KEY, ZFILESIZE INTEGER, ZMOVIEDURATION INTEGER,
             ZTITLE VARCHAR, ZMEDIALOCALPATH VARCHAR, ZXMPPTHUMBPATH VARCHAR,
             ZTHUMBNAILLOCALPATH VARCHAR, ZMETADATA BLOB
         );
         CREATE TABLE ZWAMESSAGE (
             Z_PK INTEGER PRIMARY KEY, ZSTANZAID VARCHAR, ZCHATSESSION INTEGER,
             ZGROUPMEMBER INTEGER, ZMEDIAITEM INTEGER, ZMESSAGEDATE TIMESTAMP,
             ZISFROMME INTEGER, ZFROMJID VARCHAR, ZPUSHNAME VARCHAR,
             ZMESSAGETYPE INTEGER, ZTEXT VARCHAR
         );
         INSERT INTO ZWACHATSESSION VALUES (1, '120363000001@g.us', 'Busy Group', 1, 0, 0, 0, 0, 2205, 819200000.0, 'msg');",
    )
    .unwrap();

    let mention_blob = encode_pb_string(8, "999999999999@lid");
    {
        let tx = chat.transaction().unwrap();
        tx.execute(
            "INSERT INTO ZWAMEDIAITEM VALUES (1, 0, 0, NULL, NULL, NULL, NULL, ?1)",
            [mention_blob],
        )
        .unwrap();
        // Old message #2 mentioning me & from SpecialSender containing "deploy"
        tx.execute(
            "INSERT INTO ZWAMESSAGE VALUES (2, 'S2', 1, NULL, 1, 819100002.0, 0, 'special@lid', 'SpecialSender', 0, 'deploy @999999999999 please')",
            [],
        )
        .unwrap();
        // Insert 2,100 newer messages from OtherSender also containing "deploy"
        let mut stmt = tx
            .prepare("INSERT INTO ZWAMESSAGE VALUES (?1, ?2, 1, NULL, NULL, ?3, 0, 'other@lid', 'OtherSender', 0, 'deploy update')")
            .unwrap();
        for i in 3..=2102i64 {
            stmt.execute(rusqlite::params![
                i,
                format!("S{i}"),
                819100000.0 + (i as f64)
            ])
            .unwrap();
        }
        drop(stmt);
        tx.commit().unwrap();
    }

    let mut cfg = AppConfig::default();
    cfg.whatsapp.my_jids = vec!["999999999999@lid".to_string()];
    let store = WhatsAppStore::with_data_dir(dir.path().to_path_buf(), cfg);

    store
        .with_snapshot(|view| {
            let mentions = get_messages(
                view,
                &GetMessagesQuery {
                    only_mentions_of_me: true,
                    limit: 10,
                    ..Default::default()
                },
            )?;
            assert_eq!(mentions.total_returned, 1);
            assert_eq!(mentions.messages[0].message_id, 2);
            assert!(!mentions.scan_truncated);

            let by_sender = search_messages(
                view,
                &SearchMessagesQuery {
                    query: "deploy".to_string(),
                    sender: Some("SpecialSender".to_string()),
                    limit: 10,
                    ..Default::default()
                },
            )?;
            assert_eq!(by_sender.total_returned, 1);
            assert_eq!(by_sender.messages[0].message_id, 2);
            Ok(())
        })
        .unwrap();
}

#[test]
fn regression_concurrent_snapshot_refresh_safety() {
    let (dir, store) = build_fixture();
    let store = Arc::new(store);
    let db_path = dir.path().join("ChatStorage.sqlite");

    // Prime initial snapshot
    store.with_snapshot(get_status).unwrap();

    // Run 4 concurrent reader threads while a writer mutates the WAL in parallel
    let mut handles = Vec::new();
    for _ in 0..4 {
        let s = Arc::clone(&store);
        handles.push(std::thread::spawn(move || {
            for _ in 0..10 {
                let res = s.with_snapshot(|v| {
                    list_chats(v, ChatFilter::All, 10, false)?;
                    get_status(v)
                });
                assert!(res.is_ok(), "Concurrent reader failed: {res:?}");
            }
        }));
    }

    let writer = std::thread::spawn(move || {
        let conn = Connection::open(db_path).unwrap();
        for i in 100..106i64 {
            conn.execute(
                "INSERT INTO ZWAMESSAGE VALUES (?1, ?2, 1, NULL, NULL, ?3, 0, '100000000001@lid', 'Alice', 0, 'concurrent msg')",
                rusqlite::params![i, format!("SC{i}"), 819200000.0 + (i as f64)],
            )
            .unwrap();
            std::thread::sleep(std::time::Duration::from_millis(5));
        }
    });

    writer.join().unwrap();
    for h in handles {
        h.join().unwrap();
    }
    store.clear_snapshot();
}

#[test]
fn regression_allowlist_and_launchagent_plist() {
    let (dir, mut store) = build_fixture();
    store.config.whatsapp.allowed_chats = vec!["120363000001@g.us".to_string()];
    let store = WhatsAppStore::with_data_dir(dir.path().to_path_buf(), store.config);

    store
        .with_snapshot(|view| {
            // Only chat 1 is allowed; chat 2 (DM) and chat 3 (hidden) are excluded
            let chats = list_chats(view, ChatFilter::All, 10, false)?;
            assert_eq!(chats.len(), 1);
            assert_eq!(chats[0].name, "Engineering Sync");

            // Searching for DM text in chat 2 returns nothing
            let dm_search = search_messages(
                view,
                &SearchMessagesQuery {
                    query: "Private DM".to_string(),
                    limit: 10,
                    ..Default::default()
                },
            )?;
            assert_eq!(dm_search.total_returned, 0);
            Ok(())
        })
        .unwrap();

    // LaunchAgent plist retains --config, --data-dir, WA_MCP_AUTH_TOKEN, and host/port
    let plist = render_plist(
        Path::new("/usr/local/bin/wa-mcp"),
        Some(Path::new("/tmp/wa.toml")),
        Some(Path::new("/tmp/wa-data")),
        "127.0.0.1",
        8787,
        Some("my-secret-token"),
        false,
        Path::new("/tmp/logs"),
    );
    assert!(plist.contains("--config"));
    assert!(plist.contains("--data-dir"));
    assert!(plist.contains("WA_MCP_AUTH_TOKEN"));
    assert!(plist.contains("my-secret-token"));
    assert!(!plist.contains("--allow-unauthenticated-local"));
}

#[test]
fn allowlist_requires_jids_and_ignores_conflicting_titles() {
    let (dir, mut store) = build_fixture();
    let db = Connection::open(dir.path().join("ChatStorage.sqlite")).unwrap();
    db.execute_batch(
        "INSERT INTO ZWACHATSESSION (Z_PK,ZCONTACTJID,ZPARTNERNAME,ZSESSIONTYPE)
        VALUES (4,'999000@g.us','120363000001@g.us',1),(5,'999001@g.us','Engineering Sync',1);",
    )
    .unwrap();
    store.config.whatsapp.allowed_chats = vec![" 120363000001@G.US ".into()];
    store
        .with_snapshot(|v| {
            assert_eq!(v.access_policy.accessible_pks, [1].into());
            Ok(())
        })
        .unwrap();
    for invalid in [
        "",
        " ",
        "1",
        "Engineering Sync",
        "123@",
        "a@lid",
        "123@lid@lid",
    ] {
        store.config.whatsapp.allowed_chats = vec![invalid.into()];
        assert!(
            store
                .status()
                .unwrap_err()
                .to_string()
                .contains("allowed_chats")
        );
    }
    store.config.whatsapp.allowed_chats = vec!["100000000001@lid".into()];
    store
        .with_snapshot(|v| {
            assert_eq!(v.access_policy.accessible_pks, [2].into());
            Ok(())
        })
        .unwrap();
}

#[test]
fn failed_refresh_blocks_reads_until_hidden_chat_is_excluded() {
    let (dir, store) = build_fixture();
    let before = store.status().unwrap();
    assert_eq!(before.chats.total_sessions, 2);
    let db = Connection::open(dir.path().join("ChatStorage.sqlite")).unwrap();
    db.execute("UPDATE ZWACHATSESSION SET ZHIDDEN=1 WHERE Z_PK=1", [])
        .unwrap();
    let path = dir.path().join("ContactsV2.sqlite");
    let valid = std::fs::read(&path).unwrap();
    std::fs::write(&path, b"fixture with invalid sqlite header").unwrap();
    let result = store.with_snapshot(|_| -> anyhow::Result<()> { panic!("stale read") });
    assert!(result.unwrap_err().to_string().contains("refresh failed"));
    let stale = store.status().unwrap();
    assert!(stale.stale_snapshot && stale.stale_reason.is_some());
    assert_eq!(stale.last_snapshot_refresh, before.last_snapshot_refresh);
    std::fs::write(path, valid).unwrap();
    let after = store.status().unwrap();
    assert!(!after.stale_snapshot);
    assert_eq!(after.chats.total_sessions, 1);
    assert!(store.with_snapshot(|v| get_media_info(v, 3)).is_err());
}

#[test]
fn quotes_and_inferred_self_ids_require_the_same_chat() {
    let (dir, store) = build_fixture();
    let db = Connection::open(dir.path().join("ChatStorage.sqlite")).unwrap();
    db.execute_batch(
        "INSERT INTO ZWAMESSAGE VALUES
        (8,'STANZA_ME_1',2,NULL,NULL,819100600,0,'100000000001@lid','Alice',0,'DM only'),
        (9,'OTHER',2,NULL,105,819100700,0,'100000000001@lid','Alice',0,'DM reply');",
    )
    .unwrap();
    let meta = [
        encode_pb_string(5, "STANZA_ME_1"),
        encode_pb_string(6, "100000000001@lid"),
    ]
    .concat();
    db.execute(
        "INSERT INTO ZWAMEDIAITEM (Z_PK,ZMETADATA) VALUES(105,?)",
        [meta],
    )
    .unwrap();
    store
        .with_snapshot(|v| {
            assert!(!v.identity.is_me("100000000001@lid"));
            assert!(v.identity.is_me("999999999999@lid"));
            let page = get_messages(
                v,
                &GetMessagesQuery {
                    limit: 20,
                    ..Default::default()
                },
            )?;
            for (id, parent) in [(2, 1), (9, 8)] {
                let row = page.messages.iter().find(|m| m.message_id == id).unwrap();
                assert_eq!(row.reply_to.as_ref().unwrap().message_id, Some(parent));
                assert_eq!(row.is_reply_to_me, id == 2);
            }
            Ok(())
        })
        .unwrap();
}

#[test]
fn sub_microsecond_history_and_search_cursors_round_trip() {
    let (dir, store) = build_fixture();
    let db = Connection::open(dir.path().join("ChatStorage.sqlite")).unwrap();
    db.execute_batch("INSERT INTO ZWAMESSAGE (Z_PK,ZCHATSESSION,ZMESSAGEDATE,ZISFROMME,ZMESSAGETYPE,ZTEXT) VALUES
      (8,1,819100900.1234566,1,0,'cursor match'),
      (9,1,819100900.1234567,1,0,'cursor match'),
      (10,1,819100900.1234567,1,0,'cursor match');").unwrap();
    store
        .with_snapshot(|v| {
            let mut cursor = None;
            for id in [10, 9, 8] {
                let history = get_messages(
                    v,
                    &GetMessagesQuery {
                        before_cursor: cursor.clone(),
                        limit: 1,
                        ..Default::default()
                    },
                )?;
                let search = search_messages(
                    v,
                    &SearchMessagesQuery {
                        query: "cursor".into(),
                        before_cursor: cursor,
                        limit: 1,
                        ..Default::default()
                    },
                )?;
                assert_eq!(history.messages[0].message_id, id);
                assert_eq!(search.messages[0].message_id, id);
                assert_eq!(history.next_before_cursor, search.next_before_cursor);
                cursor = search.next_before_cursor;
            }
            Ok(())
        })
        .unwrap();
}

#[test]
fn search_resumes_after_empty_truncated_page() {
    let (dir, store) = build_fixture();
    let db = Connection::open(dir.path().join("ChatStorage.sqlite")).unwrap();
    db.execute_batch(
        "CREATE INDEX msg_order ON ZWAMESSAGE(COALESCE(ZMESSAGEDATE,0),Z_PK);
        WITH RECURSIVE n(i) AS (SELECT 1 UNION ALL SELECT i+1 FROM n WHERE i<50000)
        INSERT INTO ZWAMESSAGE (Z_PK,ZCHATSESSION,ZMESSAGEDATE,ZISFROMME,ZMESSAGETYPE,ZTEXT)
        SELECT i+7,1,819100600+i,1,0,'Sounds good' FROM n;",
    )
    .unwrap();
    store
        .with_snapshot(|v| {
            let mut query = SearchMessagesQuery {
                query: "Sounds good".into(),
                sender: Some("Alice".into()),
                limit: 5,
                ..Default::default()
            };
            let first = search_messages(v, &query)?;
            assert!(first.scan_truncated && first.has_more && first.messages.is_empty());
            query.before_cursor = Some(first.next_before_cursor.unwrap());
            let next = search_messages(v, &query)?;
            assert_eq!(next.messages[0].message_id, 2);
            assert!(!next.has_more);
            Ok(())
        })
        .unwrap();
}

fn isolated_command(root: &Path) -> std::process::Command {
    let mut cmd = std::process::Command::new(env!("CARGO_BIN_EXE_wa-mcp"));
    cmd.current_dir(root)
        .env_clear()
        .env("HOME", root)
        .env("RUST_LOG", "error")
        .env("TMPDIR", root)
        .env("PATH", "/usr/bin:/bin");
    cmd
}

#[test]
fn launchagent_preview_preserves_env_config_without_secrets() {
    let dir = TempDir::new().unwrap();
    let path = dir.path().join("work.toml");
    std::fs::write(
        &path,
        "[server]\nauth_token='from-file'\nport=3344\n[whatsapp]\nallowed_chats=['123-456@g.us']",
    )
    .unwrap();
    let mut cmd = isolated_command(dir.path());
    cmd.env("WA_MCP_CONFIG", "work.toml")
        .args(["install", "--print-only"]);
    for from_env in [false, true] {
        if from_env {
            cmd.env("WA_MCP_AUTH_TOKEN", "from-env");
        }
        let output = cmd.output().unwrap();
        assert!(output.status.success(), "{:?}", output.stderr);
        let text = String::from_utf8(output.stdout).unwrap();
        assert!(text.contains("--config") && text.contains(path.to_str().unwrap()));
        assert!(text.contains("3344"));
        assert!(!text.contains("from-file") && !text.contains("from-env"));
        assert_eq!(text.contains("[REDACTED]"), from_env);
        assert_eq!(text.contains("WA_MCP_AUTH_TOKEN"), from_env);
    }
    assert!(!dir.path().join("Library/LaunchAgents").exists());
    assert!(
        !cmd.env("WA_MCP_AUTH_TOKEN", "")
            .output()
            .unwrap()
            .status
            .success()
    );
}

#[cfg(unix)]
#[test]
fn stdio_enforces_contact_scope_and_terminates_with_open_stdin() {
    use serde_json::{Value, json};
    use std::io::{BufRead, BufReader, Write};
    use std::process::Stdio;
    use std::time::{Duration, Instant};

    let (dir, _store) = build_fixture();
    let db = Connection::open(dir.path().join("ChatStorage.sqlite")).unwrap();
    db.execute(
        "INSERT INTO ZWAPROFILEPUSHNAME VALUES(100,'777777777777@lid','HiddenAlias')",
        [],
    )
    .unwrap();
    db.execute(
        "UPDATE ZWAMESSAGE SET ZTEXT='deploy older' WHERE Z_PK=6",
        [],
    )
    .unwrap();
    drop(db);
    let mut child = isolated_command(dir.path())
        .arg("--data-dir")
        .arg(dir.path())
        .args(["serve", "--stdio"])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .spawn()
        .unwrap();
    let mut input = child.stdin.take().unwrap();
    let stdout = child.stdout.take().unwrap();
    let (tx, rx) = std::sync::mpsc::channel();
    std::thread::spawn(move || {
        for line in BufReader::new(stdout).lines().map_while(Result::ok) {
            if tx.send(line).is_err() {
                break;
            }
        }
    });
    let receive = |id: i64| -> Value {
        loop {
            let line = rx
                .recv_timeout(Duration::from_secs(5))
                .expect("MCP response");
            let frame: Value = serde_json::from_str(&line).unwrap();
            if frame["id"] == id {
                return frame;
            }
        }
    };
    writeln!(input,"{}",json!({"jsonrpc":"2.0","id":1,"method":"initialize","params":{"protocolVersion":"2025-06-18","capabilities":{},"clientInfo":{"name":"test","version":"1"}}})).unwrap();
    assert!(receive(1)["result"].is_object());
    writeln!(
        input,
        "{}",
        json!({"jsonrpc":"2.0","method":"notifications/initialized"})
    )
    .unwrap();
    let mut call = |id: i64, name: &str, arguments: Value| {
        writeln!(input,"{}",json!({"jsonrpc":"2.0","id":id,"method":"tools/call","params":{"name":name,"arguments":arguments}})).unwrap();
        receive(id)
    };
    let data = |frame: Value| -> Value {
        let text = frame["result"]["content"][0]["text"].as_str().unwrap();
        let payload: Value = serde_json::from_str(text).unwrap();
        assert_eq!(payload["stale_snapshot"], false);
        assert!(payload["last_snapshot_refresh"].is_string());
        payload
    };
    let blocked = call(2, "list_contacts", json!({"resolve_id":"777777777777@lid"}));
    assert!(blocked["error"].is_object() || blocked["result"]["isError"] == true);
    assert!(!blocked.to_string().contains("HiddenAlias"));
    let listed = data(call(3, "list_contacts", json!({"query":"HiddenAlias"})));
    assert_eq!(listed["count"], 0);
    let normal = data(call(
        4,
        "list_contacts",
        json!({"resolve_id":"100000000001@lid"}),
    ));
    assert_eq!(normal["identity"]["display_name"], "Alice Chen");
    let page = data(call(
        5,
        "search_messages",
        json!({"query":"deploy","limit":1}),
    ));
    assert_eq!(page["messages"][0]["message_id"], 1);
    let older = data(call(
        6,
        "search_messages",
        json!({"query":"deploy","limit":1,"before_cursor":page["next_before_cursor"]}),
    ));
    assert_eq!(older["messages"][0]["message_id"], 6);
    let prefix = format!("wa-mcp-snap-{}-", child.id());
    let has_snapshot = || {
        std::fs::read_dir(dir.path())
            .unwrap()
            .flatten()
            .any(|e| e.file_name().to_string_lossy().starts_with(&prefix))
    };
    assert!(has_snapshot());
    assert!(
        std::process::Command::new("/bin/kill")
            .args(["-TERM", &child.id().to_string()])
            .status()
            .unwrap()
            .success()
    );
    let start = Instant::now();
    loop {
        if let Some(status) = child.try_wait().unwrap() {
            assert!(status.success(), "{status:?}");
            break;
        }
        if start.elapsed() > Duration::from_secs(4) {
            let _ = child.kill();
            let _ = child.wait();
            panic!("SIGTERM hung with open stdin");
        }
        std::thread::sleep(Duration::from_millis(20));
    }
    drop(input);
    assert!(!has_snapshot());
}
