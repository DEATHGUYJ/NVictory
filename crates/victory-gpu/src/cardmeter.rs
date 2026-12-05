//! What the card's time goes to, by kind of list, in every run.
//!
//! The card's clock (`crate::host`) says how long the card had work of
//! ours, not which work. The timing run (`VICTORY_GPU_TIMING`) names every
//! title command but sends each list on its own, which changes the frame,
//! and it never timed the lists the layer adds for itself: the one that
//! brings copies in the card's memory up to date and hashes their pieces
//! again, and the one that compares pieces after a submission's lists.
//! Run 187's table left 64 ms a frame of card time unexplained beside
//! them (40 ms by the count outside timing runs); with draw windows off
//! the card is the frame's limit (run 225: 85 to 98 % busy), so that sum
//! decides what is worth changing.
//!
//! Here a list gets one timestamp where it begins and one where it ends,
//! both resolved into one read-back buffer by the list itself. The card
//! writes them when it gets there; a pair is read a second and a half
//! after it was recorded, when every flight of that time has long landed,
//! and its length goes to the totals by kind. So the frame-rate
//! line's card figures are of the frames of a moment ago: right for the
//! usual frame, not for placing one long frame.
//!
//! On by default in every build, diagnostics or not (it is the card's time by kind of list that
//! `VICTORY_GPU_TIMING` cannot give without changing the frame); `VICTORY_CARD_METER=0` turns it off. Two
//! queries and a resolve a list. The frame-rate line is followed by the
//! per-kind totals ([`line`]).

use std::sync::Mutex;
use std::sync::atomic::{AtomicU64, Ordering::Relaxed};

use windows::Win32::Graphics::Direct3D12::*;
use windows::Win32::Graphics::Dxgi::Common::DXGI_SAMPLE_DESC;

/// What a timed list is.
#[derive(Clone, Copy)]
pub(crate) enum Kind {
    /// Ours: changed bytes go up to copies in the card's memory and their
    /// pieces are hashed again (`Host::card_before`).
    Sync,
    /// Ours: the compare of the pieces a submission's shaders may have
    /// written, and the fetch of the flagged ones inside the flight.
    Check,
    /// Every other host list: the title's own, our present copies.
    Lists,
    /// Inside one of those: from where a pipeline is bound to where the
    /// next one is, or the list ends ([`begin_named`]).
    Pipeline,
}

/// Since the last frame-rate line: microseconds and lists of ours that bring
/// the card's copies up to date (sync), of ours that compare (check), and of
/// every other host list.
static TOTALS: [AtomicU64; 6] = [const { AtomicU64::new(0) }; 6];

/// Pairs of timestamps in the ring.
const PAIRS: u32 = 32768;
/// A pair is read this long after it was recorded.
const AFTER: std::time::Duration = std::time::Duration::from_millis(1000);

/// A pair being recorded: its place in the ring, or none.
#[derive(Clone, Copy)]
pub(crate) struct Span(u32);

impl Span {
    pub(crate) const NONE: Span = Span(u32::MAX);
    /// For keeping in an atomic.
    pub(crate) fn raw(self) -> u32 {
        self.0
    }
    pub(crate) fn from_raw(raw: u32) -> Span {
        Span(raw)
    }
}

