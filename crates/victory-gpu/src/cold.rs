//! Cold memory: write-watched blocks of the title's buffers that nothing has
//! written for a while are made read-only and left out of the kernel's
//! asking, instead of being asked about at every submission.
//!
//! Every submission asks the kernel which pages of what its lists read were
//! written (`GetWriteWatch`, [`super::ask_once`]). Its cost goes with the
//! memory asked about, not with what it finds: about 1 us a MiB on this PC
//! (one call over 1.5 GB: 1.6 ms), and in the house about 1.45 GB a frame
//! were asked to find some 10 MB written, 5.6 ms a frame of the submitting
//! thread inside `NtGetWriteWatch`, in the time the card waits for us
//! (`shadertools/gapattr.py` over a timeline: the asking was the largest part
//! of our share of the card's gaps).
//!
//! A block of 64 KiB inside a title buffer whose pages no asking has found
//! written for [`QUIET`] is *cooled*: marked [`COLD`], made read-only
//! (write-combined memory keeps its attribute), and asked about once more
//! after that, so a write that came before the protection is noted and keeps
//! it warm. From then on [`super::kernel_written`] leaves it out: nothing can
//! write it without faulting. The first write *warms* it in the fault handler
//! ([`warm_fault`]): its protection comes back and the write is made again;
//! the kernel's bit for that page is set as ever, and the block is asked about
//! from the next asking on. Writes that do not fault, the kernel's, are told
//! first ([`super::kernel_writing`], [`super::writing`]) and warm what they
//! cover; so does a change of protection the title makes, and a free or an
//! allocation forgets what was cold there. A block warmed again and again
//! waits longer each time before it is cooled again.
//!
//! Blocks inside the title's registered buffers are cooled, and outside them
//! (the windows of title memory shaders read by address) only memory the
//! title gave a GPU protection of its own (`PAGE_GRAPHICS_*`), in an
//! allocation no kernel write was ever told into: the title's general memory
//! may be written by the kernel in ways nobody tells (an overlapped read's
//! status block). `VICTORY_COLD_WINDOWS=0`: buffers alone.
//!
//! `VICTORY_COLD=1` turns it on; off by default. Measured (RTX 3080, the
//! house, in-run A/B): buffers alone +0.6 +/- 1.1 ms a frame (null); with the
//! windows too (9b4040543) the phases with it on were ~14 ms a frame SLOWER
//! (65-71 against 51-55 ms), while little more was cold: the cause is not
//! found yet (the cooler's walk over every asked block, with a buffer and a
//! protection lookup each, is the first suspect). Do not turn it on to play.
//!
//! Later, on the downtown benchmark route (3 min, RTX 3080; 16.75 fps
//! without it, six runs): the cooler retried blocks it could not cool four
//! times a second (fixed: a minute's rest), and with ~255 MB cold and some
//! 850 MB a frame no longer asked about, the run was still slower: 14.4 fps,
//! the asking 15.5 ms a frame against 9.6; with only long cold runs left
//! out, 13.2 fps and 18.7 ms. The asking grows with the protections, not
//! only the pages: a read-only block in the middle of an allocation splits
//! it into separately protected regions, and every address-space operation
//! (the asking, VirtualQuery, the title's faults and streaming) gets
//! slower. Page protection is not a way to ask less on Windows here: a dead
//! end, kept off.

use super::{BLOCK, Bits, PAGE};
use std::sync::atomic::{AtomicU64, Ordering::Relaxed};

/// Blocks read-only by [`cool`], to be warmed by the first write.
pub(super) static COLD: Bits = Bits::new();
/// Of those, the ones whose memory is write-combined.
static COLD_WC: Bits = Bits::new();
/// Blocks being warmed: a second thread's fault waits for the first's.
static WARMING: Bits = Bits::new();
/// Blocks cooled at least once since they were allocated: a fault there
/// that finds the block writable already (warmed by another thread a moment
/// before) is made again.
static EVER: Bits = Bits::new();

/// How long a block must go unwritten before it is cooled, the first time;
/// doubled for each time it was warmed again soon after.
const QUIET: std::time::Duration = std::time::Duration::from_secs(2);
/// How often the cooler looks.
const TICK: std::time::Duration = std::time::Duration::from_millis(250);
/// A kernel write told with [`kernel_write_told`] keeps its blocks warm this long.
const KERNEL_KEEP: std::time::Duration = std::time::Duration::from_secs(5);

