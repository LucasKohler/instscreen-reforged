//! Property tests for crypto, signaling, WebRTC, STUN, viewer, and relay bug fixes.

use proptest::prelude::*;
use std::net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr};

use crate::media::encoder::{EncoderKind, Layer};
use crate::relay::{
    Cipher, RelayConfig, mqtt_connect, mqtt_next, mqtt_parse_publish, mqtt_publish, mqtt_subscribe,
    new_viewer_id, topic_tag_v2, utc_day,
};
use crate::rtc::{
    self, Hub, LayerRates, admission, choose_layer, has_name, peer_stats_shows_recent_feedback,
    shed_video_frame, target_kbps, upload_budget_kbps,
};
use crate::session::{
    Room, TitularIdentity, TitularInfo, next_encoder_bitrate, titular_applied_kbps,
    titular_current_after_change,
};
use crate::stun;
use crate::viewer::{
    End, Link, Phase, RetryStep, end_phase, parse_link, sdp_has_ipv6, step_watch_retry,
};

fn build_stun_xor_mapped(txid: [u8; 12], addr: SocketAddr, extra_attr: &[u8]) -> Vec<u8> {
    const MAGIC: u32 = 0x2112_A442;
    let mut attrs = Vec::new();
    // Optional preceding unknown attribute (type 0x8022, padded to 4 bytes).
    if !extra_attr.is_empty() {
        attrs.extend_from_slice(&0x8022u16.to_be_bytes());
        attrs.extend_from_slice(&(extra_attr.len() as u16).to_be_bytes());
        attrs.extend_from_slice(extra_attr);
        while !attrs.len().is_multiple_of(4) {
            attrs.push(0);
        }
    }
    // XOR-MAPPED-ADDRESS (0x0020)
    attrs.extend_from_slice(&0x0020u16.to_be_bytes());
    let xport = addr.port() ^ (MAGIC >> 16) as u16;
    match addr.ip() {
        IpAddr::V4(v4) => {
            attrs.extend_from_slice(&8u16.to_be_bytes());
            attrs.push(0);
            attrs.push(1);
            attrs.extend_from_slice(&xport.to_be_bytes());
            let xip = u32::from(v4) ^ MAGIC;
            attrs.extend_from_slice(&xip.to_be_bytes());
        }
        IpAddr::V6(v6) => {
            attrs.extend_from_slice(&20u16.to_be_bytes());
            attrs.push(0);
            attrs.push(2);
            attrs.extend_from_slice(&xport.to_be_bytes());
            let mut mask = [0u8; 16];
            mask[..4].copy_from_slice(&MAGIC.to_be_bytes());
            mask[4..].copy_from_slice(&txid);
            let mut oct = v6.octets();
            for (b, m) in oct.iter_mut().zip(mask) {
                *b ^= m;
            }
            attrs.extend_from_slice(&oct);
        }
    }
    let mut msg = Vec::with_capacity(20 + attrs.len());
    msg.extend_from_slice(&0x0101u16.to_be_bytes());
    msg.extend_from_slice(&(attrs.len() as u16).to_be_bytes());
    msg.extend_from_slice(&MAGIC.to_be_bytes());
    msg.extend_from_slice(&txid);
    msg.extend_from_slice(&attrs);
    msg
}

