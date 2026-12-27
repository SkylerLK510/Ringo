//! Unified background worker event bus for the TUI shell.
//!
//! Replaces six separate polled `JoinHandle` fields on `App` (`releasing`, `doctor_job`,
//! `verify_job`, `plans`, `listing`, `quota`) with a single `mpsc` channel carrying typed
//! [`BgEvent`] payloads. Workers execute inside `std::panic::catch_unwind` so a panic always
//! arrives as a structured error payload instead of leaking across a `JoinHandle`.

use ringo_cli::Agent;
use ringo_cli::copy_git::{CommitPlan, FailedRun, PrPlan, PrState, PrStatus, PushPlan};
use ringo_cli::verify_gate::{GateRecord, VerificationGate};
use std::any::Any;
use std::panic::AssertUnwindSafe;
use std::sync::mpsc::{self, Receiver, Sender};

pub(super) enum PrPrepareOutcome {
    Existing(Box<PrStatus>),
    NeedConfirm(PrPlan),
}

pub(super) type ReleaseCheck = (String, Option<crate::updates::Release>, Option<String>);
pub(super) type Pick = Result<(String, String), String>;
pub(super) type PlanRead = (Agent, Result<ringo_cli::Plan, String>);
pub(super) type ModelList = Result<Vec<ringo_cli::Model>, String>;

/// Typed completion event emitted by a background TUI worker thread.
pub(super) enum BgEvent {
    Release(Result<ReleaseCheck, String>),
    Doctor(Result<String, String>),
    Verify {
        job_id: usize,
        root_turn_id: usize,
        author: Agent,
        result: Result<Box<(VerificationGate, GateRecord)>, String>,
    },
    Plan {
        agent: Agent,
        said: bool,
        result: Result<PlanRead, String>,
    },
    Models {
        agent: Agent,
        said: bool,
        result: Result<ModelList, String>,
    },
    Quota {
        job_id: usize,
        result: Result<Pick, String>,
    },
    CommitExec {
        job_id: usize,
        branch: String,
        result: Result<Result<(CommitPlan, String), String>, String>,
    },
    PushPrepare {
        job_id: usize,
        result: Result<Result<PushPlan, String>, String>,
    },
    PushExec {
        job_id: usize,
        remote: String,
        result: Result<Result<String, String>, String>,
    },
    PrPrepare {
        job_id: usize,
        result: Result<Result<PrPrepareOutcome, String>, String>,
    },
    PrCreate {
        job_id: usize,
        result: Result<Result<(PrState, Box<PrStatus>), String>, String>,
    },
    PrStatus {
        job_id: usize,
        result: Result<Result<Box<PrStatus>, String>, String>,
    },
    PrLogs {
        job_id: usize,
        result: Result<Result<(Vec<FailedRun>, String), String>, String>,
    },
    PrFix {
        job_id: usize,
        result: Result<Result<(String, String), String>, String>,
    },
    PrRerunPrepare {
        job_id: usize,
        pr_number: u64,
        result: Result<Result<Vec<FailedRun>, String>, String>,
    },
    PrRerunExec {
        job_id: usize,
        result: Result<Result<String, String>, String>,
    },
    PrWatchPoll {
        job_id: usize,
        result: Result<Result<Box<PrStatus>, String>, String>,
    },
}

/// Owns the single `mpsc` channel and in-flight tracking for all TUI background workers.
pub(super) struct BgBus {
    tx: Sender<BgEvent>,
    rx: Receiver<BgEvent>,
    releasing: bool,
    doctor: bool,
    verify_job_id: Option<usize>,
    plans_in_flight: usize,
    listing: Option<(Agent, bool)>,
    quota_job_id: Option<usize>,
    git_ops_in_flight: usize,
}

impl BgBus {
    pub(super) fn new() -> Self {
        let (tx, rx) = mpsc::channel();
        Self {
            tx,
            rx,
            releasing: false,
            doctor: false,
            verify_job_id: None,
            plans_in_flight: 0,
            listing: None,
            quota_job_id: None,
            git_ops_in_flight: 0,
        }
    }

    /// Whether any background worker is currently in flight.
    pub(super) fn has_in_flight(&self) -> bool {
        self.releasing
            || self.doctor
            || self.verify_job_id.is_some()
            || self.plans_in_flight > 0
            || self.listing.is_some()
            || self.quota_job_id.is_some()
            || self.git_ops_in_flight > 0
    }

    /// Whether a worker is out whose answer names a job of this conversation by its number.
    pub(super) fn has_job_work(&self) -> bool {
        self.verify_job_id.is_some() || self.quota_job_id.is_some() || self.git_ops_in_flight > 0
    }

    pub(super) fn is_releasing(&self) -> bool {
        self.releasing
    }

    pub(super) fn is_doctor_running(&self) -> bool {
        self.doctor
    }

    pub(super) fn verify_running(&self) -> Option<usize> {
        self.verify_job_id
    }

