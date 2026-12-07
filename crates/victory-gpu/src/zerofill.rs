//! The title's memory that is in the PC's memory and holds nothing but
//! zeros, given back to Windows (`VICTORY_ZERO_FILL`, below).
//!
//! On the console a title's memory is physical memory it owns from the
//! start. Here the title brings its whole heap into the PC's memory as it
//! loads and leaves most of it zero: run base of 2026-12-02 (Series X, the
//! menus) had 3.5 of the 4.6 GB of its heaps in memory all zero, 3.4 of 4.7
//! GB in the world. Only a little of that is the title's `memset` (403-490
//! MB in fills of 1 MiB and more over a run, run zf1).
//!
//! `VICTORY_ZERO_FILL`: `0` (unset) off, as before. `1`: the title's large zero fills
//! are counted (its imported `memset` is ours then, and does what it did).
//! `2`: also, every [`reclaim_every`] seconds, a thread of ours gives back
//! the blocks of the title's own allocations that are in memory and all zero
//! ([`reclaim`]): reset (`MEM_RESET`: Windows need not keep their bytes)
//! and trimmed out of the working set. They stay committed and readable;
//! touched again, a page reads zero whether Windows kept it (its bytes
//! were zero) or not (a page dropped is given back zero).
//!
//! What may be given back, and how ([`give_back`]):
//! - only memory the title allocated itself (`XMemVirtualAlloc`, told by
//!   [`title_allocated`]), never ours (thread stacks lie at such addresses
//!   too);
//! - private, committed and read-write, every page in memory and zero;
//! - no guard of ours on it, no host copy of ours over it that shaders write (copy-back lands
//!   there) or that is placed or mapped, no texture's
//!   staging over it, no kernel write (a file read) into it under way, an
//!   overlapped one still pending included ([`pending_read`]): the kernel's
//!   write into a read-only page fails instead of faulting into our handler;
//! - at most [`STEP`] at a time, under the lock a change of mapping takes
//!   (no read of title memory in place by our threads meanwhile), and under
//!   [`hold`], which the title's frees and the kernel's writes into title
//!   memory take too;
//! - made read-only before it is looked at again, so a title thread that
//!   writes meanwhile faults and waits for the change to end (`came_back`);
//! - no page is ever decommitted: commit charge does not change, and no
//!   access by anyone can find the memory gone.

use std::collections::BTreeMap;
use std::sync::Mutex;
use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering::Relaxed};

/// The fills counted: at least this many bytes.
const LARGE: usize = 1 << 20;
const PAGE: usize = 4096;
/// The unit memory is given back in: the console's page, and the guards' block.
const BLOCK: usize = 64 << 10;
/// The most given back in one change of mapping: what waits for it meanwhile
/// waits a short time.
const STEP: usize = 4 << 20;

/// The `memset` the title's import was bound to before us.
static REAL: AtomicUsize = AtomicUsize::new(0);

type Set = unsafe extern "system-unwind" fn(*mut u8, i32, usize) -> *mut u8;

/// Since the start: large zero fills, their bytes, the bytes of their pages
/// that were not resident before the fill (asked one page in 16), the fills
/// of other values of that size; bytes given back; runs left alone because
/// they were not plain private memory, were guarded, had a host copy or a
/// staging buffer over them, a kernel write into them; resets refused.
static SEEN: [AtomicU64; 10] = [const { AtomicU64::new(0) }; 10];
/// Bytes of the runs left alone, by why ([`ours_to_clear`]): not plain private memory, guarded,
/// a copy or staging of ours, a kernel write.
static WHY_BYTES: [AtomicU64; 4] = [const { AtomicU64::new(0) }; 4];
/// The last pass over the title's allocations: bytes allocated, in memory, in memory and zero in
/// blocks wholly in memory, in memory and zero in blocks partly in memory (pages).
static LAST: [AtomicU64; 4] = [const { AtomicU64::new(0) }; 4];

/// Passes of [`reclaim`] and their milliseconds in all.
static RECLAIM: [AtomicU64; 2] = [const { AtomicU64::new(0) }; 2];

fn mode() -> u8 {
    static MODE: std::sync::OnceLock<u8> = std::sync::OnceLock::new();
    *MODE.get_or_init(|| std::env::var("VICTORY_ZERO_FILL").ok().and_then(|v| v.trim().parse().ok()).unwrap_or(0))
}

