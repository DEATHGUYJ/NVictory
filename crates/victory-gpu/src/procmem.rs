//! What holds the process's memory, said in the log every five seconds, in
//! every build.
//!
//! `copystat`'s memory lines (diagnostics builds) sort the process's memory
//! by what the layer's own counters say. This looks at the address space
//! itself (a walk with `VirtualQuery`) and splits the committed pages by
//! what they are:
//!
//! - private pages and pages of sections at console addresses (below 1 TiB:
//!   the title's own heaps and its page views, as `copystat`'s memory map
//!   takes them; with the title's allocations recorded, `VICTORY_ZERO_FILL=2`,
//!   only those in one of them);
//! - private and mapped pages at host addresses, that is everywhere else (the
//!   layer's heap, thread stacks, the card's driver, our mapped files,
//!   DirectStorage's views; on Windows much of it below 1 TiB too);
//! - images (the title's executable, its libraries, the system's).
//!
//! Beside them the counters of what the layer holds in its own memory that
//! need no lock to read (translated shaders, shader containers, the pipeline
//! library's file, host copies of title memory, texture staging, upload
//! buffers held by lists, `XMemAlloc` blocks), which only the code that makes
//! them can say.
//!
//! The line is `process memory:`. What the system counts as private and the
//! census does not find at console addresses or in our counters is "unnamed"
//! there; the process heaps' retained free blocks can be asked for with
//! `VICTORY_PROCESS_HEAPS=1` (it walks the process heaps, which takes their
//! locks: off by default). The walk runs on a thread of its own, so a slow
//! one holds up no frame; `VICTORY_PROCESS_MEMORY=0` leaves the line out.

use std::sync::atomic::{AtomicBool, AtomicU64, Ordering::Relaxed};

/// Console addresses lie below this; everything the host allocates, above.
const HOST: usize = 1 << 40;
/// The regions at host addresses named in the line, largest first.
const BIGGEST: usize = 4;

/// Blocks of the title's general allocator that are alive (`XMemAlloc`
/// without a hook of the title's own: the layer's heap), and their bytes.
static HEAP_BLOCKS: [AtomicU64; 2] = [const { AtomicU64::new(0) }; 2];
/// Physical-memory sections made (`XMemAllocatePhysicalPages`), and the
/// bytes they reserve; their committed part is in the census.
static SECTIONS: [AtomicU64; 2] = [const { AtomicU64::new(0) }; 2];

/// An `XMemAlloc` block of `size` bytes was made (`made`) or freed.
pub fn heap_block(size: usize, made: bool) {
    if made {
        HEAP_BLOCKS[0].fetch_add(1, Relaxed);
        HEAP_BLOCKS[1].fetch_add(size as u64, Relaxed);
    } else {
        HEAP_BLOCKS[0].fetch_sub(1, Relaxed);
        HEAP_BLOCKS[1].fetch_sub(size as u64, Relaxed);
    }
}

/// A section of physical pages of `bytes` bytes was made.
pub fn section_made(bytes: u64) {
    SECTIONS[0].fetch_add(1, Relaxed);
    SECTIONS[1].fetch_add(bytes, Relaxed);
}

/// What a committed region of the address space is.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Kind {
    Private,
    Mapped,
    Image,
}

/// A committed region.
#[derive(Clone, Copy, Debug)]
pub(crate) struct Region {
    pub(crate) base: usize,
    pub(crate) size: u64,
    pub(crate) kind: Kind,
    /// The base of the allocation (reservation) the region is part of.
    pub(crate) allocation: usize,
}

/// The committed bytes of the address space by owner.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub(crate) struct Census {
    pub(crate) regions: u64,
    /// Private pages at console addresses, and at host addresses.
    pub(crate) private: [u64; 2],
    /// Pages of sections (or files) at console addresses, and at host ones.
    pub(crate) mapped: [u64; 2],
    pub(crate) image: u64,
    /// The largest regions at host addresses: address, bytes, kind.
    pub(crate) biggest: Vec<(usize, u64, Kind)>,
    /// Committed bytes at console addresses by band ([`BANDS`]): private, mapped.
    pub(crate) bands: [[u64; 2]; 3],
    /// The allocations with the most committed private bytes in the title's
    /// window ([`BANDS`]): base, bytes, largest first.
    pub(crate) window_allocations: Vec<(usize, u64)>,
    /// The allocations with the most committed private bytes that are not
    /// the title's own (wherever they lie): base, bytes, largest first.
    pub(crate) ours_allocations: Vec<(usize, u64)>,
}

