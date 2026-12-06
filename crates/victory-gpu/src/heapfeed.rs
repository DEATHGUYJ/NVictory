//! The title's statements that a range of its graphics heap is written
//! (`VICTORY_HEAP_FEED=1`): the hooks of `apps/victory` `heap_events` turn
//! the title's own calls (its cache write-backs, its frame heaps' flip, the
//! enqueues of its command lists with their transient pages, its material
//! constants and record pool writers, its views' instance lists) into byte
//! ranges of title memory and tell them here.
//!
//! Ported from gamingwithhomie/larp (`crates/larp-gpu/src/heapfeed.rs`,
//! GPL-3.0-or-later), which keeps the heap as one buffer in the card's
//! memory fed from these ranges alone: no write watch, no compare, nothing
//! fetched back. The heap is the title's 174 MB constants buffer (our
//! `VICTORY_GPU_PULL` copies up 60 MB of it a frame in ~600 pieces on the
//! downtown route, and with it in place, `VICTORY_PORT_CONSTANTS=1`, the
//! card's gaps fell from 18.9 to 5.9 ms a frame).
//!
//! This first part hears only: per announcement kind, how many ranges and
//! bytes a flip; and with `VICTORY_HEAP_CHECK=1`, a model of the heap as the
//! announcements carried it, compared with title memory at each flip, so
//! that a CPU write no announcement carried shows (by the heap's named
//! parts). Nothing the layer sends to the card changes.

use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Mutex, OnceLock};

/// What the title's announcement was.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Event {
    /// A cache write-back of cached heap memory.
    WriteBack,
    /// The frame heaps' flip: what was allocated after the write-back job.
    Flip,
    /// A transient page released.
    TransientRelease,
    /// A kept transient page at a kick, up to its cursor.
    TransientKick,
    /// A transient page its context retired and still holds, at the enqueue
    /// of lists that read it.
    TransientRetired,
    /// The material constants pool.
    Material,
    /// The record pool.
    RecordPool,
    /// The instance lists a view's finish job fills (frame heap 5).
    InstanceLists,
    /// A write of the layer's own into title memory.
    Layer,
}

const EVENTS: usize = 9;

const NAMES: [&str; EVENTS] = [
    "write-backs",
    "flips",
    "transient releases",
    "transient kicks",
    "retired transient pages",
    "material constants",
    "record pool",
    "instance lists",
    "writes of ours",
];

/// A named part of the heap's title memory, `[from, to)`.
#[derive(Clone, Copy, Debug)]
pub struct Region {
    pub name: &'static str,
    pub from: usize,
    pub to: usize,
}

/// `VICTORY_HEAP_FEED=1`: the title's announcements are hooked and heard.
pub fn asked() -> bool {
    static ON: OnceLock<bool> = OnceLock::new();
    *ON.get_or_init(|| {
        std::env::var_os("VICTORY_HEAP_FEED").is_some_and(|v| v != "0") || check_on()
    })
}

/// `VICTORY_HEAP_CHECK=1`: the model and its compare at each flip (slow:
/// the whole heap is read a flip).
pub fn check_on() -> bool {
    static ON: OnceLock<bool> = OnceLock::new();
    *ON.get_or_init(|| std::env::var_os("VICTORY_HEAP_CHECK").is_some_and(|v| v == "1"))
}

static HOOKED: AtomicBool = AtomicBool::new(false);

/// `VICTORY_HEAP_FEED=1`: the heap's copy is brought up to date from the
/// announcements alone (`crate::shadow`'s update of the fed span), the write
/// watch not asked there. (The check alone only hears.)
pub fn feeding() -> bool {
    static ON: OnceLock<bool> = OnceLock::new();
    *ON.get_or_init(|| std::env::var_os("VICTORY_HEAP_FEED").is_some_and(|v| v != "0"))
}

/// The heap's span as the last flip told it, `[SPAN[0], SPAN[1])`: its named
/// parts and the transient pool (0, 0 before the first flip).
static SPAN: [std::sync::atomic::AtomicUsize; 2] = [const { std::sync::atomic::AtomicUsize::new(0) }; 2];

