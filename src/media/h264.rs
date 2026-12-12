//! Minimal H.264 Annex-B inspection helpers (pure, never panic on arbitrary input).

use crate::media::encoder::nals;

/// `constraint_set1_flag` inside the SPS constraint byte (bit 6, MSB-first).
// Only the classification helper below (and its tests) reads it now that every
// backend encodes High; kept for SPS diagnostics.
#[allow(dead_code)]
const CONSTRAINT_SET1: u8 = 0x40;

/// `constraint_set4_flag | constraint_set5_flag` inside the SPS constraint
/// byte (bits 3-2, MSB-first): set together they make a High bitstream a
/// Constrained High one -- RFC 6184 table 5 pattern `00001100` (`640c..`),
/// the same distinction the WebRTC `h264_profile_level_id` parser makes.
/// A plain High SPS carries `0x00` there (`6400..`, e.g. the observed
/// NVIDIA MFT `64002a`); the two are different SDP profiles and must not
/// be conflated.
const CONSTRAINED_HIGH_CONSTRAINTS: u8 = 0x0c;

/// Finds the first SPS NAL (type 7) in an Annex-B access unit (3- or 4-byte start codes, an
/// access-unit delimiter or other NALs may precede it) and returns
/// `(profile_idc, constraint_flags, level_idc)`.
pub fn parse_sps_profile(au: &[u8]) -> Option<(u8, u8, u8)> {
    let (_, nal) = nals(au).find(|(t, _)| *t == 7)?;
    match nal {
        [_, profile, constraints, level, ..] => Some((*profile, *constraints, *level)),
        _ => None,
    }
}

/// True for Baseline profile (`profile_idc` 66) with `constraint_set1_flag`, i.e. Constrained
/// Baseline, the profile every browser decoder accepts. No backend encodes it
/// anymore; the Linux VA path logs it when a driver ignores the High profile.
#[allow(dead_code)] // no non-test caller on Windows
pub fn is_constrained_baseline(profile: u8, constraints: u8) -> bool {
    profile == 66 && constraints & CONSTRAINT_SET1 != 0
}

/// True for Constrained High: High profile (`profile_idc` 100) with both
/// `constraint_set4_flag` and `constraint_set5_flag` set in the SPS
/// constraint byte (`0x0c`, giving profile-level-id `640c2a` at level 4.2).
/// This is the literal SPS/SDP form the spec asks for; a High SPS with
/// constraint byte `0x00` (`64002a`) is plain High, not this, however the
/// encoder was configured (no B-frames alone does not set the flags).
pub fn is_constrained_high(profile: u8, constraints: u8) -> bool {
    profile == 100 && constraints & CONSTRAINED_HIGH_CONSTRAINTS == CONSTRAINED_HIGH_CONSTRAINTS
}

/// True for the High *family* (`profile_idc` 100, any constraint byte).
/// This is NOT equivalence to Constrained High: `64002a` and `640c2a` are
/// both family members but different profiles for SDP matching. Prefer
/// [`is_constrained_high`]/[`classify_sps_profile`] when the distinction
/// matters; the no-B-frames half of Constrained High is enforced by each
/// backend's configuration, not by the SPS bytes parsed here.
#[allow(dead_code)] // Windows production logs use classify_sps_profile
pub fn is_high_profile(profile: u8, _constraints: u8) -> bool {
    profile == 100
}

/// True only for the exact spec target: Constrained High at level 4.2
/// (`640c2a`).
#[allow(dead_code)] // the Windows log reaches it through classify + level
pub fn is_constrained_high_4_2(profile: u8, constraints: u8, level: u8) -> bool {
    is_constrained_high(profile, constraints) && level == 42
}

/// The SDP `profile-level-id` packed from an SPS triple:
/// `profile_idc | constraint byte | level_idc` (e.g. `64002a` plain High
/// 4.2 vs `640c2a` Constrained High 4.2 -- only the middle byte differs).
#[cfg(any(windows, test))]
pub fn profile_level_id(profile: u8, constraints: u8, level: u8) -> u32 {
    u32::from(profile) << 16 | u32::from(constraints) << 8 | u32::from(level)
}

/// SPS profile classification from the actual `profile_idc` + constraint
/// byte, following RFC 6184 table 5 (the patterns str0m/WebRTC match on).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[cfg(any(windows, test))]
pub enum SpsProfile {
    ConstrainedBaseline,
    Baseline,
    Main,
    Extended,
    High,
    ConstrainedHigh,
    Other,
}

#[cfg(windows)]
impl SpsProfile {
    /// Short label for encoder first-AU logs; derived from the SPS bytes,
    /// never from the profile the encoder was merely asked for.
    pub fn label(self) -> &'static str {
        match self {
            SpsProfile::ConstrainedBaseline => "Constrained Baseline",
            SpsProfile::Baseline => "Baseline",
            SpsProfile::Main => "Main",
            SpsProfile::Extended => "Extended",
            SpsProfile::High => "High (sem flags Constrained)",
            SpsProfile::ConstrainedHigh => "Constrained High",
            SpsProfile::Other => "desconhecido",
        }
    }
}

