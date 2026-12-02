//! Host memory for the textures the title fills, and for their staging
//! buffers, cut from blocks made once.
//!
//! Each such texture had an allocation of its own and its staging buffer
//! another. On an RX 7900 XTX an allocation takes about 310 microseconds
//! whatever its size, on one thread (`texture::allocation_costs`), and a
//! texture cut from a block 6: the pass that makes the textures shaders
//! pick by index (`draw.rs` `heap_textures`) got through 350-500 of the
//! 24,000 queued when the world loads in each of its 250 ms turns, some
//! forty seconds of a world without its textures.
//! `VICTORY_TEXTURE_POOL=0` makes every one an allocation of its own again.
//!
//! Resident texture pieces still use a timed quarantine (nothing the card
//! was told before that is still running: Windows resets a card that takes
//! that long over one submission), and by then no list names it (the owners' rule, as for allocations of their own): a
//! texture's piece comes back when the last reference to the host texture
//! goes (an object of ours the texture holds says so). A staging piece can
//! be reused as soon as the last list holding its owner is reset.

use std::collections::{BTreeMap, VecDeque};
use std::ffi::c_void;
use std::sync::{Mutex, OnceLock};
use std::sync::atomic::{AtomicU32, AtomicU64, AtomicUsize, Ordering};

use windows::Win32::Graphics::Direct3D12::*;
use windows::core::{GUID, HRESULT, IUnknown, Interface};

/// Bytes of a block; pieces of more than half of one are not pooled (with
/// blocks made ahead, [`ahead`]: of more than one).
const BLOCK: u64 = 64 << 20;
/// Blocks with nothing in them that are kept.
const SPARE: usize = 2;
/// The same while the card has room ([`room`]): 4 GiB of them.
const SPARE_KEPT: usize = 64;
/// The same while the card's memory is spilling into the PC's
/// ([`crate::memory_budget::Budget::spilled`]): 512 MiB.
///
/// What the plays measured is a card with no room of its own while this pool
/// was allowed to hold 4 GiB of blocks with nothing in them, resident
/// ([`make_block`] asks for that itself): the game's textures went to the PC's
/// memory and crossed the PCIe at every read instead of staying where they
/// were made ([`crate::memory_budget`] says the numbers). Sixteen times fewer
/// is still a stock a frame can cut its textures out of without waiting for a
/// `CreateHeap` of its own — emptying it is what made frames run without their
/// textures (runs n08, n11, and the 716 ms block of run 198).
const SPILL_KEPT: usize = 8;
/// Fully empty upload blocks kept when there is room in system memory.
const STAGING_KEPT: usize = 2;
/// How many are kept now.
static SPARES: AtomicUsize = AtomicUsize::new(SPARE);

/// Bytes of the texture blocks no texture holds, for the memory line: what the
/// pool keeps resident of the card's memory for the next textures to be cut
/// out of ([`spares`], [`crate::memory_budget::spilling`]).
#[cfg(feature = "diagnostics")]
pub(crate) fn idle_bytes() -> u64 {
    let pool = lock(&TEXTURES);
    (pool.blocks.iter().flatten().filter(|b| b.free.whole(BLOCK)).count() as u64) * BLOCK
}

/// Milliseconds a failed block waits before it is asked for again.
const GROWTH_RETRY: u64 = 500;

const RETURNS_PER_PASS: usize = 256;
const BLOCKS_PER_PASS: usize = 2;
const RETURNS_ON_ALLOCATION: usize = 16;

static ROOM: Mutex<Option<crate::memory_budget::Budget>> = Mutex::new(None);
static RECLAIMER: OnceLock<Option<std::thread::Thread>> = OnceLock::new();

/// Ask a worker to reclaim retired pieces even when streaming is idle, and to
/// keep blocks empty ready for the textures of the next frames ([`warm`]).
pub(crate) fn room(budget: crate::memory_budget::Budget) {
    if let Some(worker) = worker() {
        *lock(&ROOM) = Some(budget);
        worker.unpark();
    } else {
        // Resource pressure still needs relief if the host could not start the worker.
        let _ = reclaim_step(budget);
    }
}

/// The pool's one worker thread, which trims the pools ([`reclaim_step`]) and
/// stocks them ([`warm`]). `None`: it could not be started, and every thread
/// that runs out of room asks the host for a block itself, as it used to.
fn worker() -> Option<&'static std::thread::Thread> {
    RECLAIMER
        .get_or_init(|| {
            std::thread::Builder::new().name("texture pool reclaim".into()).spawn(reclaim).ok()
                .map(|handle| handle.thread().clone())
        })
        .as_ref()
}

fn reclaim() {
    let mut budget = None;
    loop {
        budget = lock(&ROOM).take().or(budget);
        let trimmed = match budget {
            Some(sample) => reclaim_step(sample),
            None => false,
        };
        let warmed = warm();
        if trimmed || warmed {
            std::thread::park_timeout(std::time::Duration::from_millis(2));
        } else {
            budget = None;
            std::thread::park();
        }
    }
}

fn reclaim_step(budget: crate::memory_budget::Budget) -> bool {
    let headroom = budget.system_headroom();
    let textures = spares(budget.video, crate::host::keep_freed() && !budget.local_limited, headroom, budget.spilled);
    let (texture_releases, more_textures) = lock(&TEXTURES).maintain(now(), textures);
    SPARES.store(textures, Ordering::Relaxed);
    let staging = if budget.staging_can_grow() && !budget.spilled {
        staging_spares(headroom)
    } else {
        warm_staging(headroom)
    };
    let (staging_releases, more_staging) = lock(&STAGING).maintain(now(), staging);
    // Small buffers lie in blocks of their own, of the PC's memory: kept as
    // their staging is, and none while there is no room for 64 MiB more.
    let small = if budget.staging_can_grow() && !budget.spilled { SMALL_KEPT } else { 0 };
    let (upload_releases, more_upload) = lock(&SMALL[SMALL_UPLOAD]).maintain(now(), small);
    let (shared_releases, more_shared) = lock(&SMALL[SMALL_SHARED]).maintain(now(), small);
    // COM releases, including any driver synchronization, happen without a pool lock.
    drop((texture_releases, staging_releases, upload_releases, shared_releases));
    more_textures || more_staging || more_upload || more_shared
}

fn staging_spares(headroom: Option<u64>) -> usize {
    match headroom {
        Some(bytes) if bytes < 768 << 20 => 0,
        Some(bytes) if bytes < 2 << 30 => 1,
        _ => STAGING_KEPT,
    }
}

/// The staging blocks to keep while the PC's memory is short
/// ([`crate::memory_budget::Budget::staging_can_grow`] says it is): one warm
/// rather than none. Giving them all back is what made the pressure worse,
/// not better (victory-amd eb7ca47, where emptying the upload pools under
/// host pressure meant ~330 committed buffers a second made anew for as long
/// as it held — the same committed memory leaving and coming back, in the
/// pages written out and in the allocation calls of the frames that needed
/// them most). A block is 64 MiB, and the copies the title fills need one
/// every frame, so one kept is the least that saves a making.
/// `VICTORY_SPARE_PRESSURE=0`: all of them given back, as before.
fn warm_staging(headroom: Option<u64>) -> usize {
    if !crate::toggled!("VICTORY_SPARE_PRESSURE") || crate::memory_budget::keeping_is_risky() {
        return 0;
    }
    match headroom {
        // With less than 768 MiB left the block is not ours to keep.
        Some(bytes) if bytes < 768 << 20 => 0,
        _ => 1,
    }
}

fn spares(memory: Option<[u64; 4]>, keep: bool, headroom: Option<u64>, spilled: bool) -> usize {
    match memory {
        Some([budget, used, ..]) if keep && u128::from(used) * 100 < u128::from(budget) * 85 => {
            match headroom {
                Some(bytes) if bytes < 768 << 20 => SPARE,
                Some(bytes) if bytes < 2 << 30 => 4,
                _ if spilled => SPILL_KEPT,
                _ => SPARE_KEPT,
            }
        }
        _ => SPARE,
    }
}

