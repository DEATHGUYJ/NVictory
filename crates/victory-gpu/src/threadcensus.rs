//! Where the process's CPU time goes, by thread, every five seconds beside
//! the memory line (`threads:`; `VICTORY_THREAD_CENSUS=0` leaves it out).
//!
//! Each thread's cycles since the last line (`QueryThreadCycleTime`, read as
//! the processor's time-stamp counter, which it counts in on this hardware)
//! as a share of one core, and its priority. Threads are grouped by their
//! name (ours are `victory-*`; a number at the end is dropped) or, unnamed,
//! by priority: the title's own threads and the driver's are unnamed. On a
//! CPU that is full, what the frame's threads get of it is what a placement
//! or priority change can move: the submitting thread's share against the
//! time the frame-rate line says it spends preparing is how much of its
//! working time it actually ran.

use std::collections::HashMap;
use std::sync::Mutex;
use std::time::{Duration, Instant};

/// Whether the line is made (`VICTORY_THREAD_CENSUS=0`: not).
fn on() -> bool {
    static ON: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *ON.get_or_init(|| std::env::var_os("VICTORY_THREAD_CENSUS").is_none_or(|v| v != "0"))
}

/// Time-stamp counter ticks a second, measured once against the clock.
fn tsc_hz() -> f64 {
    static HZ: std::sync::OnceLock<f64> = std::sync::OnceLock::new();
    *HZ.get_or_init(|| {
        // SAFETY: reading the time-stamp counter has no requirements.
        let (t0, c0) = (Instant::now(), unsafe { core::arch::x86_64::_rdtsc() });
        std::thread::sleep(Duration::from_millis(50));
        // SAFETY: as above.
        let (t1, c1) = (Instant::now(), unsafe { core::arch::x86_64::_rdtsc() });
        (c1.wrapping_sub(c0)) as f64 / (t1 - t0).as_secs_f64()
    })
}

#[link(name = "kernel32")]
unsafe extern "system" {
    /// (In windows-sys behind a feature this crate does not take.)
    fn QueryThreadCycleTime(thread: windows_sys::Win32::Foundation::HANDLE, cycles: *mut u64) -> i32;
}

/// One thread as seen now: id, name (empty if none), priority, cycles.
#[derive(Clone, Debug)]
pub(crate) struct Seen {
    pub(crate) id: u32,
    pub(crate) name: String,
    pub(crate) priority: i32,
    pub(crate) cycles: u64,
}

/// The threads of this process now.
fn threads() -> Vec<Seen> {
    use windows_sys::Win32::Foundation::{CloseHandle, INVALID_HANDLE_VALUE, LocalFree};
    use windows_sys::Win32::System::Diagnostics::ToolHelp::{
        CreateToolhelp32Snapshot, TH32CS_SNAPTHREAD, THREADENTRY32, Thread32First, Thread32Next,
    };
    use windows_sys::Win32::System::Threading::{
        GetCurrentProcessId, GetThreadDescription, GetThreadPriority, OpenThread, THREAD_QUERY_LIMITED_INFORMATION,
    };
    let mut out = Vec::new();
    // SAFETY: a snapshot of the system's threads, closed below.
    let snap = unsafe { CreateToolhelp32Snapshot(TH32CS_SNAPTHREAD, 0) };
    if snap == INVALID_HANDLE_VALUE || snap.is_null() {
        return out;
    }
    // SAFETY: plain data the calls fill in, with its size set.
    let mut entry: THREADENTRY32 = unsafe { std::mem::zeroed() };
    entry.dwSize = size_of::<THREADENTRY32>() as u32;
    // SAFETY: our own process id.
    let me = unsafe { GetCurrentProcessId() };
    // SAFETY: the snapshot and an entry of the right size.
    let mut more = unsafe { Thread32First(snap, &mut entry) } != 0;
    while more {
        if entry.th32OwnerProcessID == me {
            // SAFETY: a thread of ours, opened to be asked about only.
            let thread = unsafe { OpenThread(THREAD_QUERY_LIMITED_INFORMATION, 0, entry.th32ThreadID) };
            if !thread.is_null() {
                let mut cycles = 0u64;
                // SAFETY: an open thread handle and an out pointer.
                unsafe { QueryThreadCycleTime(thread, &mut cycles) };
                // SAFETY: as above.
                let priority = unsafe { GetThreadPriority(thread) };
                let mut text: windows_sys::core::PWSTR = std::ptr::null_mut();
                // SAFETY: as above; the text is the system's, freed below.
                let name = if unsafe { GetThreadDescription(thread, &mut text) } >= 0 && !text.is_null() {
                    // SAFETY: a nul-terminated string the system made.
                    let n = unsafe { (0..).take_while(|&i| *text.add(i) != 0).count() };
                    // SAFETY: `n` characters there.
                    let s = String::from_utf16_lossy(unsafe { std::slice::from_raw_parts(text, n) });
                    // SAFETY: the system's allocation, once.
                    unsafe { LocalFree(text.cast()) };
                    s
                } else {
                    String::new()
                };
                // SAFETY: opened above.
                unsafe { CloseHandle(thread) };
                out.push(Seen { id: entry.th32ThreadID, name, priority, cycles });
            }
        }
        // SAFETY: as for the first.
        more = unsafe { Thread32Next(snap, &mut entry) } != 0;
    }
    // SAFETY: opened above.
    unsafe { CloseHandle(snap) };
    out
}