/// Since the start: blocks cooled, warmed by a fault, warmed by a kernel write
/// or a change of protection, found written by the last asking when cooled,
/// and blocks the kernel was not asked about.
pub(crate) static COUNTS: [AtomicU64; 5] = [const { AtomicU64::new(0) }; 5];
const COOLED: usize = 0;
const BY_FAULT: usize = 1;
const BY_TELLING: usize = 2;
const CAUGHT: usize = 3;
const SKIPPED: usize = 4;

/// Whether blocks are cooled and left out of the asking (`VICTORY_COLD=1`;
/// off by default until a run shows it pays: one in-run A/B session read
/// +0.6 +/- 1.1 ms; with `VICTORY_AB` naming it, it changes with its phases).
pub(super) fn on() -> bool {
    // (The tests drive the mechanism itself.)
    if cfg!(test) {
        return true;
    }
    #[cfg(any(feature = "diagnostics", feature = "ab"))]
    if let Some(on) = crate::ab::pick("VICTORY_COLD") {
        return on;
    }
    static ON: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *ON.get_or_init(|| std::env::var_os("VICTORY_COLD").is_some_and(|v| v == "1"))
}

/// [`super::kernel_written`] skipped these blocks.
pub(super) fn skipped(blocks: usize) {
    COUNTS[SKIPPED].fetch_add(blocks as u64, Relaxed);
}

/// The protection a cooled block had and gets back.
fn writable_protection(block: usize) -> u32 {
    use windows_sys::Win32::System::Memory::{PAGE_READWRITE, PAGE_WRITECOMBINE};
    if COLD_WC.any(block, block + 1) { PAGE_READWRITE | PAGE_WRITECOMBINE } else { PAGE_READWRITE }
}

/// Makes `block` writable again if it is cold; true if it is writable now
/// (warmed here, by another thread meanwhile, or never cold).
fn warm(block: usize, count: usize) -> bool {
    use windows_sys::Win32::System::Memory::VirtualProtect;
    if COLD.take(block) {
        WARMING.set(block);
        let mut old = 0;
        // SAFETY: a committed block of title memory we made read-only.
        let ok = unsafe { VirtualProtect((block * BLOCK) as *const _, BLOCK, writable_protection(block), &mut old) } != 0;
        WARMING.clear(block);
        COUNTS[count].fetch_add(1, Relaxed);
        return ok;
    }
    let mut spins = 0u32;
    while WARMING.any(block, block + 1) {
        spins += 1;
        if spins < 64 {
            std::hint::spin_loop();
        } else {
            std::thread::yield_now();
        }
    }
    true
}

/// From the fault handler: a write fault at `at`, in block `block`. True if
/// the block was cold (or just warmed by another thread) and the write can
/// be made again.
pub(super) fn warm_fault(at: usize, block: usize) -> bool {
    if COLD.any(block, block + 1) || WARMING.any(block, block + 1) {
        return warm(block, BY_FAULT) || writable_now(at);
    }
    EVER.any(block, block + 1) && writable_now(at)
}

/// Whether `at` can be written now (read-write, write-combined or not).
fn writable_now(at: usize) -> bool {
    use windows_sys::Win32::System::Memory::{MEM_COMMIT, MEMORY_BASIC_INFORMATION, PAGE_READWRITE, VirtualQuery};
    // SAFETY: plain data filled in by the query.
    let mut info: MEMORY_BASIC_INFORMATION = unsafe { std::mem::zeroed() };
    // SAFETY: a valid out pointer of the right size.
    let n = unsafe { VirtualQuery(at as *const _, &mut info, size_of_val(&info)) };
    n != 0 && info.State == MEM_COMMIT && info.Protect & 0xff == PAGE_READWRITE
}

/// Warms the cold blocks of `[at, at + len)`, before something that does not
/// fault writes there (the kernel) or changes its protection. Taken with the
/// guards' lock, under which blocks are cooled, so none is cooled half-way.
pub(super) fn warm_range(at: usize, len: usize) {
    let (first, last) = (at / BLOCK, at.saturating_add(len.max(1)).div_ceil(BLOCK));
    if !COLD.any(first, last) && !WARMING.any(first, last) {
        return;
    }
    let _g = super::guards();
    for block in first..last {
        if COLD.any(block, block + 1) || WARMING.any(block, block + 1) {
            warm(block, BY_TELLING);
        }
    }
}

