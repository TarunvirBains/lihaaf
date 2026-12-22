//! Admission of fixture runs: how many compilers run at once, the
//! out-of-memory retry that runs alone, and the stop that ends dispatch.
//!
//! One [`Scheduler`] holds the state every worker thread reads and changes
//! under one lock, so admitting a run, stopping dispatch, and taking a
//! fixture from the queue are one transition each — a worker never takes
//! a fixture after another one stopped dispatch, and a fixture is never
//! taken twice. The state also records where each fixture is, so the
//! dispatcher can account for every one of them when the workers are done,
//! however they ended.
//!
//! ## Admission and the memory retry
//!
//! A run is admitted while fewer runs than the cap are active. When a
//! run's compiler is killed for exceeding its memory ceiling, the cap drops
//! by one at once (floor: 1) and the fixture waits for its retry: no new
//! run starts while a retry waits, the runs already active finish, and the
//! retry then runs alone. Afterwards dispatch continues under the lower
//! cap. Two runs that both hit the ceiling retry one after the other.

use std::collections::VecDeque;
use std::num::NonZeroUsize;
use std::sync::{Condvar, Mutex, MutexGuard, PoisonError};

/// Where one fixture is.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Slot {
    /// Not started.
    Queued,
    /// Its compiler is running (a first attempt or its retry).
    Running,
    /// Its first attempt was killed for memory; the retry waits for the
    /// other runs to finish.
    WaitingForRetry,
    /// Its run ended (the dispatcher holds what it produced).
    Finished,
    /// Its worker stopped without finishing it — a panic outside the run.
    Lost,
}

#[derive(Debug)]
struct State {
    /// How many runs may be active at once; lowered by memory kills.
    cap: usize,
    /// Runs whose compiler may be running now.
    active: usize,
    /// The most runs that were active at once.
    max_active: usize,
    /// Fixtures not yet started, in dispatch order.
    queue: VecDeque<usize>,
    /// Fixtures waiting for their retry.
    retry_waiting: usize,
    /// The fixture whose retry is running alone.
    exclusive: Option<usize>,
    /// Set once dispatch stops: nothing new starts.
    stopped: bool,
    slots: Vec<Slot>,
}

/// The shared admission state of one dispatch (see the module docs).
#[derive(Debug)]
pub(crate) struct Scheduler {
    state: Mutex<State>,
    changed: Condvar,
}

/// Lock `mutex`, recovering the data when a thread panicked while holding
/// the lock: every update below leaves the state consistent between
/// statements that can panic, and propagating the poison would turn one
/// worker's failure into a crash of every worker — losing their verdicts.
fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(PoisonError::into_inner)
}

impl Scheduler {
    /// A scheduler for `fixtures` fixtures, all queued, at most `cap`
    /// running at once.
    pub(crate) fn new(fixtures: usize, cap: NonZeroUsize) -> Self {
        Self {
            state: Mutex::new(State {
                cap: cap.get(),
                active: 0,
                max_active: 0,
                queue: (0..fixtures).collect(),
                retry_waiting: 0,
                exclusive: None,
                stopped: false,
                slots: vec![Slot::Queued; fixtures],
            }),
            changed: Condvar::new(),
        }
    }

    fn wait<'a>(&self, guard: MutexGuard<'a, State>) -> MutexGuard<'a, State> {
        self.changed
            .wait(guard)
            .unwrap_or_else(PoisonError::into_inner)
    }

    /// Wait until the next queued fixture may start and take it, or return
    /// `None` when none will: the queue is empty or dispatch stopped.
    pub(crate) fn admit(&self) -> Option<Admission<'_>> {
        let mut state = lock(&self.state);
        loop {
            if state.stopped || state.queue.is_empty() {
                return None;
            }
            if state.exclusive.is_none() && state.retry_waiting == 0 && state.active < state.cap {
                let position = state.queue.pop_front()?;
                state.slots[position] = Slot::Running;
                state.active += 1;
                state.max_active = state.max_active.max(state.active);
                return Some(Admission {
                    scheduler: self,
                    position,
                    settled: false,
                });
            }
            state = self.wait(state);
        }
    }

    /// Stop dispatch: no run starts after this, and retries waiting to run
    /// are given up. Runs already active finish.
    pub(crate) fn stop(&self) {
        lock(&self.state).stopped = true;
        self.changed.notify_all();
    }

    /// Whether dispatch stopped.
    pub(crate) fn stopped(&self) -> bool {
        lock(&self.state).stopped
    }

    /// The first attempt of the active fixture at `position` was killed for
    /// exceeding its memory ceiling. Lowers the cap by one at once (floor:
    /// 1), then waits until every other run finished and no other retry
    /// runs, and admits the retry alone. Returns `false`, without admitting
    /// it, when dispatch stops first.
    pub(crate) fn begin_retry(&self, position: usize) -> bool {
        let mut state = lock(&self.state);
        state.cap = state.cap.saturating_sub(1).max(1);
        if state.slots[position] == Slot::Running {
            state.active -= 1;
        }
        state.slots[position] = Slot::WaitingForRetry;
        state.retry_waiting += 1;
        self.changed.notify_all();
        loop {
            if state.stopped {
                state.retry_waiting -= 1;
                self.changed.notify_all();
                return false;
            }
            if state.exclusive.is_none() && state.active == 0 {
                state.retry_waiting -= 1;
                state.exclusive = Some(position);
                state.slots[position] = Slot::Running;
                state.active += 1;
                state.max_active = state.max_active.max(state.active);
                return true;
            }
            state = self.wait(state);
        }
    }

    /// The current cap.
    #[cfg(test)]
    pub(crate) fn cap(&self) -> usize {
        lock(&self.state).cap
    }

    /// The most runs that were active at once.
    #[cfg(test)]
    pub(crate) fn max_active(&self) -> usize {
        lock(&self.state).max_active
    }

    /// Where every fixture is, in dispatch order.
    pub(crate) fn slots(&self) -> Vec<Slot> {
        lock(&self.state).slots.clone()
    }

    /// The fixture at `position` leaves the active runs, as `slot`.
    fn settle(&self, position: usize, slot: Slot) {
        let mut state = lock(&self.state);
        if state.slots[position] == Slot::Running {
            state.active -= 1;
        }
        if state.exclusive == Some(position) {
            state.exclusive = None;
        }
        state.slots[position] = slot;
        self.changed.notify_all();
    }
}