/// What the title's import of `name`, bound to `address` so far, is bound to.
pub fn import(name: &str, address: usize) -> usize {
    if name != "memset" || mode() == 0 {
        return address;
    }
    REAL.store(address, Relaxed);
    if mode() >= 2 {
        start_reclaim();
    }
    fill as *const () as usize
}

unsafe extern "system-unwind" fn fill(to: *mut u8, byte: i32, n: usize) -> *mut u8 {
    // SAFETY: the function the import was bound to, noted before the title ran.
    let real: Set = unsafe { std::mem::transmute(REAL.load(Relaxed)) };
    if n >= LARGE {
        if byte as u8 == 0 {
            SEEN[0].fetch_add(1, Relaxed);
            SEEN[1].fetch_add(n as u64, Relaxed);
            SEEN[2].fetch_add(absent_bytes(to as usize, n), Relaxed);
        } else {
            SEEN[3].fetch_add(1, Relaxed);
        }
    }
    // SAFETY: the title's fill, as it asked for it.
    unsafe { real(to, byte, n) }
}

/// The title's own allocations: first byte to past the last.
static TITLE: Mutex<BTreeMap<usize, usize>> = Mutex::new(BTreeMap::new());

/// The title's own allocations ([`TITLE`]) as they are now, for the memory
/// census; `None` while they are not recorded ([`mode`] below 2).
pub(crate) fn title_ranges() -> Option<BTreeMap<usize, usize>> {
    (mode() >= 2).then(|| TITLE.lock().unwrap_or_else(|e| e.into_inner()).clone())
}

/// Whether `at` lies in one of `ranges` ([`title_ranges`]).
pub(crate) fn in_ranges(ranges: &BTreeMap<usize, usize>, at: usize) -> bool {
    ranges.range(..=at).next_back().is_some_and(|(_, &end)| end > at)
}

/// For the memory line: who made the allocation at `at`, if known: " (title)" for the title's
/// `XMemVirtualAlloc`s (while [`mode`] is 2), else what the layer knows of it.
pub(crate) fn owner_of(at: usize, len: usize) -> String {
    let title = TITLE.lock().unwrap_or_else(|e| e.into_inner());
    if title.range(..=at).next_back().is_some_and(|(_, &end)| end > at) {
        return " (title)".to_owned();
    }
    drop(title);
    let (n, bytes) = crate::shadow::host_sides_in(at, len);
    if n > 0 {
        return format!(" ({n} host copies, {} MB)", bytes >> 20);
    }
    // The layer's allocator's own arenas (mimalloc, the global allocator).
    unsafe extern "C" {
        fn mi_is_in_heap_region(p: *const std::ffi::c_void) -> bool;
    }
    // SAFETY: a query of mimalloc's own bookkeeping; the address is not read.
    if unsafe { mi_is_in_heap_region(at as *const _) } {
        return " (mimalloc)".to_owned();
    }
    // Else what the system says of its pages: the protection of its first region, and of 256
    // pages spread over it how many are in memory, locked (the card's driver locks what it shares
    // with the card), shared.
    use windows_sys::Win32::System::Memory::{MEMORY_BASIC_INFORMATION, VirtualQuery};
    use windows_sys::Win32::System::ProcessStatus::K32QueryWorkingSetEx;
    use windows_sys::Win32::System::Threading::GetCurrentProcess;
    // SAFETY: plain data filled in by the query.
    let mut info: MEMORY_BASIC_INFORMATION = unsafe { std::mem::zeroed() };
    // SAFETY: a valid out pointer of the right size.
    unsafe { VirtualQuery(at as *const _, &mut info, size_of_val(&info)) };
    let step = (len / 256).max(PAGE) / PAGE * PAGE;
    let mut asked: Vec<[usize; 2]> = (at..at + len).step_by(step).take(256).map(|p| [p, 0]).collect();
    // SAFETY: our own process; two words an entry, as the call fills them.
    unsafe { K32QueryWorkingSetEx(GetCurrentProcess(), asked.as_mut_ptr().cast(), (asked.len() * 16) as u32) };
    let valid = asked.iter().filter(|a| a[1] & 1 != 0).count();
    let locked = asked.iter().filter(|a| a[1] & 1 != 0 && a[1] >> 22 & 1 != 0).count();
    let shared = asked.iter().filter(|a| a[1] & 1 != 0 && a[1] >> 15 & 1 != 0).count();
    format!(
        " (protect {:#x}, alloc protect {:#x}, type {:#x}; of {}: in memory {valid}, locked {locked}, shared {shared})",
        info.Protect, info.AllocationProtect, info.Type, asked.len()
    )
}

