//! Shared, short-lived DXGI and system memory sample. Admission uses
//! headroom and hysteresis; the OS remains the owner of residency.

use std::sync::Mutex;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering::Relaxed};

const MIB: u64 = 1 << 20;

/// Below this much commit headroom a reclaim is wanted even right after one
/// that gave nothing back: the backoff never rides out a real shortage.
const FLOOR_HEADROOM_BYTES: u64 = 256 * MIB;
/// A round of trimming that gave back less than this was for nothing.
const FUTILE_RECLAIM_BYTES: u64 = 128 * MIB;
/// Rounds of nothing in a row before low headroom alone stops being an
/// emergency, and for how long it stops being one. Without it a PC whose
/// commit settles just under the floor trims every pool every 125 ms, gets a
/// few megabytes back each time and has to make the resources again: the
/// emergency is the loop, not the shortage (victory-amd ecd57c1, where
/// holding commit at 2.3 GiB turned 10.5 fps into 24.4).
const FUTILE_ROUNDS: u8 = 3;
const FUTILE_BACKOFF_MS: u64 = 10_000;

/// Until this many milliseconds of [`crate::host::now_ms`]: headroom alone is
/// not an emergency, and since the start: rounds judged futile, backoffs
/// begun, and samples the backoff softened.
static FUTILE: [AtomicU64; 4] = [const { AtomicU64::new(0) }; 4];

/// Where a reclaim round began, for what a paced sweep's parts freed
/// together ([`crate::host::sweep`] sets it at the round's first part).
pub(crate) const ROUND_OPEN: u64 = u64::MAX;

/// Whether the backoff is on: it is, unless its variable says `0`, and on and
/// off through a run with `VICTORY_AB` naming it.
fn backing_off_asked() -> bool {
    #[cfg(windows)]
    {
        crate::toggled!("VICTORY_FUTILE_RECLAIM")
    }
    #[cfg(not(windows))]
    {
        false
    }
}

/// Whether a futile reclaim lets headroom alone stand down.
fn backing_off() -> bool {
    backing_off_asked() && crate::host::now_ms() < FUTILE[0].load(Relaxed)
}

/// Whether the PC's memory is short enough to trim for: physical RAM or
/// commit headroom under its floor. A reclaim round that has just given
/// nothing back (`futile`) lets commit alone stand down while it stays above
/// [`FLOOR_HEADROOM_BYTES`]: a physical shortage needs relief whatever a
/// round freed, and so does a commit that is really running out.
fn limited_by(physical: u64, commit: u64, phys_floor: u64, commit_floor: u64, futile: bool) -> bool {
    physical < phys_floor || (commit < commit_floor && !(futile && commit >= FLOOR_HEADROOM_BYTES))
}

/// Whether the PC's memory is under its floors right now, softened or not:
/// what says a round of trimming was asked for by pressure.
fn short_of_floors() -> bool {
    crate::host::system_memory_available().is_some_and(|[physical, commit]| {
        physical < 384 * MIB || commit < 640 * MIB
    })
}

/// What a round of trimming gave back, and the backoff it earned: `before`
/// and `after` are the headroom at its ends (`u64::MAX`: not sampled).
///
/// Only a round that pressure asked for can prove itself futile: a quiet one
/// releases what its timers happen to have retired.
pub(crate) fn note_reclaim(before: u64, after: u64) {
    if !backing_off_asked() || before == ROUND_OPEN || before == u64::MAX || after == u64::MAX || !short_of_floors() {
        FUTILE[2].store(0, Relaxed);
        return;
    }
    let gained = after.saturating_sub(before);
    let rounds = if gained < FUTILE_RECLAIM_BYTES {
        let seen = FUTILE[2].fetch_add(1, Relaxed) + 1;
        if seen < FUTILE_ROUNDS as u64 {
            return;
        }
        seen
    } else {
        FUTILE[2].store(0, Relaxed);
        return;
    };
    let now = crate::host::now_ms();
    let was = FUTILE[0].swap(now + FUTILE_BACKOFF_MS, Relaxed);
    FUTILE[1].fetch_add(1, Relaxed);
    if was <= now {
        tracing::info!(
            rounds,
            freed_mib = gained >> 20,
            headroom_mib = after >> 20,
            "memory trimming gave nothing back: headroom alone is no emergency for 10 s"
        );
    }
}