/// The group a thread is counted in: its name without a number at the end,
/// or, unnamed, its priority.
pub(crate) fn group(name: &str, priority: i32) -> String {
    if name.is_empty() {
        return format!("unnamed p{priority:+}");
    }
    let trimmed = name.trim_end_matches(|c: char| c.is_ascii_digit());
    let trimmed = trimmed.strip_suffix('-').unwrap_or(trimmed);
    if trimmed.is_empty() { name.to_owned() } else { trimmed.to_owned() }
}

/// Per thread, the share of one core between two looks `seconds` apart.
pub(crate) fn shares(before: &HashMap<u32, u64>, now: &[Seen], seconds: f64, hz: f64) -> Vec<(Seen, f64)> {
    now.iter()
        .filter_map(|t| {
            let was = *before.get(&t.id)?;
            Some((t.clone(), t.cycles.saturating_sub(was) as f64 / (hz * seconds)))
        })
        .collect()
}

static LAST: Mutex<Option<(Instant, HashMap<u32, u64>)>> = Mutex::new(None);

/// The highest priority (-2 to 2) at which the title's threads (unnamed: the
/// title's and the driver's; not time-critical ones, such as audio) used at
/// least half a core at the last line; `i32::MIN` before the first line or
/// with none. The threads a frame waits for follow it (`crate::cores`).
pub(crate) static TITLE_TOP: std::sync::atomic::AtomicI32 = std::sync::atomic::AtomicI32::new(i32::MIN);

/// Of `shares`, the highest priority from -2 to 2 whose unnamed threads used
/// half a core or more together.
pub(crate) fn title_top(shares: &[(Seen, f64)]) -> Option<i32> {
    let mut by = [0.0f64; 5];
    for (t, s) in shares {
        if t.name.is_empty() && (-2..=2).contains(&t.priority) {
            by[(t.priority + 2) as usize] += s;
        }
    }
    (0..5).rev().find(|&i| by[i] >= 0.5).map(|i| i as i32 - 2)
}

/// The line, on the memory line's thread (`crate::procmem::line`).
pub(crate) fn line() {
    if !on() {
        return;
    }
    let hz = tsc_hz();
    let now = threads();
    let at = Instant::now();
    let mut last = LAST.lock().unwrap_or_else(|e| e.into_inner());
    let cycles: HashMap<u32, u64> = now.iter().map(|t| (t.id, t.cycles)).collect();
    let Some((then, before)) = last.replace((at, cycles)) else {
        return;
    };
    drop(last);
    let seconds = (at - then).as_secs_f64();
    if seconds <= 0.5 {
        return;
    }
    let shares = shares(&before, &now, seconds, hz);
    TITLE_TOP.store(title_top(&shares).unwrap_or(i32::MIN), std::sync::atomic::Ordering::Relaxed);
    let mut groups: HashMap<String, (f64, u32)> = HashMap::new();
    for (t, s) in &shares {
        let g = groups.entry(group(&t.name, t.priority)).or_default();
        g.0 += s;
        g.1 += 1;
    }
    let total: f64 = groups.values().map(|g| g.0).sum();
    let mut groups: Vec<(String, (f64, u32))> = groups.into_iter().collect();
    groups.sort_by(|a, b| b.1.0.total_cmp(&a.1.0));
    let mut busiest = shares;
    busiest.sort_by(|a, b| b.1.total_cmp(&a.1));
    tracing::info!(
        "threads: {:.2} cores used by the process over {:.1} s; by group (cores, threads): {}; busiest: {}",
        total,
        seconds,
        groups.iter().take(16).map(|(g, (c, n))| format!("{g} {c:.2} ({n})")).collect::<Vec<_>>().join(", "),
        busiest
            .iter()
            .take(10)
            .map(|(t, s)| format!("{} p{:+} {:.0}%", if t.name.is_empty() { format!("#{}", t.id) } else { t.name.clone() }, t.priority, s * 100.0))
            .collect::<Vec<_>>()
            .join(", "),
    );
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn groups_drop_a_number_and_name_the_unnamed_by_priority() {
        assert_eq!(group("victory-list-3", 0), "victory-list");
        assert_eq!(group("victory-submit", 1), "victory-submit");
        assert_eq!(group("", 2), "unnamed p+2");
        assert_eq!(group("", -1), "unnamed p-1");
        assert_eq!(group("7", 0), "7");
    }

    #[test]
    fn the_title_top_is_the_highest_priority_with_half_a_core() {
        let t = |name: &str, priority: i32| Seen { id: 1, name: name.to_owned(), priority, cycles: 0 };
        let shares = vec![
            (t("", 2), 0.3),
            (t("", 2), 0.3),
            (t("", 15), 0.9),
            (t("victory-list-0", 1), 0.9),
            (t("", 0), 0.6),
        ];
        assert_eq!(title_top(&shares), Some(2));
        assert_eq!(title_top(&shares[2..]), Some(0));
        assert_eq!(title_top(&shares[2..4]), None);
    }

    #[test]
    fn a_busy_thread_counts_near_one_core() {
        let hz = tsc_hz();
        let me = unsafe { windows_sys::Win32::System::Threading::GetCurrentThreadId() };
        let find = || threads().into_iter().find(|t| t.id == me).map(|t| t.cycles).unwrap();
        let before: HashMap<u32, u64> = [(me, find())].into();
        let start = Instant::now();
        let mut x = 0u64;
        while start.elapsed() < Duration::from_millis(300) {
            x = std::hint::black_box(x.wrapping_mul(6364136223846793005).wrapping_add(1));
        }
        let seconds = start.elapsed().as_secs_f64();
        let now = vec![Seen { id: me, name: String::new(), priority: 0, cycles: find() }];
        let share = shares(&before, &now, seconds, hz)[0].1;
        assert!((0.6..1.3).contains(&share), "{share}");
    }
}
