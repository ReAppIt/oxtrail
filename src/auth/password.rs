//! Password rules and hashing: 12 to 128 characters, not a well-known password, Argon2id.

use std::sync::LazyLock;

use argon2::Argon2;
use argon2::password_hash::{PasswordHash, PasswordHasher, PasswordVerifier, SaltString};

const COMMON_PASSWORDS: &str = include_str!("common_passwords.txt");

/// Why a new password is refused.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Problem {
    Length,
    Common,
}

/// The rules a new password must meet.
pub fn check(password: &str) -> Result<(), Problem> {
    if !(12..=128).contains(&password.chars().count()) {
        return Err(Problem::Length);
    }
    if COMMON_PASSWORDS
        .lines()
        .any(|common| password.eq_ignore_ascii_case(common))
    {
        return Err(Problem::Common);
    }
    Ok(())
}

/// Argon2id with the crate's defaults (19 MiB, 2 passes). Slow on purpose: call it off the runtime.
pub fn hash(password: &str) -> anyhow::Result<String> {
    let mut salt = [0_u8; 16];
    getrandom::fill(&mut salt).map_err(|error| anyhow::anyhow!("no randomness: {error}"))?;
    let salt = SaltString::encode_b64(&salt).map_err(|error| anyhow::anyhow!("{error}"))?;
    Ok(Argon2::default()
        .hash_password(password.as_bytes(), &salt)
        .map_err(|error| anyhow::anyhow!("{error}"))?
        .to_string())
}

/// Whether `password` matches `hash`; a malformed hash matches nothing.
pub fn verify(password: &str, hash: &str) -> bool {
    PasswordHash::new(hash).is_ok_and(|parsed| {
        Argon2::default()
            .verify_password(password.as_bytes(), &parsed)
            .is_ok()
    })
}

/// Checked when the email is unknown, so a sign-in takes as long either way.
pub static DUMMY_HASH: LazyLock<String> =
    LazyLock::new(|| hash("not a real password, only for timing").unwrap_or_default());

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn rules_and_round_trip() {
        assert_eq!(check("short"), Err(Problem::Length));
        assert_eq!(check(&"x".repeat(129)), Err(Problem::Length));
        assert_eq!(check("Password1234"), Err(Problem::Common));
        assert_eq!(check("correct horse battery"), Ok(()));
        let hashed = hash("correct horse battery").unwrap();
        assert!(hashed.starts_with("$argon2id$"));
        assert!(verify("correct horse battery", &hashed));
        assert!(!verify("correct horse batter", &hashed));
        assert!(!verify("anything", "not a hash"));
    }
}
