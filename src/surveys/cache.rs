//! Each project's running surveys as the SDKs fetch them: one shared copy, built on first use after a change.

use std::collections::{BTreeMap, HashMap};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};

use axum::body::Bytes;

use super::public;
use crate::intake::budget::{Budget, Held};

/// Bytes of running surveys kept; past them the least recently used projects are dropped.
pub const MAX_CACHE_BYTES: usize = 64 << 20;
/// What a kept project costs besides its surveys, so projects without any are bounded too.
pub const ENTRY_BYTES: usize = 256;
/// Bytes `/api/surveys/` answers hold until they are sent; past them it answers 503.
pub const MAX_ANSWER_BYTES: usize = 64 << 20;
/// Build locks and change counters; a project uses the one its id falls on.
const STRIPES: usize = 16;
/// How an `/api/surveys/` answer starts; the running surveys and `}` follow.
const PREFIX: &str = "{\"surveys\":";

pub struct Cache {
    kept: Mutex<Kept>,
    /// Bumped by every [`Cache::forget`] of the stripe's projects, so a build that raced one isn't kept.
    changes: [AtomicU64; STRIPES],
    /// One build at a time per stripe: concurrent first requests wait for it instead of each reading.
    building: [tokio::sync::Mutex<()>; STRIPES],
    answers: Budget,
}

#[derive(Default)]
struct Kept {
    entries: HashMap<uuid::Uuid, (Arc<Running>, u64)>,
    /// Each entry by its last use, least recent first.
    used: BTreeMap<u64, uuid::Uuid>,
    tick: u64,
    bytes: usize,
}

/// A project's running surveys, in the order the SDKs break ties by.
pub struct Running {
    /// The JSON array of docs/compat/surveys.md §2.
    pub json: Array,
    pub count: usize,
}

/// A JSON array kept inside the `/api/surveys/` answer that carries it, so both share one allocation.
pub struct Array(Arc<str>);

impl Array {
    /// The array's text.
    pub fn get(&self) -> &str {
        &self.0[PREFIX.len()..self.0.len() - 1]
    }
}

impl Running {
    /// `count` surveys whose JSON array is `json`.
    pub fn new(json: &str, count: usize) -> Self {
        let mut answer = String::with_capacity(PREFIX.len() + json.len() + 1);
        answer.push_str(PREFIX);
        answer.push_str(json);
        answer.push('}');
        Self {
            json: Array(answer.into()),
            count,
        }
    }

    /// Bytes of the `/api/surveys/` answer.
    pub fn answer_len(&self) -> usize {
        self.json.0.len()
    }

    /// The `/api/surveys/` answer, sharing the kept bytes and holding `held` until it is dropped.
    pub fn answer(&self, held: Held) -> Bytes {
        Bytes::from_owner(Answer {
            text: self.json.0.clone(),
            _held: held,
        })
    }

    fn cost(&self) -> usize {
        ENTRY_BYTES + self.json.0.len()
    }
}

struct Answer {
    text: Arc<str>,
    _held: Held,
}

impl AsRef<[u8]> for Answer {
    fn as_ref(&self) -> &[u8] {
        self.text.as_bytes()
    }
}

impl Default for Cache {
    fn default() -> Self {
        Self::with_answer_bytes(MAX_ANSWER_BYTES)
    }
}

impl Cache {
    /// A cache whose `/api/surveys/` answers hold at most `bytes` at once.
    pub fn with_answer_bytes(bytes: usize) -> Self {
        Self {
            kept: Mutex::default(),
            changes: std::array::from_fn(|_| AtomicU64::new(0)),
            building: std::array::from_fn(|_| tokio::sync::Mutex::new(())),
            answers: Budget::new(bytes),
        }
    }

    fn stripe(project: uuid::Uuid) -> usize {
        (project.as_u128() % STRIPES as u128) as usize
    }

    /// Drops what is kept of `project`, after any change to its surveys.
    pub fn forget(&self, project: uuid::Uuid) {
        self.changes[Self::stripe(project)].fetch_add(1, Ordering::SeqCst);
        if let Ok(mut kept) = self.kept.lock() {
            kept.remove(project);
        }
    }

    fn kept(&self, project: uuid::Uuid) -> Option<Arc<Running>> {
        self.kept.lock().ok()?.touch(project)
    }