/// The title allocated (reserved or committed) `[at, at + len)` with
/// `XMemVirtualAlloc`.
pub fn title_allocated(at: usize, len: usize) {
    if len == 0 || mode() < 2 {
        return;
    }
    let mut title = TITLE.lock().unwrap_or_else(|e| e.into_inner());
    let end = title.get(&at).copied().unwrap_or(0).max(at + len);
    title.insert(at, end);
}

/// The title frees or decommits `[at, at + len)` (`len` 0: the whole
/// allocation at `at`). Called with [`hold`] held, before the call.
pub(crate) fn title_freed(at: usize, len: usize) {
    if mode() < 2 {
        return;
    }
    let mut title = TITLE.lock().unwrap_or_else(|e| e.into_inner());
    if len == 0 {
        let end = title.get(&at).copied().unwrap_or(at + 1);
        let gone: Vec<usize> = title.range(at..end).map(|(&s, _)| s).collect();
        for s in gone {
            title.remove(&s);
        }
    }
    // (A decommit leaves the reservation: a pass finds those pages
    // uncommitted and leaves them alone.)
}

/// Held while memory is given back; the title's frees and the kernel's
/// writes into title memory take it too, so that neither falls into the
/// moment a run is read-only or away.
static CLEARING: Mutex<()> = Mutex::new(());

/// [`CLEARING`], for those who must not overlap a give-back. Nothing when
/// mode 2 is off.
pub fn hold() -> Option<std::sync::MutexGuard<'static, ()>> {
    (mode() >= 2).then(|| CLEARING.lock().unwrap_or_else(|e| e.into_inner()))
}

/// Seconds between passes of [`reclaim`] (`VICTORY_ZERO_RECLAIM_S`; 0, the
/// default: none). Off since 2026-12-07: on Series X downtown, 3 pairs, the
/// pass every 20 s cost 8 % of fps and doubled the frames over 100 ms (its
/// walks hold the process's address-space lock that GetWriteWatch and
/// VirtualQuery on the submit thread wait for), with no less RAM to show.
fn reclaim_every() -> u64 {
    std::env::var("VICTORY_ZERO_RECLAIM_S").ok().and_then(|v| v.trim().parse().ok()).unwrap_or(0)
}

fn start_reclaim() {
    static ONCE: std::sync::Once = std::sync::Once::new();
    let every = reclaim_every();
    if every == 0 {
        return;
    }
    ONCE.call_once(|| {
        let _ = std::thread::Builder::new().name("leonida-zero-reclaim".into()).spawn(move || {
            loop {
                std::thread::sleep(std::time::Duration::from_secs(every));
                reclaim();
            }
        });
    });
}

/// One pass over the title's allocations: every run of whole blocks that are
/// in memory and zero now is given back, [`STEP`] at a time.
fn reclaim() {
    let began = std::time::Instant::now();
    // Reads done since the last pass are forgotten.
    pending_over(0, 0);
    let allocations: Vec<(usize, usize)> =
        TITLE.lock().unwrap_or_else(|e| e.into_inner()).iter().map(|(&s, &e)| (s, e)).collect();
    let mut given = 0u64;
    let mut last_pass = [0u64; 4];
    for (start, end) in allocations {
        let (mut block, last) = (start.next_multiple_of(BLOCK), end / BLOCK * BLOCK);
        last_pass[0] += (last.saturating_sub(block)) as u64;
        while block < last {
            let first = block;
            while block < last && block - first < STEP && zero_in_memory_counted(block, BLOCK, &mut last_pass) {
                block += BLOCK;
            }
            if block > first {
                given += give_back(first, block - first);
            } else {
                block += BLOCK;
            }
        }
    }
    SEEN[4].fetch_add(given, Relaxed);
    for (slot, v) in LAST.iter().zip(last_pass) {
        slot.store(v, Relaxed);
    }
    RECLAIM[0].fetch_add(1, Relaxed);
    RECLAIM[1].fetch_add(began.elapsed().as_millis() as u64, Relaxed);
}

