//! Property tests for Community, Voice sync state, Files store, Discord import, and Web Bridge bug fixes.

use proptest::prelude::*;
use serde_json::{Value, json};
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, Instant};

use crate::community::{
    Community, MAX_NAME, MAX_SEALED, MAX_TEXT, To, open_msg, seal_msg, seal_text, uid, unhex,
};
use crate::discord;
use crate::files::{
    CHUNK, FileRef, MAX_FILE, MAX_GET, MAX_UPLOADS, STALE, Store, Transfers, cache_path, chunk_len,
    chunks, is_bidi, is_windows_reserved, open_chunk, parse_id, ranges, seal_chunk,
};
use crate::preview::Embed;
use crate::relay::{Cipher, hex};
use crate::update::parse_http;
use crate::voice::{Line, Phase, State};
use crate::web_bridge::{
    MAX_SNAPSHOT_BYTES, b64_decode, b64_encode, build_snapshot_from_state, parse_streams,
};

fn first_op(replies: &[(To, Value)]) -> Option<&str> {
    replies.first().and_then(|(_, v)| v["op"].as_str())
}

static TMP_SEQ: AtomicU64 = AtomicU64::new(0);

fn fresh_temp_dir(tag: &str) -> std::path::PathBuf {
    let n = TMP_SEQ.fetch_add(1, Ordering::Relaxed);
    let p = std::env::temp_dir().join(format!("instscreen-prop-{tag}-{}-{n}", std::process::id()));
    let _ = std::fs::remove_dir_all(&p);
    std::fs::create_dir_all(&p).unwrap();
    p
}

