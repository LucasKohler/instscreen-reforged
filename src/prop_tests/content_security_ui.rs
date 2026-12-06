//! Property tests for preview/SSRF, self-updater, config parsing/migration, CLI validation,
//! and desktop UI state machines (stop-share, mute/deafen, paste tracker, auto-fetch, links, redact).

use eframe::egui;
use proptest::prelude::*;
use serde_json::json;
use std::net::{IpAddr, Ipv4Addr, Ipv6Addr};
use std::sync::Arc;
use std::time::{Duration, Instant};

use crate::app::{
    PasteTracker,
    chat::should_auto_fetch_image,
    deaf_toggle_step, is_server_link, mute_toggle_step, split_upload_shares, stop_share_transition,
    widgets::{dialog_bounds, local_time, redact, split_links},
};
use crate::config::AppConfig;
use crate::files::{FileRef, Progress};
use crate::pipeline::Preset;
use crate::preview::{
    Embed, entities, find_tag_end, first_link, is_public_ip, join, parse_meta, split_url,
};
use crate::relay::DEFAULT_VIEWER_URL;
use crate::update::{MAX_EXE, allowed_github_host, newer, parse_version};
use crate::validate_preset;

proptest! {
    // -------------------------------------------------------------------------
    // Commit 73fa3d2: preview::is_public_ip SSRF guard (IPv4, IPv6, IPv4-mapped parity)
    // -------------------------------------------------------------------------
    #[test]
    fn prop_preview_ssrf_is_public_ip_blocks_non_public_and_v4_mapped_matches(
        a in any::<u8>(),
        b in any::<u8>(),
        c in any::<u8>(),
        d in any::<u8>(),
        v6_segs in any::<[u16; 8]>(),
    ) {
        let v4 = Ipv4Addr::new(a, b, c, d);
        let pub_v4 = is_public_ip(IpAddr::V4(v4));
        // IPv4-mapped IPv6 MUST match IPv4 SSRF verdict identically!
        prop_assert_eq!(is_public_ip(IpAddr::V6(v4.to_ipv6_mapped())), pub_v4);

        let must_block = a == 0
            || a == 10
            || a == 127
            || (a == 100 && (64..128).contains(&b))
            || (a == 169 && b == 254)
            || (a == 172 && (16..32).contains(&b))
            || (a == 192 && b == 0 && c == 0)
            || (a == 192 && b == 0 && c == 2)
            || (a == 192 && b == 168)
            || (a == 198 && (b == 18 || b == 19))
            || (a == 198 && b == 51 && c == 100)
            || (a == 203 && b == 0 && c == 113)
            || a >= 224;
        if must_block {
            prop_assert!(!pub_v4, "SSRF leak for {v4}");
        }

        let v6 = Ipv6Addr::from(v6_segs);
        if v6.to_ipv4_mapped().is_none() {
            let expected = (v6_segs[0] & 0xe000) == 0x2000
                && !(v6_segs[0] == 0x2001 && v6_segs[1] == 0x0db8);
            prop_assert_eq!(is_public_ip(IpAddr::V6(v6)), expected);
        }
    }

    // -------------------------------------------------------------------------
    // Commits 3b3106e, 73fa3d2: preview::split_url & join (userinfo, IPv6, CRLF injection)
    // -------------------------------------------------------------------------
    #[test]
    fn prop_preview_split_url_fuzz_and_userinfo_ipv6_crlf(
        raw in "\\PC{0,120}",
        user in "[a-z0-9]{1,8}",
        pass in "[a-z0-9]{1,8}",
        host in "[a-z0-9-]{1,12}\\.[a-z]{2,6}",
        port in 1u16..=65535,
        path in "/[a-zA-Z0-9._~/-]{0,30}",
    ) {
        if let Some((_, h, _, p)) = split_url(&raw) {
            prop_assert!(!h.is_empty());
            prop_assert!(!h.contains('@'));
            prop_assert!(p.starts_with('/'));
            prop_assert!(!p.chars().any(|c| c.is_control() || c.is_whitespace()));
            prop_assert!(!p.contains('#'));
        }

        // user:pass@ before host must not fool :port parser.
        let with_auth = format!("https://{user}:{pass}@{host}{path}");
        let plain = format!("https://{host}{path}");
        prop_assert_eq!(split_url(&with_auth), split_url(&plain));

        // CRLF in path must be rejected (HTTP header injection / request splitting).
        let smuggle = format!("https://{host}/ok\r\nX-Evil: 1");
        prop_assert!(split_url(&smuggle).is_none());

        // Bracketed IPv6 with explicit port parses cleanly.
        let v6_url = format!("https://[2001:4860:4860::8888]:{port}{path}");
        prop_assert_eq!(
            split_url(&v6_url),
            Some((true, "[2001:4860:4860::8888]".into(), port, path.clone()))
        );

        // join resolves root-relative and protocol-relative links cleanly.
        let joined = join(&plain, "/img.png").unwrap();
        prop_assert_eq!(joined, format!("https://{host}/img.png"));
    }

    // -------------------------------------------------------------------------
    // Commit 73fa3d2: preview::entities single-pass, find_tag_end quoted '>', parse_meta fuzz,
    // and Embed::sanitized idempotence + video-only retention
    // -------------------------------------------------------------------------
    #[test]
    fn prop_preview_html_entities_tag_end_and_parse_meta_never_panic(
        raw in "\\PC{0,200}",
        codepoint in 0x20u32..=0x7Eu32,
        quoted_val in "[a-zA-Z0-9 >:=/-]{0,40}",
    ) {
        // Single-pass: &amp;lt; must decode to "&lt;", NEVER "<"!
        prop_assert_eq!(entities("&amp;lt;"), "&lt;");
        prop_assert_eq!(entities("&amp;amp;"), "&amp;");

        // Numeric and hex character references decode cleanly.
        let ch = char::from_u32(codepoint).unwrap();
        prop_assert_eq!(entities(&format!("&#{codepoint};")), ch.to_string());
        prop_assert_eq!(entities(&format!("&#x{codepoint:x};")), ch.to_string());

        // Fuzz never panics on multi-byte UTF-8 or malformed tags/entities.
        let _ = entities(&raw);
        let end = find_tag_end(&raw);
        prop_assert!(end <= raw.len());
        let _ = parse_meta(&raw);
        let _ = first_link(&raw);

        // Quoted '>' inside attribute value is NOT treated as tag close!
        let tag = format!("<meta property=\"og:title\" content=\"{quoted_val}\">tail");
        let close = find_tag_end(&tag);
        prop_assert_eq!(close, tag.len() - 5);
    }

    #[test]
    fn prop_preview_embed_sanitized_enforces_bounds_idempotent_and_keeps_video_only(
        scheme in prop_oneof![Just("https://"), Just("http://"), Just("javascript:"), Just("file:///")],
        site in "\\PC{0,80}",
        title in "\\PC{0,160}",
        desc in "\\PC{0,240}",
        has_vid in any::<bool>(),
    ) {
        let e = Embed {
            u: format!("{scheme}example.com/path"),
            s: site,
            ti: title,
            d: desc,
            img: None,
            vid: has_vid.then(|| FileRef {
                id: "0123456789abcdef".into(),
                name: "clip.mp4".into(),
                size: 1024,
            }),
        };
        let sanitized = e.clone().sanitized();
        if scheme != "https://" && scheme != "http://" {
            prop_assert!(sanitized.is_none());
        } else if let Some(out) = sanitized {
            prop_assert!(out.u.starts_with("http://") || out.u.starts_with("https://"));
            prop_assert!(out.u.len() <= 400);
            prop_assert!(out.s.chars().count() <= 40);
            prop_assert!(out.ti.chars().count() <= 100);
            prop_assert!(out.d.chars().count() <= 160);
            prop_assert!(!out.s.chars().any(|c| c.is_control()));
            prop_assert!(!out.ti.chars().any(|c| c.is_control()));
            prop_assert!(!out.d.chars().any(|c| c.is_control()));
            // Idempotent!
            prop_assert_eq!(out.clone().sanitized(), Some(out));
        } else if has_vid {
            // Video-only embed with valid http(s) URL must NEVER be dropped (73fa3d2)!
            prop_assert!(false, "video-only embed was dropped");
        }
    }

    // -------------------------------------------------------------------------
    // Commits aef69b4, 73fa3d2: update host allowlist, version ordering & mandatory SHA-256
    // -------------------------------------------------------------------------
    #[test]
    fn prop_update_host_allowlist_version_and_mandatory_sha256(
        a in 0u32..50,
        b in 0u32..50,
        c in 0u32..50,
        cur_a in 0u32..50,
        cur_b in 0u32..50,
        cur_c in 0u32..50,
        size in 0usize..=(MAX_EXE + 1024),
        sub in "[a-z0-9-]{1,12}",
        evil_prefix in "[a-z]{1,8}",
        hex_digest in "[0-9a-fA-F]{64}",
    ) {
        prop_assert_eq!(parse_version(&format!("v{a}.{b}.{c}")), Some((a, b, c)));
        prop_assert_eq!(parse_version(&format!("{a}.{b}.{c}")), Some((a, b, c)));

        // Host allowlist accepts githubusercontent subdomains, rejects spoofing!
        let ok_host = format!("{sub}.githubusercontent.com");
        let bad_host1 = format!("{evil_prefix}github.com");
        let bad_host2 = format!("githubusercontent.com.{evil_prefix}.com");
        prop_assert!(allowed_github_host(&ok_host));
        prop_assert!(!allowed_github_host(&bad_host1));
        prop_assert!(!allowed_github_host(&bad_host2));
        prop_assert!(!allowed_github_host(""));

        let cur = format!("{cur_a}.{cur_b}.{cur_c}");
        let valid_url = format!("https://github.com/eduardotai/instscreen/releases/download/v{a}.{b}.{c}/instscreen.exe");
        let rel_json = json!({
            "tag_name": format!("v{a}.{b}.{c}"),
            "assets": [{
                "name": "instscreen.exe",
                "browser_download_url": valid_url,
                "size": size,
                "digest": format!("sha256:{hex_digest}"),
            }]
        });
        let expected_ok = (a, b, c) > (cur_a, cur_b, cur_c) && size > 0 && size <= MAX_EXE;
        prop_assert_eq!(newer(&rel_json, &cur).is_some(), expected_ok);

        // Missing or non-hex digest must ALWAYS be rejected (73fa3d2).
        let no_digest = json!({
            "tag_name": "v99.0.0",
            "assets": [{
                "name": "instscreen.exe",
                "browser_download_url": "https://github.com/eduardotai/instscreen/releases/download/v99.0.0/instscreen.exe",
                "size": 1024,
            }]
        });
        prop_assert!(newer(&no_digest, &cur).is_none());

        // Spoofed repo URL must ALWAYS be rejected (aef69b4).
        let wrong_repo = json!({
            "tag_name": "v99.0.0",
            "assets": [{
                "name": "instscreen.exe",
                "browser_download_url": "https://github.com/attacker/instscreen/releases/download/v99.0.0/instscreen.exe",
                "size": 1024,
                "digest": format!("sha256:{hex_digest}"),
            }]
        });
        prop_assert!(newer(&wrong_repo, &cur).is_none());
    }

    // -------------------------------------------------------------------------
    // Commits 40a002a, 73fa3d2, 33404fc, f3fed88: AppConfig BOM invariance, NaN/Inf/range clamping,
    // legacy GitHub Pages migration idempotence, and corrupt JSON no-panic
    // -------------------------------------------------------------------------
    #[test]
    fn prop_config_parse_bom_clamping_and_legacy_migration(
        boms in 0usize..=4,
        preset in any::<usize>(),
        max_viewers in 0usize..100,
        volume in -10.0f64..10.0,
        stream_volume in -10.0f64..10.0,
        upload_mbps in -100.0f64..50_000.0,
        http_port in any::<u16>(),
        custom_kbps in any::<u32>(),
        replay_secs in 0u32..500,
        vad_threshold in -1.0f64..5.0,
        mic_gain in -1.0f64..10.0,
        ptt_vk in any::<u32>(),
        status in prop_oneof![Just("on"), Just("idle"), Just("dnd"), Just("inv"), Just("BOGUS"), Just("")],
        auth in "[a-zA-Z0-9]{16,32}",
        raw_fuzz in "\\PC{0,120}",
    ) {
        // Fuzz never panics.
        let _ = AppConfig::parse(&raw_fuzz);

        let j = json!({
            "preset": preset,
            "max_viewers": max_viewers,
            "volume": volume,
            "stream_volume": stream_volume,
            "upload_mbps": upload_mbps,
            "http_port": http_port,
            "custom_kbps": custom_kbps,
            "replay_secs": replay_secs,
            "vad_threshold": vad_threshold,
            "mic_gain": mic_gain,
            "ptt_vk": ptt_vk,
            "status": status,
            "auth": auth,
            "brokers": ["", "   "],
            "gains": { "u1": -5.0, "u2": 99.0 },
        })
        .to_string();

        let with_bom = format!("{}{j}", "\u{feff}".repeat(boms));
        let c = AppConfig::parse(&with_bom).expect("valid json with BOM");
        let c_plain = AppConfig::parse(&j).expect("valid json");
        prop_assert_eq!(&c.auth, &auth);
        prop_assert_eq!(&c.auth, &c_plain.auth);
        prop_assert!(c.preset < Preset::ALL.len());
        prop_assert!((1..=10).contains(&c.max_viewers));
        prop_assert!(c.volume.is_finite() && (0.0..=1.0).contains(&c.volume));
        prop_assert!(c.stream_volume.is_finite() && (0.0..=1.0).contains(&c.stream_volume));
        prop_assert!(c.upload_mbps.is_finite() && (0.0..=10_000.0).contains(&c.upload_mbps));
        prop_assert!((1024..=65520).contains(&c.http_port));
        prop_assert!(c.custom_kbps <= 50_000);
        prop_assert!(c.replay_secs <= 120);
        prop_assert!(c.vad_threshold.is_finite() && (0.0..=0.25).contains(&c.vad_threshold));
        prop_assert!(c.mic_gain.is_finite() && (0.0..=3.0).contains(&c.mic_gain));
        prop_assert_ne!(c.ptt_vk, 0);
        prop_assert!(matches!(c.status.as_str(), "on" | "idle" | "dnd" | "inv"));
        prop_assert!(!c.brokers.is_empty());
        prop_assert!(c.brokers.iter().all(|b| !b.trim().is_empty()));
        for &g in c.gains.values() {
            prop_assert!(g.is_finite() && (0.0..=2.0).contains(&g));
        }
    }

    #[test]
    fn prop_config_legacy_viewer_url_migration_idempotent_and_preserves_custom(
        scheme in prop_oneof![Just("https://"), Just("http://"), Just("HTTPS://")],
        slashes in 0usize..=4,
        custom in prop_oneof![
            Just("".to_string()),
            Just("https://my.viewer.example/".to_string()),
            Just("https://eduardotai.github.io/instscreen/extra".to_string()),
        ],
    ) {
        let legacy = format!(" {scheme}eduardotai.github.io/instscreen{} ", "/".repeat(slashes));
        let j_legacy = json!({ "viewer_url": legacy }).to_string();
        let (c1, migrated1) = AppConfig::parse_with_migration(&j_legacy).unwrap();
        prop_assert!(migrated1);
        prop_assert_eq!(&c1.viewer_url, DEFAULT_VIEWER_URL);
        // Second parse is idempotent (migrated == false).
        let (c2, migrated2) = AppConfig::parse_with_migration(&serde_json::to_string(&c1).unwrap()).unwrap();
        prop_assert!(!migrated2);
        prop_assert_eq!(c2.viewer_url, DEFAULT_VIEWER_URL);

        // Custom or empty viewer_url is NEVER overwritten!
        let j_custom = json!({ "viewer_url": custom }).to_string();
        let (c3, migrated3) = AppConfig::parse_with_migration(&j_custom).unwrap();
        prop_assert!(!migrated3);
        prop_assert_eq!(c3.viewer_url, custom);
    }

    // -------------------------------------------------------------------------
    // Commit 73fa3d2: CLI validate_preset enforces height/fps/kbps bounds
    // -------------------------------------------------------------------------
    #[test]
    fn prop_cli_validate_preset_bounds(
        height in 0u32..=6000,
        fps in 0u32..=360,
        kbps in 0u32..=60_000,
    ) {
        let ok = (144..=4320).contains(&height)
            && (1..=240).contains(&fps)
            && (200..=50_000).contains(&kbps);
        prop_assert_eq!(validate_preset(height, fps, kbps).is_ok(), ok);
    }

    // -------------------------------------------------------------------------
    // Commits 43cac57, 58717cd: stop_share_transition never panics, preserves focus & stage_mine IDs
    // -------------------------------------------------------------------------
    #[test]
    fn prop_app_stop_share_transition_preserves_focus_and_stage_ids(
        len in 0usize..=10,
        raw_cur in 0usize..=10,
        stage_opt in prop::option::of(0usize..=10),
        i in 0usize..=12,
    ) {
        let cur = if len == 0 { 0 } else { raw_cur % len };
        let stage_mine = if len == 0 { None } else { stage_opt.map(|m| m % len) };
        let got = stop_share_transition(len, cur, stage_mine, i);

        if i >= len {
            prop_assert_eq!(got, None);
        } else {
            let (next_cur, next_stage, clear_hist) = got.expect("in bounds");
            let mut ids: Vec<usize> = (0..len).collect();
            let focused_id = ids[cur];
            let staged_id = stage_mine.map(|m| ids[m]);
            ids.remove(i);

            if ids.is_empty() {
                prop_assert_eq!(next_cur, 0);
                prop_assert_eq!(next_stage, None);
                prop_assert!(clear_hist);
            } else {
                prop_assert!(next_cur < ids.len());
                if i != cur {
                    prop_assert_eq!(ids[next_cur], focused_id);
                    prop_assert!(!clear_hist);
                } else {
                    prop_assert!(clear_hist);
                }
                match (stage_mine, staged_id) {
                    (Some(m), _) if m == i => prop_assert_eq!(next_stage, None),
                    (Some(_), Some(sid)) => {
                        let nm = next_stage.expect("stage preserved");
                        prop_assert_eq!(ids[nm], sid);
                    }
                    _ => prop_assert_eq!(next_stage, None),
                }
            }
        }
    }

    // -------------------------------------------------------------------------
    // Commit 73fa3d2: Mute/deafen state machine invariants (deaf => muted, double-deaf roundtrip)
    // -------------------------------------------------------------------------
    #[test]
    fn prop_app_mute_deaf_state_machine_invariants(
        init_muted in any::<bool>(),
        actions in prop::collection::vec(any::<bool>(), 1..40),
    ) {
        let mut muted = init_muted;
        let mut deaf = false;
        let mut saved = false;

        for is_deaf_toggle in actions {
            if is_deaf_toggle {
                let prev_muted = muted;
                let was_deaf = deaf;
                (muted, deaf, saved) = deaf_toggle_step(muted, deaf, saved);
                // Immediate second deaf toggle restores exact prior muted state!
                if !was_deaf {
                    let (m2, d2, _) = deaf_toggle_step(muted, deaf, saved);
                    prop_assert!(!d2);
                    prop_assert_eq!(m2, prev_muted);
                }
            } else {
                let was_deaf = deaf;
                (muted, deaf) = mute_toggle_step(muted, deaf);
                if was_deaf {
                    // Unmuting while deaf MUST automatically undeafen!
                    prop_assert!(!muted && !deaf);
                }
            }
            // Fundamental invariant: never unmuted while deafened!
            prop_assert!(!deaf || muted);
        }
    }

    // -------------------------------------------------------------------------
    // Commit 73fa3d2: Weighted multi-share upload split monotonicity & total budget bound
    // -------------------------------------------------------------------------
    #[test]
    fn prop_app_split_upload_shares_monotonic_and_bounded(
        total in any::<u32>(),
        counts in prop::collection::vec(0u32..50, 0..10),
    ) {
        let shares = split_upload_shares(total, &counts);
        prop_assert_eq!(shares.len(), counts.len());
        if total == 0 {
            prop_assert!(shares.iter().all(|&s| s == 0));
        } else if counts.len() == 1 {
            prop_assert_eq!(shares[0], total);
        } else if counts.len() > 1 {
            let active_sum: u64 = counts
                .iter()
                .zip(&shares)
                .filter(|&(&c, _)| c > 0)
                .map(|(_, &s)| s as u64)
                .sum();
            prop_assert!(active_sum <= total as u64);
            for i in 0..counts.len() {
                for j in 0..counts.len() {
                    if counts[i] > 0 && counts[j] > 0 && counts[i] >= counts[j] {
                        prop_assert!(shares[i] >= shares[j]);
                    }
                }
            }
        }
    }

    // -------------------------------------------------------------------------
    // Commit c1425a3 + 8a2a672: PasteTracker dedup, no double-trigger, swallowed Ctrl+V key-up
    // -------------------------------------------------------------------------
    #[test]
    fn prop_app_paste_tracker_dedup_and_swallowed_ctrl_v(
        gap_ms in 0u64..800,
        with_ctrl in any::<bool>(),
    ) {
        let t0 = Instant::now();
        let mut tracker = PasteTracker::default();
        let img = Arc::new(egui::ColorImage::filled([2, 2], egui::Color32::RED));

        // PasteImage followed within 350ms by another PasteImage deduplicates; >=350ms accepts both.
        let (imgs1, fb1) = tracker.process_events(
            t0,
            egui::Modifiers::COMMAND,
            &[egui::Event::PasteImage(img.clone())],
        );
        prop_assert_eq!(imgs1.len(), 1);
        prop_assert!(!fb1);

        let (imgs2, fb2) = tracker.process_events(
            t0 + Duration::from_millis(gap_ms),
            egui::Modifiers::COMMAND,
            &[egui::Event::PasteImage(img)],
        );
        prop_assert_eq!(imgs2.len(), usize::from(gap_ms >= 350));
        prop_assert!(!fb2);

        // Fresh tracker: normal V key-down + key-up without Ctrl NEVER triggers fallback paste!
        let mut t_norm = PasteTracker::default();
        let (_, fb_down) = t_norm.process_events(
            t0,
            egui::Modifiers::NONE,
            &[egui::Event::Key {
                key: egui::Key::V,
                physical_key: None,
                pressed: true,
                repeat: false,
                modifiers: egui::Modifiers::NONE,
            }],
        );
        let (_, fb_up) = t_norm.process_events(
            t0 + Duration::from_millis(50),
            egui::Modifiers::NONE,
            &[egui::Event::Key {
                key: egui::Key::V,
                physical_key: None,
                pressed: false,
                repeat: false,
                modifiers: egui::Modifiers::NONE,
            }],
        );
        prop_assert!(!fb_down && !fb_up);

        // Fresh tracker: swallowed Ctrl+V (key-down eaten by egui-winit, only key-up arrives)
        // triggers fallback_paste iff Ctrl was active within 600ms!
        let mut t_swallow = PasteTracker::default();
        if with_ctrl {
            let _ = t_swallow.process_events(t0, egui::Modifiers::COMMAND, &[]);
        }
        let (_, fb_swallow) = t_swallow.process_events(
            t0 + Duration::from_millis(gap_ms),
            egui::Modifiers::NONE,
            &[egui::Event::Key {
                key: egui::Key::V,
                physical_key: None,
                pressed: false,
                repeat: false,
                modifiers: egui::Modifiers::NONE,
            }],
        );
        prop_assert_eq!(fb_swallow, with_ctrl && gap_ms < 600);
    }

    // -------------------------------------------------------------------------
    // Commit 80655f4: should_auto_fetch_image allows completed uploads to decode preview
    // -------------------------------------------------------------------------
    #[test]
    fn prop_app_should_auto_fetch_image_completed_upload_is_fetchable(
        auto_fetch in any::<bool>(),
        is_upload in any::<bool>(),
        done in 0.0f32..=1.2,
        has_err in any::<bool>(),
        is_img_ext in any::<bool>(),
        size in 0u64..=(12 * 1024 * 1024),
    ) {
        let f = FileRef {
            id: "0123456789abcdef".into(),
            name: if is_img_ext { "previa.jpg".into() } else { "doc.pdf".into() },
            size,
        };
        let prog = Progress {
            name: f.name.clone(),
            upload: is_upload,
            done,
            path: None,
            thumb: None,
            error: has_err.then(|| "err".into()),
        };
        let with_prog = should_auto_fetch_image(Some(&prog), &f, auto_fetch);
        let expected = auto_fetch
            && is_img_ext
            && size <= 10 * 1024 * 1024
            && is_upload
            && done >= 1.0
            && !has_err;
        prop_assert_eq!(with_prog, expected);

        let without_prog = should_auto_fetch_image(None, &f, auto_fetch);
        prop_assert_eq!(without_prog, auto_fetch && is_img_ext && size <= 10 * 1024 * 1024);
    }

    // -------------------------------------------------------------------------
    // Commit f54ed3c: dialog_bounds clamps modal dimensions to viewport
    // -------------------------------------------------------------------------
    #[test]
    fn prop_app_dialog_bounds_never_overflow_viewport(
        req_w in 100.0f32..2000.0,
        sw in 780.0f32..3840.0,
        sh in 560.0f32..2160.0,
    ) {
        let (w, h) = dialog_bounds(req_w, sw, sh);
        prop_assert!(w > 0.0 && w <= req_w && w <= sw - 80.0);
        prop_assert!(h > 0.0 && h <= sh - 140.0);
    }

    // -------------------------------------------------------------------------
    // Commit b6fa407: redact strips room access token and is idempotent
    // -------------------------------------------------------------------------
    #[test]
    fn prop_app_redact_never_leaks_token_and_is_idempotent(
        room in "[a-z0-9]{4,12}",
        token in "[a-zA-Z0-9_-]{8,24}",
        extra in "[a-zA-Z0-9=&_-]{0,16}",
    ) {
        let link = format!("https://instscreen.com.br/#s={room}&t={token}{extra}");
        let r = redact(&link);
        prop_assert!(!r.contains(&token));
        prop_assert!(r.ends_with("t=…"));
        prop_assert_eq!(redact(&r), r);

        let no_tok = format!("https://instscreen.com.br/#s={room}");
        prop_assert_eq!(redact(&no_tok), no_tok);
    }

    // -------------------------------------------------------------------------
    // Commit 66995b6: split_links lossless partition & strict http(s) scheme allowlist
    // -------------------------------------------------------------------------
    #[test]
    fn prop_app_split_links_lossless_and_only_http_schemes(
        text in "\\PC{0,160}",
        evil in prop_oneof!["file:///C:/Windows/win.ini", "javascript:alert(1)", "ms-settings:display", "data:text/html,hi"],
    ) {
        let combined = format!("{text} {evil} https://example.com/a,");
        let pieces = split_links(&combined);
        let rejoined: String = pieces.iter().map(|(_, s)| *s).collect();
        prop_assert_eq!(&rejoined, &combined);

        for (is_link, piece) in pieces {
            if is_link {
                prop_assert!(piece.starts_with("http://") || piece.starts_with("https://"));
                prop_assert!(!piece.chars().any(|c| c.is_whitespace() || matches!(c, '<' | '>' | '"')));
                prop_assert!(!piece.ends_with(['.', ',', ';', ':', '!', '?', ')', ']', '\'']));
                let (_, host) = piece.split_once("://").unwrap();
                prop_assert!(!host.is_empty());
            }
        }
    }

    // -------------------------------------------------------------------------
    // Commit 73fa3d2: local_time never overflows/panics for any u64 unix timestamp
    // -------------------------------------------------------------------------
    #[test]
    fn prop_app_local_time_never_panics_on_any_u64(unix in any::<u64>()) {
        let _ = local_time(unix);
    }

    // -------------------------------------------------------------------------
    // Commit 73fa3d2: is_server_link case-insensitivity
    // -------------------------------------------------------------------------
    #[test]
    fn prop_app_is_server_link_case_insensitive(
        host in "[a-z0-9.-]{3,20}",
        mixed_srv in prop_oneof![Just("servidor.html#"), Just("SERVIDOR.HTML#"), Just("Servidor.Html#")],
        frag in "[a-z0-9=&_-]{1,20}",
    ) {
        let srv_url = format!("https://{host}/{mixed_srv}{frag}");
        let idx_url = format!("https://{host}/index.html#{frag}");
        prop_assert!(is_server_link(&srv_url));
        prop_assert!(!is_server_link(&idx_url));
    }
}