/// One admitted run (see [`Scheduler::admit`]).
///
/// [`Self::finish`] or [`Self::cancel`] settles it; dropped unsettled — the
/// worker panicked outside the run — it is [`Slot::Lost`], so its place is
/// released for the others and the dispatcher reports the lost verdict.
#[derive(Debug)]
pub(crate) struct Admission<'a> {
    scheduler: &'a Scheduler,
    position: usize,
    settled: bool,
}

impl Admission<'_> {
    /// The admitted fixture's position.
    pub(crate) fn position(&self) -> usize {
        self.position
    }

    /// The run ended and its outcome was handed on.
    pub(crate) fn finish(mut self) {
        self.settled = true;
        self.scheduler.settle(self.position, Slot::Finished);
    }

    /// The run never started (dispatch stopped right after the
    /// admission): the fixture counts as not started.
    pub(crate) fn cancel(mut self) {
        self.settled = true;
        self.scheduler.settle(self.position, Slot::Queued);
    }
}

impl Drop for Admission<'_> {
    fn drop(&mut self) {
        if !self.settled {
            self.scheduler.settle(self.position, Slot::Lost);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Arc;
    use std::sync::mpsc;
    use std::thread;
    use std::time::Duration;

    fn cap(n: usize) -> NonZeroUsize {
        NonZeroUsize::new(n).unwrap()
    }

    #[test]
    fn admission_follows_the_cap_and_the_queue() {
        let scheduler = Scheduler::new(3, cap(2));
        let a = scheduler.admit().unwrap();
        let b = scheduler.admit().unwrap();
        assert_eq!((a.position(), b.position()), (0, 1));
        assert_eq!(scheduler.max_active(), 2);
        a.finish();
        let c = scheduler.admit().unwrap();
        assert_eq!(c.position(), 2);
        b.finish();
        c.finish();
        assert!(scheduler.admit().is_none(), "the queue is empty");
        assert_eq!(scheduler.slots(), [Slot::Finished; 3]);
    }

    /// After a stop nothing is admitted; a cancelled admission counts as
    /// not started.
    #[test]
    fn a_stop_ends_admission() {
        let scheduler = Scheduler::new(3, cap(2));
        let a = scheduler.admit().unwrap();
        scheduler.stop();
        a.cancel();
        assert!(scheduler.admit().is_none());
        assert_eq!(scheduler.slots(), [Slot::Queued; 3]);
    }

    /// The reduction takes effect at the kill: with a cap of two, a run
    /// killed for memory lowers it to one at once, no run starts while its
    /// retry waits, the run still active finishes, the retry runs alone,
    /// and then fixtures run one at a time — a finished run never admits a
    /// second one beside a run still active.
    #[test]
    fn a_memory_kill_lowers_the_cap_before_its_retry_and_drains_first() {
        let scheduler = Arc::new(Scheduler::new(4, cap(2)));
        let first = scheduler.admit().unwrap();
        let second = scheduler.admit().unwrap();
        let (retried, retry_started) = mpsc::channel();
        let killed = first.position();
        let retry = {
            let scheduler = Arc::clone(&scheduler);
            thread::spawn(move || {
                let granted = scheduler.begin_retry(killed);
                retried.send(granted).unwrap();
                granted
            })
        };
        // The cap dropped as the kill was reported, before any retry ran.
        while scheduler.cap() != 1 {
            thread::yield_now();
        }
        assert!(
            retry_started
                .recv_timeout(Duration::from_millis(100))
                .is_err(),
            "the retry ran beside an active run"
        );
        // No new run while the retry waits.
        let blocked = {
            let scheduler = Arc::clone(&scheduler);
            thread::spawn(move || {
                scheduler.admit().map(|admission| {
                    let position = admission.position();
                    admission.finish();
                    position
                })
            })
        };
        thread::sleep(Duration::from_millis(100));
        assert!(!blocked.is_finished(), "a run started while a retry waited");
        second.finish();
        assert!(retry_started.recv_timeout(Duration::from_secs(30)).unwrap());
        assert!(retry.join().unwrap());
        thread::sleep(Duration::from_millis(50));
        assert!(!blocked.is_finished(), "a run started beside the retry");
        assert_eq!(scheduler.max_active(), 2);
        first.finish();
        assert_eq!(blocked.join().unwrap(), Some(2));
        // At the lowered cap, one run at a time.
        let fourth = scheduler.admit().unwrap();
        assert_eq!(fourth.position(), 3);
        fourth.finish();
        assert_eq!(scheduler.max_active(), 2, "never more than the cap allowed");
    }

    /// While a retry waits, no run starts — even with room under the
    /// cap: the runs already active drain, and the retry goes first.
    #[test]
    fn no_run_starts_while_a_retry_waits() {
        let scheduler = Arc::new(Scheduler::new(4, cap(3)));
        let first = scheduler.admit().unwrap();
        let second = scheduler.admit().unwrap();
        let third = scheduler.admit().unwrap();
        let killed = first.position();
        let retry = {
            let scheduler = Arc::clone(&scheduler);
            thread::spawn(move || scheduler.begin_retry(killed))
        };
        while scheduler.cap() != 2 {
            thread::yield_now();
        }
        // One run active, a cap of two: room, but the retry waits.
        third.finish();
        let blocked = {
            let scheduler = Arc::clone(&scheduler);
            thread::spawn(move || {
                scheduler.admit().map(|admission| {
                    let position = admission.position();
                    admission.finish();
                    position
                })
            })
        };
        thread::sleep(Duration::from_millis(100));
        assert!(!blocked.is_finished(), "a run started while a retry waited");
        second.finish();
        assert!(retry.join().unwrap());
        first.finish();
        assert_eq!(blocked.join().unwrap(), Some(3));
    }

    /// Two runs killed together retry one after the other, without
    /// waiting for each other forever; the cap drops twice, to its floor.
    #[test]
    fn simultaneous_memory_kills_retry_in_turn() {
        use std::sync::atomic::{AtomicUsize, Ordering};
        let scheduler = Arc::new(Scheduler::new(3, cap(3)));
        let all_admitted = Arc::new(std::sync::Barrier::new(3));
        let retrying = Arc::new(AtomicUsize::new(0));
        let workers: Vec<_> = (0..3)
            .map(|_| {
                let (scheduler, all_admitted, retrying) = (
                    Arc::clone(&scheduler),
                    Arc::clone(&all_admitted),
                    Arc::clone(&retrying),
                );
                thread::spawn(move || {
                    let admission = scheduler.admit().unwrap();
                    all_admitted.wait();
                    if admission.position() < 2 {
                        assert!(scheduler.begin_retry(admission.position()));
                        assert_eq!(
                            retrying.fetch_add(1, Ordering::SeqCst),
                            0,
                            "two retries ran at once"
                        );
                        thread::sleep(Duration::from_millis(30));
                        retrying.fetch_sub(1, Ordering::SeqCst);
                    } else {
                        thread::sleep(Duration::from_millis(50));
                    }
                    admission.finish();
                })
            })
            .collect();
        for worker in workers {
            worker.join().unwrap();
        }
        assert_eq!(scheduler.cap(), 1);
        assert_eq!(scheduler.slots(), [Slot::Finished; 3]);
    }

    /// A stop gives up a waiting retry: it is not admitted.
    #[test]
    fn a_stop_gives_up_a_waiting_retry() {
        let scheduler = Arc::new(Scheduler::new(2, cap(2)));
        let first = scheduler.admit().unwrap();
        let _second = scheduler.admit().unwrap();
        let killed = first.position();
        let retry = {
            let scheduler = Arc::clone(&scheduler);
            thread::spawn(move || scheduler.begin_retry(killed))
        };
        thread::sleep(Duration::from_millis(50));
        scheduler.stop();
        assert!(!retry.join().unwrap(), "a retry ran after the stop");
        first.finish();
    }

    /// A worker that panics while it holds an admission gives its place
    /// back, and the fixture is recorded as lost — at the lowest cap too,
    /// where a stranded place would stall every peer.
    #[test]
    fn a_panicking_holder_releases_its_place_and_is_lost() {
        let scheduler = Arc::new(Scheduler::new(2, cap(1)));
        let holder = {
            let scheduler = Arc::clone(&scheduler);
            thread::spawn(move || {
                let _admission = scheduler.admit().unwrap();
                panic!("worker failure while holding the admission");
            })
        };
        assert!(holder.join().is_err());
        let next = scheduler.admit().expect("the place was released");
        assert_eq!(next.position(), 1);
        next.finish();
        assert_eq!(scheduler.slots(), [Slot::Lost, Slot::Finished]);
    }
}