/// For the memory line: milliseconds left of the backoff, and since the
/// start the rounds judged futile, the backoffs begun and the samples the
/// backoff softened.
#[cfg(feature = "diagnostics")]
pub(crate) fn reclaim_backoff() -> [u64; 4] {
    let left = FUTILE[0].load(Relaxed).saturating_sub(crate::host::now_ms());
    [left, FUTILE[2].load(Relaxed), FUTILE[1].load(Relaxed), FUTILE[3].load(Relaxed)]
}

/// Until this many milliseconds of [`crate::host::now_ms`]: a buffer could not
/// be made, so nothing is kept for a next ask that may not be answerable
/// either ([`keeping_is_risky`]); since the start, how often that happened.
static RISKY: [AtomicU64; 2] = [const { AtomicU64::new(0) }; 2];

/// A buffer of the PC's memory or of the card's just failed to be made: for
/// two seconds the run keeps nothing it could give back.
///
/// (victory-amd eb7ca47 empties its pools on `critical_commit`, which an
/// allocation failure sets the same way. Its other line — 1.5 GiB of commit
/// headroom — is not one this run can use: its commit has stood at 224 MiB
/// through a load and gone on, and freeing everything there is the churn the
/// commit was written to stop.)
pub(crate) fn note_allocation_failed() {
    RISKY[0].store(crate::host::now_ms() + 2000, Relaxed);
    RISKY[1].fetch_add(1, Relaxed);
}

/// Whether nothing should be kept right now: buffers are made as they are
/// asked for and given back as they are dropped.
pub(crate) fn keeping_is_risky() -> bool {
    crate::host::now_ms() < RISKY[0].load(Relaxed)
}

/// For the memory line: allocations that failed since the start, and the
/// milliseconds of [`keeping_is_risky`] left.
#[cfg(feature = "diagnostics")]
pub(crate) fn allocation_risk() -> [u64; 2] {
    [RISKY[1].load(Relaxed), RISKY[0].load(Relaxed).saturating_sub(crate::host::now_ms())]
}

/// The least spill that is worth reacting to, whatever the card's budget: a
/// few hundred megabytes of it is what a run of the game always has, and
/// asking the pools for that back only costs the making of it again.
const SPILL_MIN_BYTES: u64 = 1536 * MIB;

/// How much of a card's spilled memory says the bus, not the card, is the run's
/// limit: a quarter of what fits the card, and never less than
/// [`SPILL_MIN_BYTES`] (`VICTORY_SPILL_MB` sets the floor instead).
///
/// Why spill is asked on its own and not left to the local tier's line:
/// on a 6.8 GiB local budget of the Series S profile a play of 2x sat at
/// 89.7 % of it — under the 97 % that turns [`Budget::local_limited`] on —
/// while 6.0 to 7.0 GiB of the card's memory had been pushed into the PC's
/// and every read of it crossed the PCIe (dark-g2-hd-probe-20261201-125705,
/// 101 samples, `nonlocal_usage_bytes`). The box has no such number: its
/// memory is unified, and the port's cost is the bus. A layer that only
/// watches the local tier keeps caching while the frames wait for it.
fn spilled_at(local_budget: u64) -> u64 {
    static ASKED: std::sync::OnceLock<Option<u64>> = std::sync::OnceLock::new();
    let floor = *ASKED.get_or_init(|| {
        std::env::var("VICTORY_SPILL_MB")
            .ok()
            .and_then(|v| v.trim().parse::<u64>().ok())
            .map(|mb| mb << 20)
    });
    floor.unwrap_or_else(|| (local_budget / 4).max(SPILL_MIN_BYTES))
}

