//! Byte-level progress of an encryption or decryption run.
//!
//! Opt-in: only a caller that installs a tracker (`cokacdir --encrypt/--decrypt
//! --json`) receives it, as `ProgressMessage::EncDetail`. The TUI installs none,
//! so its progress dialog is unchanged.
//!
//! One file is read several times (MD5, encryption, then the safety checks
//! before its source is removed), so progress is reported per phase, with the
//! file's and the whole run's totals alongside. Totals are estimates made
//! before the work starts and are corrected as real sizes become known or a
//! verification read is repeated; `done` never exceeds `total`.

use std::cell::RefCell;
use std::sync::mpsc::Sender;
use std::time::{Duration, Instant};

use crate::services::file_ops::ProgressMessage;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum EncPhase {
    /// MD5 of the source (encryption, when the MD5 field is written).
    Hashing,
    /// Reading the source and writing encrypted chunks.
    Encrypting,
    /// Reading encrypted chunks and writing the plaintext.
    Decrypting,
    /// Re-reading chunks and sources before anything is deleted.
    Verifying,
}

impl EncPhase {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Hashing => "hashing",
            Self::Encrypting => "encrypting",
            Self::Decrypting => "decrypting",
            Self::Verifying => "verifying",
        }
    }

    fn index(self) -> usize {
        match self {
            Self::Hashing => 0,
            Self::Encrypting => 1,
            Self::Decrypting => 2,
            Self::Verifying => 3,
        }
    }

    const ALL: [EncPhase; 4] = [
        Self::Hashing,
        Self::Encrypting,
        Self::Decrypting,
        Self::Verifying,
    ];
}

/// Estimated bytes of work per phase for one file.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct PhaseTotals(pub [u64; 4]);