/// Bands of console addresses: below 4 GiB, the title's window of
/// `XMemVirtualAlloc` (4 GiB to 256 GiB), and above it up to 1 TiB.
const BANDS: [usize; 2] = [1 << 32, 1 << 38];

fn band(at: usize) -> usize {
    BANDS.iter().filter(|&&b| at >= b).count()
}

/// Whether a region of `kind` at `at` is the title's own: below 1 TiB and,
/// for private pages with the title's allocations recorded (`ranges`,
/// `VICTORY_ZERO_FILL=2`), in one of them. On Windows the layer's heap, its
/// host copies and the driver's memory land below 1 TiB too (an RTX 3080 PC,
/// 2026-12-07: "0 MB private at host addresses"). Mapped pages keep the
/// address rule: the title's page views are not in its `XMemVirtualAlloc`
/// ranges.
fn is_title(at: usize, kind: Kind, ranges: Option<&std::collections::BTreeMap<usize, usize>>) -> bool {
    at < HOST && (kind != Kind::Private || ranges.is_none_or(|t| crate::zerofill::in_ranges(t, at)))
}

/// Sorts committed `regions` by owner; `in_title` says whether a region of a
/// kind at an address is the title's ([`is_title`]).
pub(crate) fn tally(regions: impl IntoIterator<Item = Region>, in_title: impl Fn(usize, Kind) -> bool) -> Census {
    let mut c = Census::default();
    let mut by_allocation: std::collections::HashMap<usize, u64> = std::collections::HashMap::new();
    let mut ours: std::collections::HashMap<usize, u64> = std::collections::HashMap::new();
    for r in regions {
        c.regions += 1;
        let title = r.kind != Kind::Image && in_title(r.base, r.kind);
        if title {
            c.bands[band(r.base)][usize::from(r.kind == Kind::Mapped)] += r.size;
            if band(r.base) == 1 && r.kind == Kind::Private {
                *by_allocation.entry(r.allocation).or_default() += r.size;
            }
        }
        match (r.kind, title) {
            (Kind::Private, true) => c.private[0] += r.size,
            (Kind::Private, false) => c.private[1] += r.size,
            (Kind::Mapped, true) => c.mapped[0] += r.size,
            (Kind::Mapped, false) => c.mapped[1] += r.size,
            (Kind::Image, _) => c.image += r.size,
        }
        if !title && r.kind == Kind::Private {
            *ours.entry(r.allocation).or_default() += r.size;
        }
        if !title && r.kind != Kind::Image {
            let at = c.biggest.partition_point(|&(_, b, _)| b >= r.size);
            if at < BIGGEST {
                c.biggest.insert(at, (r.base, r.size, r.kind));
                c.biggest.truncate(BIGGEST);
            }
        }
    }
    let mut top: Vec<(usize, u64)> = by_allocation.into_iter().collect();
    top.sort_unstable_by_key(|&(_, b)| std::cmp::Reverse(b));
    top.truncate(12);
    c.window_allocations = top;
    let mut top: Vec<(usize, u64)> = ours.into_iter().collect();
    top.sort_unstable_by_key(|&(_, b)| std::cmp::Reverse(b));
    top.truncate(12);
    c.ours_allocations = top;
    c
}

/// The committed regions of this process, by a walk over the address space.
fn committed_regions() -> Vec<Region> {
    use windows_sys::Win32::System::Memory::{
        MEM_COMMIT, MEM_IMAGE, MEM_MAPPED, MEM_PRIVATE, MEMORY_BASIC_INFORMATION, VirtualQuery,
    };
    let mut out = Vec::new();
    let mut at = 0usize;
    loop {
        // SAFETY: plain data the call fills in; it reads the address space's
        // bookkeeping, not the memory at `at`.
        let mut info: MEMORY_BASIC_INFORMATION = unsafe { std::mem::zeroed() };
        let read = unsafe { VirtualQuery(at as *const _, &mut info, size_of::<MEMORY_BASIC_INFORMATION>()) };
        if read == 0 || info.RegionSize == 0 {
            break;
        }
        if info.State == MEM_COMMIT {
            let kind = match info.Type {
                MEM_PRIVATE => Some(Kind::Private),
                MEM_MAPPED => Some(Kind::Mapped),
                MEM_IMAGE => Some(Kind::Image),
                _ => None,
            };
            if let Some(kind) = kind {
                out.push(Region {
                    base: info.BaseAddress as usize,
                    size: info.RegionSize as u64,
                    kind,
                    allocation: info.AllocationBase as usize,
                });
            }
        }
        match (info.BaseAddress as usize).checked_add(info.RegionSize) {
            Some(next) if next > at => at = next,
            _ => break,
        }
    }
    out
}