#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub(crate) struct Budget {
    pub(crate) physical: Option<u64>,
    pub(crate) commit: Option<u64>,
    pub(crate) video: Option<[u64; 4]>,
    pub(crate) system_limited: bool,
    pub(crate) local_limited: bool,
    /// More of the card's memory is in the PC's than the bus can carry
    /// ([`spilled_at`]): nothing should be kept there for the sake of not
    /// making it again.
    pub(crate) spilled: bool,
}

impl Budget {
    fn observed(self, system: Option<[u64; 2]>, video: Option<[u64; 4]>) -> Self {
        let (physical, commit, system_limited) = match system {
            None => (self.physical, self.commit, self.system_limited),
            Some([physical, commit]) => {
                let (phys_floor, commit_floor) = if self.system_limited {
                    (768 * MIB, 1280 * MIB)
                } else {
                    (384 * MIB, 640 * MIB)
                };
                // Nothing to be done about it: a reclaim that keeps giving
                // nothing back only costs the frames of what it trims away,
                // so headroom alone waits the backoff out.
                let limited = limited_by(physical, commit, phys_floor, commit_floor, backing_off());
                if self.system_limited && !limited {
                    FUTILE[3].fetch_add(1, Relaxed);
                }
                (Some(physical), Some(commit), limited)
            }
        };
        let video = video.or(self.video);
        let local_limited = video.filter(|v| v[0] != 0).is_some_and(|[budget, usage, ..]| {
            usage >= budget / 100 * if self.local_limited { 91 } else { 97 }
        });
        // Where it began and where it lets go are the same pair of lines a
        // tier's own limit keeps: a spill that a trim has barely dented is not
        // a spill to reopen the caching on, and one that came down to a
        // quarter of what it was is over.
        let spilled = video
            .filter(|v| v[0] != 0)
            .map_or(self.spilled, |[budget, _, _, spill]| {
                let at = spilled_at(budget);
                if self.spilled { spill >= at / 2 } else { spill >= at }
            });
        Self { physical, commit, video, system_limited, local_limited, spilled }
    }

    pub(crate) fn system_headroom(self) -> Option<u64> {
        self.physical.zip(self.commit).map(|(physical, commit)| physical.min(commit))
    }

    pub(crate) fn staging_can_grow(self) -> bool {
        !self.system_limited
            && self.video.is_none_or(|[_, _, budget, used]| budget == 0 || used < budget / 100 * 94)
    }

    pub(crate) fn prefetch_bytes(self, ceiling: u64) -> u64 {
        if !self.staging_can_grow() || self.local_limited {
            return 0;
        }
        let headroom = self.system_headroom().unwrap_or(4 * ceiling);
        ceiling.min(headroom.saturating_sub(streaming_scratch_bytes()) / 8)
    }
}

static LAST: Mutex<Budget> = Mutex::new(Budget {
    physical: None, commit: None, video: None, system_limited: false, local_limited: false, spilled: false,
});

/// Inspection leaves the admission policy and its sampling cadence alone.
pub(crate) fn last_sample() -> Budget {
    *LAST.lock().unwrap_or_else(|error| error.into_inner())
}

/// Whether the PC's memory was short at the last sample, for a question asked
/// thousands of times a frame ([`current`] takes a lock and asks DXGI).
static SYSTEM_SHORT: AtomicBool = AtomicBool::new(false);

pub(crate) fn host_short() -> bool {
    SYSTEM_SHORT.load(Relaxed)
}

/// Whether the card's memory is spilling into the PC's, as it was at the last
/// sample: for a question asked of pools rather than of the sampler.
static SPILLED: AtomicBool = AtomicBool::new(false);

pub(crate) fn spilling() -> bool {
    SPILLED.load(Relaxed)
}

