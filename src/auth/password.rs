//! Password rules and hashing: 12 to 128 characters, not a well-known password, Argon2id.

use std::sync::{Arc, LazyLock};

use argon2::Argon2;
use argon2::password_hash::{PasswordHash, PasswordHasher, PasswordVerifier, SaltString};
use tokio::sync::Semaphore;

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

/// Argon2 is busy: more requests wait for it than [`Gate`] lets in.
#[derive(Debug)]
pub struct Busy;

/// Runs Argon2 (19 MiB each) a few at a time, off the async workers; a crowd past those waiting
/// is refused at once instead of queueing without bound.
#[derive(Clone)]
pub struct Gate {
    turns: Arc<Semaphore>,
    admitted: Arc<Semaphore>,
}

impl Gate {
    /// `turns` run at once and `waiting` more may wait for one.
    pub fn new(turns: usize, waiting: usize) -> Self {
        Self {
            turns: Arc::new(Semaphore::new(turns)),
            admitted: Arc::new(Semaphore::new(turns + waiting)),
        }
    }

    pub async fn hash(&self, password: String) -> Result<anyhow::Result<String>, Busy> {
        self.run(move || hash(&password)).await
    }

    pub async fn verify(&self, password: String, hash: String) -> Result<bool, Busy> {
        self.run(move || verify(&password, &hash)).await
    }

    async fn run<T: Send + 'static>(
        &self,
        work: impl FnOnce() -> T + Send + 'static,
    ) -> Result<T, Busy> {
        let _admitted = self
            .admitted
            .clone()
            .try_acquire_owned()
            .map_err(|_| Busy)?;
        let _turn = self.turns.acquire().await.map_err(|_| Busy)?;
        match tokio::task::spawn_blocking(work).await {
            Ok(value) => Ok(value),
            Err(error) => std::panic::resume_unwind(error.into_panic()),
        }
    }
}

impl Default for Gate {
    /// As many at once as intake decodes (2 to 4), and 32 waiting.
    fn default() -> Self {
        Self::new(crate::intake::cpu::slots(), 32)
    }
}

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

    #[tokio::test]
    async fn the_gate_runs_a_few_and_refuses_a_crowd() {
        use std::sync::atomic::{AtomicUsize, Ordering};
        use std::time::Duration;

        let gate = Gate::new(2, 2);
        let running = Arc::new(AtomicUsize::new(0));
        let most = Arc::new(AtomicUsize::new(0));
        let tasks: Vec<_> = (0..8)
            .map(|_| {
                let (gate, running, most) = (gate.clone(), running.clone(), most.clone());
                tokio::spawn(async move {
                    gate.run(move || {
                        let now = running.fetch_add(1, Ordering::SeqCst) + 1;
                        most.fetch_max(now, Ordering::SeqCst);
                        std::thread::sleep(Duration::from_millis(100));
                        running.fetch_sub(1, Ordering::SeqCst);
                    })
                    .await
                })
            })
            .collect();
        let mut busy = 0;
        for task in tasks {
            busy += usize::from(task.await.unwrap().is_err());
        }
        assert_eq!(most.load(Ordering::SeqCst), 2);
        assert_eq!(busy, 4);
    }
}