/// Milliseconds until a piece given back is used again. (It was three
/// frames, a tenth of a second while the title shows a loading screen at 30
/// a second, with up to 18 submissions in the air.)
const REST: u64 = 2500;

fn now() -> u64 {
    crate::host::now_ms()
}

pub(crate) fn on() -> bool {
    static ON: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *ON.get_or_init(|| std::env::var_os("VICTORY_TEXTURE_POOL").is_none_or(|v| v != "0"))
}

/// How many blocks of textures are made ahead, so that one has been there
/// for a while when its first piece is taken (`VICTORY_RIPE_BLOCKS`, 12;
/// 0: none, and new blocks are used at once, as before).
///
/// A page fault of lists already on the card, in a texture made the same
/// tenth of a second as the first piece of a block made for it, lost the
/// device in runs n08 and n11 (2026-11-25): the title gives a slot that
/// those lists read by index a new texture. Why the card does not have the
/// new block's addresses yet is not known (n11 waited for `MakeResident`;
/// `indirect::tests::new_blocks_under_readers` never loses it). A block that
/// every submission begun before its making has left behind ([`Ripe`]) has
/// no such lists: pieces are cut from those first.
fn ahead() -> usize {
    static AHEAD: std::sync::OnceLock<usize> = std::sync::OnceLock::new();
    *AHEAD.get_or_init(|| std::env::var("VICTORY_RIPE_BLOCKS").ok().and_then(|v| v.trim().parse().ok()).unwrap_or(12))
}

/// Submissions begun and finished ([`crate::host::submissions`]), and how
/// many blocks to make ahead (0: every block is ripe at once).
#[derive(Clone, Copy)]
struct Ripe {
    started: u64,
    finished: u64,
    ahead: usize,
}

impl Ripe {
    const ALL: Ripe = Ripe { started: 0, finished: 0, ahead: 0 };

    fn now() -> Ripe {
        let (started, finished) = crate::host::submissions();
        // Not more than are kept ([`room`]): they would go and be made again.
        Ripe { started, finished, ahead: ahead().min(SPARES.load(Ordering::Relaxed)) }
    }

    fn is<B>(self, block: &Block<B>) -> bool {
        self.ahead == 0 || block.made <= self.finished
    }
}

/// Pieces cut from blocks that were not ripe, for want of a ripe one.
static UNRIPE: AtomicU64 = AtomicU64::new(0);

/// The free ranges of a block: start and length, never two that touch.
struct Ranges(BTreeMap<u64, u64>);

impl Ranges {
    fn new(size: u64) -> Ranges {
        Ranges(BTreeMap::from([(0, size)]))
    }

    /// The lowest place for `len` bytes at a multiple of `align`.
    fn take(&mut self, len: u64, align: u64) -> Option<u64> {
        let (start, size, at) = self.0.iter().find_map(|(&start, &size)| {
            let at = start.next_multiple_of(align);
            (at + len <= start + size).then_some((start, size, at))
        })?;
        self.0.remove(&start);
        if at > start {
            self.0.insert(start, at - start);
        }
        if at + len < start + size {
            self.0.insert(at + len, start + size - at - len);
        }
        Some(at)
    }

    fn give(&mut self, mut start: u64, mut len: u64) {
        if let Some((&before, &size)) = self.0.range(..start).next_back()
            && before + size == start
        {
            self.0.remove(&before);
            (start, len) = (before, len + size);
        }
        if let Some(size) = self.0.remove(&(start + len)) {
            len += size;
        }
        self.0.insert(start, len);
    }

    fn whole(&self, size: u64) -> bool {
        self.0.get(&0) == Some(&size)
    }
}

/// A part of a block.
#[derive(Clone, Copy, Debug, PartialEq)]
pub(crate) struct Piece {
    block: usize,
    start: u64,
    len: u64,
}

struct Block<B> {
    memory: B,
    free: Ranges,
    /// The end of the highest piece ever taken: above it the memory is as
    /// it was made (zeros).
    used_to: u64,
    /// The newest submission begun when it was made ([`Ripe`]).
    made: u64,
    /// When that was (ms).
    #[cfg_attr(not(feature = "diagnostics"), allow(dead_code))]
    since: u64,
}

struct Pool<B> {
    /// `None`: a block let go, its place to be used again.
    blocks: Vec<Option<Block<B>>>,
    /// Pieces given back, and when each may be used again.
    resting: VecDeque<(u64, Piece)>,
    /// How many completely empty blocks to keep.
    spare: usize,
    retry_growth_at: u64,
    needs_trim: bool,
}

impl<B: Clone> Pool<B> {
    const fn new(spare: usize) -> Pool<B> {
        Pool { blocks: Vec::new(), resting: VecDeque::new(), spare, retry_growth_at: 0, needs_trim: false }
    }

    /// A piece of `len` bytes and the memory it lies in, and whether that
    /// part was ever used before; `make` makes a block when none has room.
    #[cfg(test)]
    fn take(&mut self, len: u64, align: u64, now: u64, make: impl FnMut() -> Option<B>) -> Option<(Piece, B, bool)> {
        self.take_ripe(len, align, now, Ripe::ALL, Some(make))
    }

    /// The same from a block that is ripe, if one has room; `make` makes one
    /// ahead too, when few are empty.
    fn take_ripe(
        &mut self,
        len: u64,
        align: u64,
        now: u64,
        ripe: Ripe,
        mut make: Option<impl FnMut() -> Option<B>>,
    ) -> Option<(Piece, B, bool)> {
        // With blocks made ahead, what would be an allocation of its own (and
        // new when the card first reads it) lies in one of those too.
        if len == 0 || len > if ripe.ahead > 0 { BLOCK } else { BLOCK / 2 } {
            return None;
        }
        self.restore_pieces(now, RETURNS_ON_ALLOCATION);
        let mut found = None;
        for (i, block) in self.blocks.iter_mut().enumerate() {
            if let Some(block) = block
                && ripe.is(block)
                && let Some(start) = block.free.take(len, align)
            {
                found = Some((i, start));
                break;
            }
        }
        if found.is_none() && ripe.ahead > 0 {
            // The one that has been there the longest.
            let mut unripe: Vec<(u64, usize)> =
                self.blocks.iter().enumerate().filter_map(|(i, b)| Some((b.as_ref()?.made, i))).collect();
            unripe.sort_unstable();
            found = unripe.into_iter().find_map(|(_, i)| Some((i, self.blocks[i].as_mut()?.free.take(len, align)?)));
        }
        let (i, start) = match found {
            Some(found) => found,
            None => {
                let block = self.grow(now, &mut make)?;
                let i = self.add(block, ripe.started);
                (i, self.blocks[i].as_mut()?.free.take(len, align)?)
            }
        };
        if ripe.ahead > 0 {
            if !ripe.is(self.blocks[i].as_ref()?) {
                let n = UNRIPE.fetch_add(1, Ordering::Relaxed) + 1;
                if n.is_power_of_two() {
                    tracing::info!("textures cut from blocks made while lists ran that still run: {n}");
                }
            }
            let empty = self.blocks.iter().flatten().filter(|b| b.free.whole(BLOCK)).count();
            if empty < ripe.ahead
                && let Some(memory) = self.grow(now, &mut make)
            {
                self.add(memory, ripe.started);
            }
        }
        let block = self.blocks[i].as_mut()?;
        let again = start < block.used_to;
        block.used_to = block.used_to.max(start + len);
        Some((Piece { block: i, start, len }, block.memory.clone(), again))
    }

    /// Reuse is checked first. Only a failed allocation starts the cooldown.
    fn grow(&mut self, now: u64, make: &mut Option<impl FnMut() -> Option<B>>) -> Option<B> {
        if now < self.retry_growth_at {
            return None;
        }
        let block = make.as_mut()?();
        if block.is_none() {
            self.growth_failed(now);
        }
        block
    }

    /// The host refused a block: the asking is left alone for a while, so that
    /// a card that cannot take another 64 MiB is not asked once per texture.
    fn growth_failed(&mut self, now: u64) {
        self.retry_growth_at = now.saturating_add(GROWTH_RETRY);
    }