proptest! {
    // -------------------------------------------------------------------------
    // Commit 548cf23: relay::hex / community::unhex roundtrip, case-insensitivity & rejection
    // -------------------------------------------------------------------------
    #[test]
    fn prop_hex_unhex_roundtrip_and_invalid_rejection(
        bytes in prop::collection::vec(any::<u8>(), 0..128),
        raw in "\\PC{0,64}",
    ) {
        let h = hex(&bytes);
        prop_assert_eq!(h.len(), bytes.len() * 2);
        prop_assert_eq!(unhex(&h), Some(bytes.clone()));
        prop_assert_eq!(unhex(&h.to_ascii_uppercase()), Some(bytes));

        let valid = raw.len().is_multiple_of(2) && raw.bytes().all(|b| b.is_ascii_hexdigit());
        prop_assert_eq!(unhex(&raw).is_some(), valid);
    }

    // -------------------------------------------------------------------------
    // Commits 95d5ee6, 7107d12, 3b3106e: seal_msg / open_msg size bound & sanitization
    // -------------------------------------------------------------------------
    #[test]
    fn prop_community_seal_open_msg_bounded_and_authenticated(
        key in any::<[u8; 32]>(),
        other_key in any::<[u8; 32]>(),
        name in "\\PC{0,60}",
        text in "\\PC{0,300}",
        include_file in any::<bool>(),
        include_embed in any::<bool>(),
    ) {
        let file = include_file.then(|| FileRef {
            id: "0123456789abcdef".into(),
            name: "foto.png".into(),
            size: 1234,
        });
        let embed = include_embed.then(|| Embed {
            u: "https://example.com/page".into(),
            s: "Site".into(),
            ti: "Titulo de teste".into(),
            d: "Descricao longa ".repeat(8),
            img: None,
            vid: None,
        });
        let sealed = seal_msg(&key, &name, &text, file.as_ref(), embed.as_ref());
        // Must always terminate and fit within MAX_SEALED for normal attachments.
        prop_assert!(sealed.len() <= MAX_SEALED);

        let opened = open_msg(&key, &sealed).expect("same key decrypts");
        prop_assert!(opened.name.chars().count() <= MAX_NAME);
        prop_assert!(opened.text.chars().count() <= MAX_TEXT);
        if other_key != key {
            prop_assert!(open_msg(&other_key, &sealed).is_none());
        }
    }

    // -------------------------------------------------------------------------
    // Commits 73fa3d2, 12b7b5e, 593b904: Community stateful invariants:
    // monotonic next_seq & next_ch across channel deletes, deleted-channel post refusal,
    // dirty tracking, voice::State::add gap convergence, rate-limit burst cap,
    // blocked DM edit/react rejection, and owner-only moderation
    // -------------------------------------------------------------------------
    #[test]
    fn prop_community_monotonic_seq_ch_and_state_add_converges_across_deletes(
        ops in prop::collection::vec(0u8..4, 1..40),
        key in any::<[u8; 32]>(),
    ) {
        let mut com = Community::default();
        let owner_auth = "owner-secret-token";
        let owner_uid = uid(owner_auth);
        com.owner = owner_uid.clone();

        let mut max_latest = com.latest();
        let mut seen_ch_ids: Vec<u32> = com.channels.iter().map(|c| c.id).collect();
        let mut active_text_chs: Vec<u32> = vec![1];
        let mut deleted_chs: Vec<u32> = vec![];
        let mut cid = 1u64;

        for op in ops {
            match op {
                0 => {
                    // Add a new text channel: id must be strictly greater than all previous ids!
                    if let Some(id) = com.add_channel(&format!("ch{cid}"), false) {
                        for &prev in &seen_ch_ids {
                            prop_assert!(id > prev);
                        }
                        seen_ch_ids.push(id);
                        active_text_chs.push(id);
                    }
                }
                1 => {
                    // Append a message to an active text channel.
                    if let Some(&ch) = active_text_chs.last() {
                        cid += 1;
                        let sealed = seal_text(&key, "Alice", &format!("msg {cid}"));
                        let _ = com.append(ch, &owner_uid, &sealed, cid, cid);
                    }
                }
                2 => {
                    // Remove a channel (keep at least channel 1 if possible, or delete any).
                    if active_text_chs.len() > 1 {
                        let ch = active_text_chs.pop().unwrap();
                        com.remove_channel(ch);
                        deleted_chs.push(ch);
                    }
                }
                _ => {
                    // Posting to a deleted channel via handle() must return op: "refused" (until rate-limited) and never mark dirty.
                    if let Some(&dead) = deleted_chs.last() {
                        com.dirty = false;
                        cid += 1;
                        let sealed = seal_text(&key, "Alice", "ghost");
                        let req = json!({ "op": "post", "auth": owner_auth, "ch": dead, "cid": cid, "sealed": sealed });
                        let replies = com.handle(&req);
                        prop_assert!(
                            first_op(&replies) == Some("refused") || replies.is_empty()
                        );
                        prop_assert!(!replies.iter().any(|(t, _)| *t == To::All));
                        prop_assert!(!com.dirty);
                    }
                }
            }
            // latest() must NEVER decrease across any op (including remove_channel)!
            prop_assert!(com.latest() >= max_latest);
            max_latest = com.latest();
            // Surviving msgs must have strictly increasing seq <= latest().
            for w in com.msgs.windows(2) {
                prop_assert!(w[0].seq < w[1].seq);
            }
            if let Some(last) = com.msgs.last() {
                prop_assert!(last.seq <= com.latest());
            }
        }

        // Paginating Community::since() into voice::State::add() must converge to latest()
        // without stalling on gaps left by deleted channels!
        let mut st = State { uid: owner_uid, ..Default::default() };
        let mut steps = 0usize;
        while st.have < com.latest() {
            let before = st.have;
            let (items, upto) = com.since(st.have);
            st.add(&key, items, upto);
            prop_assert!(st.have > before, "sync stalled at {}", st.have);
            steps += 1;
            prop_assert!(steps < 100);
        }
        prop_assert_eq!(st.have, com.latest());
        prop_assert_eq!(st.msgs.len(), com.msgs.len());
    }

    #[test]
    fn prop_community_rate_limit_burst_and_owner_moderation_and_dm_block(
        burst in 11usize..=25,
        key in any::<[u8; 32]>(),
    ) {
        let mut com = Community::default();
        let owner_auth = "owner-auth-secret-01";
        let user_auth = "member-auth-secret-2";
        let other_auth = "other-auth-secret-03";
        let owner_uid = uid(owner_auth);
        let other_uid = uid(other_auth);
        com.owner = owner_uid.clone();

        // Non-owner can NEVER ban, kick, or smute (73fa3d2).
        for op in ["ban", "kick", "smute"] {
            let replies = com.handle(&json!({ "op": op, "auth": user_auth, "uid": other_uid, "on": true }));
            prop_assert!(replies.is_empty() || first_op(&replies) == Some("refused"));
            prop_assert!(!replies.iter().any(|(t, _)| *t == To::All));
        }
        prop_assert!(com.banned.is_empty());
        prop_assert!(com.smute.is_empty());

        // Per-author rate limit burst cap: at most 10 instant posts accepted per uid, independent per uid (593b904).
        let mut accepted = 0usize;
        for i in 1..=burst {
            let sealed = seal_text(&key, "User", &format!("spam {i}"));
            let replies = com.handle(&json!({
                "op": "post", "auth": user_auth, "ch": 1, "cid": i as u64, "sealed": sealed
            }));
            if replies.iter().any(|(_, v)| v["op"].as_str() == Some("msgs")) {
                accepted += 1;
            }
        }
        prop_assert!(accepted <= 10);

        // Other user's budget is unaffected by user_auth exhausting theirs.
        let sealed_other = seal_text(&key, "Other", "hello");
        let replies_other = com.handle(&json!({
            "op": "post", "auth": other_auth, "ch": 1, "cid": 1u64, "sealed": sealed_other
        }));
        prop_assert!(replies_other.iter().any(|(_, v)| v["op"].as_str() == Some("msgs")));

        // DM block prevents edit & react on existing DMs (73fa3d2).
        let dm_sealed = seal_text(&key, "Other", "hi owner");
        let dm_replies = com.handle(&json!({
            "op": "post", "auth": other_auth, "to": owner_uid, "cid": 100u64, "sealed": dm_sealed
        }));
        prop_assert!(!dm_replies.is_empty());
        let dm_seq = com.dms.last().expect("dm appended").seq;

        let _ = com.handle(&json!({ "op": "friend", "a": "block", "auth": owner_auth, "uid": other_uid }));
        let dms_before = com.dms.len();
        let edit_replies = com.handle(&json!({
            "op": "edit", "auth": other_auth, "dm": true, "seq": dm_seq, "cid": 101u64, "sealed": seal_text(&key, "Other", "edited")
        }));
        prop_assert!(edit_replies.is_empty());
        let react_replies = com.handle(&json!({
            "op": "react", "auth": other_auth, "dm": true, "seq": dm_seq, "cid": 102u64, "e": "🔥"
        }));
        prop_assert!(react_replies.is_empty());
        prop_assert_eq!(com.dms.len(), dms_before);

        // Owner banning other_uid causes authenticated ops from other_uid to return "banned".
        let ban_replies = com.handle(&json!({ "op": "ban", "auth": owner_auth, "uid": other_uid, "on": true }));
        prop_assert!(ban_replies.iter().any(|(_, v)| v["op"].as_str() == Some("banned")));
        prop_assert!(com.banned.contains(&other_uid));
        for banned_req in [
            json!({ "op": "hi", "auth": other_auth, "name": "Other" }),
            json!({ "op": "dsync", "auth": other_auth, "from": 0 }),
            json!({ "op": "post", "auth": other_auth, "ch": 1, "cid": 999u64, "sealed": sealed_other }),
        ] {
            let after_ban = com.handle(&banned_req);
            prop_assert_eq!(first_op(&after_ban), Some("banned"));
        }

        // rotate_token always changes token and marks dirty.
        let old_tok = com.token.clone();
        com.dirty = false;
        com.rotate_token();
        prop_assert_ne!(&com.token, &old_tok);
        prop_assert_eq!(com.token.len(), 22);
        prop_assert!(com.dirty);
    }

    // -------------------------------------------------------------------------
    // Commit afb6460: Community::parse never panics on corrupt JSON/DPAPI
    // -------------------------------------------------------------------------
    #[test]
    fn prop_community_parse_never_panics_on_corrupt_input(
        raw in "\\PC{0,200}",
    ) {
        prop_assert!(Community::parse(&raw).is_none());
    }

    // -------------------------------------------------------------------------
    // Commits 7107d12, 73fa3d2: files chunk math, AEAD (fid, idx) binding, ranges, ext, openable, cache_path
    // -------------------------------------------------------------------------
    #[test]
    fn prop_files_chunk_math_and_crypto_binding(
        size in 1u64..=MAX_FILE,
        key in any::<[u8; 32]>(),
        fid in any::<[u8; 8]>(),
        other_fid in any::<[u8; 8]>(),
        idx in 0u32..1000,
        data in prop::collection::vec(any::<u8>(), 0..=CHUNK),
    ) {
        let n = chunks(size);
        prop_assert!(n >= 1);
        let last = chunk_len(size, n - 1);
        prop_assert!((1..=CHUNK).contains(&last));
        let total = (n as u64 - 1) * CHUNK as u64 + last as u64;
        prop_assert_eq!(total, size);

        // AEAD binds (fid, idx): swapping fid or idx must fail!
        let sealed = seal_chunk(&key, &fid, idx, &data);
        prop_assert_eq!(open_chunk(&key, &fid, idx, &sealed), Some(data));
        prop_assert_eq!(open_chunk(&key, &fid, idx.wrapping_add(1), &sealed), None);
        if other_fid != fid {
            prop_assert_eq!(open_chunk(&key, &other_fid, idx, &sealed), None);
        }

        // parse_id roundtrip.
        let mut hdr = Vec::with_capacity(12);
        hdr.extend_from_slice(&fid);
        hdr.extend_from_slice(&idx.to_be_bytes());
        prop_assert_eq!(parse_id(&hdr), Some((fid, idx)));
    }

    #[test]
    fn prop_files_ranges_exact_missing_set_and_disjoint(
        have in prop::collection::vec(any::<bool>(), 0..150),
    ) {
        let rs = ranges(&have);
        // Ranges are strictly sorted and non-adjacent.
        for w in rs.windows(2) {
            prop_assert!(w[0].1 + 1 < w[1].0);
        }
        // Expanding ranges reproduces exact indices where !have[i].
        let mut expanded = Vec::new();
        for (a, b) in rs {
            prop_assert!(a <= b);
            for i in a..=b {
                expanded.push(i as usize);
            }
        }
        let expected: Vec<usize> = have
            .iter()
            .enumerate()
            .filter_map(|(i, &h)| (!h).then_some(i))
            .collect();
        prop_assert_eq!(expanded, expected);
    }

    #[test]
    fn prop_files_cache_path_sanitizes_traversal_bidi_and_windows_reserved(
        raw_name in "\\PC{0,90}",
        reserved in prop_oneof![
            Just("CON"), Just("prn"), Just("Aux.txt"), Just("nul.png"),
            Just("COM1"), Just("com9.exe"), Just("LPT1.jpg"), Just("lpt9"),
        ],
        inject_bidi in any::<bool>(),
        trailing_ws in "[ \t\r\n]{0,4}",
    ) {
        let name = if inject_bidi {
            format!("\u{202E}..\\../{raw_name}{reserved}{trailing_ws}")
        } else {
            format!("{raw_name}{trailing_ws}")
        };
        let f = FileRef {
            id: "0123456789abcdef".into(),
            name: name.clone(),
            size: 100,
        };
        if let Some(p) = cache_path(&f) {
            let fname = p.file_name().unwrap().to_str().unwrap();
            prop_assert!(!fname.is_empty());
            prop_assert!(!fname.chars().any(is_bidi));
            prop_assert!(!fname.chars().any(|c| c.is_control() || r#"<>:"/\|?*"#.contains(c)));
            prop_assert!(!fname.starts_with('.') && !fname.ends_with('.'));
            prop_assert!(!fname.starts_with(' ') && !fname.ends_with(' '));
            let stem = fname.split('.').next().unwrap_or(fname);
            prop_assert!(!is_windows_reserved(stem));
            // Parent ends with anexos/<hex_fid> (no path traversal out of folder).
            prop_assert_eq!(p.parent().unwrap().file_name().unwrap(), "0123456789abcdef");
        }

        // Reserved names alone are always prefixed.
        let fr = FileRef { id: "0123456789abcdef".into(), name: reserved.into(), size: 1 };
        let pr = cache_path(&fr).unwrap();
        let stem = pr.file_name().unwrap().to_str().unwrap().split('.').next().unwrap();
        prop_assert!(!is_windows_reserved(stem));

        // FileRef::ext is invariant under trailing whitespace & executables are never openable.
        for bad_ext in ["exe", "bat", "cmd", "ps1", "vbs", "lnk", "scr", "msi", "js", "com"] {
            let fe = FileRef {
                id: "0123456789abcdef".into(),
                name: format!("payload.{bad_ext}{trailing_ws}"),
                size: 10,
            };
            prop_assert_eq!(fe.ext(), bad_ext);
            prop_assert!(!fe.openable());
        }
    }

    // -------------------------------------------------------------------------
    // Commit 73fa3d2: Transfers::on_res never treats malformed `fhave` JSON as Ok(vec![])
    // -------------------------------------------------------------------------
    #[test]
    fn prop_files_on_res_rejects_malformed_fhave(
        bad_missing in prop_oneof![
            Just(Value::Null),
            Just(json!("not-an-array")),
            Just(json!(42)),
            Just(json!({"a": 1})),
            Just(json!([[1]])),
            Just(json!([["a", "b"]])),
        ],
    ) {
        let tr = Transfers::default();
        let fid: [u8; 8] = [1, 2, 3, 4, 5, 6, 7, 8];
        let v = json!({ "op": "fhave", "id": hex(&fid), "missing": bad_missing });
        prop_assert!(tr.on_res(&v));
        let ans = tr.take_upload_res(&fid).expect("recorded");
        prop_assert!(ans.is_err());
    }

    // -------------------------------------------------------------------------
    // Commits 593b904, 19226c7, 548cf23: Store MAX_UPLOADS cap, stale purge, store_bytes
    // out-of-band lookup with empty index, and bulk Store::get slicing
    // -------------------------------------------------------------------------
    #[test]
    fn prop_files_store_bounded_uploads_purge_and_bulk_get(
        data in prop::collection::vec(any::<u8>(), 1..=3500),
        key in any::<[u8; 32]>(),
        start_idx in 0u32..10,
        count in 0u16..50,
    ) {
        let dir = fresh_temp_dir("store");
        let mut store = Store::at(dir.clone()).unwrap();

        // Bounded concurrent uploads (<= MAX_UPLOADS) + stale purge removes .part files (593b904).
        for i in 0..(MAX_UPLOADS + 3) {
            let fid = [i as u8; 8];
            let res = store
                .handle(&json!({ "op": "fnew", "id": hex(&fid), "size": 2500 }))
                .expect("fhave reply");
            if i < MAX_UPLOADS {
                prop_assert!(res["error"].is_null());
            } else {
                prop_assert!(res["error"].is_string());
            }
        }
        prop_assert_eq!(store.active_uploads(), MAX_UPLOADS);
        store.purge(Instant::now() + STALE + Duration::from_secs(1));
        prop_assert_eq!(store.active_uploads(), 0);
        let parts = std::fs::read_dir(&dir)
            .unwrap()
            .flatten()
            .filter(|e| e.path().extension().is_some_and(|x| x == "part"))
            .count();
        prop_assert_eq!(parts, 0);

        // Out-of-band store_bytes + find with empty index (19226c7) + bulk Store::get (548cf23).
        let fref = store
            .store_bytes(&Cipher::new(&key), "sample.bin", &data)
            .unwrap();
        let fid = fref.fid().unwrap();
        store.clear_index_for_test();
        prop_assert!(store.exists(&fid));

        let total_chunks = chunks(data.len() as u64);
        let got = store.get(&fid, start_idx, count);
        let expected_end = start_idx
            .saturating_add(count.min(MAX_GET) as u32)
            .min(total_chunks);
        let expected_len = expected_end.saturating_sub(start_idx) as usize;
        prop_assert_eq!(got.len(), expected_len);
        for (i, (cidx, sealed)) in got.into_iter().enumerate() {
            let want_idx = start_idx + i as u32;
            prop_assert_eq!(cidx, want_idx);
            let plain = open_chunk(&key, &fid, want_idx, &sealed).expect("decrypt chunk");
            let off = want_idx as usize * CHUNK;
            let end = (off + CHUNK).min(data.len());
            prop_assert_eq!(plain, &data[off..end]);
        }

        let _ = std::fs::remove_dir_all(&dir);
    }

    // -------------------------------------------------------------------------
    // Commit 73fa3d2: update::parse_http chunk-size overflow guard & chunked roundtrip (used by Discord)
    // -------------------------------------------------------------------------
    #[test]
    fn prop_discord_parse_http_chunked_roundtrip_and_fuzz(
        parts in prop::collection::vec(prop::collection::vec(any::<u8>(), 1..64), 0..8),
        fuzz in prop::collection::vec(any::<u8>(), 0..256),
        huge_hex in prop_oneof![Just("ffffffffffffffff"), Just("8000000000000000"), Just("7fffffffffffffff")],
    ) {
        // Fuzz never panics.
        let _ = parse_http(&fuzz);
        // Huge hex chunk size never panics/overflows!
        let evil = format!("HTTP/1.1 200 OK\r\nTransfer-Encoding: gzip, chunked\r\n\r\n{huge_hex}\r\nabc");
        prop_assert!(parse_http(evil.as_bytes()).is_err());

        // Valid chunked response with optional chunk extensions roundtrips exact body.
        let mut raw = b"HTTP/1.1 200 OK\r\nTransfer-Encoding: chunked\r\n\r\n".to_vec();
        let mut expected = Vec::new();
        for p in &parts {
            raw.extend_from_slice(format!("{:x};ext=1\r\n", p.len()).as_bytes());
            raw.extend_from_slice(p);
            raw.extend_from_slice(b"\r\n");
            expected.extend_from_slice(p);
        }
        raw.extend_from_slice(b"0\r\n\r\n");
        let (status, body) = parse_http(&raw).expect("valid chunked");
        prop_assert_eq!(status, 200);
        prop_assert_eq!(body, expected);
    }

    // -------------------------------------------------------------------------
    // Commit 73fa3d2: discord::chunks UTF-8/JSON <= 320 budget & message fallback author name
    // -------------------------------------------------------------------------
    #[test]
    fn prop_discord_chunks_and_message_author_fallback(
        text in "\\PC{0,400}",
        global_name in prop_oneof![Just(String::new()), Just("   ".to_string()), "[a-zA-Z]{1,12}"],
        username in prop_oneof![Just(String::new()), Just("  ".to_string()), "[a-zA-Z]{1,12}"],
    ) {
        let cs = discord::chunks(&text);
        prop_assert_eq!(cs.concat(), text);
        for c in &cs {
            prop_assert!(!c.is_empty());
            prop_assert!(serde_json::to_string(c).unwrap().len() <= 320);
        }

        let m = json!({
            "type": 0,
            "content": "hello",
            "author": { "id": "123", "global_name": global_name, "username": username }
        });
        let parsed = discord::message(&m).expect("parsed");
        prop_assert!(!parsed.name.trim().is_empty());
        if !global_name.trim().is_empty() {
            prop_assert_eq!(parsed.name, global_name);
        } else if !username.trim().is_empty() {
            prop_assert_eq!(parsed.name, username);
        } else {
            prop_assert_eq!(parsed.name, "Discord");
        }
    }

    // -------------------------------------------------------------------------
    // Commits eea432d, 73fa3d2: web_bridge snapshot byte cap, no empty file/embed bubbles,
    // cursor pagination convergence, stream link validation, and base64 roundtrip/fuzz
    // -------------------------------------------------------------------------
    #[test]
    fn prop_web_bridge_snapshot_cap_preserves_files_embeds_and_converges(
        specs in prop::collection::vec((0u8..3, 10usize..300), 1..40),
    ) {
        let mut st = State {
            uid: "me".into(),
            phase: Phase::Live,
            ..Default::default()
        };
        for (i, (kind, len)) in specs.into_iter().enumerate() {
            let seq = (i + 1) as u64;
            let (text, file, embed) = match kind {
                0 => ("x".repeat(len), None, None),
                1 => (
                    String::new(),
                    Some(FileRef {
                        id: format!("{seq:016x}"),
                        name: format!("doc{seq}.png"),
                        size: 4096,
                    }),
                    None,
                ),
                _ => (
                    String::new(),
                    None,
                    Some(Embed {
                        u: format!("https://example.com/{seq}"),
                        s: "Ex".into(),
                        ti: "T".repeat(len.min(80)),
                        d: "D".repeat(len.min(120)),
                        img: None,
                        vid: None,
                    }),
                ),
            };
            Arc::make_mut(&mut st.msgs).push(Line {
                seq,
                ch: 1,
                cid: seq,
                to: String::new(),
                uid: "u1".into(),
                name: "User".into(),
                text,
                ts: seq,
                file,
                embed,
                edited: false,
                reacts: vec![],
                rev: 0,
            });
        }

        // Paginate snapshots with simulated write failures: failed writes don't advance cursors,
        // successful writes deliver every single line exactly once in strictly increasing seq order
        // while staying within MAX_SNAPSHOT_BYTES per batch.
        let mut sent = 0u64;
        let mut edits = 0u64;
        let mut gone = 0usize;
        let mut delivered = Vec::new();
        let mut rounds = 0usize;
        while sent < st.msgs.len() as u64 {
            let (snap, next_sent, next_edits, next_gone, _) =
                build_snapshot_from_state(&st, sent, edits, gone, false);
            let lines = snap["lines"].as_array().unwrap();
            prop_assert!(!lines.is_empty());
            prop_assert!(lines.len() <= 120);
            let total_sz: usize = lines.iter().map(|v| v.to_string().len()).sum();
            if lines.len() > 1 {
                prop_assert!(total_sz <= MAX_SNAPSHOT_BYTES);
            }
            for v in lines {
                // Every non-empty source line projects non-empty text, file, or embed (eea432d).
                let has_text = !v["text"].as_str().unwrap_or("").is_empty();
                let has_file = !v["file"].is_null();
                let has_embed = !v["embed"].is_null();
                prop_assert!(has_text || has_file || has_embed);
                delivered.push(v["seq"].as_u64().unwrap());
            }
            sent = next_sent;
            edits = next_edits;
            gone = next_gone;
            rounds += 1;
            prop_assert!(rounds <= st.msgs.len() + 1);
        }
        let expected_seqs: Vec<u64> = (1..=st.msgs.len() as u64).collect();
        prop_assert_eq!(delivered, expected_seqs);
    }

    #[test]
    fn prop_web_bridge_b64_and_parse_streams(
        bytes in prop::collection::vec(any::<u8>(), 0..256),
        fuzz_b64 in "\\PC{0,128}",
        urls in prop::collection::vec("\\PC{0,80}", 0..10),
    ) {
        let enc = b64_encode(&bytes);
        prop_assert_eq!(b64_decode(&enc), Some(bytes));
        let _ = b64_decode(&fuzz_b64);

        let arr = Value::Array(urls.into_iter().map(Value::String).collect());
        let parsed = parse_streams(&arr);
        prop_assert!(parsed.len() <= 4);
        for (u, _) in &parsed {
            prop_assert!(u.len() <= 256);
            prop_assert!(crate::viewer::parse_link(u).is_ok());
        }
    }
}

// -------------------------------------------------------------------------
// Commit 61c6e68: Discord import is strictly all-or-nothing on mid-import failure
// -------------------------------------------------------------------------
#[test]
fn prop_discord_import_is_all_or_nothing_across_failure_points() {
    use std::io::{Read, Write};
    use std::net::TcpListener;
    use std::sync::Mutex;

    for fail_on_ch in 0..3usize {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        let stop = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let stop2 = stop.clone();
        let handle = std::thread::spawn(move || {
            for _ in 0..12 {
                let Ok((mut s, _)) = listener.accept() else {
                    break;
                };
                if stop2.load(Ordering::Relaxed) {
                    break;
                }
                let _ = s.set_read_timeout(Some(Duration::from_secs(2)));
                let mut buf = [0u8; 2048];
                let n = s.read(&mut buf).unwrap_or(0);
                let req = String::from_utf8_lossy(&buf[..n]);
                let path = req.split_whitespace().nth(1).unwrap_or("");
                let (status, body) = if path.contains("/channels") && !path.contains("/messages") {
                    (
                        "200 OK",
                        r#"[{"id":"10","name":"c0","type":0,"position":0},{"id":"11","name":"c1","type":0,"position":1},{"id":"12","name":"c2","type":0,"position":2}]"#.to_string(),
                    )
                } else if path.contains(&format!("/channels/{}/messages", 10 + fail_on_ch)) {
                    ("500 Internal Server Error", "boom".to_string())
                } else {
                    (
                        "200 OK",
                        r#"[{"id":"1000000000000000000","type":0,"content":"hi","author":{"id":"1","username":"u"}}]"#.to_string(),
                    )
                };
                let resp = format!(
                    "HTTP/1.1 {status}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                    body.len()
                );
                let _ = s.write_all(resp.as_bytes());
                if status.starts_with("500") {
                    break;
                }
            }
        });

        let com = Mutex::new(Community::default());
        let before_chs = com.lock().unwrap().channels.clone();
        let before_msgs = com.lock().unwrap().msgs.clone();
        let before_seq = com.lock().unwrap().next_seq;
        let before_next_ch = com.lock().unwrap().next_ch;

        let res = discord::import_from(Some(addr), None, "tok", "g1", &com, &[7u8; 32], &|_| {});
        stop.store(true, Ordering::Relaxed);
        let _ = std::net::TcpStream::connect(addr);
        assert!(
            res.is_err(),
            "expected failure when channel {fail_on_ch} fails"
        );
        let after = com.lock().unwrap();
        assert_eq!(after.channels.len(), before_chs.len());
        assert_eq!(after.msgs.len(), before_msgs.len());
        assert_eq!(after.next_seq, before_seq);
        assert_eq!(after.next_ch, before_next_ch);
        drop(after);
        let _ = handle.join();
    }
}