    pub(super) fn has_plans_in_flight(&self) -> bool {
        self.plans_in_flight > 0
    }

    pub(super) fn is_listing(&self) -> bool {
        self.listing.is_some()
    }

    #[cfg(test)]
    pub(super) fn listing_said(&self) -> bool {
        self.listing.is_some_and(|(_, said)| said)
    }

    /// Marks an in-flight model list request as explicitly requested by `/model` so its output is printed.
    pub(super) fn mark_listing_said(&mut self) -> bool {
        if let Some((_, said)) = &mut self.listing {
            *said = true;
            true
        } else {
            false
        }
    }

    #[cfg(test)]
    pub(super) fn clear_listing(&mut self) {
        self.listing = None;
    }

    pub(super) fn spawn_release(&mut self, f: impl FnOnce() -> ReleaseCheck + Send + 'static) {
        self.releasing = true;
        let tx = self.tx.clone();
        std::thread::spawn(move || {
            let result = catch_worker(f);
            let _ = tx.send(BgEvent::Release(result));
        });
    }

    pub(super) fn spawn_doctor(&mut self, f: impl FnOnce() -> String + Send + 'static) {
        self.doctor = true;
        let tx = self.tx.clone();
        std::thread::spawn(move || {
            let result = catch_worker(f);
            let _ = tx.send(BgEvent::Doctor(result));
        });
    }

    pub(super) fn spawn_verify(
        &mut self,
        job_id: usize,
        root_turn_id: usize,
        author: Agent,
        f: impl FnOnce() -> (VerificationGate, GateRecord) + Send + 'static,
    ) {
        self.verify_job_id = Some(job_id);
        let tx = self.tx.clone();
        std::thread::spawn(move || {
            let result = catch_worker(f).map(Box::new);
            let _ = tx.send(BgEvent::Verify {
                job_id,
                root_turn_id,
                author,
                result,
            });
        });
    }

    pub(super) fn spawn_plan(&mut self, agent: Agent, said: bool, f: impl FnOnce() -> PlanRead + Send + 'static) {
        self.plans_in_flight += 1;
        let tx = self.tx.clone();
        std::thread::spawn(move || {
            let result = catch_worker(f);
            let _ = tx.send(BgEvent::Plan { agent, said, result });
        });
    }

    pub(super) fn spawn_models(&mut self, agent: Agent, said: bool, f: impl FnOnce() -> ModelList + Send + 'static) {
        self.listing = Some((agent, said));
        let tx = self.tx.clone();
        std::thread::spawn(move || {
            let result = catch_worker(f);
            let _ = tx.send(BgEvent::Models { agent, said, result });
        });
    }

    pub(super) fn spawn_quota(&mut self, job_id: usize, f: impl FnOnce() -> Pick + Send + 'static) {
        self.quota_job_id = Some(job_id);
        let tx = self.tx.clone();
        std::thread::spawn(move || {
            let result = catch_worker(f);
            let _ = tx.send(BgEvent::Quota { job_id, result });
        });
    }

    pub(super) fn spawn_git_op<T: Send + 'static>(
        &mut self,
        f: impl FnOnce() -> T + Send + 'static,
        wrap: impl FnOnce(Result<T, String>) -> BgEvent + Send + 'static,
    ) {
        self.git_ops_in_flight += 1;
        let tx = self.tx.clone();
        std::thread::spawn(move || {
            let result = catch_worker(f);
            let _ = tx.send(wrap(result));
        });
    }

    /// Drains all completed background worker events currently queued on the bus, updating in-flight state.
    pub(super) fn drain(&mut self) -> Vec<BgEvent> {
        let mut events = Vec::new();
        while let Ok(ev) = self.rx.try_recv() {
            match ev {
                BgEvent::Release(result) => {
                    self.releasing = false;
                    events.push(BgEvent::Release(result));
                }
                BgEvent::Doctor(result) => {
                    self.doctor = false;
                    events.push(BgEvent::Doctor(result));
                }
                BgEvent::Verify {
                    job_id,
                    root_turn_id,
                    author,
                    result,
                } => {
                    if self.verify_job_id == Some(job_id) {
                        self.verify_job_id = None;
                        events.push(BgEvent::Verify {
                            job_id,
                            root_turn_id,
                            author,
                            result,
                        });
                    }
                }
                BgEvent::Plan { agent, said, result } => {
                    self.plans_in_flight = self.plans_in_flight.saturating_sub(1);
                    events.push(BgEvent::Plan { agent, said, result });
                }
                BgEvent::Models {
                    agent,
                    said: initial_said,
                    result,
                } => {
                    // Preserve any live upgrade from `said == false` to `said == true` via `/model`.
                    let said = match self.listing.take() {
                        Some((a, s)) if a == agent => s || initial_said,
                        other => {
                            self.listing = other;
                            initial_said
                        }
                    };
                    events.push(BgEvent::Models { agent, said, result });
                }
                BgEvent::Quota { job_id, result } => {
                    if self.quota_job_id == Some(job_id) {
                        self.quota_job_id = None;
                        events.push(BgEvent::Quota { job_id, result });
                    }
                }
                other @ (BgEvent::CommitExec { .. }
                | BgEvent::PushPrepare { .. }
                | BgEvent::PushExec { .. }
                | BgEvent::PrPrepare { .. }
                | BgEvent::PrCreate { .. }
                | BgEvent::PrStatus { .. }
                | BgEvent::PrLogs { .. }
                | BgEvent::PrFix { .. }
                | BgEvent::PrRerunPrepare { .. }
                | BgEvent::PrRerunExec { .. }
                | BgEvent::PrWatchPoll { .. }) => {
                    self.git_ops_in_flight = self.git_ops_in_flight.saturating_sub(1);
                    events.push(other);
                }
            }
        }
        events
    }
}