/// The process's memory in bytes: in physical memory, and committed
/// (private bytes).
pub(crate) fn process_memory() -> (u64, u64) {
    use windows_sys::Win32::System::ProcessStatus::{K32GetProcessMemoryInfo, PROCESS_MEMORY_COUNTERS};
    use windows_sys::Win32::System::Threading::GetCurrentProcess;
    let mut c = PROCESS_MEMORY_COUNTERS { cb: size_of::<PROCESS_MEMORY_COUNTERS>() as u32, ..Default::default() };
    // SAFETY: our own process and a sized structure.
    unsafe { K32GetProcessMemoryInfo(GetCurrentProcess(), &mut c, c.cb) };
    (c.WorkingSetSize as u64, c.PagefileUsage as u64)
}

/// The PC's memory in bytes: physical memory free, and what is left to
/// commit.
pub(crate) fn system_memory() -> (u64, u64) {
    use windows_sys::Win32::System::SystemInformation::{GlobalMemoryStatusEx, MEMORYSTATUSEX};
    // SAFETY: plain data the call fills in.
    let mut m: MEMORYSTATUSEX = unsafe { std::mem::zeroed() };
    m.dwLength = size_of::<MEMORYSTATUSEX>() as u32;
    // SAFETY: a sized structure.
    unsafe { GlobalMemoryStatusEx(&mut m) };
    (m.ullAvailPhys, m.ullAvailPageFile)
}

/// What the process heaps hold: bytes allocated and bytes committed
/// (the difference is free but kept), and how many heaps.
fn heaps() -> (u64, u64, usize) {
    use windows_sys::Win32::System::Memory::{GetProcessHeaps, HEAP_SUMMARY, HeapSummary};
    // SAFETY: plain queries; the handle array is sized by the first call
    // (and some room for heaps made since).
    unsafe {
        let n = GetProcessHeaps(0, std::ptr::null_mut()) as usize;
        let mut handles = vec![std::ptr::null_mut(); n + 8];
        let n = (GetProcessHeaps(handles.len() as u32, handles.as_mut_ptr()) as usize).min(handles.len());
        let (mut allocated, mut committed) = (0u64, 0u64);
        for &h in &handles[..n] {
            let mut s: HEAP_SUMMARY = std::mem::zeroed();
            s.cb = size_of::<HEAP_SUMMARY>() as u32;
            if HeapSummary(h, 0, &mut s) != 0 {
                allocated += s.cbAllocated as u64;
                committed += s.cbCommitted as u64;
            }
        }
        (allocated, committed, n)
    }
}

/// How often the address space is walked for the census, in seconds
/// (`VICTORY_PROCESS_MEMORY_WALK=<s>`, 600; 5 or less: at every line, as
/// before). The lines between say the last walk's census. Every 60 s it was
/// a walk of about 2 s over 82,000 regions a minute into the house (Series X),
/// holding the lock the title's mappings and the guards wait for.
///
/// The walk is one `VirtualQuery` a region, each taking the address space's
/// lock that the title's page mapping and the guards' protection changes
/// wait for. With the title's pools cut into 64 KiB views the regions grow
/// through a session: 102 ms a walk at the start of the opening cutscene,
/// 1,253 ms over 69,200 regions five minutes in, every five seconds (RTX
/// 3080 PC, Ryzen 5 5600T, 2026-11-30), about a quarter of a core for a log
/// line; the thread was running in all 15 of 15 stack snapshots taken.
fn walk_every() -> std::time::Duration {
    static EVERY: std::sync::OnceLock<std::time::Duration> = std::sync::OnceLock::new();
    *EVERY.get_or_init(|| {
        let s = std::env::var("VICTORY_PROCESS_MEMORY_WALK").ok().and_then(|v| v.trim().parse::<u64>().ok()).unwrap_or(600);
        std::time::Duration::from_secs(s)
    })
}