impl PhaseTotals {
    pub fn sum(&self) -> u64 {
        self.0.iter().sum()
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum EncProgress {
    /// The run starts: number of files (encryption) or archive groups
    /// (decryption), their input bytes, and the estimated bytes of work.
    Run {
        files: usize,
        bytes: u64,
        work_total: u64,
    },
    /// Work on one file starts (`index` counts from 1).
    File {
        index: usize,
        name: String,
        bytes: u64,
        work_total: u64,
    },
    Work {
        phase: EncPhase,
        phase_done: u64,
        phase_total: u64,
        file_done: u64,
        file_total: u64,
        all_done: u64,
        all_total: u64,
    },
    /// A verification read did not match and is being repeated.
    Recheck { phase: EncPhase },
}

/// Minimum spacing of `Work` reports; a phase change is reported at once.
const REPORT_INTERVAL: Duration = Duration::from_millis(100);

struct FileWork {
    done: [u64; 4],
    total: [u64; 4],
}

struct Tracker {
    tx: Sender<ProgressMessage>,
    all_done: u64,
    all_total: u64,
    file: Option<FileWork>,
    last_phase: Option<EncPhase>,
    last_report: Option<Instant>,
}

impl Tracker {
    fn send(&self, progress: EncProgress) {
        let _ = self.tx.send(ProgressMessage::EncDetail(progress));
    }

    fn report(&mut self, phase: EncPhase, force: bool) {
        let Some(file) = self.file.as_ref() else {
            return;
        };
        let now = Instant::now();
        let due = force
            || self.last_phase != Some(phase)
            || self
                .last_report
                .is_none_or(|last| now.duration_since(last) >= REPORT_INTERVAL);
        if !due {
            return;
        }
        let index = phase.index();
        let progress = EncProgress::Work {
            phase,
            phase_done: file.done[index],
            phase_total: file.total[index],
            file_done: file.done.iter().sum(),
            file_total: file.total.iter().sum(),
            all_done: self.all_done,
            all_total: self.all_total,
        };
        self.last_phase = Some(phase);
        self.last_report = Some(now);
        self.send(progress);
    }
}

thread_local! {
    static TRACKER: RefCell<Option<Tracker>> = const { RefCell::new(None) };
}

fn with_tracker(action: impl FnOnce(&mut Tracker)) {
    TRACKER.with(|slot| {
        if let Some(tracker) = slot.borrow_mut().as_mut() {
            action(tracker);
        }
    });
}

/// Removes the tracker of this thread when dropped.
pub struct TrackerGuard(());

impl Drop for TrackerGuard {
    fn drop(&mut self) {
        TRACKER.with(|slot| *slot.borrow_mut() = None);
    }
}

/// Report detailed progress of the work done on this thread to `tx` until the
/// returned guard is dropped.
pub fn install(tx: Sender<ProgressMessage>) -> TrackerGuard {
    TRACKER.with(|slot| {
        *slot.borrow_mut() = Some(Tracker {
            tx,
            all_done: 0,
            all_total: 0,
            file: None,
            last_phase: None,
            last_report: None,
        })
    });
    TrackerGuard(())
}

pub(crate) fn is_active() -> bool {
    TRACKER.with(|slot| slot.borrow().is_some())
}

pub(crate) fn run_started(files: usize, bytes: u64, work_total: u64) {
    with_tracker(|tracker| {
        tracker.all_done = 0;
        tracker.all_total = work_total;
        tracker.send(EncProgress::Run {
            files,
            bytes,
            work_total,
        });
    });
}

pub(crate) fn file_started(index: usize, name: &str, bytes: u64, totals: PhaseTotals) {
    with_tracker(|tracker| {
        tracker.file = Some(FileWork {
            done: [0; 4],
            total: totals.0,
        });
        tracker.last_phase = None;
        tracker.send(EncProgress::File {
            index,
            name: name.to_string(),
            bytes,
            work_total: totals.sum(),
        });
    });
}

/// `bytes` of `phase` were processed.
pub(crate) fn add(phase: EncPhase, bytes: u64) {
    if bytes == 0 {
        return;
    }
    with_tracker(|tracker| {
        let Some(file) = tracker.file.as_mut() else {
            return;
        };
        let index = phase.index();
        file.done[index] += bytes;
        if file.done[index] > file.total[index] {
            // The estimate was low: grow the totals rather than pass 100 %.
            let grow = file.done[index] - file.total[index];
            file.total[index] += grow;
            tracker.all_total += grow;
        }
        tracker.all_done += bytes;
        tracker.report(phase, false);
    });
}

/// Correct the estimated total of `phase` by `delta` bytes.
pub(crate) fn correct(phase: EncPhase, delta: i64) {
    with_tracker(|tracker| {
        let Some(file) = tracker.file.as_mut() else {
            return;
        };
        let index = phase.index();
        let floor = file.done[index];
        let before = file.total[index];
        let after = (before as i64 + delta).max(floor as i64) as u64;
        file.total[index] = after;
        tracker.all_total = (tracker.all_total as i64 + after as i64 - before as i64).max(0) as u64;
    });
}

/// A read of `bytes` is being repeated: it becomes extra work of `phase`.
pub(crate) fn recheck(phase: EncPhase, bytes: u64) {
    with_tracker(|tracker| {
        let Some(file) = tracker.file.as_mut() else {
            return;
        };
        file.total[phase.index()] += bytes;
        tracker.all_total += bytes;
        tracker.send(EncProgress::Recheck { phase });
    });
}

/// The current file is finished, whatever the outcome: work it did not need
/// (a failure, or an over-estimate) counts as done so the run total stays
/// reachable.
pub(crate) fn file_finished() {
    with_tracker(|tracker| {
        let Some(file) = tracker.file.as_mut() else {
            return;
        };
        let mut last = None;
        for phase in EncPhase::ALL {
            let index = phase.index();
            let remaining = file.total[index] - file.done[index];
            tracker.all_done += remaining;
            file.done[index] = file.total[index];
            if file.total[index] > 0 {
                last = Some(phase);
            }
        }
        if let Some(phase) = last {
            tracker.report(phase, true);
        }
        tracker.file = None;
    });
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Report the current state now, bypassing the throttle.
    fn report_now(phase: EncPhase) {
        with_tracker(|tracker| tracker.report(phase, true));
    }

    fn works(rx: &std::sync::mpsc::Receiver<ProgressMessage>) -> Vec<EncProgress> {
        rx.try_iter()
            .filter_map(|message| match message {
                ProgressMessage::EncDetail(progress) => Some(progress),
                _ => None,
            })
            .collect()
    }

    fn last_work(events: &[EncProgress]) -> (EncPhase, u64, u64, u64, u64, u64, u64) {
        events
            .iter()
            .rev()
            .find_map(|event| match *event {
                EncProgress::Work {
                    phase,
                    phase_done,
                    phase_total,
                    file_done,
                    file_total,
                    all_done,
                    all_total,
                } => Some((phase, phase_done, phase_total, file_done, file_total, all_done, all_total)),
                _ => None,
            })
            .expect("a work event")
    }

    #[test]
    fn nothing_is_reported_without_a_tracker() {
        assert!(!is_active());
        add(EncPhase::Encrypting, 10);
        file_finished();
        assert!(!is_active());
    }

    #[test]
    fn totals_grow_instead_of_passing_one_hundred_percent() {
        let (tx, rx) = std::sync::mpsc::channel();
        let _guard = install(tx);
        run_started(1, 100, 300);
        file_started(1, "a", 100, PhaseTotals([0, 100, 0, 200]));
        add(EncPhase::Encrypting, 100);
        add(EncPhase::Encrypting, 20); // estimate was low
        report_now(EncPhase::Encrypting);
        let (phase, done, total, file_done, file_total, all_done, all_total) = last_work(&works(&rx));
        assert_eq!(phase, EncPhase::Encrypting);
        assert_eq!((done, total), (120, 120));
        assert_eq!((file_done, file_total), (120, 320));
        assert_eq!((all_done, all_total), (120, 320));
    }

    #[test]
    fn corrections_and_rechecks_keep_done_within_total() {
        let (tx, rx) = std::sync::mpsc::channel();
        let _guard = install(tx);
        run_started(1, 100, 300);
        file_started(1, "a", 100, PhaseTotals([0, 100, 0, 200]));
        add(EncPhase::Verifying, 150);
        correct(EncPhase::Verifying, -100); // never below what is already done
        recheck(EncPhase::Verifying, 40);
        add(EncPhase::Verifying, 40);
        report_now(EncPhase::Verifying);
        let events = works(&rx);
        assert!(events.contains(&EncProgress::Recheck { phase: EncPhase::Verifying }));
        let (_, done, total, _, _, all_done, all_total) = last_work(&events);
        assert_eq!((done, total), (190, 190));
        assert!(all_done <= all_total);
    }

    #[test]
    fn an_unfinished_file_still_completes_the_run_total() {
        let (tx, rx) = std::sync::mpsc::channel();
        let _guard = install(tx);
        run_started(2, 200, 600);
        file_started(1, "fails", 100, PhaseTotals([100, 100, 0, 100]));
        add(EncPhase::Hashing, 30);
        file_finished(); // failed after 30 bytes
        file_started(2, "ok", 100, PhaseTotals([100, 100, 0, 100]));
        add(EncPhase::Hashing, 100);
        add(EncPhase::Encrypting, 100);
        add(EncPhase::Verifying, 100);
        file_finished();
        let (_, _, _, file_done, file_total, all_done, all_total) = last_work(&works(&rx));
        assert_eq!((file_done, file_total), (300, 300));
        assert_eq!((all_done, all_total), (600, 600));
    }

    #[test]
    fn reports_are_throttled_but_phase_changes_are_not() {
        let (tx, rx) = std::sync::mpsc::channel();
        let _guard = install(tx);
        run_started(1, 1000, 2000);
        file_started(1, "a", 1000, PhaseTotals([1000, 1000, 0, 0]));
        for _ in 0..1000 {
            add(EncPhase::Hashing, 1);
        }
        add(EncPhase::Encrypting, 1);
        let events = works(&rx);
        let hashing = events
            .iter()
            .filter(|e| matches!(e, EncProgress::Work { phase: EncPhase::Hashing, .. }))
            .count();
        assert!(hashing < 10, "{hashing} hashing reports for 1000 tiny reads");
        assert!(matches!(last_work(&events).0, EncPhase::Encrypting));
    }
}