/// The ranges announced since the copy last took them; `lost`: more came
/// than are kept, or none was taken yet, so the whole span goes up once.
struct Pending {
    ranges: Vec<(usize, usize)>,
    lost: bool,
}

static PENDING: Mutex<Pending> = Mutex::new(Pending { ranges: Vec::new(), lost: true });
static HAS_PENDING: AtomicBool = AtomicBool::new(true);
/// The most ranges kept between two takings.
const PENDING_MOST: usize = 1 << 20;

/// The fed span `[from, to)` once the hooks are in, the heap is fed and a
/// flip told it.
pub(crate) fn span() -> Option<(usize, usize)> {
    if !feeding() || !on() {
        return None;
    }
    let (a, b) = (SPAN[0].load(Ordering::Acquire), SPAN[1].load(Ordering::Acquire));
    (a != 0 && b > a).then_some((a, b))
}

thread_local! {
    /// Whether this thread is taking the announcements into the copy now.
    static TAKING: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
}

/// Pulls noted ([`pulled`]) since the last line: bytes through the
/// announcements, bytes otherwise (the write watch's) of the fed copy.
static PULLS: [AtomicU64; 2] = [const { AtomicU64::new(0) }; 2];

/// `f` with this thread marked as taking the announcements.
pub(crate) fn taking<T>(f: impl FnOnce() -> T) -> T {
    TAKING.with(|t| t.set(true));
    let out = f();
    TAKING.with(|t| t.set(false));
    out
}

/// A copy noted `bytes` for the card to pull of title memory at `at`.
pub(crate) fn pulled(at: usize, bytes: usize) {
    let Some((lo, hi)) = span() else { return };
    if at >= hi || at + bytes <= lo {
        return;
    }
    let by_feed = TAKING.with(|t| t.get());
    PULLS[usize::from(!by_feed)].fetch_add(bytes as u64, Ordering::Relaxed);
}

/// Whether ranges were announced since the copy last took them.
pub(crate) fn has_pending() -> bool {
    HAS_PENDING.load(Ordering::Acquire)
}

/// The ranges announced since the last taking, in order and joined where
/// they touch, cut to `[from, to)`; or the whole of it when they were lost.
pub(crate) fn take_pending(from: usize, to: usize) -> Vec<(usize, usize)> {
    let mut pending = PENDING.lock().unwrap_or_else(|e| e.into_inner());
    HAS_PENDING.store(false, Ordering::Release);
    let lost = std::mem::take(&mut pending.lost);
    let mut ranges = std::mem::take(&mut pending.ranges);
    drop(pending);
    if lost {
        count(LOST, 1);
        return vec![(from, to)];
    }
    ranges.retain_mut(|r| {
        *r = (r.0.max(from), r.1.min(to));
        r.0 < r.1
    });
    ranges.sort_unstable();
    let mut joined: Vec<(usize, usize)> = Vec::with_capacity(ranges.len());
    for (a, b) in ranges {
        match joined.last_mut() {
            Some(last) if a <= last.1 => last.1 = last.1.max(b),
            _ => joined.push((a, b)),
        }
    }
    count(TAKEN, joined.len() as u64);
    count(TAKEN + 1, joined.iter().map(|r| (r.1 - r.0) as u64).sum());
    joined
}

/// Announced ranges the copy could not take yet (shaders are writing them):
/// pending again, for the next taking.
pub(crate) fn again(ranges: &[(usize, usize)]) {
    if ranges.is_empty() {
        return;
    }
    let mut pending = PENDING.lock().unwrap_or_else(|e| e.into_inner());
    if !pending.lost {
        pending.ranges.extend_from_slice(ranges);
    }
    HAS_PENDING.store(true, Ordering::Release);
}

/// `[from, to)` without the ranges in `skip` (sorted and apart).
pub(crate) fn without(from: usize, to: usize, skip: &[(usize, usize)]) -> Vec<(usize, usize)> {
    outside(from, to, skip)
}

/// The title-side hooks are all in: announcements will come.
pub fn hooked() {
    HOOKED.store(true, Ordering::Release);
}