/// The census of the last walk, walked again when [`walk_every`] has passed:
/// the census, how long its walk took, and how long ago it was made.
fn census() -> (Census, std::time::Duration, std::time::Duration) {
    static LAST: std::sync::Mutex<Option<(std::time::Instant, std::time::Duration, Census)>> = std::sync::Mutex::new(None);
    let mut last = LAST.lock().unwrap_or_else(|e| e.into_inner());
    if let Some((at, took, census)) = last.as_ref()
        && walk_every() > std::time::Duration::from_secs(5)
        && at.elapsed() < walk_every()
    {
        return (census.clone(), *took, at.elapsed());
    }
    let started = std::time::Instant::now();
    let title = crate::zerofill::title_ranges();
    let census = tally(committed_regions(), |at, kind| is_title(at, kind, title.as_ref()));
    let took = started.elapsed();
    *last = Some((std::time::Instant::now(), took, census.clone()));
    (census, took, std::time::Duration::ZERO)
}

/// Whether the line is made (`VICTORY_PROCESS_MEMORY=0`: not).
fn on() -> bool {
    static ON: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *ON.get_or_init(|| std::env::var_os("VICTORY_PROCESS_MEMORY").is_none_or(|v| v != "0"))
}

unsafe extern "C" {
    /// mimalloc's statistics, written out a line at a time through `out`.
    fn mi_stats_print_out(out: Option<unsafe extern "C" fn(*const std::ffi::c_char, *mut std::ffi::c_void)>, arg: *mut std::ffi::c_void);
}

/// [`mi_stats_print_out`]'s writer: the text gathered in the `String` at `arg`.
unsafe extern "C" fn stats_out(text: *const std::ffi::c_char, arg: *mut std::ffi::c_void) {
    // SAFETY: mimalloc hands a C string and the `arg` given below, a live `String`.
    let (text, into) = unsafe { (std::ffi::CStr::from_ptr(text), &mut *arg.cast::<String>()) };
    into.push_str(&text.to_string_lossy());
}

/// mimalloc's statistics in the log, a line each (`VICTORY_MI_STATS=1`, once a minute from a
/// thread of its own).
fn stats_on() -> bool {
    static ON: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *ON.get_or_init(|| std::env::var_os("VICTORY_MI_STATS").is_some_and(|v| v == "1"))
}

fn log_stats() {
    let mut text = String::new();
    // SAFETY: the writer above, and a live `String` for it.
    unsafe { mi_stats_print_out(Some(stats_out), (&raw mut text).cast()) };
    for line in text.lines().filter(|l| !l.trim().is_empty()) {
        tracing::info!("allocator: {line}");
    }
}

/// Title memory mapped anew since the last line (`crate::watch::title_memory_remapped`), at most
/// [`REMAPS_KEPT`] ranges; and the calls and bytes of all of them.
static REMAPS: std::sync::Mutex<Vec<(usize, usize)>> = std::sync::Mutex::new(Vec::new());
static REMAPPED: [AtomicU64; 2] = [const { AtomicU64::new(0) }; 2];
const REMAPS_KEPT: usize = 1 << 18;

/// Notes a mapping of title memory for the line: how many fall in windows of ours.
pub(crate) fn remapped(at: usize, len: usize) {
    REMAPPED[0].fetch_add(1, Relaxed);
    REMAPPED[1].fetch_add(len as u64, Relaxed);
    let mut kept = REMAPS.lock().unwrap_or_else(|e| e.into_inner());
    if kept.len() < REMAPS_KEPT {
        kept.push((at, len));
    }
}

/// The mappings since the last call: calls, MB, and how many of the kept ones touch a window
/// outside buffers and how many a title buffer's copy.
fn remaps_since() -> String {
    let taken = std::mem::take(&mut *REMAPS.lock().unwrap_or_else(|e| e.into_inner()));
    let (calls, bytes) = (REMAPPED[0].swap(0, Relaxed), REMAPPED[1].swap(0, Relaxed));
    let mut spans = crate::shadow::spans();
    spans.sort_unstable_by_key(|s| s.0);
    let touches = |at: usize, len: usize, window: bool| {
        let end = (at + len.max(1)) as u64;
        let i = spans.partition_point(|s| s.0 < end);
        spans[..i].iter().rev().take(64).any(|s| s.2 == window && s.0 + s.1 > at as u64)
    };
    let in_windows = taken.iter().filter(|&&(a, l)| touches(a, l, true)).count();
    let in_buffers = taken.iter().filter(|&&(a, l)| touches(a, l, false)).count();
    format!("title memory mapped since the last line: {calls} times, {} MB; in windows {in_windows}, in title buffers' copies {in_buffers}", bytes >> 20)
}