    fn add(&mut self, memory: B, made: u64) -> usize {
        let i = match self.blocks.iter().position(Option::is_none) {
            Some(i) => i,
            None => {
                self.blocks.push(None);
                self.blocks.len() - 1
            }
        };
        self.blocks[i] = Some(Block { memory, free: Ranges::new(BLOCK), used_to: 0, made, since: crate::host::now_ms() });
        i
    }

    /// Whether a block is worth asking the host for now: the cooldown a failed
    /// allocation starts ([`Pool::grow`]) is waited out without making one.
    fn can_grow(&self, now: u64) -> bool {
        now >= self.retry_growth_at
    }

    fn give(&mut self, piece: Piece, now: u64) {
        self.give_at(piece, now + REST);
    }

    /// Gives `piece` back to be used again from `ready` (ms) on: a piece whose
    /// buffer was already sent through [`crate::host::retire`] has waited for
    /// the submissions that could read it, and needs no quarantine of its own.
    fn give_at(&mut self, piece: Piece, ready: u64) {
        self.resting.push_back((ready, piece));
    }

    /// The staging owner lives in every command list that references the
    /// upload. Its last release is the retirement point for this piece.
    fn give_ready(&mut self, piece: Piece) {
        let block = self.blocks[piece.block].as_mut().expect("a live staging block");
        block.free.give(piece.start, piece.len);
        self.needs_trim |= block.free.whole(BLOCK);
    }

    fn maintain(&mut self, now: u64, spare: usize) -> (Vec<Block<B>>, bool) {
        self.needs_trim |= spare < self.spare;
        self.spare = spare;
        self.restore_pieces(now, RETURNS_PER_PASS);
        let mut retired = Vec::new();
        if std::mem::take(&mut self.needs_trim) {
            let mut empty = 0;
            for block in &mut self.blocks {
                if block.as_ref().is_some_and(|b| b.free.whole(BLOCK)) {
                    empty += 1;
                    if empty > self.spare {
                        if retired.len() == BLOCKS_PER_PASS {
                            self.needs_trim = true;
                            break;
                        }
                        retired.push(block.take().expect("empty block exists"));
                    }
                }
            }
        }
        let more = self.needs_trim || self.resting.front().is_some_and(|&(ready, _)| ready <= now);
        (retired, more)
    }

    /// A piece can be reused only after the owning resource was released
    /// and its quarantine expired. Allocation never destroys pool blocks.
    fn restore_pieces(&mut self, now: u64, limit: usize) {
        for _ in 0..limit {
            let Some(&(ready, _)) = self.resting.front() else { break };
            if ready > now {
                break;
            }
            let (_, piece) = self.resting.pop_front().expect("ready piece exists");
            let block = self.blocks[piece.block].as_mut().expect("quarantined piece has a block");
            block.free.give(piece.start, piece.len);
            self.needs_trim |= block.free.whole(BLOCK);
        }
    }

    fn blocks(&self) -> usize {
        self.blocks.iter().flatten().count()
    }
}

/// A mapped upload buffer's memory.
#[derive(Clone)]
struct Upload(ID3D12Resource, *mut u8);
// SAFETY: the mapping is written by the owners of its pieces, each its own.
unsafe impl Send for Upload {}

static TEXTURES: Mutex<Pool<ID3D12Heap>> = Mutex::new(Pool::new(SPARE));
static STAGING: Mutex<Pool<Upload>> = Mutex::new(Pool::new(STAGING_KEPT));

fn lock<T>(m: &'static Mutex<T>) -> std::sync::MutexGuard<'static, T> {
    m.lock().unwrap_or_else(|e| e.into_inner())
}

/// Bytes of the pieces textures hold now.
static HELD: AtomicU64 = AtomicU64::new(0);

/// Bytes of the texture blocks no texture holds: the card's memory in use
/// by us that new textures take first.
pub(crate) fn texture_room() -> u64 {
    (lock(&TEXTURES).blocks() as u64 * BLOCK).saturating_sub(HELD.load(Ordering::Relaxed))
}

/// For the memory line: blocks of textures and of staging buffers, in MiB.
#[cfg(feature = "diagnostics")]
pub(crate) fn memory() -> [u64; 2] {
    [lock(&TEXTURES).blocks() as u64 * (BLOCK >> 20), lock(&STAGING).blocks() as u64 * (BLOCK >> 20)]
}

/// Part of a block of mapped upload memory, back in the pool when dropped.
pub(crate) struct StagingPiece(Piece);

impl Drop for StagingPiece {
    fn drop(&mut self) {
        lock(&STAGING).give_ready(self.0);
    }
}

/// Cap new speculative allocations while the game is short of RAM or commit.
fn staging_growth_allowed() -> bool {
    crate::memory_budget::current().staging_can_grow()
}

type PooledUpload = (StagingPiece, ID3D12Resource, u64, *mut u8);

/// Upload memory, initialized to zeros. `Ok(None)` permits a dedicated
/// allocation. `Err(())` defers speculative work until there is room.
pub(crate) fn staging(host: &crate::host::Host, bytes: u64, speculative: bool) -> Result<Option<PooledUpload>, ()> {
    let now = now();
    let may_grow = !speculative || staging_growth_allowed();
    let result = if on() && bytes > 0 && bytes <= BLOCK / 2 {
        // Copies from a buffer begin at multiples of 512.
        let bytes = bytes.next_multiple_of(512);
        let make = || {
            let (buffer, data) = host.upload_buffer(BLOCK)?;
            crate::host::name(&buffer, || "staging of textures (a block)".into());
            Some(Upload(buffer, data))
        };
        lock(&STAGING).take_ripe(bytes, 512, now, Ripe::ALL, may_grow.then_some(make))
    } else {
        return if may_grow { Ok(None) } else { Err(()) };
    };
    let Some((piece, memory, again)) = result else {
        return if speculative { Err(()) } else { Ok(None) };
    };
    let bytes = piece.len;
    let owned = StagingPiece(piece);
    // SAFETY: the piece lies in the block's mapping.
    let data = unsafe { memory.1.add(piece.start as usize) };
    if again {
        // What is not detiled into it (an unmapped texture) uploads zeros,
        // as from a buffer of its own.
        // SAFETY: the piece is ours alone.
        unsafe { std::ptr::write_bytes(data, 0, bytes as usize) };
    }
    Ok(Some((owned, memory.0, piece.start, data)))
}

/// Small upload and shared buffers cut from blocks made once
/// (`VICTORY_SMALL_BUFFER_POOL`), after Leonida's `pool::small`.
///
/// `Host::upload_buffer` and `Host::shared_buffer` each made a committed
/// resource: an allocation, a `MakeResident` and a `Map`, on the thread that
/// asked — the title's threads that translate its lists, and the lane that
/// submits. A buffer of up to [`SMALL_MOST`] bytes is now a placed resource in
/// a 64 MiB heap of the same kind: one placement and one mapping, the heap
/// made resident and waited for once for all the buffers of it
/// ([`crate::host::mapped`]).
///
/// A piece comes back when the device destroys the buffer (an object of ours
/// the buffer holds says so, as for textures in blocks) and only once every
/// submission begun or queued by then has run: the piece goes through
/// [`crate::host::retire`] as an object would, and waits in [`SMALL_BACK`]
/// until the pool is used again, so that nothing is given back from inside the
/// device's release. A piece that was used before is zeroed by the CPU before
/// it is handed out again — a buffer of its own is zeros, and callers count on
/// that.
///
/// Off until asked for, and `VICTORY_AB` can name it: these are the buffers
/// the title's constants and vertex data lie in, which is what a frame's draws
/// read.
const SMALL_MOST: u64 = 4 << 20;
/// Where buffers lie in a block: whole 64 KiB, as a buffer of its own takes.
const SMALL_ALIGN: u64 = 64 << 10;
/// Empty blocks of each kind kept while there is room.
const SMALL_KEPT: usize = 2;
/// Buffers in the upload heap (write-combined for the CPU).
const SMALL_UPLOAD: usize = 0;
/// Buffers in the PC's memory that the CPU maps write-back and shaders write.
const SMALL_SHARED: usize = 1;

/// The blocks of each kind of small buffer, and the pieces whose buffers went
/// and whose submissions have run.
static SMALL: [Mutex<Pool<ID3D12Heap>>; 2] = [Mutex::new(Pool::new(SMALL_KEPT)), Mutex::new(Pool::new(SMALL_KEPT))];
static SMALL_BACK: [Mutex<Vec<Piece>>; 2] = [Mutex::new(Vec::new()), Mutex::new(Vec::new())];
/// The lock a block of small buffers is made under, apart from its pool's own
/// ([`MAKING`]).
static SMALL_MAKING: [Mutex<()>; 2] = [Mutex::new(()), Mutex::new(())];
/// Bytes of the pieces buffers hold now, of each kind.
static SMALL_HELD: [AtomicU64; 2] = [AtomicU64::new(0), AtomicU64::new(0)];

/// Whether small buffers are cut from blocks: on, and `VICTORY_SMALL_BUFFER_POOL=0`
/// makes each one a committed resource of its own, as before. Promoted from
/// opt-in after the run of 2026-12-02 played the map with it on and lost
/// nothing (`small buffers in blocks`: 128 MB of upload and 384 MB of shared
/// blocks carrying 63 and 280 MB of buffers, against 479 upload and 1157
/// shared allocations committed before). Like every other lever of this
/// module it still goes by `VICTORY_AB` when a phase names it.
fn small_on() -> bool {
    crate::toggled!("VICTORY_SMALL_BUFFER_POOL")
}

/// The bytes a buffer of `size` takes in a block, if it is placed in one.
fn small_piece(size: u64) -> Option<u64> {
    let len = size.max(1).next_multiple_of(SMALL_ALIGN);
    (len <= SMALL_MOST).then_some(len)
}

/// The pool of `kind`, with the pieces whose buffers went free again: they
/// waited for their submissions through [`crate::host::retire`] already.
fn small_pool(kind: usize) -> std::sync::MutexGuard<'static, Pool<ID3D12Heap>> {
    let back = std::mem::take(&mut *lock(&SMALL_BACK[kind]));
    let mut pool = lock(&SMALL[kind]);
    for piece in back {
        pool.give_at(piece, 0);
    }
    pool
}