/// Whether the hooks are in (else a hook has nothing to tell).
pub fn on() -> bool {
    HOOKED.load(Ordering::Acquire)
}

/// Per [`Event`]: ranges and bytes, since the last line; then ranges in the
/// card's own memory passed over and their bytes.
/// Then ranges and bytes the copy took ([`take_pending`]), and the takings
/// that went up whole.
static COUNTS: [AtomicU64; 2 * EVENTS + 5] = [const { AtomicU64::new(0) }; 2 * EVENTS + 5];
const REFUSED: usize = 2 * EVENTS;
const TAKEN: usize = 2 * EVENTS + 2;
const LOST: usize = 2 * EVENTS + 4;

fn count(at: usize, n: u64) {
    COUNTS[at].fetch_add(n, Ordering::Relaxed);
}

/// The ranges the card alone writes (frame heap 4's buffers), sorted and
/// apart: read by every announcement, written once a flip.
static CARDS_OWN: std::sync::RwLock<Vec<(usize, usize)>> = std::sync::RwLock::new(Vec::new());

/// The heap's parts as the last flip told them.
struct Layout {
    regions: Vec<Region>,
    transient: (usize, usize),
    /// With the check: the span the model covers and the model.
    model: Option<(usize, Vec<u8>)>,
    /// With the check: runs `[from, to)` that differed at the flip
    /// numbered with them, followed until an announcement covers them.
    follow: std::collections::BTreeMap<usize, (usize, u64)>,
}

static LAYOUT: Mutex<Layout> =
    Mutex::new(Layout { regions: Vec::new(), transient: (0, 0), model: None, follow: std::collections::BTreeMap::new() });

fn layout() -> std::sync::MutexGuard<'static, Layout> {
    LAYOUT.lock().unwrap_or_else(|e| e.into_inner())
}

/// `[from, to)` without the ranges in `skip` (sorted and apart), in order.
fn outside(from: usize, to: usize, skip: &[(usize, usize)]) -> Vec<(usize, usize)> {
    let mut out = Vec::new();
    let mut at = from;
    for &(a, b) in skip.iter().filter(|&&(a, b)| a < to && b > from) {
        if a > at {
            out.push((at, a));
        }
        at = at.max(b);
    }
    if at < to {
        out.push((at, to));
    }
    out
}

/// Title memory `[from, to)` into `into` (zeros where it cannot be read).
fn take(from: usize, into: &mut [u8]) {
    if !crate::host::read_into(from as *const u8, into) {
        into.fill(0);
    }
}

/// These bytes of title memory, `[address, address + len)`, are final now
/// (`event`: what the title's announcement was). Called from any title
/// thread.
pub fn written(address: usize, len: usize, event: Event) {
    if len == 0 || !on() {
        return;
    }
    let end = address.saturating_add(len);
    let pieces = outside(address, end, &CARDS_OWN.read().unwrap_or_else(|e| e.into_inner()));
    let kept: usize = pieces.iter().map(|&(a, b)| b - a).sum();
    count(2 * event as usize, 1);
    count(2 * event as usize + 1, kept as u64);
    if kept < len {
        count(REFUSED, 1);
        count(REFUSED + 1, (len - kept) as u64);
    }
    if feeding() && !pieces.is_empty() {
        let mut pending = PENDING.lock().unwrap_or_else(|e| e.into_inner());
        if pending.ranges.len() + pieces.len() > PENDING_MOST {
            pending.ranges.clear();
            pending.lost = true;
        } else if !pending.lost {
            pending.ranges.extend_from_slice(&pieces);
        }
        HAS_PENDING.store(true, Ordering::Release);
    }
    // The model and the followed runs exist with the check alone.
    if !check_on() {
        return;
    }
    let mut layout = layout();
    if !layout.follow.is_empty() {
        for &(a, b) in &pieces {
            cover(&mut layout.follow, a, b);
        }
    }
    if let Some((start, model)) = &mut layout.model {
        let start = *start;
        let stop = start + model.len();
        for (a, b) in pieces {
            let (a, b) = (a.max(start), b.min(stop));
            if a < b {
                take(a, &mut model[a - start..b - start]);
            }
        }
    }
}