struct Meter {
    heap: ID3D12QueryHeap,
    back: ID3D12Resource,
    /// The read-back buffer's bytes, mapped for good.
    mapped: usize,
    /// Ticks a second of the queue's clock.
    frequency: u64,
    next: u32,
    /// Pairs recorded and not read yet: place, kind, when recorded.
    pending: std::collections::VecDeque<(u32, Kind, std::time::Instant)>,
    /// What the list of a pair mostly is ([`end_named`]), by place, until
    /// the pair is read.
    names: std::collections::HashMap<u32, String>,
    /// Since the last table: by name, the lists and their microseconds.
    by_name: std::collections::HashMap<String, (u64, u64)>,
    /// The same by pipeline ([`begin_named`]): the times it was bound and
    /// the microseconds until the next one was.
    by_pipeline: std::collections::HashMap<String, (u64, u64)>,
    /// Frames since the last table.
    frames: u64,
    /// What each place held when it was last read: a place the card has
    /// not written since (its list never ran) still holds that, and is
    /// not counted again.
    seen: Vec<(u64, u64)>,
    /// Since the last table: every list's begin and end (in the queue's ticks), for how much of
    /// the card's time from the first to the last is covered by lists, and the gaps between them
    /// ([`coverage`]).
    spans: Vec<(u64, u64, u32)>,
    /// By pair: the CPU's performance counter when the title submitted its list, when the list's
    /// translation closed it, and when its submission was being prepared ([`tag`]); 0: not known.
    cpu: Vec<[u64; 4]>,
    /// By pair: the title queue's kind its list was submitted from, plus one (0: not known), as
    /// [`tag`] says; and since the last frame-rate line, microseconds and lists by that.
    tags: Vec<u8>,
    by_tag: [(u64, u64); 4],
}

// SAFETY: host objects (free-threaded) and a mapping only read, behind a lock.
unsafe impl Send for Meter {}

static METER: Mutex<Option<Option<Meter>>> = Mutex::new(None);

/// Whether lists are timed.
pub(crate) fn on() -> bool {
    // On in every build: two timestamps and a resolve a list.
    crate::toggled!("VICTORY_CARD_METER")
}

fn make() -> Option<Meter> {
    let host = crate::host::host()?;
    let device = &host.device;
    let mut heap: Option<ID3D12QueryHeap> = None;
    let mut back: Option<ID3D12Resource> = None;
    let readback = D3D12_HEAP_PROPERTIES { Type: D3D12_HEAP_TYPE_READBACK, ..Default::default() };
    let desc = D3D12_RESOURCE_DESC {
        Dimension: D3D12_RESOURCE_DIMENSION_BUFFER,
        Width: u64::from(PAIRS) * 16,
        Height: 1,
        DepthOrArraySize: 1,
        MipLevels: 1,
        SampleDesc: DXGI_SAMPLE_DESC { Count: 1, Quality: 0 },
        Layout: D3D12_TEXTURE_LAYOUT_ROW_MAJOR,
        ..Default::default()
    };
    // SAFETY: plain object creation; the buffer is mapped once and stays so.
    unsafe {
        device
            .CreateQueryHeap(
                &D3D12_QUERY_HEAP_DESC { Type: D3D12_QUERY_HEAP_TYPE_TIMESTAMP, Count: PAIRS * 2, NodeMask: 0 },
                &mut heap,
            )
            .ok()?;
        device
            .CreateCommittedResource(&readback, D3D12_HEAP_FLAG_NONE, &desc, D3D12_RESOURCE_STATE_COPY_DEST, None, &mut back)
            .ok()?;
        let (heap, back) = (heap?, back?);
        let mut mapped = std::ptr::null_mut();
        back.Map(0, None, Some(&mut mapped)).ok()?;
        let frequency = host.timestamp_frequency();
        if mapped.is_null() || frequency == 0 {
            return None;
        }
        tracing::info!(
            "the card's time is measured by kind of list, a timestamp where each list begins and ends (VICTORY_CARD_METER=0: not)"
        );
        Some(Meter {
            heap,
            back,
            mapped: mapped as usize,
            frequency,
            next: 0,
            pending: Default::default(),
            names: Default::default(),
            by_name: Default::default(),
            by_pipeline: Default::default(),
            frames: 0,
            seen: vec![(0, 0); PAIRS as usize],
            spans: Vec::new(),
            tags: vec![0; PAIRS as usize],
            cpu: vec![[0; 4]; PAIRS as usize],
            by_tag: [(0, 0); 4],
        })
    }
}