/// A piece of `len` bytes of `kind` and the block it lies in. One thread asks
/// the host for a block at a time, and not with its pool's lock in its hand as
/// [`Pool::take_ripe`] would: making one is a `CreateHeap` of 64 MiB, a
/// `MakeResident` and a fence waited for, on the thread that translates the
/// title's lists ([`take_room`] says what that cost the textures).
fn small_take(device: &ID3D12Device, kind: usize, len: u64) -> Option<(Piece, ID3D12Heap, bool)> {
    let at = now();
    let ripe = Ripe::now();
    if let Some(found) = small_pool(kind).take_ripe(len, SMALL_ALIGN, at, ripe, None::<fn() -> Option<ID3D12Heap>>) {
        return Some(found);
    }
    // Nothing has room for the piece: one thread asks the host for a block.
    let _making = lock(&SMALL_MAKING[kind]);
    // A waiter checks again: the thread that asked before it may have made a
    // block with room for both.
    let at = now();
    let mut pool = small_pool(kind);
    if let Some(found) = pool.take_ripe(len, SMALL_ALIGN, at, Ripe::now(), None::<fn() -> Option<ID3D12Heap>>) {
        return Some(found);
    }
    let block = if staging_growth_allowed() { small_block(device, kind) } else { None };
    match block {
        Some(block) => {
            pool.add(block, ripe.started);
        }
        // The host refused, or there was no room to ask: no other attempt for
        // a while, so that a thread is not left asking per buffer.
        None => pool.growth_failed(at),
    }
    pool.take_ripe(len, SMALL_ALIGN, now(), Ripe::now(), None::<fn() -> Option<ID3D12Heap>>)
}

/// The heap properties of a kind's blocks: those of its buffers of their own.
fn small_properties(kind: usize) -> D3D12_HEAP_PROPERTIES {
    if kind == SMALL_UPLOAD {
        D3D12_HEAP_PROPERTIES { Type: D3D12_HEAP_TYPE_UPLOAD, ..Default::default() }
    } else {
        D3D12_HEAP_PROPERTIES {
            Type: D3D12_HEAP_TYPE_CUSTOM,
            CPUPageProperty: D3D12_CPU_PAGE_PROPERTY_WRITE_BACK,
            MemoryPoolPreference: D3D12_MEMORY_POOL_L0,
            ..Default::default()
        }
    }
}

/// A block of `kind` of the PC's memory, resident and mapped; `None`: the host
/// refused, and the cooldown holds the asking off ([`Pool::growth_failed`]).
fn small_block(device: &ID3D12Device, kind: usize) -> Option<ID3D12Heap> {
    let desc = D3D12_HEAP_DESC {
        SizeInBytes: BLOCK,
        Properties: small_properties(kind),
        Alignment: 0,
        Flags: D3D12_HEAP_FLAG_ALLOW_ONLY_BUFFERS | crate::host::not_resident(),
    };
    let mut heap: Option<ID3D12Heap> = None;
    // SAFETY: plain creation.
    if let Err(e) = unsafe { device.CreateHeap(&desc, &mut heap) } {
        tracing::warn!(error = %e, kind, "no block of small buffers");
        crate::memory_budget::note_allocation_failed();
    }
    if let Some(h) = &heap
        && let Err(e) = crate::host::resident(device, h).and_then(|()| crate::host::mapped(device))
    {
        tracing::warn!(error = %e, kind, "a block of small buffers is not resident");
        return None;
    }
    heap
}

/// The object a placed buffer holds: when the device releases it, the buffer
/// is gone and its piece is on its way back.
#[repr(C)]
struct SmallToken {
    methods: &'static [*const (); 3],
    references: AtomicU32,
    kind: usize,
    piece: Piece,
}

static SMALL_TOKEN: Methods = Methods([small_query as *const (), small_add_ref as *const (), small_release as *const ()]);

unsafe extern "system" fn small_query(this: *mut c_void, iid: *const GUID, out: *mut *mut c_void) -> HRESULT {
    // SAFETY: COM's arguments.
    unsafe {
        if out.is_null() {
            return HRESULT(0x8000_4003_u32 as i32);
        }
        if iid.as_ref().is_some_and(|iid| *iid == IUnknown::IID) {
            small_add_ref(this);
            *out = this;
            return HRESULT(0);
        }
        *out = std::ptr::null_mut();
    }
    HRESULT(0x8000_4002_u32 as i32)
}

unsafe extern "system" fn small_add_ref(this: *mut c_void) -> u32 {
    // SAFETY: one of ours, alive while a reference to it is.
    unsafe { (*this.cast::<SmallToken>()).references.fetch_add(1, Ordering::Relaxed) + 1 }
}

unsafe extern "system" fn small_release(this: *mut c_void) -> u32 {
    // SAFETY: as above; the last reference frees the box it was made as.
    // (The device may call this on any thread, under its own locks: no lock of
    // a pool is taken here, and the piece is only set down once its
    // submissions have run.)
    unsafe {
        let left = (*this.cast::<SmallToken>()).references.fetch_sub(1, Ordering::AcqRel) - 1;
        if left == 0 {
            let gone = Box::from_raw(this.cast::<SmallToken>());
            SMALL_HELD[gone.kind].fetch_sub(gone.piece.len, Ordering::Relaxed);
            crate::host::retire(SmallBack { kind: gone.kind, piece: gone.piece });
        }
        left
    }
}

/// A buffer's piece on its way back: in its pool's resting list when dropped,
/// which is after every submission that could read the buffer has run.
struct SmallBack {
    kind: usize,
    piece: Piece,
}