/// The followed runs (apart, by their start) that `[a, b)` covers in part
/// or whole lose those bytes (counted once a run).
fn cover(follow: &mut std::collections::BTreeMap<usize, (usize, u64)>, a: usize, b: usize) {
    let hit: Vec<(usize, usize, u64)> =
        follow.range(..b).rev().take_while(|(_, v)| v.0 > a).map(|(&s, &(e, f))| (s, e, f)).collect();
    for (s, e, f) in hit {
        follow.remove(&s);
        CHECKED[3].fetch_add(1, Ordering::Relaxed);
        if s < a {
            follow.insert(s, (a, f));
        }
        if e > b {
            follow.insert(b, (e, f));
        }
    }
}

/// The set of title ranges `[from, to)` the card alone writes is now
/// `ranges` (told at each flip).
pub fn cards_own(ranges: &[(usize, usize)]) {
    let mut own: Vec<(usize, usize)> = ranges.iter().copied().filter(|&(a, b)| a < b).collect();
    own.sort_unstable();
    let mut joined: Vec<(usize, usize)> = Vec::with_capacity(own.len());
    for (a, b) in own {
        match joined.last_mut() {
            Some(last) if a <= last.1 => last.1 = last.1.max(b),
            _ => joined.push((a, b)),
        }
    }
    *CARDS_OWN.write().unwrap_or_else(|e| e.into_inner()) = joined;
}

/// The heap's named parts are now `named` (told at each flip).
pub fn regions(named: &[Region]) {
    let mut layout = layout();
    if layout.regions.len() != named.len() || layout.regions.iter().zip(named).any(|(a, b)| (a.from, a.to) != (b.from, b.to)) {
        layout.regions = named.to_vec();
    }
}

/// The title's transient pool is `[range.0, range.1)` of title memory: the
/// check leaves it out (its pages of contexts still recording differ
/// rightly).
pub fn transient_pool(range: (usize, usize)) {
    let mut layout = layout();
    layout.transient = range;
    let lo = layout.regions.iter().map(|r| r.from).chain((range.0 != 0).then_some(range.0)).min().unwrap_or(0);
    let hi = layout.regions.iter().map(|r| r.to).chain((range.0 != 0).then_some(range.1)).max().unwrap_or(0);
    if (lo, hi) != (SPAN[0].load(Ordering::Relaxed), SPAN[1].load(Ordering::Relaxed)) {
        tracing::info!("heap feed: the heap's span is {lo:#x}..{hi:#x} (its named parts and the transient pool {:#x}..{:#x})", range.0, range.1);
    }
    SPAN[0].store(lo, Ordering::Release);
    SPAN[1].store(hi, Ordering::Release);
}