/// For the frame-rate line, over `frames` frames: the card's time per frame
/// by kind of list, as read since the last line (of the frames a moment ago,
/// see the module's notes).
pub(crate) fn line(frames: f64) {
    crate::shadow::lookups_line(frames);
    if !on() {
        return;
    }
    let [sync_us, syncs, check_us, checks, lists_us, lists] = [0, 1, 2, 3, 4, 5].map(|i| TOTALS[i].swap(0, Relaxed));
    let ms = |us: u64| us as f64 / 1e3 / frames;
    tracing::info!(
        "the card's time per frame by kind of list (card meter, read a second after the frames): {:.1} ms in the title's \
         {:.0} lists and our present copies, {:.1} ms in {:.0} of our lists that bring the card's copies up to date, \
         {:.1} ms in {:.0} of our compare lists",
        ms(lists_us),
        lists as f64 / frames,
        ms(sync_us),
        syncs as f64 / frames,
        ms(check_us),
        checks as f64 / frames
    );
    let by_tag = {
        let mut meter = METER.lock().unwrap_or_else(|e| e.into_inner());
        match meter.as_mut() {
            Some(Some(m)) => std::mem::take(&mut m.by_tag),
            _ => [(0, 0); 4],
        }
    };
    tracing::info!(
        "the card's time per frame in the title's lists by the title queue they came from: not known or ours {:.1} ms in {:.1},          kind 0 (direct) {:.1} ms in {:.1}, kind 1 {:.1} ms in {:.1}, kind 2 (compute) and up {:.1} ms in {:.1}",
        ms(by_tag[0].0),
        by_tag[0].1 as f64 / frames,
        ms(by_tag[1].0),
        by_tag[1].1 as f64 / frames,
        ms(by_tag[2].0),
        by_tag[2].1 as f64 / frames,
        ms(by_tag[3].0),
        by_tag[3].1 as f64 / frames
    );
}

/// The list timed by `span` was submitted from a title queue of `kind` (`None`: ours or not known).
/// `cpu`: the CPU's performance counter when the title submitted the list, when its translation
/// closed it, and now, as its submission is prepared (0: not known).
pub(crate) fn tag(span: Span, kind: Option<u32>, cpu: [u64; 4]) {
    if span.0 >= PAIRS {
        return;
    }
    let mut meter = METER.lock().unwrap_or_else(|e| e.into_inner());
    if let Some(Some(m)) = meter.as_mut() {
        m.tags[span.0 as usize] = kind.map_or(0, |k| (k + 1).min(3) as u8);
        m.cpu[span.0 as usize] = cpu;
    }
}

/// What told the title something it may have waited for ([`told`]).
#[derive(Clone, Copy)]
pub(crate) enum Told {
    /// A fence of the title's moved by us (a submission it waits for has run and landed).
    Fence = 0,
    /// A bottom-of-pipe write landed in a fence's value.
    Written = 1,
    /// A frame event of our clock (`crate::frame`).
    Frame = 2,
}

/// The CPU's performance counter at each [`told`], with what it was, for [`coverage`].
static TOLD: Mutex<std::collections::VecDeque<(u64, u8)>> = Mutex::new(std::collections::VecDeque::new());

/// The title was told something it may have waited for: now.
pub(crate) fn told(what: Told) {
    if !on() {
        return;
    }
    let now = qpc();
    let mut told = TOLD.lock().unwrap_or_else(|e| e.into_inner());
    if told.len() >= 1 << 17 {
        told.pop_front();
    }
    told.push_back((now, what as u8));
}