impl Drop for SmallBack {
    fn drop(&mut self) {
        lock(&SMALL_BACK[self.kind]).push(self.piece);
    }
}

/// Makes `buffer` give `piece` back when the device destroys it. `false`: it
/// cannot, and the piece stays taken rather than be reused under a buffer that
/// may be alive.
fn small_give_back_with(buffer: &ID3D12Resource, kind: usize, piece: Piece) -> bool {
    const KEY: GUID = GUID::from_u128(0x4a1f7c93_6b28_4d5e_9f07_c82b3e61da45);
    let made =
        Box::into_raw(Box::new(SmallToken { methods: &SMALL_TOKEN.0, references: AtomicU32::new(1), kind, piece }));
    // SAFETY: a COM object of ours with one reference, which this takes and
    // drops at the end; the buffer takes its own.
    unsafe {
        let object = IUnknown::from_raw(made.cast());
        if buffer.SetPrivateDataInterface(&KEY, &object).is_err() {
            std::mem::forget(object);
            return false;
        }
    }
    true
}

/// A buffer of `size` bytes of `kind` placed in a block, mapped and all zeros,
/// and its piece; `None`: too big for a block, or the host refused.
fn small_place(device: &ID3D12Device, kind: usize, size: u64) -> Option<(ID3D12Resource, *mut u8)> {
    let len = small_piece(size)?;
    let (piece, heap, again) = small_take(device, kind, len)?;
    let desc = D3D12_RESOURCE_DESC {
        Dimension: D3D12_RESOURCE_DIMENSION_BUFFER,
        Width: size.max(1),
        Height: 1,
        DepthOrArraySize: 1,
        MipLevels: 1,
        SampleDesc: windows::Win32::Graphics::Dxgi::Common::DXGI_SAMPLE_DESC { Count: 1, Quality: 0 },
        Layout: D3D12_TEXTURE_LAYOUT_ROW_MAJOR,
        Flags: if kind == SMALL_SHARED { D3D12_RESOURCE_FLAG_ALLOW_UNORDERED_ACCESS } else { D3D12_RESOURCE_FLAG_NONE },
        ..Default::default()
    };
    let state = if kind == SMALL_UPLOAD { D3D12_RESOURCE_STATE_GENERIC_READ } else { D3D12_RESOURCE_STATE_COMMON };
    let mut made: Option<ID3D12Resource> = None;
    let mut data = std::ptr::null_mut();
    // SAFETY: the piece is no one else's, and the heap lives while a piece of
    // it is taken (the placed buffer holds a reference to it, and so does the
    // token it is given).
    let result = unsafe {
        device
            .CreatePlacedResource(&heap, piece.start, &desc, state, None, &mut made)
            .and_then(|()| {
                made.as_ref().ok_or_else(windows::core::Error::empty)?.Map(0, None, Some(&mut data))
            })
    };
    let buffer = match (result, made) {
        (Ok(()), Some(buffer)) if !data.is_null() => buffer,
        (result, made) => {
            if let Err(e) = result {
                tracing::warn!(error = %e, kind, size, "no small buffer placed in a block");
            }
            // Never seen by the card: free at once (the buffer, if any, goes
            // first, without a token).
            drop(made);
            small_pool(kind).give_at(piece, 0);
            return None;
        }
    };
    if !small_give_back_with(&buffer, kind, piece) {
        return None;
    }
    SMALL_HELD[kind].fetch_add(piece.len, Ordering::Relaxed);
    let data = data.cast::<u8>();
    if again {
        // SAFETY: the mapping holds the buffer's bytes, which are ours alone.
        unsafe { std::ptr::write_bytes(data, 0, size as usize) };
    }
    #[cfg(feature = "diagnostics")]
    crate::book::made(&buffer, || {
        if kind == SMALL_UPLOAD { "an upload buffer in a block" } else { "a shared buffer in a block" }.into()
    });
    Some((buffer, data))
}

/// An upload buffer of `size` bytes cut from a block, if the gate is on and it
/// is small enough; `None`: the caller makes one of its own
/// ([`crate::host::Host::upload_buffer`]).
pub(crate) fn small_upload(device: &ID3D12Device, size: u64) -> Option<(ID3D12Resource, *mut u8)> {
    if !small_on() {
        return None;
    }
    small_place(device, SMALL_UPLOAD, size)
}

/// A shared buffer of `size` bytes cut from a block ([`crate::host::Host::shared_buffer`]).
pub(crate) fn small_shared(device: &ID3D12Device, size: u64) -> Option<(ID3D12Resource, *mut u8)> {
    if !small_on() {
        return None;
    }
    small_place(device, SMALL_SHARED, size)
}

/// For the memory line: MiB of blocks of upload and of shared buffers, and MiB
/// of the pieces their buffers hold.
#[cfg_attr(not(feature = "diagnostics"), allow(dead_code))]
pub(crate) fn small_memory() -> [u64; 4] {
    let blocks = |k: usize| lock(&SMALL[k]).blocks() as u64 * (BLOCK >> 20);
    [
        blocks(SMALL_UPLOAD),
        blocks(SMALL_SHARED),
        SMALL_HELD[SMALL_UPLOAD].load(Ordering::Relaxed) >> 20,
        SMALL_HELD[SMALL_SHARED].load(Ordering::Relaxed) >> 20,
    ]
}

/// An object the host texture holds and releases when it goes: its piece
/// is free then.
#[repr(C)]
struct Reclaim {
    methods: &'static [*const (); 3],
    references: AtomicU32,
    piece: Piece,
}

struct Methods([*const (); 3]);
// SAFETY: function addresses only.
unsafe impl Sync for Methods {}

static RECLAIM: Methods = Methods([query as *const (), add_ref as *const (), release as *const ()]);

unsafe extern "system" fn query(this: *mut c_void, iid: *const GUID, out: *mut *mut c_void) -> HRESULT {
    const E_NOINTERFACE: HRESULT = HRESULT(0x8000_4002_u32 as i32);
    // SAFETY: COM's arguments.
    unsafe {
        if out.is_null() {
            return HRESULT(0x8000_4003_u32 as i32);
        }
        if iid.as_ref().is_some_and(|iid| *iid == IUnknown::IID) {
            add_ref(this);
            *out = this;
            return HRESULT(0);
        }
        *out = std::ptr::null_mut();
    }
    E_NOINTERFACE
}

unsafe extern "system" fn add_ref(this: *mut c_void) -> u32 {
    // SAFETY: one of ours, alive while a reference to it is.
    unsafe { (*this.cast::<Reclaim>()).references.fetch_add(1, Ordering::Relaxed) + 1 }
}

unsafe extern "system" fn release(this: *mut c_void) -> u32 {
    // SAFETY: as above; the last reference frees the box it was made as.
    unsafe {
        let left = (*this.cast::<Reclaim>()).references.fetch_sub(1, Ordering::AcqRel) - 1;
        if left == 0 {
            let gone = Box::from_raw(this.cast::<Reclaim>());
            HELD.fetch_sub(gone.piece.len, Ordering::Relaxed);
            lock(&TEXTURES).give(gone.piece, now());
        }
        left
    }
}

/// Textures made in the last second ([`fresh`]), and when.
static RECENT: Mutex<VecDeque<(usize, u64)>> = Mutex::new(VecDeque::new());

/// Whether `texture` was made in a block in the last second.
pub(crate) fn fresh(texture: &ID3D12Resource) -> bool {
    let raw = texture.as_raw() as usize;
    let since = now().saturating_sub(1000);
    RECENT.lock().unwrap_or_else(|e| e.into_inner()).iter().rev().take_while(|r| r.1 >= since).any(|r| r.0 == raw)
}

fn made_now(texture: &ID3D12Resource) {
    let now = now();
    let mut recent = RECENT.lock().unwrap_or_else(|e| e.into_inner());
    while recent.front().is_some_and(|r| r.1 + 1000 < now) {
        recent.pop_front();
    }
    recent.push_back((texture.as_raw() as usize, now));
}