pub(crate) fn current() -> Budget {
    static NEXT: AtomicU64 = AtomicU64::new(0);
    let now = crate::host::coarse_ms();
    let next = NEXT.load(Relaxed);
    if now >= next && NEXT.compare_exchange(next, now.saturating_add(125), Relaxed, Relaxed).is_ok() {
        // Only the sampled values and the hysteresis state use the lock.
        let system = crate::host::system_memory_available();
        let video = crate::host::host().and_then(|host| host.video_memory());
        let mut last = LAST.lock().unwrap_or_else(|error| error.into_inner());
        *last = last.observed(system, video);
        SYSTEM_SHORT.store(last.system_limited, Relaxed);
        SPILLED.store(last.spilled, Relaxed);
        *last
    } else {
        *LAST.lock().unwrap_or_else(|error| error.into_inner())
    }
}

static STREAM_SCRATCH: AtomicU64 = AtomicU64::new(0);

pub(crate) fn streaming_scratch_bytes() -> u64 {
    STREAM_SCRATCH.load(Relaxed)
}

fn stream_limit(budget: Budget) -> u64 {
    budget.system_headroom().map_or(u64::MAX, |headroom| headroom / 16)
}

/// Use the latest Windows sample, keeping DXGI calls outside scheduler locks.
pub fn streaming_scratch_limit() -> u64 {
    stream_limit(last_sample())
}

/// Transient bytes reserved for a decode or scatter request while its worker runs.
#[must_use]
pub struct StreamingScratch(u64);

pub fn streaming_scratch(bytes: u64) -> StreamingScratch {
    STREAM_SCRATCH.fetch_add(bytes, Relaxed);
    StreamingScratch(bytes)
}

impl Drop for StreamingScratch {
    fn drop(&mut self) {
        STREAM_SCRATCH.fetch_sub(self.0, Relaxed);
    }
}

static NATIVE_FRAME_US: AtomicU64 = AtomicU64::new(0);

pub(crate) fn observe_native_frame(us: u64) {
    let _ = NATIVE_FRAME_US.fetch_update(Relaxed, Relaxed, |old| {
        let us = us.min(250_000);
        Some(if old == 0 { us } else { (old * 7 + us) / 8 })
    });
}