/// Milliseconds of CPU time thread `tid` used since this was last asked about it (the first
/// time: since it began); `None` if it cannot be read.
fn thread_cpu(tid: u64) -> Option<f64> {
    use windows_sys::Win32::Foundation::{CloseHandle, FILETIME};
    use windows_sys::Win32::System::Threading::{GetThreadTimes, OpenThread, THREAD_QUERY_LIMITED_INFORMATION};
    static LAST: Mutex<Option<std::collections::HashMap<u64, u64>>> = Mutex::new(None);
    // SAFETY: a plain open of a thread of ours by its number.
    let handle = unsafe { OpenThread(THREAD_QUERY_LIMITED_INFORMATION, 0, u32::try_from(tid).ok()?) };
    if handle.is_null() {
        return None;
    }
    let zero = FILETIME { dwLowDateTime: 0, dwHighDateTime: 0 };
    let (mut a, mut b, mut kernel, mut user) = (zero, zero, zero, zero);
    // SAFETY: the handle just opened and our own variables.
    let ok = unsafe { GetThreadTimes(handle, &mut a, &mut b, &mut kernel, &mut user) } != 0;
    // SAFETY: the handle just opened.
    unsafe { CloseHandle(handle) };
    if !ok {
        return None;
    }
    let t = |f: FILETIME| (u64::from(f.dwHighDateTime) << 32) | u64::from(f.dwLowDateTime);
    let now = t(kernel) + t(user);
    let mut last = LAST.lock().unwrap_or_else(|e| e.into_inner());
    let was = last.get_or_insert_with(Default::default).insert(tid, now).unwrap_or(0);
    Some(now.saturating_sub(was) as f64 / 10_000.0)
}

/// The CPU's performance counter now.
pub(crate) fn qpc() -> u64 {
    let mut now = 0i64;
    // SAFETY: writes our variable.
    unsafe { windows_sys::Win32::System::Performance::QueryPerformanceCounter(&mut now) };
    now as u64
}

/// Ticks a second of [`qpc`].
fn qpc_frequency() -> u64 {
    static F: std::sync::OnceLock<u64> = std::sync::OnceLock::new();
    *F.get_or_init(|| {
        let mut f = 0i64;
        // SAFETY: writes our variable.
        unsafe { windows_sys::Win32::System::Performance::QueryPerformanceFrequency(&mut f) };
        f.max(1) as u64
    })
}

/// A list of `kind` begins here: the first timestamp of a pair.
pub(crate) fn begin(list: &ID3D12GraphicsCommandList, kind: Kind) -> Span {
    if !on() {
        return Span::NONE;
    }
    let mut meter = METER.lock().unwrap_or_else(|e| e.into_inner());
    let Some(m) = meter.get_or_insert_with(make) else {
        return Span::NONE;
    };
    // The ring must not come round to pairs that were not read yet.
    if m.pending.len() as u32 >= PAIRS - 64 {
        return Span::NONE;
    }
    let pair = m.next;
    m.next = (m.next + 1) % PAIRS;
    m.pending.push_back((pair, kind, std::time::Instant::now()));
    // SAFETY: an open list and our query heap.
    unsafe { list.EndQuery(&m.heap, D3D12_QUERY_TYPE_TIMESTAMP, pair * 2) };
    Span(pair)
}

/// The list ends here: the pair's second timestamp, and both go to the
/// read-back buffer when the card has run the list.
pub(crate) fn end(list: &ID3D12GraphicsCommandList, span: Span) {
    if span.0 == u32::MAX {
        return;
    }
    let meter = METER.lock().unwrap_or_else(|e| e.into_inner());
    let Some(Some(m)) = meter.as_ref() else {
        return;
    };
    // SAFETY: an open list, our heap and our read-back buffer, the pair's
    // own sixteen bytes of it.
    unsafe {
        list.EndQuery(&m.heap, D3D12_QUERY_TYPE_TIMESTAMP, span.0 * 2 + 1);
        list.ResolveQueryData(&m.heap, D3D12_QUERY_TYPE_TIMESTAMP, span.0 * 2, 2, &m.back, u64::from(span.0) * 16);
    }
}

/// Whether the card's time is also measured pipeline by pipeline inside the
/// title's lists (`VICTORY_CARD_METER_PIPELINES=1`; off by default: two
/// more queries and a resolve at every change of pipeline).
pub(crate) fn pipelines() -> bool {
    static ON: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *ON.get_or_init(|| on() && std::env::var_os("VICTORY_CARD_METER_PIPELINES").is_some_and(|v| v == "1"))
}