/// Recent kernel writes told by [`super::writing`] (which has no end): their
/// blocks are not cooled for [`KERNEL_KEEP`].
static KERNEL_TOLD: std::sync::Mutex<Vec<(usize, usize, std::time::Instant)>> = std::sync::Mutex::new(Vec::new());

/// Allocations (their base) a kernel write was told into: none of their
/// memory outside the title's buffers is cooled ([`cool`]'s `strict`).
static KERNEL_ALLOCS: std::sync::Mutex<Option<std::collections::HashSet<usize>>> = std::sync::Mutex::new(None);

/// The allocation `at` lies in (its base), if it is memory.
fn allocation_of(at: usize) -> Option<usize> {
    use windows_sys::Win32::System::Memory::{MEMORY_BASIC_INFORMATION, VirtualQuery};
    // SAFETY: plain data filled in by the query.
    let mut info: MEMORY_BASIC_INFORMATION = unsafe { std::mem::zeroed() };
    // SAFETY: a valid out pointer of the right size.
    (unsafe { VirtualQuery(at as *const _, &mut info, size_of_val(&info)) } != 0 && !info.AllocationBase.is_null())
        .then_some(info.AllocationBase as usize)
}

/// A kernel write into `[at, at + len)` is about to be made: its cold blocks
/// are warmed and stay out of cooling a while; its allocation's memory
/// outside buffers is never cooled.
pub(super) fn kernel_write_told(at: usize, len: usize) {
    if !EVER.any(at / BLOCK, at.saturating_add(len.max(1)).div_ceil(BLOCK)) && !on() {
        return;
    }
    if let Some(base) = allocation_of(at) {
        KERNEL_ALLOCS.lock().unwrap_or_else(|e| e.into_inner()).get_or_insert_with(Default::default).insert(base);
    }
    warm_range(at, len);
    let (first, last) = (at / BLOCK, at.saturating_add(len.max(1)).div_ceil(BLOCK));
    let mut told = KERNEL_TOLD.lock().unwrap_or_else(|e| e.into_inner());
    let now = std::time::Instant::now();
    told.retain(|t| now.duration_since(t.2) < KERNEL_KEEP);
    if told.len() < 4096 {
        told.push((first, last, now));
    }
}

/// The title freed or allocated `[first, last)` (blocks): nothing of what
/// was cooled there stands.
pub(super) fn forget(first: usize, last: usize) {
    if !EVER.any(first, last) {
        return;
    }
    let _g = super::guards();
    for bits in [&COLD, &COLD_WC, &EVER] {
        bits.clear_all(first, last);
    }
}

/// What the cooler knows of a block it cooled: how often it was warmed
/// again, and when it may be cooled next.
#[derive(Clone, Copy)]
struct Strikes {
    n: u32,
    not_before: std::time::Instant,
}

/// The cooler's books.
#[derive(Default)]
struct Cooler {
    /// Blocks cooled, to see which were warmed since.
    cold: std::collections::BTreeSet<usize>,
    strikes: std::collections::HashMap<usize, Strikes>,
    /// (when, asking number then), the last few seconds.
    askings: std::collections::VecDeque<(std::time::Instant, u64)>,
    ahead: Vec<(usize, usize)>,
    /// When the counts were last told, and what they were.
    told: Option<(std::time::Instant, [u64; 5])>,
}

/// The cooler's passes so far (its first few are told stage by stage).
static TICKS: AtomicU64 = AtomicU64::new(0);

/// Starts the cooler once (from the first submission's asking).
pub(super) fn start() {
    static STARTED: std::sync::Once = std::sync::Once::new();
    if !on() {
        return;
    }
    STARTED.call_once(|| {
        let spawned = std::thread::Builder::new().name("victory-cold".into()).spawn(|| {
            let mut c = Cooler::default();
            loop {
                std::thread::sleep(TICK);
                let _ = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| c.tick()));
            }
        });
        if let Err(e) = spawned {
            tracing::warn!(error = %e, "no thread for cold memory: nothing is cooled");
        }
    });
}

