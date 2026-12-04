//! Turns for the CPU work of `/flags`: run on the blocking pool, a few at a time, so the async workers stay free.
//! A request that finds the line full, or waits past [`WAIT`], answers PostHog's 504, which the SDKs retry.

use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::Duration;

use tokio::sync::Semaphore;
use tokio::time::Instant;

/// How long a request waits for a turn.
pub const WAIT: Duration = Duration::from_secs(2);
/// Requests that may wait at once for each turn.
const WAITING_PER_TURN: usize = 1024;

/// No turn came: the line was full, or the wait ran out after `waited`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Busy {
    pub waited: Duration,
}

impl std::fmt::Display for Busy {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(
            formatter,
            "Evaluation pool busy, timed out after {}ms. Please retry.",
            self.waited.as_millis()
        )
    }
}

pub struct Gate {
    turns: Arc<Semaphore>,
    waiting: AtomicUsize,
    max_waiting: usize,
    wait: Duration,
}

impl Gate {
    /// The server's gate: a turn for every two cores, at least one.
    pub fn for_cores() -> Self {
        let turns =
            std::thread::available_parallelism().map_or(1, |cores| (cores.get() / 2).max(1));
        Self::new(turns, turns * WAITING_PER_TURN, WAIT)
    }

    pub fn new(turns: usize, max_waiting: usize, wait: Duration) -> Self {
        Self {
            turns: Arc::new(Semaphore::new(turns)),
            waiting: AtomicUsize::new(0),
            max_waiting,
            wait,
        }
    }

    /// Turns no work holds now.
    pub fn free_turns(&self) -> usize {
        self.turns.available_permits()
    }

    /// Runs `work` on the blocking pool in a turn; the turn ends when `work` does, even if the caller is gone.
    pub async fn run<T: Send + 'static>(
        &self,
        work: impl FnOnce() -> T + Send + 'static,
    ) -> Result<T, Busy> {
        let started = Instant::now();
        let turn = match Arc::clone(&self.turns).try_acquire_owned() {
            Ok(turn) => turn,
            Err(_) => {
                let _waiting = Waiting::join(&self.waiting, self.max_waiting).ok_or(Busy {
                    waited: Duration::ZERO,
                })?;
                let busy = || Busy {
                    waited: started.elapsed(),
                };
                tokio::time::timeout(self.wait, Arc::clone(&self.turns).acquire_owned())
                    .await
                    .map_err(|_| busy())?
                    .map_err(|_| busy())?
            }
        };
        let task = tokio::task::spawn_blocking(move || {
            let _turn = turn;
            work()
        });
        match task.await {
            Ok(value) => Ok(value),
            Err(error) => std::panic::resume_unwind(error.into_panic()),
        }
    }
}

/// One place in the line, given back when dropped.
struct Waiting<'a>(&'a AtomicUsize);

impl<'a> Waiting<'a> {
    fn join(count: &'a AtomicUsize, most: usize) -> Option<Self> {
        count
            .fetch_update(Ordering::AcqRel, Ordering::Acquire, |now| {
                (now < most).then_some(now + 1)
            })
            .ok()
            .map(|_| Self(count))
    }
}

impl Drop for Waiting<'_> {
    fn drop(&mut self) {
        self.0.fetch_sub(1, Ordering::AcqRel);
    }
}

#[cfg(test)]
mod tests {
    use std::sync::atomic::AtomicBool;

    use super::*;

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn turns_bound_the_work_and_the_line_bounds_the_waiting() {
        let gate = Arc::new(Gate::new(2, 3, Duration::from_secs(60)));
        let release = Arc::new(AtomicBool::new(false));
        let running = Arc::new(AtomicUsize::new(0));
        let most = Arc::new(AtomicUsize::new(0));
        let tasks: Vec<_> = (0..5)
            .map(|_| {
                let (gate, release, running, most) =
                    (gate.clone(), release.clone(), running.clone(), most.clone());
                tokio::spawn(async move {
                    gate.run(move || {
                        let now = running.fetch_add(1, Ordering::SeqCst) + 1;
                        most.fetch_max(now, Ordering::SeqCst);
                        while !release.load(Ordering::SeqCst) {
                            std::thread::yield_now();
                        }
                        running.fetch_sub(1, Ordering::SeqCst);
                    })
                    .await
                })
            })
            .collect();
        while gate.waiting.load(Ordering::SeqCst) < 3 || running.load(Ordering::SeqCst) < 2 {
            tokio::task::yield_now().await;
        }
        let refused = gate.run(|| ()).await;
        assert_eq!(
            refused,
            Err(Busy {
                waited: Duration::ZERO
            }),
            "the line is full"
        );
        release.store(true, Ordering::SeqCst);
        for task in tasks {
            assert_eq!(task.await.unwrap(), Ok(()));
        }
        assert_eq!(most.load(Ordering::SeqCst), 2);
        assert_eq!(gate.waiting.load(Ordering::SeqCst), 0);
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_burst_of_a_thousand_a_turn_waits_for_its_turns() {
        let gate = Arc::new(Gate::for_cores());
        let turns = gate.free_turns();
        let held: Vec<_> = (0..turns)
            .map(|_| Arc::clone(&gate.turns).try_acquire_owned().unwrap())
            .collect();
        let burst = turns * 1000;
        let refused = Arc::new(AtomicUsize::new(0));
        let line: Vec<_> = (0..burst)
            .map(|_| {
                let (gate, refused) = (gate.clone(), refused.clone());
                tokio::spawn(async move {
                    let answer = gate.run(|| ()).await;
                    if answer.is_err() {
                        refused.fetch_add(1, Ordering::SeqCst);
                    }
                    answer
                })
            })
            .collect();
        while gate.waiting.load(Ordering::SeqCst) + refused.load(Ordering::SeqCst) < burst {
            tokio::task::yield_now().await;
        }
        assert_eq!(refused.load(Ordering::SeqCst), 0, "a burst is not refused");
        drop(held);
        for task in line {
            assert_eq!(task.await.unwrap(), Ok(()));
        }
    }

    #[tokio::test(start_paused = true)]
    async fn a_wait_past_its_bound_is_refused() {
        let gate = Gate::new(1, 8, Duration::from_millis(500));
        let held = Arc::clone(&gate.turns).acquire_owned().await.unwrap();
        let refused = gate.run(|| ()).await.unwrap_err();
        assert_eq!(refused.waited, Duration::from_millis(500));
        assert_eq!(
            refused.to_string(),
            "Evaluation pool busy, timed out after 500ms. Please retry."
        );
        drop(held);
        assert_eq!(gate.run(|| 7).await, Ok(7));
    }
}