pub(crate) fn copy_batch_bytes(maximum: u64) -> u64 {
    let budget = current();
    let frame = NATIVE_FRAME_US.load(Relaxed);
    if !budget.staging_can_grow() {
        maximum / 4
    } else if frame > 60_000 {
        maximum / 2
    } else {
        maximum
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn futile_reclaim_softens_a_commit_only_shortage() {
        let gib = 1 << 30;
        let mib = MIB;
        // Off (as now): commit under its floor is an emergency.
        assert!(limited_by(4 * gib, 500 * mib, 384 * mib, 640 * mib, false));
        // A futile round lets it stand down above the hard floor.
        assert!(!limited_by(4 * gib, 500 * mib, 384 * mib, 640 * mib, true));
        // Not below the floor, and not when the PC's memory itself is short.
        assert!(limited_by(4 * gib, 200 * mib, 384 * mib, 640 * mib, true));
        assert!(limited_by(300 * mib, 8 * gib, 384 * mib, 640 * mib, true));
    }

    #[test]
    fn both_pressure_limits_require_headroom_before_reopening() {
        let base = Budget::default();
        let constrained = base.observed(Some([300 * MIB, 4 << 30]), Some([8000, 7800, 5000, 4000]));
        assert!(constrained.system_limited && constrained.local_limited);
        assert_eq!(constrained.prefetch_bytes(96 * MIB), 0);
        let between = constrained.observed(Some([600 * MIB, 1100 * MIB]), Some([8000, 7500, 5000, 4000]));
        assert!(between.system_limited && between.local_limited);
        let recovered = between.observed(Some([900 * MIB, 1800 * MIB]), Some([8000, 7000, 5000, 4000]));
        assert!(!recovered.system_limited && !recovered.local_limited);
        assert_eq!(recovered.prefetch_bytes(96 * MIB), 96 * MIB);
    }

    #[test]
    fn streaming_admission_leaves_headroom_for_the_title() {
        assert_eq!(stream_limit(Budget::default()), u64::MAX);
        let budget = Budget::default().observed(Some([8 << 30, 256 << 20]), None);
        assert_eq!(stream_limit(budget), 16 << 20);
    }

    #[test]
    fn nonlocal_budget_guards_speculative_staging() {
        let budget = Budget::default().observed(Some([4 << 30, 4 << 30]), Some([8000, 4000, 1000, 955]));
        assert!(!budget.staging_can_grow());
        assert!(!budget.local_limited);
    }

    /// The 2x play of the Series S profile, sample for sample: the local tier
    /// sitting at 89.7 % of its budget, which is not the line
    /// [`Budget::local_limited`] is drawn at, while 6.0 GiB of the card's
    /// memory had been pushed into the PC's and crossed the PCIe at every read.
    #[test]
    fn spill_is_a_limit_of_its_own_and_not_of_the_local_tier_being_full() {
        let at = |usage: u64, spill: u64| [7000 * MIB, usage, 11 << 30, spill];
        let system = Some([4 << 30, 4 << 30]);
        let calm = Budget::default().observed(system, Some(at(6245 * MIB, 300 * MIB)));
        assert!(!calm.local_limited && !calm.spilled, "an ordinary run spills a little");
        let full = calm.observed(system, Some(at(6800 * MIB, 300 * MIB)));
        assert!(full.local_limited && !full.spilled, "the card being full is its own question");
        let spilled = calm.observed(system, Some(at(6245 * MIB, 6185 * MIB)));
        assert!(spilled.spilled && !spilled.local_limited, "the bus can be the limit with room on the card");
        // A trim that has not taken the spill below half of where it began
        // (1 750 MiB, a quarter of this budget) is a trim to go on with.
        assert!(spilled.observed(system, Some(at(6245 * MIB, 900 * MIB))).spilled);
        assert!(!spilled.observed(system, Some(at(300 * MIB, 850 * MIB))).spilled);
        // A run the card says nothing to keeps the answer it had: no DXGI,
        // no verdict, and no pools emptied for a number that is not there.
        assert!(!Budget::default().observed(system, None).spilled);
        assert!(Budget { spilled: true, ..Default::default() }.observed(system, None).spilled);
        // A card with no budget to measure the spill against is not one to ask.
        assert!(!Budget::default().observed(system, Some([0, 0, 11 << 30, 9 << 30])).spilled);
    }

    /// The floor is a quarter of the card's own budget, so a big card is not
    /// asked for its caching over a spill that costs it nothing, and a small
    /// one is not left to a quarter of nothing.
    #[test]
    fn a_quarter_of_the_cards_budget_says_where_it_spilled() {
        assert_eq!(spilled_at(6958 * MIB), 6958 * MIB / 4);
        assert_eq!(spilled_at(24 << 30), 6 << 30);
        assert_eq!(spilled_at(512 * MIB), SPILL_MIN_BYTES);
        assert_eq!(spilled_at(0), SPILL_MIN_BYTES);
    }

    /// What the spill is for: the pools keep less of it ([`crate::pool`]). It
    /// is never an answer about what a frame is reading now — the generated
    /// frames' history and the lists' staging are admitted by the PC's own
    /// headroom, and a run that spills 6 GiB of an 8 GiB card has been playing
    /// at those numbers all along.
    #[test]
    fn spilling_asks_the_pools_for_their_stock_and_leaves_a_frames_admission_alone() {
        let spilled = Budget {
            physical: Some(4 << 30),
            commit: Some(4 << 30),
            video: Some([8 << 30, 7 << 30, 12 << 30, 6 << 30]),
            spilled: true,
            ..Default::default()
        };
        assert!(spilled.staging_can_grow());
        assert_eq!(spilled.prefetch_bytes(96 * MIB), 96 * MIB);
        assert_eq!(spilled.system_headroom(), Some(4 << 30));
        // The non-local tier's own budget stays a question of its own: filled
        // to the last megabyte, it is the PC that is out of memory, and that is
        // the one thing a frame may not be shown for.
        let full = Budget { video: Some([8 << 30, 7 << 30, 12 << 30, 11_600 * MIB]), ..Default::default() };
        assert!(!full.staging_can_grow());
    }
}