impl Cooler {
    fn tick(&mut self) {
        let now = std::time::Instant::now();
        self.tell(now);
        // Blocks warmed since the last look: struck, and kept warm longer.
        let warmed: Vec<usize> = self.cold.iter().copied().filter(|&b| !COLD.any(b, b + 1)).collect();
        for block in warmed {
            self.cold.remove(&block);
            let s = self.strikes.entry(block).or_insert(Strikes { n: 0, not_before: now });
            s.n = (s.n + 1).min(8);
            s.not_before = now + QUIET * (1 << s.n);
        }
        if !on() {
            // Off (or an A/B phase without it): everything warm again.
            let all: Vec<usize> = std::mem::take(&mut self.cold).into_iter().collect();
            for block in all {
                if COLD.any(block, block + 1) {
                    let _g = super::guards();
                    warm(block, BY_TELLING);
                }
            }
            return;
        }
        let asked = super::ASKED.load(Relaxed);
        self.askings.push_back((now, asked));
        while self.askings.len() > 2 && now.duration_since(self.askings[1].0) >= QUIET {
            self.askings.pop_front();
        }
        let Some(&(when, quiet_since)) = self.askings.front() else { return };
        if now.duration_since(when) < QUIET || quiet_since == 0 {
            return;
        }
        let stage = std::time::Instant::now();
        let say = |what: &str, extra: String| {
            let ms = stage.elapsed().as_secs_f64() * 1000.0;
            if ms > 20.0 || TICKS.load(Relaxed) < 6 {
                tracing::info!("cold memory: the cooler's pass: {what} at {ms:.1} ms {extra}");
            }
        };
        TICKS.fetch_add(1, Relaxed);
        super::ahead_snapshot_into(&mut self.ahead);
        say("asked ranges taken", format!("({} ranges)", self.ahead.len()));
        let told: Vec<(usize, usize)> = {
            let told = KERNEL_TOLD.lock().unwrap_or_else(|e| e.into_inner());
            told.iter().filter(|t| now.duration_since(t.2) < KERNEL_KEEP).map(|t| (t.0, t.1)).collect()
        };
        say("kernel writes told taken", String::new());
        let mut runs: Vec<(usize, usize)> = Vec::new();
        for &(first, last) in &self.ahead.clone() {
            let mut block = first;
            while block < last {
                let ok = !COLD.any(block, block + 1)
                    && !super::PROTECTED.any(block, block + 1)
                    && !super::WRITTEN_EPOCHS.any_after(block, block + 1, quiet_since)
                    && self.strikes.get(&block).is_none_or(|s| now >= s.not_before)
                    && !told.iter().any(|&(a, b)| a <= block && block < b);
                if ok {
                    match runs.last_mut() {
                        Some(r) if r.1 == block => r.1 += 1,
                        _ => runs.push((block, block + 1)),
                    }
                }
                block += 1;
            }
        }
        say("candidates found", format!("({} runs, {} blocks)", runs.len(), runs.iter().map(|r| r.1 - r.0).sum::<usize>()));
        for (first, last) in runs {
            if super::owned(first * BLOCK / PAGE, last * BLOCK / PAGE) {
                continue;
            }
            // Inside the title's buffers, a buffer at a time; outside them,
            // memory the title gave a GPU protection ([`windows`]), a run of
            // such blocks at a time, strictly ([`cool`]).
            let mut at = first;
            while at < last {
                let Some((start, len)) = crate::shadow::in_buffer((at * BLOCK) as u64, BLOCK as u64) else {
                    if windows() {
                        let from = at;
                        while at < last
                            && crate::shadow::in_buffer((at * BLOCK) as u64, BLOCK as u64).is_none()
                            && crate::shadow::gpu_intended((at * BLOCK) as u64, BLOCK as u64)
                        {
                            at += 1;
                        }
                        if from < at {
                            say("cooling a window run", format!("({} blocks at {:#x})", at - from, from * BLOCK));
                            let cooled = cool(from, at, true);
                            self.left(from, at, &cooled, now);
                            for (a, b) in cooled {
                                self.cold.extend(a..b);
                            }
                            continue;
                        }
                    }
                    at += 1;
                    continue;
                };
                // Whole blocks of that buffer only.
                let from = (start as usize).div_ceil(BLOCK).max(at);
                let to = ((start + len) as usize / BLOCK).min(last);
                if from < to {
                    say("cooling a buffer run", format!("({} blocks at {:#x})", to - from, from * BLOCK));
                    let cooled = cool(from, to, false);
                    self.left(from, to, &cooled, now);
                    for (a, b) in cooled {
                        self.cold.extend(a..b);
                    }
                }
                at = to.max(at + 1);
            }
        }
    }
}

