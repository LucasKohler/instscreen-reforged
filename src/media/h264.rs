//! Minimal H.264 Annex-B inspection helpers (pure, never panic on arbitrary input).

use crate::media::encoder::nals;

/// `constraint_set1_flag` inside the SPS constraint byte (bit 6, MSB-first).
// Only the classification helper below (and its tests) reads it now that every
// backend encodes High; kept for SPS diagnostics.
#[allow(dead_code)]
const CONSTRAINT_SET1: u8 = 0x40;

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

/// True for the High profile (`profile_idc` 100) as encoded without
/// B-frames -- the plan's Constrained High. The SPS constraint byte for
/// High varies by encoder (commonly `0x00`, giving profile-level-id
/// `64002a` at level 4.2), so only the profile id is checked here; the
/// no-B-frames half is enforced by each backend's configuration.
pub fn is_high_profile(profile: u8, _constraints: u8) -> bool {
    profile == 100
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
        assert!(is_high_profile(100, 0x00));
        assert!(is_high_profile(100, 0x40));
        assert!(!is_high_profile(66, 0x40));
        assert!(!is_high_profile(77, 0x00));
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