static FLIPS: AtomicU64 = AtomicU64::new(0);
/// Flips a line.
const FLIPS_PER_LINE: u64 = 300;
/// With the check, since the last line: flips checked, bytes that differed,
/// the 4 KiB pages they lay in; then per named part (by index, at most 32)
/// the bytes that differed there.
/// Then runs covered (in part or whole) by a later announcement, and runs
/// and bytes still not covered [`FOLLOW_FLIPS`] flips on (never announced).
static CHECKED: [AtomicU64; 6] = [const { AtomicU64::new(0) }; 6];
/// Flips a differing run is followed.
const FOLLOW_FLIPS: u64 = 2;
static BY_PART: Mutex<Vec<(&'static str, u64)>> = Mutex::new(Vec::new());

/// The title's frame heaps flipped (after the flip's own [`written`]
/// calls): the check runs, and every [`FLIPS_PER_LINE`] flips the counts
/// are said.
pub fn flipped() {
    if !on() {
        return;
    }
    if check_on() {
        check();
    }
    let flips = FLIPS.fetch_add(1, Ordering::Relaxed) + 1;
    if flips.is_multiple_of(FLIPS_PER_LINE) {
        line(FLIPS_PER_LINE as f64);
    }
}

/// Title memory against the model, over the span of the heap's named parts
/// but the transient pool and the card's own ranges.
fn check() {
    let mut layout = layout();
    let lo = layout.regions.iter().map(|r| r.from).min().unwrap_or(0);
    let hi = layout.regions.iter().map(|r| r.to).max().unwrap_or(0);
    if lo == 0 || hi <= lo {
        return;
    }
    let fresh = !matches!(&layout.model, Some((s, m)) if *s == lo && m.len() == hi - lo);
    if fresh {
        // The first flip with the parts known (or a changed span): the model
        // starts as title memory is.
        let mut model = vec![0u8; hi - lo];
        take(lo, &mut model);
        layout.model = Some((lo, model));
        return;
    }
    let mut skip = CARDS_OWN.read().unwrap_or_else(|e| e.into_inner()).clone();
    skip.push(layout.transient);
    skip.sort_unstable();
    let regions = layout.regions.clone();
    let Some((start, model)) = &mut layout.model else { return };
    let start = *start;
    const CHUNK: usize = 1 << 20;
    let mut now = vec![0u8; CHUNK];
    let (mut differ, mut pages) = (0u64, 0u64);
    let mut parts: Vec<u64> = vec![0; regions.len() + 1];
    let flip = FLIPS.load(Ordering::Relaxed);
    let mut runs: Vec<(usize, usize, u64)> = Vec::new();
    for (a, b) in outside(start, start + model.len(), &skip) {
        let mut at = a;
        while at < b {
            let n = (b - at).min(CHUNK);
            take(at, &mut now[..n]);
            let was = &mut model[at - start..at - start + n];
            if was[..] != now[..n] {
                let mut page = usize::MAX;
                for (i, (x, y)) in was.iter_mut().zip(&now[..n]).enumerate() {
                    if x != y {
                        *x = *y;
                        differ += 1;
                        let address = at + i;
                        // (Runs a few bytes apart are followed as one.)
                        match runs.last_mut() {
                            Some(r) if address < r.1 + 64 => r.1 = address + 1,
                            _ => runs.push((address, address + 1, flip)),
                        }
                        if address >> 12 != page {
                            page = address >> 12;
                            pages += 1;
                        }
                        let part = regions.iter().position(|r| address >= r.from && address < r.to).unwrap_or(regions.len());
                        parts[part] += 1;
                    }
                }
            }
            at += n;
        }
    }
    // Runs followed long enough and still not covered: never announced.
    let (mut missed, mut missed_b) = (0u64, 0u64);
    layout.follow.retain(|&a, &mut (b, at)| {
        let old = flip >= at + FOLLOW_FLIPS;
        if old {
            missed += 1;
            missed_b += (b - a) as u64;
        }
        !old
    });
    for (a, b, at) in runs {
        // A run already followed stays as it was.
        if layout.follow.range(..b).next_back().is_none_or(|(_, v)| v.0 <= a) {
            layout.follow.insert(a, (b, at));
        }
    }
    drop(layout);
    CHECKED[4].fetch_add(missed, Ordering::Relaxed);
    CHECKED[5].fetch_add(missed_b, Ordering::Relaxed);
    CHECKED[0].fetch_add(1, Ordering::Relaxed);
    CHECKED[1].fetch_add(differ, Ordering::Relaxed);
    CHECKED[2].fetch_add(pages, Ordering::Relaxed);
    let mut by = BY_PART.lock().unwrap_or_else(|e| e.into_inner());
    for (i, &n) in parts.iter().enumerate() {
        if n == 0 {
            continue;
        }
        let name = regions.get(i).map_or("outside the named parts", |r| r.name);
        match by.iter_mut().find(|(k, _)| *k == name) {
            Some(e) => e.1 += n,
            None => by.push((name, n)),
        }
    }
}

fn line(flips: f64) {
    let take = |i: usize| COUNTS[i].swap(0, Ordering::Relaxed) as f64 / flips;
    let mut text = String::new();
    let mut total = 0.0;
    for (e, name) in NAMES.iter().enumerate() {
        let (n, b) = (take(2 * e), take(2 * e + 1));
        total += b;
        if n > 0.0 {
            text.push_str(&format!("{name} {n:.1} ({:.2} MB), ", b / 1e6));
        }
    }
    let (refused, refused_b) = (take(REFUSED), take(REFUSED + 1));
    let (taken, taken_b, lost) = (take(TAKEN), take(TAKEN + 1), take(LOST));
    if feeding() {
        tracing::info!(
            "heap feed: the copy took per flip {taken:.1} ranges ({:.2} MB) of the announcements; whole span {lost:.2}; pulls in the span per flip: {:.2} MB through the announcements, {:.2} MB otherwise",
            taken_b / 1e6,
            PULLS[0].swap(0, Ordering::Relaxed) as f64 / flips / 1e6,
            PULLS[1].swap(0, Ordering::Relaxed) as f64 / flips / 1e6,
        );
    }
    tracing::info!(
        "heap feed (VICTORY_HEAP_FEED=1): the title's announcements of its graphics heap per flip: {:.2} MB in all; \
         {text}in the card's own ranges passed over {refused:.1} ({:.2} MB)",
        total / 1e6,
        refused_b / 1e6
    );
    if check_on() {
        let checked = CHECKED[0].swap(0, Ordering::Relaxed).max(1) as f64;
        let differ = CHECKED[1].swap(0, Ordering::Relaxed) as f64 / checked;
        let pages = CHECKED[2].swap(0, Ordering::Relaxed) as f64 / checked;
        let mut by = std::mem::take(&mut *BY_PART.lock().unwrap_or_else(|e| e.into_inner()));
        by.sort_by_key(|e| std::cmp::Reverse(e.1));
        let parts: Vec<String> = by.iter().take(8).map(|(k, n)| format!("{k} {:.0} B", *n as f64 / checked)).collect();
        let covered = CHECKED[3].swap(0, Ordering::Relaxed) as f64 / checked;
        let missed = CHECKED[4].swap(0, Ordering::Relaxed) as f64 / checked;
        let missed_b = CHECKED[5].swap(0, Ordering::Relaxed) as f64 / checked;
        tracing::info!(
            "heap feed check: of the differing runs, per flip {covered:.1} covered by a later announcement, {missed:.1} ({missed_b:.0} bytes) never announced within {FOLLOW_FLIPS} flips"
        );
        tracing::info!(
            "heap feed check (VICTORY_HEAP_CHECK=1) per flip: {differ:.0} bytes of title memory in {pages:.1} pages differ from \
             what the announcements carried (written and not announced by the flip), but the transient pool and the \
             card's own; by part: {}",
            parts.join(", ")
        );
    }
}

#[cfg(test)]
mod tests {
    use super::{cover, outside};

    #[test]
    fn outside_leaves_the_skipped_ranges_out() {
        assert_eq!(outside(0, 100, &[]), vec![(0, 100)]);
        assert_eq!(outside(0, 100, &[(10, 20), (50, 60)]), vec![(0, 10), (20, 50), (60, 100)]);
        assert_eq!(outside(15, 55, &[(10, 20), (50, 60)]), vec![(20, 50)]);
        assert_eq!(outside(0, 100, &[(0, 100)]), vec![]);
    }

    #[test]
    fn an_announcement_takes_the_bytes_it_covers_out_of_the_followed_runs() {
        let mut follow = std::collections::BTreeMap::new();
        follow.insert(10, (20, 1));
        follow.insert(30, (40, 1));
        follow.insert(50, (60, 2));
        // The middle of the first, the whole second, the head of the third.
        cover(&mut follow, 12, 15);
        cover(&mut follow, 28, 41);
        cover(&mut follow, 45, 55);
        let left: Vec<(usize, usize, u64)> = follow.iter().map(|(&a, &(b, f))| (a, b, f)).collect();
        assert_eq!(left, vec![(10, 12, 1), (15, 20, 1), (55, 60, 2)]);
        // One that touches none.
        cover(&mut follow, 20, 55);
        assert_eq!(follow.len(), 3);
    }
}