/// Whether memory outside the title's buffers is cooled too: what the title
/// gave a GPU protection of its own, in allocations no kernel write was told
/// into (`VICTORY_COLD_WINDOWS=0`: buffers alone).
fn windows() -> bool {
    static ON: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *ON.get_or_init(|| std::env::var_os("VICTORY_COLD_WINDOWS").is_none_or(|v| v != "0"))
}

/// Cools the blocks `[first, last)` where their memory allows it (committed,
/// private, read-write, no kernel write under way; `strict`: and in an
/// allocation no kernel write was ever told into): makes them read-only,
/// asks the kernel once more and notes what it found, and leaves cold those
/// it found unwritten. The runs left cold.
pub(super) fn cool(first: usize, last: usize, strict: bool) -> Vec<(usize, usize)> {
    use windows_sys::Win32::System::Memory::{
        MEM_COMMIT, MEM_PRIVATE, MEMORY_BASIC_INFORMATION, PAGE_READONLY, PAGE_READWRITE, PAGE_WRITECOMBINE,
        VirtualProtect, VirtualQuery,
    };
    let mut cooled = Vec::new();
    let mut block = first;
    while block < last {
        // SAFETY: plain data filled in by the query.
        let mut info: MEMORY_BASIC_INFORMATION = unsafe { std::mem::zeroed() };
        // SAFETY: a valid out pointer of the right size.
        if unsafe { VirtualQuery((block * BLOCK) as *const _, &mut info, size_of_val(&info)) } == 0 {
            break;
        }
        // (The region holds `block`'s first byte; whole blocks of it alone.)
        let to = ((info.BaseAddress as usize + info.RegionSize) / BLOCK).min(last);
        if to <= block {
            block += 1;
            continue;
        }
        let wc = info.Protect == PAGE_READWRITE | PAGE_WRITECOMBINE;
        let plain = info.Protect == PAGE_READWRITE;
        if info.State != MEM_COMMIT || info.Type != MEM_PRIVATE || !(plain || wc) {
            static SAID: AtomicU64 = AtomicU64::new(0);
            if SAID.fetch_add(1, Relaxed) < 12 {
                tracing::info!(
                    at = format_args!("{:#x}", block * BLOCK),
                    blocks = to - block,
                    state = format_args!("{:#x}", info.State),
                    kind = format_args!("{:#x}", info.Type),
                    protect = format_args!("{:#x}", info.Protect),
                    "cold memory: not cooled: not committed private read-write memory"
                );
            }
            block = to;
            continue;
        }
        if strict
            && KERNEL_ALLOCS
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .as_ref()
                .is_some_and(|k| k.contains(&(info.AllocationBase as usize)))
        {
            block = to;
            continue;
        }
        let (a, b) = (block, to);
        block = to;
        // The asking of these pages is ours alone meanwhile.
        let _held = super::Asking::hold(a * BLOCK / PAGE, b * BLOCK / PAGE);
        {
            let g = super::guards();
            if g.kernel.iter().any(|&(f, l)| f < b && a < l) {
                continue;
            }
            for blk in a..b {
                if wc {
                    COLD_WC.set(blk);
                } else {
                    COLD_WC.clear(blk);
                }
                EVER.set(blk);
                COLD.set(blk);
            }
            let mut old = 0;
            // SAFETY: committed private memory of the title's, read-write;
            // writes to it fault into the handler, which warms it.
            let protect = PAGE_READONLY | if wc { PAGE_WRITECOMBINE } else { 0 };
            if unsafe { VirtualProtect((a * BLOCK) as *const _, (b - a) * BLOCK, protect, &mut old) } == 0 {
                COLD.clear_all(a, b);
                continue;
            }
            drop(g);
        }
        // What was written before the protection: noted, and its blocks
        // warm again. (`kernel_written_raw`: these blocks are marked cold.)
        let Some(pages) = super::kernel_written_raw(a * BLOCK / PAGE, b * BLOCK / PAGE) else {
            let _g = super::guards();
            for blk in a..b {
                warm(blk, CAUGHT);
            }
            continue;
        };
        if !pages.is_empty() {
            let mut j = super::journal_mut();
            let now = super::next_asking();
            for &(page, parts) in &pages {
                j.note(page, parts, now);
            }
            drop(j);
            let _g = super::guards();
            for &(page, _) in &pages {
                warm(page * PAGE / BLOCK, CAUGHT);
            }
        }
        // The runs still cold.
        let mut s = None;
        for blk in a..=b {
            let cold = blk < b && COLD.any(blk, blk + 1);
            match (cold, s) {
                (true, None) => s = Some(blk),
                (false, Some(start)) => {
                    cooled.push((start, blk));
                    COUNTS[COOLED].fetch_add((blk - start) as u64, Relaxed);
                    s = None;
                }
                _ => {}
            }
        }
    }
    cooled
}