/// Starts the thread that logs the allocator's statistics ([`stats_on`]).
fn start_collect() {
    static ONCE: std::sync::Once = std::sync::Once::new();
    if !stats_on() {
        return;
    }
    ONCE.call_once(|| {
        let _ = std::thread::Builder::new().name("victory-mi-stats".into()).spawn(|| {
            loop {
                std::thread::sleep(std::time::Duration::from_secs(60));
                log_stats();
            }
        });
    });
}

/// Starts the line on a thread of its own; called with the frame-rate
/// line's five-second part. A walk still running when the next is due is
/// not doubled.
pub(crate) fn line() {
    crate::zerofill::line();
    crate::profiler::start();
    start_collect();
    static WALKING: AtomicBool = AtomicBool::new(false);
    if !on() || WALKING.swap(true, Relaxed) {
        return;
    }
    // One thread for the life of the process, woken for each line: a thread made and ended every
    // five seconds left the allocator's pages it had used abandoned (mimalloc: 70 of 228 threads
    // ended by 250 s, 2.9 K of its 6 K pages abandoned).
    static WAKE: std::sync::OnceLock<std::sync::mpsc::SyncSender<()>> = std::sync::OnceLock::new();
    let wake = WAKE.get_or_init(|| {
        let (send, receive) = std::sync::mpsc::sync_channel::<()>(1);
        let started = std::thread::Builder::new().name("victory-process-memory".into()).spawn(move || {
            while receive.recv().is_ok() {
                crate::threadcensus::line();
                log();
                WALKING.store(false, Relaxed);
            }
        });
        if started.is_err() {
            tracing::warn!("the process memory line's thread could not be started");
        }
        send
    });
    if wake.try_send(()).is_err() {
        WALKING.store(false, Relaxed);
    }
}