/// [`zero_in_memory`], counting into `last` (see [`LAST`]) the bytes in memory, and the zero
/// bytes in memory of a block wholly in memory or, page by page, of one partly in memory.
fn zero_in_memory_counted(at: usize, len: usize, last: &mut [u64; 4]) -> bool {
    use windows_sys::Win32::System::ProcessStatus::K32QueryWorkingSetEx;
    use windows_sys::Win32::System::Threading::GetCurrentProcess;
    let mut asked: Vec<[usize; 2]> = (at..at + len).step_by(PAGE).map(|p| [p, 0]).collect();
    // SAFETY: our own process; two words an entry, as the call fills them.
    if unsafe { K32QueryWorkingSetEx(GetCurrentProcess(), asked.as_mut_ptr().cast(), (asked.len() * 16) as u32) } == 0 {
        return false;
    }
    let valid: Vec<usize> = asked.iter().filter(|a| a[1] & 1 != 0).map(|a| a[0]).collect();
    last[1] += (valid.len() * PAGE) as u64;
    if valid.len() == asked.len() {
        let zero = all_zero(at, len);
        if zero {
            last[2] += len as u64;
        }
        return zero;
    }
    last[3] += valid.iter().filter(|&&p| all_zero(p, PAGE)).count() as u64 * PAGE as u64;
    false
}

/// Whether every page of `[at, at + len)` is committed, in memory and all
/// zero (asked without bringing anything in).
#[cfg(test)]
fn zero_in_memory(at: usize, len: usize) -> bool {
    use windows_sys::Win32::System::ProcessStatus::K32QueryWorkingSetEx;
    use windows_sys::Win32::System::Threading::GetCurrentProcess;
    let mut asked: Vec<[usize; 2]> = (at..at + len).step_by(PAGE).map(|p| [p, 0]).collect();
    // SAFETY: our own process; two words an entry, as the call fills them.
    let ok = unsafe { K32QueryWorkingSetEx(GetCurrentProcess(), asked.as_mut_ptr().cast(), (asked.len() * 16) as u32) } != 0;
    // Bit 0: valid (in memory).
    if !ok || asked.iter().any(|a| a[1] & 1 == 0) {
        return false;
    }
    all_zero(at, len)
}

/// Whether `[at, at + len)` (whole pages) holds nothing but zeros, read a
/// page at a time through `crate::safecopy`: a page the title frees or
/// changes meanwhile fails the read instead of faulting (false).
fn all_zero(at: usize, len: usize) -> bool {
    if !crate::safecopy::on() {
        return false;
    }
    let mut page = [0u64; PAGE / 8];
    (at..at + len).step_by(PAGE).all(|p| {
        // SAFETY: `page` is ours and no reference covers it; the source is title memory.
        let read = unsafe { crate::safecopy::copy(page.as_mut_ptr().cast(), p as *const u8, PAGE) };
        read && page.iter().all(|&w| w == 0)
    })
}

/// Gives back the run `[at, at + len)` of blocks found zero, if it may be
/// ([`ours_to_clear`], asked once the change and [`hold`] are taken, so
/// nothing of the kind can begin meanwhile): made read-only, looked at
/// again (what is zero now stays zero until it is writable again), reset
/// and trimmed out of the working set, then made writable again. The bytes
/// given back.
fn give_back(at: usize, len: usize) -> u64 {
    use windows_sys::Win32::System::Memory::{PAGE_READONLY, PAGE_READWRITE, VirtualProtect};
    let _held = CLEARING.lock().unwrap_or_else(|e| e.into_inner());
    let changing = crate::watch::title_memory_remapping_of(&[(at, at + len)]);
    if !ours_to_clear(at, len) {
        return 0;
    }
    let mut old = 0u32;
    // SAFETY: the title's committed private memory, read-write throughout
    // (just asked); its writes meanwhile fault and wait for the change to end.
    if unsafe { VirtualProtect(at as *const _, len, PAGE_READONLY, &mut old) } == 0 {
        return 0;
    }
    // Read-only now: what is zero stays zero.
    let given = all_zero(at, len) && reset(at, len);
    // SAFETY: as above: back as it was.
    unsafe { VirtualProtect(at as *const _, len, PAGE_READWRITE, &mut old) };
    drop(changing);
    if given { len as u64 } else { 0 }
}