/// Makes `texture` give `piece` back when the last reference to it goes.
fn give_back_with(texture: &ID3D12Resource, piece: Piece) {
    const KEY: GUID = GUID::from_u128(0x6f0e2f0c_5a59_4b1e_9a3f_7f4d2c9be713);
    let made = Box::into_raw(Box::new(Reclaim { methods: &RECLAIM.0, references: AtomicU32::new(1), piece }));
    // SAFETY: a COM object of ours with one reference, which this takes and
    // drops at the end; the texture takes its own.
    unsafe {
        let object = IUnknown::from_raw(made.cast());
        if texture.SetPrivateDataInterface(&KEY, &object).is_err() {
            // Never given back: the piece stays taken, nothing is reused
            // under a texture that may be alive.
            std::mem::forget(object);
        }
    }
}

/// A texture of `desc` (no target, depth or unordered access) in a block;
/// `None`: not pooled, or the host refused.
///
/// # Safety
/// `desc` is a valid description.
pub(crate) unsafe fn texture(
    device: &ID3D12Device,
    desc: *const D3D12_RESOURCE_DESC,
    state: D3D12_RESOURCE_STATES,
) -> Option<ID3D12Resource> {
    if !on() {
        return None;
    }
    // Small textures lie at multiples of 4 KiB where the host allows it
    // (the top mip is 64 KiB at most): 64 KiB each otherwise.
    // SAFETY: the caller's description.
    let mut d = unsafe { *desc };
    d.Alignment = u64::from(D3D12_SMALL_RESOURCE_PLACEMENT_ALIGNMENT);
    // SAFETY: plain queries.
    let mut info = unsafe { device.GetResourceAllocationInfo(0, &[d]) };
    if info.SizeInBytes == u64::MAX || info.Alignment != d.Alignment {
        d.Alignment = 0;
        info = unsafe { device.GetResourceAllocationInfo(0, &[d]) };
    }
    if info.SizeInBytes == u64::MAX {
        return None;
    }
    #[cfg_attr(not(feature = "diagnostics"), allow(unused_variables))]
    let (piece, heap, again) = take_room(device, info.SizeInBytes, info.Alignment.max(1))?;
    let mut made: Option<ID3D12Resource> = None;
    // SAFETY: the piece is no one else's; the heap lives while a piece of
    // it is taken.
    let result = unsafe { device.CreatePlacedResource(&heap, piece.start, &d, state, None, &mut made) };
    match (result, made) {
        (Ok(()), Some(made)) => {
            HELD.fetch_add(piece.len, Ordering::Relaxed);
            give_back_with(&made, piece);
            made_now(&made);
            #[cfg(feature = "diagnostics")]
            {
                crate::book::made(&made, || "a texture in a block".into());
                crate::book::block(&heap, &made, piece.start, BLOCK);
                crate::book::note(made.as_raw() as usize, || {
                    let block = lock(&TEXTURES).blocks.get(piece.block).and_then(Option::as_ref).map(|b| (b.made, b.since));
                    let (submission, since) = block.unwrap_or_default();
                    format!(
                        "; piece {:#x}+{:#x} of block {} {:#x} made {:.1} s before it at submission {submission}, used before: {again}, made at submissions {:?}",
                        piece.start,
                        piece.len,
                        piece.block,
                        heap.as_raw() as usize,
                        now().saturating_sub(since) as f64 / 1e3,
                        crate::host::submissions()
                    )
                });
            }
            Some(made)
        }
        _ => {
            lock(&TEXTURES).give(piece, now());
            None
        }
    }
}

/// A piece of pooled texture memory and the block it lies in: what asks the
/// host for a block is done with the pool's lock let go.
///
/// It used to be done inside it. Making a block is a `CreateHeap` of 64 MiB, a
/// `MakeResident`, and a copy sent to a queue of ours that is waited for
/// ([`crate::host::mapped`]): a tenth of a millisecond to some, and the longest
/// 716 ms of them (run dark-g2-hd-probe-20261201-125705: 11,000 askings over the run,
/// 10.4 s of them). Every thread cutting a texture of the frame's 2,568 slots
/// waited behind that with the pool's lock in its hand, and with them the
/// submitting thread — which is where a stutter in the middle of streaming came
/// from that nothing else in the frame accounted for.
///
/// One thread asks the host at a time ([`MAKING`]), as they did behind the
/// pool's lock: the pool would else gain a block for every thread that found no
/// room at once. Blocks go on being made ahead of the need, so that a piece is
/// never cut from a block the card has only this moment been given ([`Ripe`]) —
/// but ahead of the need is the worker's business ([`warm`]): a thread that has
/// its piece already only says the stock is short, and one that has none makes
/// the block it came for and no more.
fn take_room(device: &ID3D12Device, len: u64, align: u64) -> Option<(Piece, ID3D12Heap, bool)> {
    let at = now();
    let ripe = Ripe::now();
    if len == 0 || len > if ripe.ahead > 0 { BLOCK } else { BLOCK / 2 } {
        return None;
    }
    let (found, behind) = {
        let mut pool = lock(&TEXTURES);
        let found = pool.take_ripe(len, align, at, ripe, None::<fn() -> Option<ID3D12Heap>>);
        let empty = pool.blocks.iter().flatten().filter(|b| b.free.whole(BLOCK)).count();
        // Fewer blocks empty than the pool keeps ahead of the need, and the
        // cooldown of a failed making is not running.
        let behind = pool.can_grow(at) && ripe.ahead > 0 && empty < ripe.ahead;
        (found, behind)
    };
    if let Some(found) = found {
        TAKEN_POOLED.fetch_add(1, Ordering::Relaxed);
        // The stock is short: the worker is told to bring it back up. The
        // piece this thread came for is in hand already, and a block made
        // here would be a block this frame waited for.
        if behind {
            ask_worker();
        }
        return Some(found);
    }
    // Nothing has room for the piece: this thread asks the host for a block.
    let _making = lock(&MAKING);
    if !lock(&TEXTURES).can_grow(at) {
        // A block the host refused a moment ago: the texture goes without a
        // pooled piece rather than asking again every frame.
        return None;
    }
    let began = std::time::Instant::now();
    let block = make_block(device);
    MADE_US.fetch_add(began.elapsed().as_micros() as u64, Ordering::Relaxed);
    let mut pool = lock(&TEXTURES);
    match block {
        Some(block) => {
            MADE_BLOCKS.fetch_add(1, Ordering::Relaxed);
            pool.add(block, ripe.started);
        }
        None => pool.growth_failed(at),
    }
    let found = pool.take_ripe(len, align, now(), Ripe::now(), None::<fn() -> Option<ID3D12Heap>>);
    drop(pool);
    if found.is_some() {
        TAKEN_POOLED.fetch_add(1, Ordering::Relaxed);
    }
    if behind {
        ask_worker();
    }
    found
}

/// Blocks the frames have found the stock short of, and the worker has not
/// made yet.
static WANT: AtomicUsize = AtomicUsize::new(0);
/// Blocks made at a time by the worker, so that a worker that cannot keep up
/// does not run away with the card's memory.
const WARM_LIMIT: usize = 4;

/// Tell the pool's worker that its stock of empty blocks is behind
/// ([`warm`]). `false`: there is no worker, and the stock stays where it is
/// until some thread runs out of room and makes a block itself.
fn ask_worker() -> bool {
    let Some(worker) = worker() else { return false };
    WANT.store((WANT.load(Ordering::Relaxed) + 1).min(WARM_LIMIT), Ordering::Relaxed);
    worker.unpark();
    true
}