/// The pipeline `name` is bound on `list` here: the first timestamp of a
/// pair that [`end`] closes where the next pipeline is bound or the list
/// ends. What the card does between the two (the draws or dispatches of
/// that pipeline, and what the layer records around them) is that
/// pipeline's time in the table.
pub(crate) fn begin_named(list: &ID3D12GraphicsCommandList, name: &str) -> Span {
    let span = begin(list, Kind::Pipeline);
    if span.0 != u32::MAX {
        let mut meter = METER.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(Some(m)) = meter.as_mut() {
            m.names.insert(span.0, name.to_owned());
        }
    }
    span
}

/// What the layer itself records on one of the title's lists, measured on
/// the card while this lives, under `what` (with
/// `VICTORY_CARD_METER_PIPELINES=1` alone; nothing otherwise). It is a row
/// of the table by pipeline: the pipeline's own row around it still holds
/// it, so this row says how much of the card's time is ours.
pub(crate) struct Ours<'a>(Option<(&'a ID3D12GraphicsCommandList, Span)>);

pub(crate) fn ours<'a>(list: &'a ID3D12GraphicsCommandList, what: &str) -> Ours<'a> {
    if !pipelines() {
        return Ours(None);
    }
    let span = begin_named(list, what);
    Ours((span.0 != u32::MAX).then_some((list, span)))
}

impl Drop for Ours<'_> {
    fn drop(&mut self) {
        if let Some((list, span)) = self.0.take() {
            end(list, span);
        }
    }
}

/// [`end`] for one of the title's lists, with what it mostly is: the
/// pipelines it binds (`names`, in order, as the list keeps them). Every
/// 256 frames the card's time is logged by that name: which of the title's
/// passes the card's time goes to, in a run like any other (the timing run
/// that names every command sends each list alone and needs the
/// device-removed notes).
pub(crate) fn end_named(list: &ID3D12GraphicsCommandList, span: Span, names: &std::collections::BTreeSet<String>) {
    if span.0 == u32::MAX {
        return;
    }
    end(list, span);
    let name = name_of(names);
    let mut meter = METER.lock().unwrap_or_else(|e| e.into_inner());
    if let Some(Some(m)) = meter.as_mut() {
        m.names.insert(span.0, name);
    }
}

/// A list's name in the table: how many pipelines it binds and the first
/// two of them (the set is in the order of the names, so a pass has the
/// same name every frame).
fn name_of(names: &std::collections::BTreeSet<String>) -> String {
    let short = |n: &String| n.chars().take(60).collect::<String>();
    let mut first = names.iter();
    match (first.next(), first.next()) {
        (None, _) => "no pipeline (copies, clears, barriers)".to_string(),
        (Some(a), None) => format!("1 pipeline: {}", short(a)),
        (Some(a), Some(b)) => format!("{} pipelines: {} / {}", names.len(), short(a), short(b)),
    }
}

/// Microseconds between two timestamps of a clock of `frequency` ticks a
/// second; 0 if the second is not after the first (a pair the card has not
/// written, or a list that never ran).
fn micros(begin: u64, end: u64, frequency: u64) -> u64 {
    if end <= begin || frequency == 0 {
        return 0;
    }
    ((end - begin) as u128 * 1_000_000 / frequency as u128).min(10_000_000) as u64
}