/// Whether `[at, at + len)` may be given back: the title's private memory,
/// committed and read-write throughout, nothing of ours over it, no kernel
/// write into it under way. Counted by why not.
fn ours_to_clear(at: usize, len: usize) -> bool {
    use windows_sys::Win32::System::Memory::{
        MEM_COMMIT, MEM_PRIVATE, MEMORY_BASIC_INFORMATION, PAGE_READWRITE, VirtualQuery,
    };
    let end = at + len;
    let mut p = at;
    while p < end {
        // SAFETY: plain data filled in by the query.
        let mut info: MEMORY_BASIC_INFORMATION = unsafe { std::mem::zeroed() };
        // SAFETY: a valid out pointer of the right size.
        if unsafe { VirtualQuery(p as *const _, &mut info, size_of_val(&info)) } == 0
            || info.State != MEM_COMMIT
            || info.Type != MEM_PRIVATE
            || info.Protect != PAGE_READWRITE
        {
            SEEN[5].fetch_add(1, Relaxed);
        WHY_BYTES[0].fetch_add(len as u64, Relaxed);
            return false;
        }
        p = (info.BaseAddress as usize).saturating_add(info.RegionSize);
    }
    if crate::watch::guards_any(at, len) {
        SEEN[6].fetch_add(1, Relaxed);
        WHY_BYTES[1].fetch_add(len as u64, Relaxed);
        return false;
    }
    // (Copies of ours over it only if something of ours may write it: copy-back lands into copies
    // shaders write, and the card reads and writes placed ones itself; `crate::shadow::landing_spans`.)
    if crate::shadow::landing_spans().iter().any(|&(start, stop)| (start as usize) < end && at < stop as usize)
        || crate::texture::staged_over(at, len)
    {
        SEEN[7].fetch_add(1, Relaxed);
        WHY_BYTES[2].fetch_add(len as u64, Relaxed);
        return false;
    }
    if crate::watch::kernel_writes_over(at, len) || pending_over(at, len) {
        SEEN[8].fetch_add(1, Relaxed);
        WHY_BYTES[3].fetch_add(len as u64, Relaxed);
        return false;
    }
    true
}

/// Tells Windows the bytes of `[at, at + len)` (zero, read-only) need not
/// be kept, and takes the pages out of the working set: they cost no
/// physical memory until touched, and read zero when they are. False if
/// Windows refused the reset.
fn reset(at: usize, len: usize) -> bool {
    use windows_sys::Win32::System::Memory::{MEM_RESET, PAGE_NOACCESS, VirtualAlloc, VirtualUnlock};
    // SAFETY: the title's committed private memory, zero and read-only for
    // the moment (under `hold` and the change): no byte of it is lost.
    if unsafe { VirtualAlloc(at as *const _, len, MEM_RESET, PAGE_NOACCESS) }.is_null() {
        SEEN[9].fetch_add(1, Relaxed);
        return false;
    }
    // Unlocking pages that are not locked takes them out of the working set
    // (and fails, which is all it is asked for here).
    // SAFETY: as above.
    unsafe { VirtualUnlock(at as *const _, len) };
    true
}

/// Overlapped reads of the title's that were still pending when its
/// `ReadFile` returned: the destination and its length, and the address of
/// the request's `OVERLAPPED`, whose first word is `STATUS_PENDING` until
/// the read is done.
static PENDING: Mutex<Vec<(usize, usize, usize)>> = Mutex::new(Vec::new());

/// The title's `ReadFile` into `[at, at + len)` goes on after the call, with
/// its `OVERLAPPED` at `overlapped`: no give-back touches the range until the
/// read is done.
pub fn pending_read(at: usize, len: usize, overlapped: usize) {
    if mode() >= 2 && len != 0 && overlapped != 0 {
        PENDING.lock().unwrap_or_else(|e| e.into_inner()).push((at, len, overlapped));
    }
}

/// Whether an overlapped read still pending writes into `[at, at + len)`;
/// those done are forgotten.
fn pending_over(at: usize, len: usize) -> bool {
    const STATUS_PENDING: usize = 0x103;
    let mut pending = PENDING.lock().unwrap_or_else(|e| e.into_inner());
    pending.retain(|&(_, _, overlapped)| {
        let mut status = 0usize;
        // SAFETY: the title's memory, read the guarded way: an OVERLAPPED
        // freed since reads as gone (the read is over by then).
        let read = crate::safecopy::on()
            && unsafe { crate::safecopy::copy((&raw mut status).cast(), overlapped as *const u8, size_of::<usize>()) };
        read && status == STATUS_PENDING
    });
    pending.iter().any(|&(start, bytes, _)| start < at + len && at < start + bytes)
}