fn catch_worker<T>(f: impl FnOnce() -> T) -> Result<T, String> {
    std::panic::catch_unwind(AssertUnwindSafe(f)).map_err(|payload| panic_message(payload.as_ref()))
}

pub(super) fn panic_message(payload: &(dyn Any + Send)) -> String {
    if let Some(s) = payload.downcast_ref::<&str>() {
        (*s).to_string()
    } else if let Some(s) = payload.downcast_ref::<String>() {
        s.clone()
    } else {
        "unknown panic".to_string()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::{Duration, Instant};

    #[test]
    fn bus_tracks_in_flight_and_captures_panics() {
        let mut bus = BgBus::new();
        assert!(!bus.has_in_flight());

        bus.spawn_doctor(|| "ok report".to_string());
        assert!(bus.has_in_flight());
        assert!(bus.is_doctor_running());

        let deadline = Instant::now() + Duration::from_secs(3);
        let mut got = Vec::new();
        while got.is_empty() {
            assert!(Instant::now() < deadline, "doctor event timed out");
            got = bus.drain();
            std::thread::sleep(Duration::from_millis(5));
        }
        assert!(!bus.has_in_flight());
        assert!(matches!(got.as_slice(), [BgEvent::Doctor(Ok(s))] if s == "ok report"));

        bus.spawn_doctor(|| panic!("boom bus"));
        let deadline = Instant::now() + Duration::from_secs(3);
        let mut panicked = Vec::new();
        while panicked.is_empty() {
            assert!(Instant::now() < deadline, "panic event timed out");
            panicked = bus.drain();
            std::thread::sleep(Duration::from_millis(5));
        }
        assert!(!bus.has_in_flight());
        assert!(matches!(panicked.as_slice(), [BgEvent::Doctor(Err(m))] if m == "boom bus"));
    }

    #[test]
    fn bus_upgrades_listing_said_flag_while_in_flight() {
        let mut bus = BgBus::new();
        let codex = Agent::from_name("codex").unwrap();
        let (tx, rx) = mpsc::channel::<()>();
        bus.spawn_models(codex, false, move || {
            let _ = rx.recv_timeout(Duration::from_secs(3));
            Ok(Vec::new())
        });
        assert!(bus.is_listing());
        assert!(!bus.listing_said());
        assert!(bus.mark_listing_said());
        assert!(bus.listing_said());
        let _ = tx.send(());

        let deadline = Instant::now() + Duration::from_secs(3);
        let mut got = Vec::new();
        while got.is_empty() {
            assert!(Instant::now() < deadline);
            got = bus.drain();
            std::thread::sleep(Duration::from_millis(5));
        }
        assert!(!bus.is_listing());
        assert!(matches!(got.as_slice(), [BgEvent::Models { said: true, .. }]));
    }

    #[test]
    fn bus_discards_superseded_quota_events() {
        let mut bus = BgBus::new();
        let (tx, rx) = mpsc::channel::<()>();
        let (done_tx, done_rx) = mpsc::channel::<()>();
        bus.spawn_quota(1, move || {
            let _ = rx.recv_timeout(Duration::from_secs(3));
            let _ = done_tx.send(());
            Ok(("stale".to_string(), String::new()))
        });
        bus.spawn_quota(2, || Ok(("fresh".to_string(), String::new())));
        let _ = tx.send(());
        done_rx.recv_timeout(Duration::from_secs(3)).unwrap();

        let deadline = Instant::now() + Duration::from_secs(3);
        let mut seen = Vec::new();
        while bus.has_in_flight() || seen.is_empty() {
            assert!(Instant::now() < deadline, "quota events timed out");
            seen.extend(bus.drain());
            std::thread::sleep(Duration::from_millis(5));
        }
        // Let the stale thread finish its channel send after signaling done_tx.
        std::thread::sleep(Duration::from_millis(25));
        seen.extend(bus.drain());
        assert!(matches!(
            seen.as_slice(),
            [BgEvent::Quota {
                job_id: 2,
                result: Ok(Ok((backend, _)))
            }] if backend == "fresh"
        ));
    }
}