fn log() {
    if let Some(line) = crate::shadow::census_line() {
        tracing::info!("{line}");
    }
    static N: AtomicU64 = AtomicU64::new(0);
    let (working, private) = process_memory();
    // The walk's time, of the walk the census comes from ([`census`]).
    let (census, walked, _age) = census();
    let mb = |b: u64| b >> 20;
    let (free, _) = system_memory();
    let [shaders, shader_bytes, translated, translated_bytes, library, saved, trimmed] = crate::pipeline::kept();
    let copies = crate::shadow::live_copies();
    let staging = crate::texture::live_staging_bytes();
    let [lists_held, lists_held_bytes] = [crate::host::ALIVE[6].load(Relaxed), crate::host::ALIVE[7].load(Relaxed)];
    let heap = [HEAP_BLOCKS[0].load(Relaxed), HEAP_BLOCKS[1].load(Relaxed)];
    let sections = [SECTIONS[0].load(Relaxed), SECTIONS[1].load(Relaxed)];
    // The pipeline library's file is mapped: file pages, not commit.
    let mapped_other = census.mapped[1].saturating_sub(library);
    // Ours, in the process's own commit. The texture staging and the upload
    // buffers are the card driver's (system memory it shares with the card).
    let ours = shader_bytes + translated_bytes + copies[1] + heap[1];
    let found = census.private[0] + census.mapped[0] + ours;
    let seen = census.private[0] + census.private[1] + census.mapped[0] + mapped_other;
    let heaps = if std::env::var_os("VICTORY_PROCESS_HEAPS").is_some_and(|v| v != "0") {
        let (allocated, committed, n) = heaps();
        format!(
            "; the process's {n} heaps hold {} MB in blocks and {} MB committed ({} MB free but kept)",
            mb(allocated),
            mb(committed),
            mb(committed.saturating_sub(allocated))
        )
    } else {
        String::new()
    };
    let biggest: Vec<String> = census
        .biggest
        .iter()
        .map(|&(at, b, k)| format!("{at:#x} {} MB {}", mb(b), if k == Kind::Private { "private" } else { "mapped" }))
        .collect();
    let ours = census
        .ours_allocations
        .iter()
        .map(|&(at, b)| format!("{at:#x} {} MB{}", mb(b), crate::zerofill::owner_of(at, b as usize)))
        .collect::<Vec<_>>()
        .join(", ");
    // The title's write-combined heap committed as it is used (`crate::wcdemand`).
    let wc = match crate::wcdemand::figures() {
        Some(([now, most, faults, refused, ..], [commits, commit_ms, decommits, decommit_ms])) => format!(
            "; the title's write-combined heap committed as it is used: {} MB for live allocations (at most {}),              {faults} pages committed for an access outside one, {refused} commits refused, {commits:.1} commits              ({commit_ms:.3} ms) and {decommits:.1} decommits ({decommit_ms:.3} ms) a frame",
            now >> 20,
            most >> 20
        ),
        None => String::new(),
    };
    let remaps = remaps_since();
    let remaps = format!(
        "{remaps}; alias copies since the start {} through a buffer, {} straight across; castable textures made {}, table reads through them {}; queue waits let go behind a signal in the line (VICTORY_LATE_FENCE) {}; indirect batches opened {}; root arguments set {} of them already held {}; frames {}; buffers made where the frame waits since the start: scratch chunks {} ({} MB), one-shot scratch {} ({} MB), placed constants {}; scratch misses by kind [first, 4 MiB, other] x [wb, wc, shared] {:?}, chunks freed {}, spare {} MB in {}",
        crate::texture::ALIAS_COPIES[0].load(Relaxed),
        crate::texture::ALIAS_COPIES[1].load(Relaxed),
        crate::cast::COUNTS[0].load(Relaxed),
        crate::cast::COUNTS[1].load(Relaxed),
        crate::host::LATE_FENCE_MET.load(Relaxed),
        crate::draw::BATCH_OPENS.load(Relaxed),
        crate::draw::ROOT_SET_COUNTS[0].load(Relaxed) + crate::draw::ROOT_SET_COUNTS[1].load(Relaxed),
        crate::draw::ROOT_SET_COUNTS[1].load(Relaxed),
        crate::queue::presented(),
        crate::host::MADE_BY[0].load(Relaxed),
        crate::host::MADE_BY[1].load(Relaxed) >> 20,
        crate::host::MADE_BY[2].load(Relaxed),
        crate::host::MADE_BY[3].load(Relaxed) >> 20,
        crate::host::MADE_BY[4].load(Relaxed),
        crate::host::MISSED.iter().map(|k| k.iter().map(|n| n.load(Relaxed)).collect::<Vec<_>>()).collect::<Vec<_>>(),
        crate::host::CHUNKS_FREED.load(Relaxed),
        crate::host::spare_bytes().0 >> 20,
        crate::host::spare_bytes().1
    );
    let kinds = {
        let k = crate::shadow::live_kinds();
        format!(
            "windows {} (in card memory the CPU maps {}, on the card with a CPU's side {}, the CPU's side alone {}), placed {}, mapped {}, on the card never written {} / written {} (pulled {}), no card side {}",
            mb(k[0]), mb(k[7]), mb(k[8]), mb(k[9]), mb(k[1]), mb(k[2]), mb(k[3]), mb(k[4]), mb(k[5]), mb(k[6])
        )
    };
    tracing::info!(
        n = N.fetch_add(1, Relaxed) + 1,
        "process memory: {} MB private by the system ({} MB in memory), {} MB committed found by address in {} regions \
         ({} ms): at console addresses (the title's own) {} MB private and {} MB mapped ({} sections made, {} MB \
         reserved), at host addresses {} MB private (the layer's heap, stacks, the driver) and {} MB mapped (without the \
         pipeline library's file, {} MB), images {} MB; the PC has {} MB free{wc}; {remaps} | held by us, in the process: shader \
         containers {} ({} MB), translated shaders {} ({} MB host code), host copies of title memory {} ({} MB: {kinds}), XMem \
         heap blocks {} ({} MB); the pipeline library file {} MB, last save {} MB, {} MB let go from memory | in the \
         PC's memory shared with the card: staging of textures {} MB, upload buffers held by lists {} ({} MB) | named \
         {} MB, unnamed {} MB of the private bytes; largest at host addresses: {}{heaps}; the most private of ours by allocation: {ours} | console addresses by band, private/mapped MB:          below 4 GiB {}/{}, the title's window to 256 GiB {}/{} (most in one allocation: {}), above it {}/{}",
        mb(private),
        mb(working),
        mb(seen),
        census.regions,
        walked.as_millis(),
        mb(census.private[0]),
        mb(census.mapped[0]),
        sections[0],
        mb(sections[1]),
        mb(census.private[1]),
        mb(mapped_other),
        mb(library),
        mb(census.image),
        mb(free),
        shaders,
        mb(shader_bytes),
        translated,
        mb(translated_bytes),
        copies[0],
        mb(copies[1]),
        heap[0],
        mb(heap[1]),
        mb(library),
        mb(saved),
        mb(trimmed),
        mb(staging),
        lists_held,
        mb(lists_held_bytes),
        mb(found),
        mb(private.saturating_sub(found)),
        if biggest.is_empty() { "none".to_owned() } else { biggest.join(", ") },
        mb(census.bands[0][0]),
        mb(census.bands[0][1]),
        mb(census.bands[1][0]),
        mb(census.bands[1][1]),
        census.window_allocations.iter().map(|&(at, b)| format!("{at:#x} {} MB{}", mb(b), crate::zerofill::owner_of(at, b as usize))).collect::<Vec<_>>().join(", "),
        mb(census.bands[2][0]),
        mb(census.bands[2][1]),
    );
}