/// Of `[at, at + n)`, the bytes of pages not in the process's memory now,
/// asked one page in 16 and counted for all 16.
fn absent_bytes(at: usize, n: usize) -> u64 {
    use windows_sys::Win32::System::ProcessStatus::K32QueryWorkingSetEx;
    use windows_sys::Win32::System::Threading::GetCurrentProcess;
    const ASK: usize = 16 * PAGE;
    let first = at.next_multiple_of(PAGE);
    let end = (at + n) / PAGE * PAGE;
    let mut asked: Vec<[usize; 2]> = (first..end).step_by(ASK).map(|p| [p, 0]).collect();
    if asked.is_empty() {
        return 0;
    }
    // SAFETY: our own process; two words an entry, as the call fills them.
    let ok = unsafe { K32QueryWorkingSetEx(GetCurrentProcess(), asked.as_mut_ptr().cast(), (asked.len() * 16) as u32) } != 0;
    if !ok {
        return 0;
    }
    asked.iter().filter(|a| a[1] & 1 == 0).map(|a| ASK.min(end - a[0]) as u64).sum()
}

/// For the memory line: what was seen and done, if the switch is on.
pub(crate) fn line() {
    if mode() == 0 {
        return;
    }
    let s: Vec<u64> = SEEN.iter().map(|s| s.load(Relaxed)).collect();
    tracing::info!(
        "the title's zero memory (VICTORY_ZERO_FILL), since the start: {} fills of 1 MiB and more of {} MB, {} MB of it in pages \
         not in memory before; {} large fills of other values; given back: {} MB in {} passes ({} ms in all); runs left alone: \
         {} not plain private memory, {} guarded, {} with a copy or staging of ours, {} under a kernel write; resets refused: {}",
        s[0],
        s[1] >> 20,
        s[2] >> 20,
        s[3],
        s[4] >> 20,
        RECLAIM[0].load(Relaxed),
        RECLAIM[1].load(Relaxed),
        s[5],
        s[6],
        s[7],
        s[8],
        s[9]
    );
    let w: Vec<u64> = WHY_BYTES.iter().map(|s| s.load(Relaxed) >> 20).collect();
    let l: Vec<u64> = LAST.iter().map(|s| s.load(Relaxed) >> 20).collect();
    tracing::info!(
        "the title's zero memory, the last pass: {} MB of the title's allocations, {} MB in memory, of it zero {} MB in blocks wholly in          memory and {} MB in pages of blocks partly in memory; left alone since the start (MB): {} not plain private memory, {} guarded,          {} with a copy or staging of ours, {} under a kernel write",
        l[0], l[1], l[2], l[3], w[0], w[1], w[2], w[3]
    );
}

#[cfg(test)]
mod tests {
    use super::*;
    use windows_sys::Win32::System::Memory::{MEM_COMMIT, MEM_RELEASE, MEM_RESERVE, PAGE_READWRITE, VirtualAlloc, VirtualFree};

    /// Committed, read-write private memory of `blocks` blocks of ours.
    fn region(blocks: usize) -> usize {
        // SAFETY: plain allocation.
        let at = unsafe { VirtualAlloc(std::ptr::null(), blocks * BLOCK, MEM_RESERVE | MEM_COMMIT, PAGE_READWRITE) } as usize;
        assert_ne!(at, 0);
        at
    }

    fn resident(at: usize, len: usize) -> usize {
        use windows_sys::Win32::System::ProcessStatus::K32QueryWorkingSetEx;
        use windows_sys::Win32::System::Threading::GetCurrentProcess;
        let mut asked: Vec<[usize; 2]> = (at..at + len).step_by(PAGE).map(|p| [p, 0]).collect();
        // SAFETY: our own process.
        unsafe { K32QueryWorkingSetEx(GetCurrentProcess(), asked.as_mut_ptr().cast(), (asked.len() * 16) as u32) };
        asked.iter().filter(|a| a[1] & 1 != 0).count()
    }