    /// The running surveys of `project`, from memory or one statement.
    pub async fn running(
        &self,
        db: &toasty::Db,
        project: uuid::Uuid,
    ) -> toasty::Result<Arc<Running>> {
        if let Some(running) = self.kept(project) {
            return Ok(running);
        }
        let stripe = Self::stripe(project);
        let _building = self.building[stripe].lock().await;
        if let Some(running) = self.kept(project) {
            return Ok(running);
        }
        let changes = self.changes[stripe].load(Ordering::SeqCst);
        let running = Arc::new(public::load(db, project).await?);
        if let Ok(mut kept) = self.kept.lock()
            && self.changes[stripe].load(Ordering::SeqCst) == changes
        {
            kept.keep(project, running.clone());
        }
        Ok(running)
    }

    /// `bytes` of the answers' budget, or `None` when it hasn't them.
    pub fn hold_answer(&self, bytes: usize) -> Option<Held> {
        let mut held = self.answers.share();
        held.take(bytes).ok()?;
        Some(held)
    }
}

impl Kept {
    fn touch(&mut self, project: uuid::Uuid) -> Option<Arc<Running>> {
        let (running, used) = self.entries.get_mut(&project)?;
        self.used.remove(used);
        self.tick += 1;
        *used = self.tick;
        self.used.insert(self.tick, project);
        Some(running.clone())
    }

    fn remove(&mut self, project: uuid::Uuid) {
        if let Some((running, used)) = self.entries.remove(&project) {
            self.used.remove(&used);
            self.bytes -= running.cost();
        }
    }

    /// Keeps `running`, dropping the least recently used projects until it fits; one larger than the bound isn't kept.
    fn keep(&mut self, project: uuid::Uuid, running: Arc<Running>) {
        self.remove(project);
        let cost = running.cost();
        if cost > MAX_CACHE_BYTES {
            return;
        }
        while self.bytes + cost > MAX_CACHE_BYTES {
            let Some((_, oldest)) = self.used.pop_first() else {
                break;
            };
            if let Some((dropped, _)) = self.entries.remove(&oldest) {
                self.bytes -= dropped.cost();
            }
        }
        self.tick += 1;
        self.used.insert(self.tick, project);
        self.entries.insert(project, (running, self.tick));
        self.bytes += cost;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Running surveys that cost exactly `cost` bytes kept.
    fn sized(cost: usize) -> Arc<Running> {
        let fixed = ENTRY_BYTES + PREFIX.len() + 1;
        let running = Running::new(&format!("\"{}\"", "x".repeat(cost - fixed - 2)), 1);
        assert_eq!(running.cost(), cost);
        Arc::new(running)
    }

    #[test]
    fn the_cache_drops_the_least_recently_used_projects_past_its_bound() {
        let mut kept = Kept::default();
        let [a, b, c, d] = std::array::from_fn(|_| uuid::Uuid::now_v7());
        kept.keep(a, sized(MAX_CACHE_BYTES / 2));
        kept.keep(b, sized(MAX_CACHE_BYTES / 4));
        kept.keep(c, sized(MAX_CACHE_BYTES / 4));
        assert_eq!(
            (kept.entries.len(), kept.bytes),
            (3, MAX_CACHE_BYTES),
            "exactly the bound is kept"
        );
        kept.keep(c, sized(MAX_CACHE_BYTES / 4));
        assert_eq!(
            kept.entries.len(),
            3,
            "a project kept again replaces its own bytes"
        );
        assert!(kept.touch(a).is_some());
        kept.keep(d, sized(ENTRY_BYTES + 100));
        let mut left: Vec<_> = kept.entries.keys().copied().collect();
        left.sort();
        assert_eq!(
            left,
            [a, c, d],
            "one byte past the bound drops b, the least recently used"
        );
        kept.keep(d, sized(MAX_CACHE_BYTES));
        assert_eq!(
            kept.entries.keys().copied().collect::<Vec<_>>(),
            [d],
            "the bound itself still fits"
        );
        kept.keep(
            a,
            Arc::new(Running::new(
                &format!("\"{}\"", "x".repeat(MAX_CACHE_BYTES)),
                1,
            )),
        );
        assert!(
            kept.entries.contains_key(&d) && !kept.entries.contains_key(&a),
            "a larger one isn't kept"
        );
    }

    #[test]
    fn the_array_and_the_answer_share_one_text() {
        let running = Running::new("[{\"id\":\"x\"}]", 1);
        assert_eq!(running.json.get(), "[{\"id\":\"x\"}]");
        let answer = running.answer(Held::default());
        assert_eq!(&answer[..], b"{\"surveys\":[{\"id\":\"x\"}]}");
        assert_eq!(answer.as_ptr(), running.json.0.as_ptr(), "no copy");
    }
}