/// The pairs recorded long enough ago are read and added to the totals the
/// frame-rate line prints ([`line`]). Called once a frame.
pub(crate) fn collect() {
    if !on() {
        return;
    }
    let mut meter = METER.lock().unwrap_or_else(|e| e.into_inner());
    let Some(Some(m)) = meter.as_mut() else {
        return;
    };
    let now = std::time::Instant::now();
    while let Some(&(pair, kind, at)) = m.pending.front() {
        if now.duration_since(at) < AFTER {
            break;
        }
        m.pending.pop_front();
        // SAFETY: the pair's sixteen bytes of the mapped read-back buffer;
        // the card wrote them long ago or never.
        let (begin, end) = unsafe {
            let p = (m.mapped as *const u64).add(pair as usize * 2);
            (p.read_volatile(), p.add(1).read_volatile())
        };
        if std::mem::replace(&mut m.seen[pair as usize], (begin, end)) == (begin, end) {
            continue;
        }
        let us = micros(begin, end, m.frequency);
        if us > 0 && !matches!(kind, Kind::Pipeline) && m.spans.len() < 1 << 20 {
            m.spans.push((begin, end, pair));
        }
        match kind {
            Kind::Sync => {
                TOTALS[0].fetch_add(us, Relaxed);
                TOTALS[1].fetch_add(1, Relaxed);
            }
            Kind::Check => {
                TOTALS[2].fetch_add(us, Relaxed);
                TOTALS[3].fetch_add(1, Relaxed);
            }
            Kind::Lists => {
                TOTALS[4].fetch_add(us, Relaxed);
                TOTALS[5].fetch_add(1, Relaxed);
                let tag = usize::from(std::mem::take(&mut m.tags[pair as usize]).min(3));
                m.by_tag[tag].0 += us;
                m.by_tag[tag].1 += 1;
                if let Some(name) = m.names.remove(&pair) {
                    let e = m.by_name.entry(name).or_insert((0, 0));
                    e.0 += 1;
                    e.1 += us;
                }
            }
            Kind::Pipeline => {
                if let Some(name) = m.names.remove(&pair) {
                    let e = m.by_pipeline.entry(name).or_insert((0, 0));
                    e.0 += 1;
                    e.1 += us;
                }
            }
        }
    }
    m.frames += 1;
    if m.frames >= 256 {
        let frames = m.frames as f64;
        let calibration = crate::host::host().and_then(|h| h.clock_calibration());
        coverage(&mut m.spans, &mut m.cpu, m.frequency, calibration, frames);
        let mut table: Vec<(String, (u64, u64))> = m.by_name.drain().collect();
        table.sort_by_key(|&(_, (_, us))| std::cmp::Reverse(us));
        let all: u64 = table.iter().map(|&(_, (_, us))| us).sum();
        tracing::info!(
            "card time of the title's lists by what they bind, per frame over {} frames: {:.1} ms in {:.0} lists of {} kinds; the largest follow",
            m.frames,
            all as f64 / 1e3 / frames,
            table.iter().map(|&(_, (n, _))| n).sum::<u64>() as f64 / frames,
            table.len()
        );
        for (name, (n, us)) in table.into_iter().take(24) {
            tracing::info!("  card {:6.2} ms a frame in {:5.1} lists: {name}", us as f64 / 1e3 / frames, n as f64 / frames);
        }
        if !m.by_pipeline.is_empty() {
            let mut table: Vec<(String, (u64, u64))> = m.by_pipeline.drain().collect();
            table.sort_by_key(|&(_, (_, us))| std::cmp::Reverse(us));
            let all: u64 = table.iter().map(|&(_, (_, us))| us).sum();
            tracing::info!(
                "card time by pipeline (from where it is bound to where the next is), per frame over {} frames: {:.1} ms in {:.0} bindings of {} pipelines; the largest follow",
                m.frames,
                all as f64 / 1e3 / frames,
                table.iter().map(|&(_, (n, _))| n).sum::<u64>() as f64 / frames,
                table.len()
            );
            for (name, (n, us)) in table.into_iter().take(48) {
                tracing::info!(
                    "  pipeline {:6.2} ms a frame in {:6.1} bindings ({:7.1} us each): {name}",
                    us as f64 / 1e3 / frames,
                    n as f64 / frames,
                    us as f64 / n.max(1) as f64
                );
            }
        }
        m.frames = 0;
    }
}