#[cfg(test)]
mod tests {
    use super::*;

    fn region(base: usize, size: u64, kind: Kind) -> Region {
        Region { base, size, kind, allocation: base }
    }

    #[test]
    fn regions_are_sorted_by_owner() {
        let title = |at: usize| (0x1000..0x9000).contains(&at);
        let c = tally(
            [
                region(0x1000, 10, Kind::Private),
                region(0x2000, 20, Kind::Mapped),
                region(0x10000, 30, Kind::Private),
                region(0x20000, 40, Kind::Mapped),
                region(0x30000, 50, Kind::Image),
                region(0x4000, 60, Kind::Image),
            ],
            |at, _| title(at),
        );
        assert_eq!(c.private, [10, 30]);
        assert_eq!(c.mapped, [20, 40]);
        assert_eq!(c.image, 110, "an image is an image wherever it lies");
        assert_eq!(c.regions, 6);
    }

    /// With the title's allocations recorded, private pages outside them are
    /// ours wherever they lie; mapped pages below 1 TiB stay the title's (its
    /// page views lie outside those ranges), and without a record the address
    /// alone decides, as before.
    #[test]
    fn private_pages_are_the_titles_only_in_its_allocations() {
        let ranges: std::collections::BTreeMap<usize, usize> = [(0x1_0000_0000, 0x2_0000_0000)].into();
        assert!(is_title(0x1_8000_0000, Kind::Private, Some(&ranges)));
        assert!(!is_title(0xe_1c80_0000, Kind::Private, Some(&ranges)), "ours below 1 TiB");
        assert!(is_title(0xe_1c80_0000, Kind::Mapped, Some(&ranges)), "a page view of the title's");
        assert!(!is_title(HOST + 0x1000, Kind::Mapped, Some(&ranges)));
        assert!(is_title(0xe_1c80_0000, Kind::Private, None), "no record: the address rule");
    }

    #[test]
    fn the_largest_regions_at_host_addresses_are_named_in_order() {
        let c = tally((0..10).map(|i| region(0x10_0000 + i * 0x1000, (i as u64 % 5) * 7 + 1, Kind::Private)), |_, _| false);
        let sizes: Vec<u64> = c.biggest.iter().map(|b| b.1).collect();
        assert_eq!(sizes.len(), BIGGEST);
        assert!(sizes.windows(2).all(|w| w[0] >= w[1]), "{sizes:?}");
        assert_eq!(sizes[0], 29);
        let inside = tally([region(0x10, 1 << 30, Kind::Private)], |_, _| true);
        assert!(inside.biggest.is_empty(), "the title's own are not asked about");
        assert!(inside.ours_allocations.is_empty());
        // Ours are summed by allocation (`region` gives each its own base).
        assert_eq!(c.ours_allocations.len(), 10);
        assert_eq!(c.ours_allocations[0].1, 29);
    }

    #[test]
    fn a_walk_of_this_process_finds_what_it_holds() {
        // (black_box: a release build would leave out a vector nothing reads.)
        let big = std::hint::black_box(vec![1u8; 64 << 20]);
        let c = tally(committed_regions(), |_, _| false);
        assert!(c.private[1] >= 64 << 20, "{} MB private", c.private[1] >> 20);
        assert!(c.image > 0);
        assert!(c.regions > 10);
        drop(big);
    }
}