    /// A block is taken as zero only when every page of it is in memory and
    /// zero: an untouched block (its pages could as well be in the page file)
    /// or one with a byte set is not.
    #[test]
    fn only_blocks_wholly_in_memory_and_zero_count() {
        let at = region(3);
        // SAFETY: our own memory.
        unsafe {
            std::ptr::write_bytes(at as *mut u8, 0, BLOCK);
            std::ptr::write_bytes((at + BLOCK) as *mut u8, 0, BLOCK);
            *((at + BLOCK + 5000) as *mut u8) = 1;
        }
        assert!(zero_in_memory(at, BLOCK));
        assert!(!zero_in_memory(at + BLOCK, BLOCK));
        assert!(!zero_in_memory(at + 2 * BLOCK, BLOCK), "never touched: not in memory");
        // SAFETY: ours.
        unsafe { VirtualFree(at as *mut _, 0, MEM_RELEASE) };
    }

    /// Given back, zero blocks stay committed, leave the working set, read
    /// zero, and can be written as before.
    #[test]
    fn a_block_given_back_is_zero_and_not_in_memory() {
        let at = region(2);
        // SAFETY: our own memory.
        unsafe { std::ptr::write_bytes(at as *mut u8, 0, 2 * BLOCK) };
        assert_eq!(resident(at, 2 * BLOCK), 2 * BLOCK / PAGE);
        assert_eq!(give_back(at, 2 * BLOCK), (2 * BLOCK) as u64);
        assert_eq!(resident(at, 2 * BLOCK), 0);
        // SAFETY: committed again, read-write.
        unsafe {
            assert_eq!(*((at + 100) as *const u8), 0);
            *((at + BLOCK) as *mut u8) = 9;
            assert_eq!(*((at + BLOCK) as *const u8), 9);
            VirtualFree(at as *mut _, 0, MEM_RELEASE);
        }
    }

    /// A thread that writes and one that reads while the blocks are given
    /// back over and over: every write lands and reads back, whether it met
    /// the blocks read-only (the fault waits for the change to end) or reset,
    /// and every read of a place the writer left zero reads zero.
    #[test]
    fn writes_during_give_back_are_never_lost() {
        use std::sync::atomic::{AtomicBool, Ordering};
        const BLOCKS: usize = 4;
        let at = region(BLOCKS);
        // SAFETY: our own memory.
        unsafe { std::ptr::write_bytes(at as *mut u8, 0, BLOCKS * BLOCK) };
        let stop = std::sync::Arc::new(AtomicBool::new(false));
        let writer = {
            let stop = stop.clone();
            std::thread::spawn(move || {
                let mut n: u64 = 1;
                while !stop.load(Ordering::Relaxed) {
                    let place = at + (n as usize * 4104) % (BLOCKS * BLOCK - 64) / 8 * 8;
                    // SAFETY: inside our region, 8-aligned.
                    unsafe {
                        std::ptr::write_volatile(place as *mut u64, n);
                        assert_eq!(std::ptr::read_volatile(place as *const u64), n, "a write was lost");
                        std::ptr::write_volatile(place as *mut u64, 0);
                        assert_eq!(std::ptr::read_volatile(place as *const u64), 0);
                    }
                    n += 1;
                }
                n
            })
        };
        let reader = {
            let stop = stop.clone();
            std::thread::spawn(move || {
                let mut reads = 0u64;
                while !stop.load(Ordering::Relaxed) {
                    // The last word of each block: the writer never writes there.
                    for b in 0..BLOCKS {
                        // SAFETY: inside our region.
                        let v = unsafe { std::ptr::read_volatile((at + (b + 1) * BLOCK - 8) as *const u64) };
                        assert_eq!(v, 0, "a zero word read otherwise");
                        reads += 1;
                    }
                }
                reads
            })
        };
        let mut given = 0;
        for _ in 0..400 {
            if zero_in_memory(at, BLOCKS * BLOCK) {
                given += give_back(at, BLOCKS * BLOCK);
            } else {
                // Bring every page back in so the next try can find them zero.
                // SAFETY: our own memory; the writer leaves each place zero.
                for p in (at..at + BLOCKS * BLOCK).step_by(PAGE) {
                    unsafe { std::ptr::read_volatile(p as *const u8) };
                }
            }
        }
        stop.store(true, Ordering::Relaxed);
        let writes = writer.join().expect("the writer saw every write");
        assert!(reader.join().expect("the reader read zeros") > 0);
        assert!(writes > 1000, "the writer ran ({writes})");
        assert!(given > 0, "something was given back while it wrote");
        // SAFETY: ours.
        unsafe { VirtualFree(at as *mut _, 0, MEM_RELEASE) };
    }
}