/// Of the lists' begins and ends since the last table: from the first begin to the last end, how
/// much the lists cover (overlaps counted once) and the gaps between them by size, per frame. A
/// gap is the card between two lists: idle with nothing of ours queued, or with work queued that
/// is not in a list (a submission's start, a wait for a fence).
///
/// Of the gaps over 2 ms, what the list that ended each was waiting for, by the CPU's clock put on
/// the card's (`calibration`): the title to submit it, its translation to close it, its
/// submission's preparing to reach it ([`tag`]), and after that (the rest of the preparing, the
/// send, the card starting it).
fn coverage(
    spans: &mut Vec<(u64, u64, u32)>,
    cpu: &mut [[u64; 4]],
    frequency: u64,
    calibration: Option<(u64, u64)>,
    frames: f64,
) {
    if spans.len() < 2 || frequency == 0 {
        spans.clear();
        return;
    }
    spans.sort_unstable();
    let us = |ticks: u64| ticks as f64 * 1e6 / frequency as f64;
    // A CPU counter on the card's clock.
    let on_card = |qpc: u64| -> Option<u64> {
        let (gpu, at) = calibration?;
        if qpc == 0 {
            return None;
        }
        let d = (i128::from(qpc) - i128::from(at)) * i128::from(frequency) / i128::from(qpc_frequency());
        u64::try_from(i128::from(gpu) + d).ok()
    };
    const EDGES: [f64; 6] = [5.0, 20.0, 100.0, 500.0, 2000.0, f64::MAX];
    let mut gaps = [(0u64, 0f64); 6];
    // Of the big gaps: the title, the translation, the queue before its preparing, the rest; not known.
    let mut why = [0f64; 5];
    // Of the title's part: until the last thing it was told in the gap, by what that was; after it;
    // with nothing told in the gap.
    let mut told_split = [0f64; 5];
    // The title's threads that submitted the lists that ended big gaps, and their part.
    let mut submitters: std::collections::HashMap<u64, f64> = std::collections::HashMap::new();
    let told: Vec<(u64, u8)> = {
        let t = TOLD.lock().unwrap_or_else(|e| e.into_inner());
        t.iter().filter_map(|&(q, w)| on_card(q).map(|g| (g, w))).collect()
    };
    let (mut covered, mut at) = (0f64, (spans[0].0, spans[0].1));
    let stamped = spans.iter().filter(|s| cpu.get(s.2 as usize).is_some_and(|c| c[0] != 0)).count();
    for (i, &(b, e, _)) in spans.iter().enumerate().skip(1) {
        if b <= at.1 {
            at.1 = at.1.max(e);
            continue;
        }
        covered += us(at.1 - at.0);
        let gap = us(b - at.1);
        // (A gap of more than a second: the card's clock went on with nothing of ours; not counted.)
        if gap < 1e6 {
            let k = EDGES.iter().position(|&edge| gap < edge).unwrap_or(5);
            gaps[k].0 += 1;
            gaps[k].1 += gap;
            if k == 5 {
                // The first of the title's lists from here (a submission begins with lists of
                // ours, which have no stamps).
                let stamps = spans[i..]
                    .iter()
                    .take(32)
                    .filter_map(|s| cpu.get(s.2 as usize).copied())
                    .find(|c| c[0] != 0)
                    .unwrap_or_default();
                match (on_card(stamps[0]), on_card(stamps[1]), on_card(stamps[2])) {
                    (Some(submitted), Some(closed), Some(prepared)) => {
                        let (g0, g1) = (at.1, b);
                        let part = |from: u64, to: u64| us(to.min(g1).saturating_sub(from.max(g0)));
                        let title = part(g0, submitted);
                        if title > 0.0 {
                            *submitters.entry(stamps[3]).or_default() += title;
                            let end = submitted.min(g1);
                            let at_told = told.partition_point(|&(g, _)| g <= end);
                            match at_told.checked_sub(1).map(|i| told[i]).filter(|&(g, _)| g >= g0) {
                                Some((g, what)) => {
                                    told_split[usize::from(what).min(2)] += us(g - g0);
                                    told_split[3] += us(end - g);
                                }
                                None => told_split[4] += title,
                            }
                        }
                        why[0] += title;
                        why[1] += part(submitted.max(g0), closed);
                        why[2] += part(submitted.max(closed).max(g0), prepared);
                        why[3] += part(submitted.max(closed).max(prepared).max(g0), g1);
                    }
                    _ => why[4] += gap,
                }
            }
        }
        at = (b, e);
    }
    covered += us(at.1 - at.0);
    let span = us(spans.last().map_or(0, |s| s.1).max(at.1) - spans[0].0);
    let all: f64 = gaps.iter().map(|g| g.1).sum();
    let names = ["<5 us", "5-20", "20-100", "100-500", "0.5-2 ms", ">2 ms"];
    let parts: Vec<String> = gaps
        .iter()
        .zip(names)
        .map(|(&(n, t), name)| format!("{name}: {:.1} a frame, {:.2} ms", n as f64 / frames, t / 1e3 / frames))
        .collect();
    tracing::info!(
        "the card's lists over {frames:.0} frames, per frame: {:.1} ms covered by lists of {:.1} ms from the first to the last ({:.0} %), {:.1} ms in gaps between them; gaps by size: {}",
        covered / 1e3 / frames,
        span / 1e3 / frames,
        100.0 * covered / span.max(1.0),
        all / 1e3 / frames,
        parts.join(", ")
    );
    let ms = |v: f64| v / 1e3 / frames;
    tracing::info!(
        "the card's gaps over 2 ms, per frame, by what the list that ended each waited for: the title to submit it {:.1} ms, \
         its translation to close it {:.1} ms, its submission's preparing to reach it {:.1} ms, the rest of that preparing, \
         the send and the card starting it {:.1} ms; not known {:.1} ms ({stamped} of {} lists stamped, calibrated {})",
        ms(why[0]),
        ms(why[1]),
        ms(why[2]),
        ms(why[3]),
        ms(why[4]),
        spans.len(),
        calibration.is_some()
    );
    let mut by: Vec<(u64, f64)> = submitters.into_iter().collect();
    by.sort_by(|a, b| b.1.total_cmp(&a.1));
    let by: Vec<String> = by
        .iter()
        .take(4)
        .map(|&(tid, t)| match thread_cpu(tid) {
            Some(cpu) => format!("thread {tid} {:.1} ms (its CPU time {:.1} ms a frame)", ms(t), cpu / frames),
            None => format!("thread {tid} {:.1} ms", ms(t)),
        })
        .collect();
    tracing::info!(
        "of the title's part of those gaps, per frame: until the last it was told in the gap, a fence we moved {:.1} ms, a \
         bottom-of-pipe write landed {:.1} ms, a frame event {:.1} ms; from that until it submitted {:.1} ms; nothing told in \
         the gap {:.1} ms; by the thread that submitted: {}",
        ms(told_split[0]),
        ms(told_split[1]),
        ms(told_split[2]),
        ms(told_split[3]),
        ms(told_split[4]),
        by.join(", ")
    );
    spans.clear();
    cpu.iter_mut().for_each(|c| *c = [0; 4]);
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_list_is_named_by_the_pipelines_it_binds() {
        let mut names = std::collections::BTreeSet::new();
        assert_eq!(name_of(&names), "no pipeline (copies, clears, barriers)");
        names.insert("compute CS_Blur".to_string());
        assert_eq!(name_of(&names), "1 pipeline: compute CS_Blur");
        names.insert("mesh VS_A, pixel PS_B".to_string());
        names.insert("a".repeat(100));
        assert_eq!(name_of(&names), format!("3 pipelines: {} / compute CS_Blur", "a".repeat(60)));
    }

    #[test]
    fn a_pairs_length_is_in_microseconds_of_the_queues_clock() {
        assert_eq!(micros(1_000, 11_000, 10_000_000), 1_000);
        assert_eq!(micros(0, 25_000_000, 25_000_000), 1_000_000);
        // Not written, or the wrong way round: nothing.
        assert_eq!(micros(5, 5, 1_000), 0);
        assert_eq!(micros(9, 5, 1_000), 0);
        assert_eq!(micros(1, 2, 0), 0);
        // A stale second stamp from the ring's last round cannot add hours.
        assert_eq!(micros(1, u64::MAX, 1), 10_000_000);
    }
}
