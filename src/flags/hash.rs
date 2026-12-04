//! Ported from PostHog's `rust/feature-flags` (`flag_matching_utils.rs`, `v1_bucketing.rs`; MIT), see THIRD_PARTY_NOTICES.md.

use sha1::{Digest, Sha1};

use super::model::Variant;

const LONG_SCALE: u64 = 0xfffffffffffffff;

/// PostHog's bucketing hash: SHA-1 of `prefix + identifier + salt`, its first 60 bits as a number in `[0, 1]`.
pub fn calculate(prefix: &str, identifier: &str, salt: &str) -> f64 {
    let mut hasher = Sha1::new();
    hasher.update(prefix.as_bytes());
    hasher.update(identifier.as_bytes());
    hasher.update(salt.as_bytes());
    let digest = hasher.finalize();
    let mut first = [0u8; 8];
    first.copy_from_slice(&digest[..8]);
    (u64::from_be_bytes(first) >> 4) as f64 / LONG_SCALE as f64
}

/// The rollout hash of `identifier` for `flag_key` with `salt`; `0.0` for an empty identifier.
pub fn flag(flag_key: &str, identifier: &str, salt: &str) -> f64 {
    if identifier.is_empty() {
        return 0.0;
    }
    calculate(&format!("{flag_key}."), identifier, salt)
}

/// Whether a hash falls inside `percentage`; 100 never computes the hash.
pub fn in_rollout(percentage: f64, hash: impl FnOnce() -> f64) -> bool {
    percentage == 100.0 || hash() <= percentage / 100.0
}

/// The variant whose cumulative share first exceeds `hash`, in stored order.
pub fn select_variant(hash: f64, variants: &[Variant]) -> Option<&str> {
    let mut cumulative = 0.0;
    for variant in variants {
        cumulative += variant.rollout_percentage / 100.0;
        if hash < cumulative {
            return Some(&variant.key);
        }
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn posthog_hash_vectors() {
        // PostHog `flag_matching_utils.rs` test_calculate_hash.
        assert_eq!(
            calculate("holdout-", "some_distinct_id", ""),
            0.7270002403585725
        );
        assert_eq!(
            calculate("holdout-", "test-identifier", ""),
            0.4493881716040236
        );
        assert_eq!(calculate("holdout-", "example_id", ""), 0.9402003475831224);
        assert_eq!(calculate("holdout-", "example_id2", ""), 0.6292740389966519);
    }

    #[test]
    fn spot_checks_of_the_consistency_flags() {
        assert_eq!(flag("simple-flag", "distinct_id_0", ""), 0.7836963764220432);
        assert_eq!(
            flag("multivariate-flag", "distinct_id_2", ""),
            0.35660411704312434
        );
        assert_eq!(
            flag("multivariate-flag", "distinct_id_2", "variant"),
            0.06390106281412483
        );
        assert_eq!(
            flag("experience-flag-test", "false_eval_user", ""),
            0.6419605071227881
        );
        assert_eq!(
            flag("experience-flag-test", "true_eval_user", ""),
            0.2416948269141822
        );
    }

    #[test]
    fn rollout_edges() {
        assert!(in_rollout(100.0, || panic!("100% must not hash")));
        assert!(in_rollout(0.0, || 0.0), "a 0.0 hash is inside 0%");
        assert!(!in_rollout(0.0, || 1e-12));
        assert!(in_rollout(50.0, || 0.5));
        assert!(!in_rollout(50.0, || 0.500_000_1));
        assert_eq!(flag("any", "", ""), 0.0);
    }

    #[test]
    fn variants_short_of_100_leave_the_rest_unassigned() {
        let variants = [Variant {
            key: "control".into(),
            rollout_percentage: 40.0,
        }];
        assert_eq!(select_variant(0.39, &variants), Some("control"));
        assert_eq!(select_variant(0.4, &variants), None);
        assert_eq!(select_variant(1.0, &variants), None);
    }
}