/// Bring the stock of empty blocks back to what the pool keeps ahead of the
/// need ([`ahead`]), one block at a time and never with the pool's lock in
/// hand. Whether there is more of it to do.
///
/// This is the same making [`take_room`] does when there is no room at all;
/// what it is to have it here is the cost of a block: a `CreateHeap` of
/// 64 MiB, a `MakeResident` and a fence waited for ([`make_block`]), 0.95 ms
/// of them as a rule and 716 ms the longest (run dark-g2-hd-probe-20261201-125705,
/// 11,000 askings over it). On the thread that cuts a texture of the frame's
/// 2,568 slots those are frames without their textures.
fn warm() -> bool {
    let asked = WANT.swap(0, Ordering::Relaxed);
    if asked == 0 {
        return false;
    }
    let Some(host) = crate::host::host() else { return false };
    let mut made = 0;
    while made < asked {
        let short = {
            let pool = lock(&TEXTURES);
            let ripe = Ripe::now();
            let empty = pool.blocks.iter().flatten().filter(|b| b.free.whole(BLOCK)).count();
            ripe.ahead > 0 && pool.can_grow(now()) && empty < ripe.ahead
        };
        if !short {
            break;
        }
        let Some(block) = make_block(&host.device) else {
            lock(&TEXTURES).growth_failed(now());
            break;
        };
        WARMED.fetch_add(1, Ordering::Relaxed);
        // The block is marked with what the card had begun when it was made,
        // so pieces are cut of it only once those submissions are behind us
        // (`Ripe`) — it ages while the worker goes on stocking.
        lock(&TEXTURES).add(block, crate::host::submissions().0);
        made += 1;
    }
    let pool = lock(&TEXTURES);
    let ripe = Ripe::now();
    made > 0
        && ripe.ahead > 0
        && pool.can_grow(now())
        && pool.blocks.iter().flatten().filter(|b| b.free.whole(BLOCK)).count() < ripe.ahead
}

/// A block of the card's texture memory, resident and mapped; `None`: the host
/// refused, and the cooldown holds the asking off ([`Pool::growth_failed`]).
/// Who made it, and whether a frame waited for it, is counted by the callers
/// ([`making`]).
fn make_block(device: &ID3D12Device) -> Option<ID3D12Heap> {
    let desc = D3D12_HEAP_DESC {
        SizeInBytes: BLOCK,
        Properties: D3D12_HEAP_PROPERTIES { Type: D3D12_HEAP_TYPE_DEFAULT, ..Default::default() },
        Alignment: 0,
        Flags: D3D12_HEAP_FLAG_ALLOW_ONLY_NON_RT_DS_TEXTURES | crate::host::not_resident(),
    };
    let mut heap: Option<ID3D12Heap> = None;
    // SAFETY: plain creation.
    if let Err(e) = unsafe { device.CreateHeap(&desc, &mut heap) } {
        tracing::warn!(error = %e, "no block of texture memory");
    }
    if let Some(h) = &heap
        && let Err(e) = crate::host::resident(device, h).and_then(|()| crate::host::mapped(device))
    {
        tracing::warn!(error = %e, "a block of texture memory is not resident");
        return None;
    }
    heap
}

/// The lock a block is made under, apart from the pool's own.
static MAKING: Mutex<()> = Mutex::new(());

/// Blocks asked of the host by a thread that was cutting a piece of one
/// ([`take_room`]), the microseconds that asking took, pieces cut of a block
/// there already without asking anything, and blocks the worker brought up
/// behind the frames ([`warm`]): since the last [`making`].
static MADE_BLOCKS: AtomicU64 = AtomicU64::new(0);
static MADE_US: AtomicU64 = AtomicU64::new(0);
static TAKEN_POOLED: AtomicU64 = AtomicU64::new(0);
static WARMED: AtomicU64 = AtomicU64::new(0);