proptest! {
    // -------------------------------------------------------------------------
    // Commit f4b9dbf: False-positive IPv6 detection in SDP (`a=candidate:` itself has ':')
    // -------------------------------------------------------------------------
    #[test]
    fn prop_sdp_ipv4_candidates_never_trigger_ipv6_detection(
        a in any::<u8>(),
        b in any::<u8>(),
        c in any::<u8>(),
        d in any::<u8>(),
        port in 1u16..=65535,
        foundation in "[a-zA-Z0-9]{1,8}",
        extra_colon_lines in prop::collection::vec("[a-zA-Z0-9:=./ -]{0,40}", 0..8),
    ) {
        let mut sdp = String::from("v=0\r\no=- 1 2 IN IP4 127.0.0.1\r\n");
        for l in &extra_colon_lines {
            if !l.starts_with("a=candidate:") {
                sdp.push_str(l);
                sdp.push_str("\r\n");
            }
        }
        // Even with colons in later extension tokens, field 4 is IPv4 so sdp_has_ipv6 must be false.
        sdp.push_str(&format!(
            "a=candidate:{foundation} 1 udp 2122260223 {a}.{b}.{c}.{d} {port} typ host tcptype a:b\r\n"
        ));
        prop_assert!(!sdp_has_ipv6(&sdp));
    }

    #[test]
    fn prop_sdp_ipv6_candidates_detected_and_truncated_lines_ignored(
        segs in any::<[u16; 8]>(),
        port in 1u16..=65535,
        short_tokens in prop::collection::vec("[a-z0-9:]{1,8}", 0..4),
    ) {
        let v6 = Ipv6Addr::from(segs);
        let sdp_v6 = format!("a=candidate:1 1 udp 100 {v6} {port} typ host\r\n");
        prop_assert!(sdp_has_ipv6(&sdp_v6));

        // Candidate lines with < 5 whitespace tokens must not trigger IPv6 detection or panic.
        let truncated = format!("a=candidate:{}\r\n", short_tokens.join(" "));
        prop_assert!(!sdp_has_ipv6(&truncated));
    }

    // -------------------------------------------------------------------------
    // Commit f4b9dbf: 4-way IPv6 failure diagnostics distinguish all (local_v6, remote_v6) pairs
    // -------------------------------------------------------------------------
    #[test]
    fn prop_end_phase_ipv6_diagnostics_are_pairwise_distinct(
        room in "[a-z0-9]{4,12}",
        token in "[a-zA-Z0-9_-]{8,22}",
    ) {
        let link = Link::Internet { room, token };
        let msgs: Vec<String> = [
            (false, false),
            (false, true),
            (true, false),
            (true, true),
        ]
        .into_iter()
        .map(|(local_v6, remote_v6)| match end_phase(End::Ice { local_v6, remote_v6 }, &link) {
            Phase::Ended { text, .. } => text,
            other => panic!("expected Ended, got {other:?}"),
        })
        .collect();
        for i in 0..msgs.len() {
            for j in (i + 1)..msgs.len() {
                prop_assert_ne!(&msgs[i], &msgs[j]);
            }
        }
    }

    // -------------------------------------------------------------------------
    // Commits 73fa3d2, f4b9dbf: STUN XOR-MAPPED-ADDRESS IPv4 & IPv6 roundtrip + fuzz resilience
    // -------------------------------------------------------------------------
    #[test]
    fn prop_stun_parse_roundtrips_v4_and_v6(
        txid in any::<[u8; 12]>(),
        is_v6 in any::<bool>(),
        v4 in any::<[u8; 4]>(),
        v6 in any::<[u16; 8]>(),
        port in any::<u16>(),
        extra in prop::collection::vec(any::<u8>(), 0..32),
        bad_txid in any::<[u8; 12]>(),
    ) {
        let ip = if is_v6 {
            IpAddr::V6(Ipv6Addr::from(v6))
        } else {
            IpAddr::V4(Ipv4Addr::from(v4))
        };
        let expected = SocketAddr::new(ip, port);
        let pkt = build_stun_xor_mapped(txid, expected, &extra);
        prop_assert_eq!(stun::parse_response(&pkt, &txid), Some(expected));
        if bad_txid != txid {
            prop_assert_eq!(stun::parse_response(&pkt, &bad_txid), None);
        }
    }

    #[test]
    fn prop_stun_parse_never_panics_on_fuzz(
        raw in prop::collection::vec(any::<u8>(), 0..256),
        txid in any::<[u8; 12]>(),
    ) {
        let _ = stun::parse_response(&raw, &txid);
    }

    // -------------------------------------------------------------------------
    // Commits 19226c7, 548cf23: Relay AEAD v2 AAD binding & open_into clears buffer on failure
    // -------------------------------------------------------------------------
    #[test]
    fn prop_relay_cipher_aad_roundtrip_and_tamper_clears_out(
        key in any::<[u8; 32]>(),
        aad in prop::collection::vec(any::<u8>(), 0..64),
        other_aad in prop::collection::vec(any::<u8>(), 0..64),
        plain in prop::collection::vec(any::<u8>(), 0..512),
        prefix in prop::collection::vec(any::<u8>(), 0..24),
        garbage in prop::collection::vec(any::<u8>(), 1..64),
        flip_idx in any::<usize>(),
    ) {
        let cipher = Cipher::new(&key);
        let mut wire = prefix.clone();
        cipher.seal_append(&aad, &plain, &mut wire);
        prop_assert_eq!(&wire[..prefix.len()], &prefix[..]);
        let sealed = &wire[prefix.len()..];

        // Valid open_into succeeds and matches plain + open_aad.
        let mut out = garbage.clone();
        prop_assert!(cipher.open_into(&aad, sealed, &mut out));
        prop_assert_eq!(&out, &plain);
        prop_assert_eq!(cipher.open_aad(&aad, sealed), Some(plain.clone()));

        // Wrong AAD must reject AND clear `out`.
        if other_aad != aad {
            let mut out2 = garbage.clone();
            prop_assert!(!cipher.open_into(&other_aad, sealed, &mut out2));
            prop_assert!(out2.is_empty());
            prop_assert_eq!(cipher.open_aad(&other_aad, sealed), None);
        }

        // Flipping any bit in nonce/ciphertext/tag must reject AND clear `out`.
        let mut tampered = sealed.to_vec();
        let idx = flip_idx % tampered.len();
        tampered[idx] ^= 0x01;
        let mut out3 = garbage;
        prop_assert!(!cipher.open_into(&aad, &tampered, &mut out3));
        prop_assert!(out3.is_empty());
    }

    // -------------------------------------------------------------------------
    // Commit 19226c7: Daily v2 MQTT topic tag properties & UTC rollover monotonicity
    // -------------------------------------------------------------------------
    #[test]
    fn prop_relay_v2_daily_topics_opaque_and_monotonic(
        token in "[a-zA-Z0-9_-]{12,32}",
        secs in 0u64..10_000_000_000,
        delta in 0u64..500_000,
    ) {
        let d1 = utc_day(secs);
        let d2 = utc_day(secs.saturating_add(delta));
        prop_assert!(d2 >= d1);
        prop_assert_eq!(d2 - d1, (secs + delta) / 86_400 - secs / 86_400);

        let tag = topic_tag_v2(&token, d1);
        prop_assert_eq!(tag.len(), 16);
        prop_assert!(tag.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f')));
        // Token must never leak verbatim into the v2 topic tag.
        prop_assert!(!tag.contains(&token));
        // Deterministic for same (token, day).
        prop_assert_eq!(tag, topic_tag_v2(&token, d1));
    }

    // -------------------------------------------------------------------------
    // Commit 73fa3d2: MQTT framing roundtrip, fuzz resistance, and viewer id validity
    // -------------------------------------------------------------------------
    #[test]
    fn prop_mqtt_framing_roundtrip_and_fuzz(
        topic in "[a-zA-Z0-9/_-]{1,80}",
        payload in prop::collection::vec(any::<u8>(), 0..600),
        client_id in "[a-zA-Z0-9_-]{1,32}",
        sub_id in 1u16..=65535,
    ) {
        let mut stream = Vec::new();
        stream.extend(mqtt_connect(&client_id, 30));
        stream.extend(mqtt_subscribe(sub_id, &topic));
        stream.extend(mqtt_publish(&topic, &payload));

        let (t1, _, _) = mqtt_next(&mut stream).expect("connect");
        prop_assert_eq!(t1, 1);
        let (t2, _, _) = mqtt_next(&mut stream).expect("subscribe");
        prop_assert_eq!(t2, 8);
        let (t3, flags, body) = mqtt_next(&mut stream).expect("publish");
        prop_assert_eq!(t3, 3);
        let parsed = mqtt_parse_publish(flags, &body).expect("parse publish");
        prop_assert_eq!(parsed.0, topic);
        prop_assert_eq!(parsed.1, payload.as_slice());
        prop_assert!(stream.is_empty());

        let (vid, _) = new_viewer_id();
        prop_assert_eq!(vid.len(), 12);
        prop_assert!(vid.bytes().all(|b| b.is_ascii_alphanumeric()));
    }

    #[test]
    fn prop_mqtt_parsers_never_panic_on_fuzz(
        mut raw in prop::collection::vec(any::<u8>(), 0..256),
        flags in any::<u8>(),
    ) {
        let copy = raw.clone();
        let _ = mqtt_parse_publish(flags, &copy);
        let mut steps = 0;
        while mqtt_next(&mut raw).is_some() && steps < 64 {
            steps += 1;
        }
    }

    // -------------------------------------------------------------------------
    // 1.3: rtc budget/target/admission -- 70% of known upload, summed
    // layer rates, no equal division (contract changed from 73fa3d2).
    // -------------------------------------------------------------------------
    #[test]
    fn prop_rtc_budget_target_and_admission_invariants(
        ceiling in 100u32..=50_000,
        upload in any::<u32>(),
        high in prop::option::of(1u32..=50_000),
        low in prop::option::of(1u32..=50_000),
        nominal_extra_high in 0u32..=50_000,
        nominal_extra_low in 0u32..=50_000,
        used in 0u64..=200_000,
        extra_used in 0u64..=200_000,
        active in 0usize..=20,
        max in 1usize..=20,
    ) {
        // Budget: exact 70% floor in u64, 0 only when upload unknown;
        // never panics/overflows even at upload == u32::MAX.
        let budget = upload_budget_kbps(upload);
        if upload == 0 {
            prop_assert_eq!(budget, 0);
        } else {
            prop_assert_eq!(budget, u64::from(upload) * 7 / 10);
        }

        // Target: nominal ceiling capped by the TOTAL budget (no /n),
        // floored at min(MIN_KBPS/2, ceiling); unknown upload = ceiling.
        let floor = (rtc::MIN_KBPS / 2).min(ceiling);
        let t = target_kbps(ceiling, upload);
        prop_assert!(t >= floor);
        prop_assert!(t <= ceiling.max(floor));
        if upload == 0 {
            prop_assert_eq!(t, ceiling);
        } else if (budget as u32) >= ceiling {
            prop_assert_eq!(t, ceiling);
        }

        // Admission choice: only layers that really exist; known upload
        // fits within the exact remaining budget (High preferred) AND
        // clears the nominal floor -- the remaining budget holds the
        // smallest nominal layer (the existing nominal Low in dual/
        // Low-only sessions), however far an effective applied rate
        // has dipped below its nominal. Nominal rates share the
        // effective layers' existence and sit at or above them
        // (applied rates clamp to the nominal ceilings in production).
        // Unknown upload takes Low when available, else the sole
        // layer, with no nominal-floor rule.
        let rates = LayerRates {
            high_kbps: high,
            low_kbps: low,
        };
        let nominal = LayerRates {
            high_kbps: high.map(|h| h.saturating_add(nominal_extra_high)),
            low_kbps: low.map(|l| l.saturating_add(nominal_extra_low)),
        };
        let remaining = budget.saturating_sub(used);
        let smallest_nominal = [nominal.high_kbps, nominal.low_kbps]
            .into_iter()
            .flatten()
            .min();
        let floor_blocks =
            smallest_nominal.is_some_and(|n| remaining < u64::from(n));
        let choice = choose_layer(upload, used, rates, nominal);
        match (upload, choice) {
            (_, None) => {
                if upload == 0 {
                    prop_assert!(high.is_none() && low.is_none());
                } else if !floor_blocks {
                    // Refusal beyond the floor is exact: no available
                    // effective layer fits the remaining budget.
                    for rate in [high, low].into_iter().flatten() {
                        prop_assert!(u64::from(rate) > remaining);
                    }
                }
            }
            (_, Some(layer)) => {
                let rate = rates.kbps(layer);
                prop_assert!(rate.is_some());
                if upload == 0 {
                    prop_assert_eq!(
                        layer,
                        if low.is_some() { Layer::Low } else { Layer::High }
                    );
                } else {
                    prop_assert!(!floor_blocks);
                    prop_assert!(used + u64::from(rate.unwrap()) <= budget);
                    // High preference: Low is only chosen when High is
                    // absent or does not fit the remaining budget.
                    if layer == Layer::Low
                        && let Some(h) = high
                    {
                        prop_assert!(u64::from(h) > remaining);
                    }
                }
            }
        }

        // Monotonicity in accounted kbps: spending more never upgrades
        // the choice (Low -> High) nor turns a refusal into admission.
        let choice2 = choose_layer(upload, used.saturating_add(extra_used), rates, nominal);
        if choice == Some(Layer::Low) {
            prop_assert!(choice2 != Some(Layer::High));
        }
        if choice2 == Some(Layer::High) {
            prop_assert_eq!(choice, Some(Layer::High));
        }
        if choice.is_none() && upload > 0 {
            prop_assert_eq!(choice2, None);
        }

        // admission(): full-room gate first, budget refusal second.
        let adm = admission(active, max, upload, used, rates, nominal);
        if active >= max {
            prop_assert!(adm.is_err());
        } else {
            prop_assert_eq!(adm.ok(), choice);
        }
    }

    // -------------------------------------------------------------------------
    // Commit 73fa3d2: Hub case-insensitive kick/ban/allow & bounded pending queue
    // -------------------------------------------------------------------------
    #[test]
    fn prop_hub_case_insensitive_ban_allow_and_pending_cap(
        names in prop::collection::vec("[a-zA-Z]{2,12}", 1..25),
    ) {
        let hub = Hub::new(6000, 5, 0, std::sync::Arc::new(|| {}));
        hub.set_private(true);
        for name in &names {
            let _ = hub.knock(name);
        }
        prop_assert!(hub.pending().len() <= 20);

        let first = &names[0];
        let upper = first.to_ascii_uppercase();
        let lower = first.to_ascii_lowercase();

        // Accept in uppercase -> allowed in lowercase too.
        hub.answer(&upper, true);
        prop_assert!(hub.is_allowed(&lower));
        prop_assert!(hub.knock(&lower).is_none());

        // Refuse another name in lowercase -> banned in uppercase too.
        let target = format!("BanUser{}", first);
        hub.answer(&target.to_ascii_lowercase(), false);
        prop_assert!(hub.is_banned(&target.to_ascii_uppercase()));
        prop_assert!(has_name(&[target.to_ascii_lowercase()], &target.to_ascii_uppercase()));
    }

    // -------------------------------------------------------------------------
    // Commit 33404fc: str0m SendQueue bufferbloat frame-shedding state machine.
    // The second generated bool is now the Hub-apurado `decodable`
    // (IDR+SPS+PPS) carried in `Msg::Video`, not the encoder keyframe
    // flag: a headerless keyframe arrives as `decodable == false`.
    // -------------------------------------------------------------------------
    #[test]
    fn prop_rtc_send_queue_shedding_state_machine(
        steps in prop::collection::vec((any::<bool>(), any::<bool>()), 1..64),
    ) {
        let mut awaiting_kf = false;
        for (congested, decodable) in steps {
            let was_awaiting = awaiting_kf;
            let (send, req_kf) = shed_video_frame(congested, decodable, &mut awaiting_kf);
            if congested {
                // Congestion sheds decodable AUs too: no IDR may enter an
                // over-age/over-bytes SendQueue, and the peer keeps
                // awaiting reacquisition.
                prop_assert!(!send);
                prop_assert!(req_kf);
                prop_assert!(awaiting_kf);
            } else if decodable {
                // An uncongested decodable AU clears awaiting_kf and is sent.
                prop_assert!(send);
                prop_assert!(!req_kf);
                prop_assert!(!awaiting_kf);
            } else if was_awaiting {
                // Non-decodable AUs while awaiting_kf are dropped & request a KF:
                // P-frames and headerless keyframes alike cannot reopen.
                prop_assert!(!send);
                prop_assert!(req_kf);
                prop_assert!(awaiting_kf);
            } else {
                prop_assert!(send);
                prop_assert!(!req_kf);
                prop_assert!(!awaiting_kf);
            }
        }
    }

    // -------------------------------------------------------------------------
    // R1-1 (1.2): evidência de feedback recente em PeerStats é apenas a
    // presença de `egress_loss_fraction` (Some, inclusive 0.0). `bwe_tx`
    // alto (estimativa retida/preset) e RTT retido, sem loss presente,
    // nunca demonstram feedback -- a property varia os três campos.
    // -------------------------------------------------------------------------
    #[test]
    fn prop_peer_stats_feedback_evidence_is_loss_presence_only(
        loss in proptest::option::of(0.0f32..=1.0),
        bwe_kbps in 0u64..=1_000_000,
        rtt_ms in proptest::option::of(0u64..=10_000),
    ) {
        let stats = str0m::stats::PeerStats {
            peer_bytes_rx: 0,
            peer_bytes_tx: 0,
            bytes_rx: 0,
            bytes_tx: 0,
            timestamp: std::time::Instant::now(),
            bwe_tx: Some(str0m::bwe::Bitrate::kbps(bwe_kbps)),
            egress_loss_fraction: loss,
            ingress_loss_fraction: None,
            rtt: rtt_ms.map(std::time::Duration::from_millis),
            selected_candidate_pair: None,
        };
        prop_assert_eq!(peer_stats_shows_recent_feedback(&stats), loss.is_some());
    }

    // -------------------------------------------------------------------------
    // Commit 73fa3d2: Session >10% bitrate hysteresis & saturating bps conversion
    // -------------------------------------------------------------------------
    #[test]
    fn prop_session_bitrate_hysteresis_and_no_overflow(
        current in 0u32..=100_000,
        target in any::<u32>(),
    ) {
        let diff = (target as i64 - current as i64).unsigned_abs();
        let res = next_encoder_bitrate(current, target);
        if diff * 10 > current as u64 {
            prop_assert_eq!(res, Some(target.saturating_mul(1000)));
        } else {
            prop_assert_eq!(res, None);
        }
    }

    // ---------------------------------------------------------------------
    // R1-2 (1.3 revisão): taxa APLICADA ao titular -- clamp ao teto
    // nominal da camada titular sob a mesma histerese >10% do loop.
    // O valor publicado é sempre `min(target, nominal)` (o pedido de
    // fato ao encoder), nunca acima do nominal nem o nominal fingido
    // quando o alvo capa.
    // ---------------------------------------------------------------------
    #[test]
    fn prop_session_titular_applied_clamp_and_hysteresis(
        current in 0u32..=100_000,
        target in 0u32..=100_000,
        nominal in 0u32..=100_000,
    ) {
        let desired = target.min(nominal.max(1));
        let diff = (desired as i64 - current as i64).unsigned_abs();
        match titular_applied_kbps(current, target, nominal) {
            Some(applied) => {
                prop_assert_eq!(applied, desired);
                prop_assert!(applied <= nominal.max(1));
                prop_assert!(diff * 10 > current as u64);
            }
            None => {
                prop_assert!(diff * 10 <= current as u64);
            }
        }
    }

    // -------------------------------------------------------------------------
    // Revisão etapa 2.1-3: identidade do produtor titular -- mesma
    // identidade preserva a taxa aplicada (sem anunciar o nominal e
    // sem pedido redundante); identidade nova (fallback do titular)
    // rebaseia na inicial REAL do substituto, e a subida ao teto
    // nominal continua pela regra de histerese existente.
    // -------------------------------------------------------------------------
    #[test]
    fn prop_session_titular_identity_preserves_or_rebases_on_initial(
        prev_high in any::<bool>(),
        prev_nominal in 1u32..=100_000,
        prev_initial in 1u32..=100_000,
        prev_sw in any::<bool>(),
        prev_name in "[a-z]{0,4}",
        live_high in any::<bool>(),
        live_initial in 1u32..=100_000,
        live_nominal_extra in 0u32..=100_000,
        live_sw in any::<bool>(),
        live_name in "[a-z]{0,4}",
        prev_current in 0u32..=200_000,
    ) {
        let layer = |high: bool| if high { Layer::High } else { Layer::Low };
        let kind = |sw: bool| {
            if sw {
                EncoderKind::Software
            } else {
                EncoderKind::Hardware
            }
        };
        let live_nominal = live_initial.saturating_add(live_nominal_extra);
        let prev_identity = TitularIdentity {
            layer: layer(prev_high),
            nominal_kbps: prev_nominal,
            initial_kbps: prev_initial,
            kind: kind(prev_sw),
            name: prev_name,
        };
        let live_identity = TitularIdentity {
            layer: layer(live_high),
            nominal_kbps: live_nominal,
            initial_kbps: live_initial,
            kind: kind(live_sw),
            name: live_name,
        };
        let live_info = TitularInfo {
            layer: live_identity.layer,
            nominal_kbps: live_nominal,
            initial_kbps: live_initial,
        };
        let result = titular_current_after_change(
            Some(&prev_identity),
            prev_current,
            &live_identity,
            &live_info,
        );
        if prev_identity == live_identity {
            // Mesmo produtor (irmã aposentada ao lado): aplicada
            // preservada, clampada ao teto que a identidade fixa.
            prop_assert_eq!(result, prev_current.max(1).min(live_nominal.max(1)));
            // Publicar de novo esse alvo não pede nada ao encoder.
            prop_assert_eq!(titular_applied_kbps(result, result, live_nominal), None);
        } else {
            // Produtor novo (fallback do titular): inicial real dele,
            // nunca o nominal como aplicado.
            prop_assert_eq!(result, live_initial.max(1));
            // Recuperação ao teto pela regra existente, quando a
            // histerese a enxerga (>10% entre inicial e teto).
            if live_nominal > live_initial
                && u64::from(live_nominal - live_initial) * 10 > u64::from(live_initial)
            {
                prop_assert_eq!(
                    titular_applied_kbps(result, live_nominal, live_nominal),
                    Some(live_nominal)
                );
            }
        }
    }

    // -------------------------------------------------------------------------
    // Commits 73fa3d2, f3fed88: viewer::parse_link scheme/CRLF/empty validation + URL roundtrip
    // -------------------------------------------------------------------------
    #[test]
    fn prop_viewer_parse_link_fuzz_and_strict_invariants(
        raw in "\\PC{0,120}",
    ) {
        if let Ok(link) = parse_link(&raw) {
            let trimmed = raw.trim();
            prop_assert!(
                trimmed.starts_with("http://")
                    || trimmed.starts_with("https://")
                    || trimmed.to_ascii_lowercase().starts_with("instscreen://")
                    || trimmed.starts_with('#')
            );
            prop_assert!(!trimmed.chars().any(|c| c.is_control() || c.is_whitespace()));
            match link {
                Link::Internet { room, token } => {
                    prop_assert!(!room.is_empty());
                    prop_assert!(!token.is_empty());
                }
                Link::Lan { addr, token } => {
                    prop_assert!(!addr.is_empty());
                    prop_assert!(!token.is_empty());
                }
            }
        }
    }

    #[test]
    fn prop_viewer_parse_link_roundtrips_native_invite_and_legacy_urls(
        room_id in "[a-z0-9]{4,16}",
        token in "[a-zA-Z0-9_-]{8,24}",
        legacy_base in prop_oneof![
            Just("https://eduardotai.github.io/instscreen/".to_string()),
            Just("https://example.org/watch/".to_string()),
            Just("https://example.org/watch".to_string()),
        ],
    ) {
        let room = Room { id: room_id.clone(), token: token.clone() };
        let cfg = RelayConfig { brokers: vec![] };
        let link = cfg.link(&room);
        prop_assert_eq!(&link, &format!("instscreen://sala/{room_id}#t={token}"));
        prop_assert_eq!(
            parse_link(&link).ok(),
            Some(Link::Internet { room: room_id.clone(), token: token.clone() })
        );
        let legacy_native = format!("instscreen://#s={room_id}&t={token}");
        prop_assert_eq!(
            parse_link(&legacy_native).ok(),
            Some(Link::Internet { room: room_id.clone(), token: token.clone() })
        );
        // Legacy published-page links still parse to the same Internet link (compat).
        let legacy = format!("{legacy_base}#s={room_id}&t={token}");
        prop_assert_eq!(
            parse_link(&legacy).ok(),
            Some(Link::Internet { room: room_id, token })
        );
    }

    // -------------------------------------------------------------------------
    // Commit 73fa3d2: viewer::step_watch_retry reconnect state machine (ever_live & 3 retries)
    // -------------------------------------------------------------------------
    #[test]
    fn prop_viewer_watch_retry_state_machine(
        outcomes in prop::collection::vec((0u8..6, any::<bool>()), 1..30),
    ) {
        let mut ever_live = false;
        let mut retries = 0u64;
        for (kind, was_live) in outcomes {
            let res = match kind {
                0 => Ok(()),
                1 => Err((End::Stopped, was_live)),
                2 => Err((End::Wait("aguardando".into()), was_live)),
                3 => Err((End::Refused("recusado".into()), was_live)),
                4 => Err((End::Dropped, was_live)),
                _ => Err((End::Ice { local_v6: false, remote_v6: true }, was_live)),
            };
            let prev_ever = ever_live;
            let step = step_watch_retry(res, &mut ever_live, &mut retries);
            match kind {
                0 | 1 => prop_assert_eq!(step, RetryStep::Stop),
                2 => prop_assert!(matches!(step, RetryStep::Wait(_))),
                3 => prop_assert!(matches!(step, RetryStep::End(End::Refused(_)))),
                _ => {
                    if was_live {
                        prop_assert!(ever_live);
                        prop_assert_eq!(retries, 1);
                        prop_assert_eq!(step, RetryStep::Retry(1));
                    } else if !prev_ever {
                        prop_assert!(!ever_live);
                        prop_assert!(matches!(step, RetryStep::End(_)));
                    } else {
                        prop_assert!(retries <= 3);
                    }
                }
            }
        }
    }

    // -------------------------------------------------------------------------
    // Commit 73fa3d2: signal::handle_offer rejects bad token / fuzzed body without panicking
    // -------------------------------------------------------------------------
    #[test]
    fn prop_signal_handle_offer_rejects_bad_token_and_fuzz(
        real_token in "[a-zA-Z0-9_-]{8,24}",
        sent_token in "[a-zA-Z0-9_-]{0,24}",
        fuzz_body in "\\PC{0,120}",
    ) {
        let hub = std::sync::Arc::new(Hub::new(6000, 4, 0, std::sync::Arc::new(|| {})));
        // Valid JSON shape with wrong token -> strictly 403.
        let req_json = serde_json::json!({ "t": sent_token, "sdp": "v=0", "name": "Alice" }).to_string();
        let (code, resp) =
            crate::signal::handle_offer(&hub, &real_token, &req_json, crate::rtc::OfferRoute::Mqtt);
        if sent_token != real_token {
            prop_assert_eq!(code, 403);
        } else {
            prop_assert!(code >= 400);
        }
        prop_assert!(serde_json::from_str::<serde_json::Value>(&resp).is_ok());

        // Arbitrary fuzzed body never panics and returns valid JSON.
        let (fcode, fresp) = crate::signal::handle_offer(
            &hub,
            &real_token,
            &fuzz_body,
            crate::rtc::OfferRoute::Mqtt,
        );
        prop_assert!(fcode >= 400);
        prop_assert!(serde_json::from_str::<serde_json::Value>(&fresp).is_ok());
    }
}