/// Classifies an SPS `(profile_idc, constraint byte)` pair. High with the
/// `0x0c` constraint bits is [`SpsProfile::ConstrainedHigh`]; any other
/// profile-100 SPS is plain [`SpsProfile::High`].
#[cfg(any(windows, test))]
pub fn classify_sps_profile(profile: u8, constraints: u8) -> SpsProfile {
    match profile {
        66 if is_constrained_baseline(profile, constraints) => SpsProfile::ConstrainedBaseline,
        66 => SpsProfile::Baseline,
        77 => SpsProfile::Main,
        88 => SpsProfile::Extended,
        100 if is_constrained_high(profile, constraints) => SpsProfile::ConstrainedHigh,
        100 => SpsProfile::High,
        _ => SpsProfile::Other,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use proptest::prelude::*;

    #[test]
    fn parses_four_byte_start_code() {
        let au = [
            0, 0, 0, 1, 0x67, 0x42, 0xc0, 0x1e, 0xaa, 0, 0, 0, 1, 0x68, 0xce,
        ];
        let (p, c, l) = parse_sps_profile(&au).unwrap();
        assert_eq!((p, c, l), (0x42, 0xc0, 0x1e));
        assert!(is_constrained_baseline(p, c));
    }

    #[test]
    fn parses_three_byte_start_code_and_0x27_header() {
        let au = [0, 0, 1, 0x27, 0x42, 0xc0, 0x1e, 0x99];
        assert_eq!(parse_sps_profile(&au), Some((0x42, 0xc0, 0x1e)));
    }

    #[test]
    fn skips_aud_before_sps() {
        let au = [
            0, 0, 0, 1, 0x09, 0xf0, 0, 0, 0, 1, 0x67, 0x4d, 0x40, 0x28, 0x01, 0, 0, 1, 0x65, 0x88,
        ];
        let (p, c, l) = parse_sps_profile(&au).unwrap();
        assert_eq!((p, l), (0x4d, 0x28));
        assert!(!is_constrained_baseline(p, c));
    }

    #[test]
    fn rejects_missing_or_truncated_sps() {
        assert_eq!(parse_sps_profile(&[]), None);
        assert_eq!(parse_sps_profile(&[0, 0, 0, 1, 0x65, 1, 2, 3]), None);
        assert_eq!(parse_sps_profile(&[0, 0, 0, 1, 0x67, 0x42, 0xc0]), None);
    }

    #[test]
    fn high_profile_is_100_regardless_of_constraint_byte() {
        // Family check only: both 64002a and 640c2a are profile 100, but
        // they are not the same SDP profile (see the tests below).
        assert!(is_high_profile(100, 0x00));
        assert!(is_high_profile(100, 0x40));
        assert!(!is_high_profile(66, 0x40));
        assert!(!is_high_profile(77, 0x00));
    }

    #[test]
    fn constrained_high_requires_100_and_both_0x0c_bits() {
        assert!(is_constrained_high(100, 0x0c));
        assert!(
            is_constrained_high(100, 0x4c),
            "extra bits do not unset 4/5"
        );
        assert!(!is_constrained_high(100, 0x00), "plain High 64002a");
        assert!(!is_constrained_high(100, 0x08), "only constraint_set4");
        assert!(!is_constrained_high(100, 0x04), "only constraint_set5");
        assert!(!is_constrained_high(66, 0xc0));
        assert!(!is_constrained_high(77, 0x0c));
    }

    #[test]
    fn classify_distinguishes_64002a_from_640c2a() {
        assert_eq!(classify_sps_profile(0x64, 0x00), SpsProfile::High);
        assert_eq!(
            classify_sps_profile(0x64, 0x0c),
            SpsProfile::ConstrainedHigh
        );
        assert_eq!(
            classify_sps_profile(0x42, 0xc0),
            SpsProfile::ConstrainedBaseline
        );
        assert_eq!(classify_sps_profile(0x42, 0x00), SpsProfile::Baseline);
        assert_eq!(classify_sps_profile(0x4d, 0x00), SpsProfile::Main);
        assert_eq!(classify_sps_profile(0x58, 0x00), SpsProfile::Extended);
        assert_eq!(classify_sps_profile(0x6e, 0x00), SpsProfile::Other);
    }

    #[test]
    fn profile_level_id_packs_the_sps_triple() {
        // The observed NVIDIA MFT SPS vs the spec target: same profile and
        // level, only the constraint byte differs.
        assert_eq!(profile_level_id(100, 0x00, 42), 0x64002a);
        assert_eq!(profile_level_id(100, 0x0c, 42), 0x640c2a);
        assert!(is_constrained_high_4_2(100, 0x0c, 42));
        assert!(!is_constrained_high_4_2(100, 0x00, 42));
        assert!(!is_constrained_high_4_2(100, 0x0c, 31));
    }

    #[test]
    fn plain_baseline_is_not_constrained() {
        assert!(!is_constrained_baseline(66, 0x00));
        assert!(!is_constrained_baseline(100, 0x40));
    }

    proptest! {
        #[test]
        fn never_panics(data in proptest::collection::vec(any::<u8>(), 0..256)) {
            let _ = parse_sps_profile(&data);
        }

        #[test]
        fn finds_embedded_sps(prefix in proptest::collection::vec(1u8..=255, 0..8), p in 1u8..=255, c in 1u8..=255, l in 1u8..=255, four in any::<bool>()) {
            let mut au = prefix.clone();
            if four { au.push(0); }
            au.extend_from_slice(&[0, 0, 1, 0x67, p, c, l, 0xAA]);
            prop_assert_eq!(parse_sps_profile(&au), Some((p, c, l)));
        }
    }
}