/// For the resource line: what the pool of texture blocks did since the last
/// one — the blocks a frame asked the host for and the microseconds that took,
/// the pieces cut without asking anything, and the blocks the worker made.
#[cfg_attr(not(feature = "diagnostics"), allow(dead_code))]
pub(crate) fn making() -> [u64; 4] {
    [
        MADE_BLOCKS.swap(0, Ordering::Relaxed),
        MADE_US.swap(0, Ordering::Relaxed),
        TAKEN_POOLED.swap(0, Ordering::Relaxed),
        WARMED.swap(0, Ordering::Relaxed),
    ]
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ranges_are_cut_aligned_and_join_again() {
        let mut r = Ranges::new(1024);
        assert_eq!(r.take(100, 64), Some(0));
        assert_eq!(r.take(100, 64), Some(128));
        assert_eq!(r.take(28, 4), Some(100));
        assert_eq!(r.take(2000, 4), None);
        r.give(128, 100);
        r.give(0, 100);
        assert!(!r.whole(1024));
        r.give(100, 28);
        assert!(r.whole(1024));
    }

    #[test]
    fn empty_blocks_stay_while_the_card_has_room() {
        let room = [7000 << 20, 2000 << 20, 11 << 30, 6 << 30];
        let plenty = 4 << 30;
        assert_eq!(spares(Some([100, 84, 0, 0]), true, None, false), SPARE_KEPT);
        assert_eq!(spares(Some([100, 85, 0, 0]), true, None, false), SPARE);
        assert_eq!(spares(Some([100, 10, 0, 0]), false, None, false), SPARE);
        assert_eq!(spares(None, true, None, false), SPARE);
        assert_eq!(spares(Some([100, 84, 0, 0]), true, Some(1 << 30), false), 4);
        assert_eq!(spares(Some([100, 84, 0, 0]), true, Some(512 << 20), false), SPARE);
        // The card's room is what says 4 GiB of them is to be had; a card that
        // has spilled its memory into the PC's keeps a stock, not a hoard.
        assert_eq!(spares(Some(room), true, Some(plenty), false), SPARE_KEPT);
        assert_eq!(spares(Some(room), true, Some(plenty), true), SPILL_KEPT);
        // The spill does not open the door the card's own fullness closes.
        assert_eq!(spares(Some([7000 << 20, 6245 << 20, 11 << 30, 6 << 30]), true, Some(plenty), true), SPARE);
        // And a stock is never asked of a PC with no room for it.
        assert_eq!(spares(Some(room), true, Some(500 << 20), true), SPARE);
    }

    #[test]
    fn failed_growth_is_retried_after_cooldown_without_blocking_reuse() {
        use std::cell::Cell;
        let attempts = Cell::new(0);
        let fail = || { attempts.set(attempts.get() + 1); None };
        let mut pool = Pool::new(0);
        pool.take(BLOCK / 2, 512, 0, || Some(7)).unwrap();
        let needed = Ripe { started: 0, finished: 0, ahead: 1 };
        assert!(pool.take_ripe(BLOCK, 512, 2, needed, Some(fail)).is_none());
        assert!(pool.take_ripe(BLOCK, 512, 499, needed, Some(fail)).is_none());
        assert_eq!(attempts.get(), 1);
        assert_eq!(pool.take(BLOCK / 2, 512, 500, fail).unwrap().1, 7);
        assert!(pool.take_ripe(BLOCK, 512, 502, needed, Some(fail)).is_none());
        assert_eq!(attempts.get(), 2);
    }

    #[test]
    fn retired_upload_space_can_be_reused_then_reclaimed_without_a_timer() {
        let mut pool = Pool::new(1);
        let (piece, _, _) = pool.take(BLOCK / 2, 512, 0, || Some(1u32)).unwrap();
        pool.give_ready(piece);
        let (again, block, reused) = pool.take(BLOCK / 2, 512, 0, || None).unwrap();
        assert_eq!((again.block, again.start, block, reused), (piece.block, piece.start, 1, true));
        pool.give_ready(again);
        drop(pool.maintain(0, 0));
        assert_eq!(pool.blocks(), 0);
    }

    #[test]
    fn buffers_of_up_to_four_mebibytes_are_cut_and_larger_ones_are_not() {
        assert_eq!(small_piece(1), Some(SMALL_ALIGN));
        assert_eq!(small_piece(0), Some(SMALL_ALIGN));
        assert_eq!(small_piece(SMALL_ALIGN - 1), Some(SMALL_ALIGN));
        assert_eq!(small_piece(SMALL_MOST), Some(SMALL_MOST));
        assert_eq!(small_piece(SMALL_MOST + 1), None);
        // [`staging`] makes its block through `Host::upload_buffer`: a block
        // must never be cut out of a block, or the asking would recurse.
        assert_eq!(small_piece(BLOCK), None);
    }

    #[test]
    fn a_small_piece_whose_buffer_was_retired_is_cut_again_without_a_making() {
        let mut pool: Pool<u32> = Pool::new(SMALL_KEPT);
        let made = std::cell::Cell::new(0);
        let mut make = || {
            made.set(made.get() + 1);
            Some(made.get())
        };
        let (first, _, _) = pool.take(BLOCK / 2, SMALL_ALIGN, 0, &mut make).unwrap();
        let at = first.start;
        let (_live, _, _) = pool.take(BLOCK / 2, SMALL_ALIGN, 0, &mut make).unwrap();
        assert_eq!(made.get(), 1, "both halves came from the one block");
        // A piece whose buffer went through [`crate::host::retire`] waited for
        // the submissions that could read it: it needs no quarantine of the
        // pool's own, and the next asking is served from it rather than from a
        // new 64 MiB heap.
        pool.give_at(first, 0);
        let (again, _, _) = pool.take(BLOCK / 2, SMALL_ALIGN, 0, &mut make).unwrap();
        assert_eq!(made.get(), 1, "the piece was cut again, not a block made");
        assert_eq!(again.start, at);
    }

    #[test]
    fn staging_maintenance_releases_only_empty_rested_blocks() {
        assert_eq!(staging_spares(Some(2 << 30)), 2);
        assert_eq!(staging_spares(Some(768 << 20)), 1);
        assert_eq!(staging_spares(Some((768 << 20) - 1)), 0);

        let mut pool = Pool::new(STAGING_KEPT);
        let (first, _, _) = pool.take(BLOCK / 2, 512, 0, || Some(1)).unwrap();
        let (second, _, _) = pool.take(BLOCK / 2, 512, 0, || Some(2)).unwrap();
        let (_live, _, _) = pool.take(BLOCK / 2, 512, 0, || Some(3)).unwrap();
        pool.give(first, 10);
        pool.give(second, 11);
        drop(pool.maintain(10 + REST, 0));
        assert_eq!(pool.blocks(), 2);
        drop(pool.maintain(11 + REST, 1));
        assert_eq!(pool.blocks(), 2);
        drop(pool.maintain(12 + REST, 0));
        assert_eq!(pool.blocks(), 1);
    }

    #[test]
    fn pieces_never_overlap_and_rest_before_they_are_used_again() {
        let mut pool: Pool<u32> = Pool::new(SPARE);
        let made = std::cell::Cell::new(0);
        let make = || {
            made.set(made.get() + 1);
            Some(made.get())
        };
        let mut taken: Vec<Piece> = Vec::new();
        for i in 0..500u64 {
            let (p, _, again) = pool.take(65536 * (1 + i % 7), 65536, 0, make).unwrap();
            assert!(!again);
            assert!(taken.iter().all(|q| q.block != p.block || p.start + p.len <= q.start || q.start + q.len <= p.start));
            taken.push(p);
        }
        let blocks = pool.blocks();
        assert!(blocks >= 2);
        // Given back at 10: not used again before 10 + REST.
        let first = taken[0];
        pool.give(first, 10);
        let (p, _, _) = pool.take(first.len, 65536, 10 + REST - 1, make).unwrap();
        assert_ne!((p.block, p.start), (first.block, first.start));
        let (q, _, again) = pool.take(first.len, 65536, 10 + REST, make).unwrap();
        assert_eq!((q.block, q.start, again), (first.block, first.start, true));
        // Everything back: the empty blocks past the spare ones go.
        for p in taken.drain(1..).chain([p, q]) {
            pool.give(p, 20);
        }
        assert!(pool.resting.len() > RETURNS_PER_PASS);
        let before_reclaim = pool.blocks();
        let mut released = 0;
        loop {
            let (retired, more) = pool.maintain(20 + REST, SPARE);
            assert!(retired.len() <= BLOCKS_PER_PASS);
            released += retired.len();
            if !more { break }
        }
        assert!(pool.resting.is_empty());
        assert_eq!(pool.blocks(), blocks.min(SPARE));
        assert_eq!(released, before_reclaim.saturating_sub(SPARE));
        // Too big for a block, and a block that cannot be made.
        assert!(pool.take(BLOCK, 65536, 30, make).is_none());
        let mut none: Pool<u32> = Pool::new(SPARE);
        assert!(none.take(65536, 65536, 0, || None).is_none());
    }

    #[test]
    fn pieces_come_from_blocks_older_than_the_lists_that_run() {
        let mut pool: Pool<u64> = Pool::new(SPARE_KEPT);
        let made = std::cell::Cell::new(0);
        let make = || {
            made.set(made.get() + 1);
            Some(made.get())
        };
        let at = |started, finished| Ripe { started, finished, ahead: 2 };
        let take = |pool: &mut Pool<u64>, ripe| pool.take_ripe(BLOCK / 2, 65536, 0, ripe, Some(make)).unwrap().1;
        // Nothing runs: at once, and two are made ahead, one a time.
        assert_eq!(take(&mut pool, at(0, 0)), 1);
        assert_eq!(made.get(), 2);
        assert_eq!(take(&mut pool, at(0, 0)), 1);
        assert_eq!(made.get(), 3);
        // 4 is made while submission 5 runs.
        assert_eq!(take(&mut pool, at(5, 4)), 2);
        assert_eq!(made.get(), 4);
        assert_eq!(take(&mut pool, at(5, 4)), 2);
        assert_eq!(take(&mut pool, at(6, 4)), 3);
        assert_eq!(take(&mut pool, at(6, 4)), 3);
        // None is ripe: the oldest; it is ripe once 5 has finished.
        assert_eq!(take(&mut pool, at(7, 4)), 4);
        assert_eq!(take(&mut pool, at(7, 5)), 4);
        // A whole block's worth too.
        assert_eq!(pool.take_ripe(BLOCK, 65536, 0, at(8, 7), Some(make)).unwrap().1, 5);
        // Off: the first with room, whatever its age, none ahead.
        let n = made.get();
        assert_eq!(pool.take(BLOCK / 2, 65536, 0, make).unwrap().1, 6);
        assert_eq!(made.get(), n);
        assert!(pool.take(BLOCK, 65536, 0, make).is_none());
    }

    /// A pooled texture's piece comes back when its last reference goes, not
    /// before; its staging piece begins as zeros.
    #[test]
    fn a_texture_gives_its_piece_back_when_it_goes() {
        let Some(host) = crate::host::host() else { return };
        let desc = D3D12_RESOURCE_DESC {
            Dimension: D3D12_RESOURCE_DIMENSION_TEXTURE2D,
            Width: 256,
            Height: 256,
            DepthOrArraySize: 1,
            MipLevels: 1,
            Format: windows::Win32::Graphics::Dxgi::Common::DXGI_FORMAT_R8G8B8A8_UNORM,
            SampleDesc: windows::Win32::Graphics::Dxgi::Common::DXGI_SAMPLE_DESC { Count: 1, Quality: 0 },
            ..Default::default()
        };
        // SAFETY: a valid description.
        let Some(t) = (unsafe { texture(&host.device, &desc, D3D12_RESOURCE_STATE_COMMON) }) else { return };
        assert_eq!(crate::host::references(&t), 1, "what the texture holds is no reference to it");
        let resting = || lock(&TEXTURES).resting.len();
        let before = resting();
        let other = t.clone();
        drop(t);
        assert_eq!(resting(), before);
        drop(other);
        assert_eq!(resting(), before + 1);
        // SAFETY: the piece's mapping, 4096 bytes of it ours.
        unsafe {
            let (piece, _, at, data) = staging(host, 4096, false).unwrap().unwrap();
            assert!(at.is_multiple_of(512));
            std::ptr::write_bytes(data, 0xAB, 4096);
            drop(piece);
            let (_piece, _, _, data) = staging(host, 4096, false).unwrap().unwrap();
            assert!((0..4096).all(|i| *data.add(i) == 0));
            // SAFETY: plain query.
            assert!(host.device.GetDeviceRemovedReason().is_ok());
        }
    }
}