impl Cooler {
    /// Blocks of `[first, last)` a cooling left warm (not memory that can
    /// be, a write before the protection, a kernel write under way) are not
    /// tried again for a minute: each try asks Windows about the memory and
    /// may wait for the asking and the guards' lock, which the submitting
    /// thread needs (tried four times a second, the downtown route ran 15 %
    /// slower).
    fn left(&mut self, first: usize, last: usize, cooled: &[(usize, usize)], now: std::time::Instant) {
        const AGAIN: std::time::Duration = std::time::Duration::from_secs(60);
        for block in first..last {
            if !cooled.iter().any(|&(a, b)| a <= block && block < b) {
                let s = self.strikes.entry(block).or_insert(Strikes { n: 0, not_before: now });
                s.not_before = s.not_before.max(now + AGAIN);
            }
        }
    }

    /// Every five seconds: what was cooled and warmed, per second.
    fn tell(&mut self, now: std::time::Instant) {
        let counts: [u64; 5] = std::array::from_fn(|i| COUNTS[i].load(Relaxed));
        let Some((then, before)) = self.told else {
            self.told = Some((now, counts));
            return;
        };
        let secs = now.duration_since(then).as_secs_f64();
        if secs < 5.0 {
            return;
        }
        self.told = Some((now, counts));
        let d: [f64; 5] = std::array::from_fn(|i| (counts[i] - before[i]) as f64 / secs);
        tracing::info!(
            "cold memory (VICTORY_COLD) per second: {:.0} MB not asked about, {:.0} blocks cooled, {:.0} warmed by a write,              {:.0} by a kernel write or a change of protection, {:.0} found written when cooled; {} MB cold now",
            d[SKIPPED] * BLOCK as f64 / f64::from(1 << 20),
            d[COOLED],
            d[BY_FAULT],
            d[BY_TELLING],
            d[CAUGHT],
            (self.cold.len() * BLOCK) >> 20
        );
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use windows_sys::Win32::System::Memory::{
        MEM_COMMIT, MEM_RELEASE, MEM_RESERVE, MEMORY_BASIC_INFORMATION, PAGE_READONLY, PAGE_READWRITE,
        PAGE_WRITECOMBINE, VirtualAlloc, VirtualFree, VirtualQuery,
    };
    const MEM_WRITE_WATCH: u32 = 0x20_0000;

    /// Write-watched title-like memory of `blocks` blocks, block-aligned, its
    /// bits read once; and its first block.
    fn memory(blocks: usize, protect: u32) -> (usize, usize) {
        // SAFETY: a fresh allocation, freed by the test.
        let p = unsafe {
            VirtualAlloc(std::ptr::null(), blocks * BLOCK, MEM_RESERVE | MEM_COMMIT | MEM_WRITE_WATCH, protect)
        } as usize;
        assert_ne!(p, 0);
        assert_eq!(p % BLOCK, 0);
        let first = p / BLOCK;
        let _held = crate::watch::Asking::hold(first * BLOCK / PAGE, (first + blocks) * BLOCK / PAGE);
        crate::watch::kernel_written_raw(first * BLOCK / PAGE, (first + blocks) * BLOCK / PAGE).expect("watched");
        (p, first)
    }

    fn protection(at: usize) -> u32 {
        // SAFETY: plain data filled in by the query.
        let mut info: MEMORY_BASIC_INFORMATION = unsafe { std::mem::zeroed() };
        // SAFETY: a valid out pointer.
        assert_ne!(unsafe { VirtualQuery(at as *const _, &mut info, size_of_val(&info)) }, 0);
        info.Protect
    }

    fn asked(first: usize, last: usize) -> Vec<usize> {
        let _held = crate::watch::Asking::hold(first * BLOCK / PAGE, last * BLOCK / PAGE);
        let pages = crate::watch::kernel_written(first * BLOCK / PAGE, last * BLOCK / PAGE).expect("watched");
        pages.into_iter().map(|(page, _)| page * PAGE / BLOCK).collect()
    }

    fn free(p: usize, blocks: usize) {
        crate::watch::title_memory_freed(p, blocks * BLOCK);
        // SAFETY: the allocation made by `memory`.
        unsafe { VirtualFree(p as *mut _, 0, MEM_RELEASE) };
    }

    /// Cooled blocks are read-only and not asked about; a write to one faults
    /// it back to read-write, the write lands, and the next asking finds it
    /// (and only it).
    #[test]
    fn a_cold_block_written_is_warm_again_and_its_write_found() {
        let _one = crate::watch::one_view_test();
        crate::watch::install();
        let (p, b) = memory(4, PAGE_READWRITE);
        assert_eq!(cool(b, b + 4, false), [(b, b + 4)]);
        assert_eq!(protection(p), PAGE_READONLY);
        // (A short cold run is asked with its neighbours, and finds nothing.)
        assert!(asked(b, b + 4).is_empty());
        // SAFETY: committed memory of ours; the handler warms the block.
        unsafe { ((p + BLOCK + 100) as *mut u32).write_volatile(0x5eed) };
        // SAFETY: as above.
        assert_eq!(unsafe { ((p + BLOCK + 100) as *const u32).read_volatile() }, 0x5eed);
        assert!(!COLD.any(b + 1, b + 2) && COLD.any(b, b + 1) && COLD.any(b + 2, b + 4));
        assert_eq!(protection(p + BLOCK), PAGE_READWRITE);
        assert_eq!(protection(p), PAGE_READONLY);
        assert_eq!(asked(b, b + 4), [b + 1]);
        assert!(asked(b, b + 4).is_empty(), "the kernel's bit was read and reset");
        free(p, 4);
        assert!(!COLD.any(b, b + 4) && !EVER.any(b, b + 4));
    }

    /// A write made after the last asking and before the protection is found
    /// by the asking that cooling makes, noted, and keeps its block warm.
    #[test]
    fn a_write_just_before_cooling_is_noted_and_keeps_its_block_warm() {
        let _one = crate::watch::one_view_test();
        crate::watch::install();
        let (p, b) = memory(3, PAGE_READWRITE);
        let before = crate::watch::ASKED.load(Relaxed);
        // SAFETY: committed memory of ours, not cooled yet.
        unsafe { ((p + 2 * BLOCK + 8) as *mut u8).write_volatile(7) };
        assert_eq!(cool(b, b + 3, false), [(b, b + 2)]);
        assert!(!COLD.any(b + 2, b + 3));
        assert_eq!(protection(p + 2 * BLOCK), PAGE_READWRITE);
        assert!(crate::watch::WRITTEN_EPOCHS.any_after(b + 2, b + 3, before), "noted in the journal");
        assert!(!crate::watch::WRITTEN_EPOCHS.any_after(b, b + 2, before));
        free(p, 3);
    }

    /// The kernel does not fault: a read from a file into a cold block fails
    /// unless told first ([`crate::watch::kernel_writing`]), which warms it.
    #[test]
    fn a_file_read_into_cold_memory_works_when_told() {
        use std::io::Write;
        #[link(name = "kernel32")]
        unsafe extern "system" {
            fn ReadFile(file: *mut std::ffi::c_void, buffer: *mut u8, len: u32, read: *mut u32, overlapped: *mut std::ffi::c_void) -> i32;
        }
        let _one = crate::watch::one_view_test();
        crate::watch::install();
        let path = std::env::temp_dir().join(format!("victory-cold-{}.bin", std::process::id()));
        std::fs::File::create(&path).unwrap().write_all(&[0xabu8; 4096]).unwrap();
        let read_into = |at: usize| -> bool {
            use std::os::windows::io::AsRawHandle;
            let f = std::fs::File::open(&path).unwrap();
            let mut n = 0u32;
            // SAFETY: a file of ours and 4 KiB at `at`.
            unsafe { ReadFile(f.as_raw_handle() as _, at as *mut u8, 4096, &mut n, std::ptr::null_mut()) != 0 && n == 4096 }
        };
        let (p, b) = memory(2, PAGE_READWRITE);
        assert_eq!(cool(b, b + 2, false), [(b, b + 2)]);
        // Untold: the kernel refuses to write a read-only page.
        assert!(!read_into(p), "a kernel write into a cold block fails untold");
        assert!(COLD.any(b, b + 1));
        // Told: warm first, and the read lands.
        let told = crate::watch::kernel_writing(p + BLOCK, 4096);
        assert!(read_into(p + BLOCK));
        drop(told);
        // SAFETY: committed memory of ours.
        assert_eq!(unsafe { ((p + BLOCK) as *const u8).read_volatile() }, 0xab);
        assert!(!COLD.any(b + 1, b + 2) && COLD.any(b, b + 1));
        assert_eq!(asked(b, b + 2), [b + 1]);
        free(p, 2);
        let _ = std::fs::remove_file(&path);
    }

    /// Threads writing one cold block at once all go on, and every write lands.
    #[test]
    fn many_threads_faulting_on_one_cold_block_all_go_on() {
        let _one = crate::watch::one_view_test();
        crate::watch::install();
        let (p, b) = memory(1, PAGE_READWRITE);
        for round in 0..20u32 {
            assert_eq!(cool(b, b + 1, false), [(b, b + 1)], "round {round}");
            let start = std::sync::Barrier::new(8);
            std::thread::scope(|s| {
                for t in 0..8usize {
                    let start = &start;
                    s.spawn(move || {
                        start.wait();
                        // SAFETY: committed memory of ours, each thread its own word.
                        unsafe { ((p + t * 64) as *mut u32).write_volatile(round * 100 + t as u32) };
                    });
                }
            });
            for t in 0..8usize {
                // SAFETY: as above.
                assert_eq!(unsafe { ((p + t * 64) as *const u32).read_volatile() }, round * 100 + t as u32);
            }
            assert_eq!(asked(b, b + 1), [b]);
        }
        free(p, 1);
    }

    /// Write-combined memory is cooled and warmed with its attribute.
    #[test]
    fn write_combined_memory_keeps_its_attribute() {
        let _one = crate::watch::one_view_test();
        crate::watch::install();
        let (p, b) = memory(1, PAGE_READWRITE | PAGE_WRITECOMBINE);
        assert_eq!(cool(b, b + 1, false), [(b, b + 1)]);
        assert_eq!(protection(p), PAGE_READONLY | PAGE_WRITECOMBINE);
        // SAFETY: committed memory of ours.
        unsafe { (p as *mut u64).write_volatile(42) };
        assert_eq!(protection(p), PAGE_READWRITE | PAGE_WRITECOMBINE);
        assert_eq!(asked(b, b + 1), [b]);
        free(p, 1);
    }

    /// Outside buffers (`strict`), an allocation a kernel write was told into
    /// is never cooled; GPU-protected memory is told from the rest.
    #[test]
    fn strict_cooling_leaves_allocations_the_kernel_wrote_alone() {
        let _one = crate::watch::one_view_test();
        crate::watch::install();
        let (p, b) = memory(2, PAGE_READWRITE);
        let (q, c) = memory(1, PAGE_READWRITE);
        drop(crate::watch::kernel_writing(p, 16));
        assert!(cool(b, b + 2, true).is_empty(), "a kernel write was told into it");
        assert_eq!(cool(c, c + 1, true), [(c, c + 1)]);
        assert_eq!(cool(b, b + 2, false), [(b, b + 2)], "buffers are cooled all the same");
        crate::shadow::title_memory_protection(q, BLOCK, PAGE_READWRITE | 0x2000);
        assert!(crate::shadow::gpu_intended(q as u64, BLOCK as u64));
        crate::shadow::title_memory_protection(q, BLOCK, PAGE_READWRITE);
        assert!(!crate::shadow::gpu_intended(q as u64, BLOCK as u64));
        free(p, 2);
        free(q, 1);
    }

    /// A change of protection the title makes finds its memory as it left it.
    #[test]
    fn the_titles_change_of_protection_warms_first() {
        let _one = crate::watch::one_view_test();
        crate::watch::install();
        let (p, b) = memory(2, PAGE_READWRITE);
        assert_eq!(cool(b, b + 2, false), [(b, b + 2)]);
        crate::watch::title_memory_protecting(p, BLOCK);
        assert_eq!(protection(p), PAGE_READWRITE);
        assert!(!COLD.any(b, b + 1) && COLD.any(b + 1, b + 2));
        free(p, 2);
    }
}
