//! A sampling profiler of the layer's own threads, in every build:
//! `VICTORY_SAMPLER=<start s>,<seconds>,<file>`. From `start` seconds after the first memory line
//! for `seconds`, a thread of its own stops each sampled thread in turn (about every half
//! millisecond each), reads its registers, walks its stack by the images' unwind data and lets it
//! go; at the end the addresses are named from the build's symbols and `file` gets, per group of
//! threads (`victory-list-3` is `victory-list`), the functions by the share of samples they are in
//! (inclusive) and on top of (self), and the stacks folded (`file.folded`: one line a stack, the
//! outermost frame first, then the count).
//!
//! `VICTORY_SAMPLER_THREADS`: the name prefixes sampled (comma-separated; unset, the threads the
//! frame waits for: list, submit, send, relay, wide, views, under, land, records, late-wait,
//! aside, heap-sync). Nothing is allocated while a thread is stopped (it may hold the allocator's
//! lock): stacks go into room made before.

#![cfg(windows)]

use std::collections::HashMap;
use std::io::Write as _;
use std::sync::OnceLock;

use windows_sys::Win32::Foundation::{CloseHandle, HANDLE};
use windows_sys::Win32::System::Diagnostics::Debug::{
    CONTEXT, CONTEXT_CONTROL_AMD64, CONTEXT_INTEGER_AMD64, GetThreadContext, IMAGE_RUNTIME_FUNCTION_ENTRY,
    RtlLookupFunctionEntry, RtlVirtualUnwind, SYMBOL_INFOW, SYMOPT_DEFERRED_LOADS, SYMOPT_UNDNAME, SymFromAddrW,
    SymInitializeW, SymSetOptions,
};
use windows_sys::Win32::System::Diagnostics::ToolHelp::{
    CreateToolhelp32Snapshot, TH32CS_SNAPTHREAD, THREADENTRY32, Thread32First, Thread32Next,
};
use windows_sys::Win32::System::Threading::{
    GetCurrentProcess, GetCurrentProcessId, GetCurrentThreadId, GetThreadDescription, OpenThread, ResumeThread,
    SuspendThread, THREAD_GET_CONTEXT, THREAD_QUERY_LIMITED_INFORMATION, THREAD_SUSPEND_RESUME,
};

/// Frames kept of a stack, innermost first.
const DEPTH: usize = 64;

struct Asked {
    start_s: u64,
    seconds: u64,
    file: String,
    prefixes: Vec<String>,
}

fn asked() -> Option<&'static Asked> {
    static ASKED: OnceLock<Option<Asked>> = OnceLock::new();
    ASKED
        .get_or_init(|| {
            let v = std::env::var("VICTORY_SAMPLER").ok()?;
            let mut parts = v.splitn(3, ',');
            let start_s = parts.next()?.trim().parse().ok()?;
            let seconds = parts.next()?.trim().parse().ok()?;
            let file = parts.next()?.trim().to_owned();
            let prefixes = std::env::var("VICTORY_SAMPLER_THREADS")
                .unwrap_or_else(|_| {
                    "victory-list,victory-submit,victory-send,victory-relay,victory-wide,victory-views,victory-under,victory-land,victory-records,victory-late-wait,victory-aside,victory-heap-sync".to_owned()
                })
                .split(',')
                .map(|p| p.trim().to_owned())
                .filter(|p| !p.is_empty())
                .collect();
            Some(Asked { start_s, seconds, file, prefixes })
        })
        .as_ref()
}

/// Starts the sampler once, if asked for (called with the memory line).
pub(crate) fn start() {
    static ONCE: std::sync::Once = std::sync::Once::new();
    let Some(a) = asked() else { return };
    ONCE.call_once(|| {
        let _ = std::thread::Builder::new().name("victory-profiler".into()).spawn(move || {
            std::thread::sleep(std::time::Duration::from_secs(a.start_s));
            run(a);
        });
    });
}

/// A thread sampled: its handle and group name.
struct Target {
    handle: HANDLE,
    group: String,
}

fn targets(prefixes: &[String]) -> Vec<Target> {
    let mut found = Vec::new();
    // SAFETY: plain calls; the entry is ours and sized.
    unsafe {
        let snap = CreateToolhelp32Snapshot(TH32CS_SNAPTHREAD, 0);
        if snap.is_null() || snap as isize == -1 {
            return found;
        }
        let me = GetCurrentProcessId();
        let self_tid = GetCurrentThreadId();
        let mut e: THREADENTRY32 = std::mem::zeroed();
        e.dwSize = size_of::<THREADENTRY32>() as u32;
        let mut ok = Thread32First(snap, &mut e) != 0;
        while ok {
            if e.th32OwnerProcessID == me && e.th32ThreadID != self_tid {
                let h = OpenThread(THREAD_SUSPEND_RESUME | THREAD_GET_CONTEXT | THREAD_QUERY_LIMITED_INFORMATION, 0, e.th32ThreadID);
                if !h.is_null() {
                    let mut name: *mut u16 = std::ptr::null_mut();
                    let named = GetThreadDescription(h, &mut name) >= 0 && !name.is_null();
                    let text = if named {
                        let mut n = 0;
                        while *name.add(n) != 0 {
                            n += 1;
                        }
                        let s = String::from_utf16_lossy(std::slice::from_raw_parts(name, n));
                        windows_sys::Win32::Foundation::LocalFree(name.cast());
                        s
                    } else {
                        String::new()
                    };
                    // `title`: the threads with no name (the title's own), each a group by its id.
                    let title = text.is_empty() && prefixes.iter().any(|p| p == "title");
                    if title || (!text.is_empty() && prefixes.iter().any(|p| text.starts_with(p.as_str()))) {
                        let group = if title {
                            format!("title-{}", e.th32ThreadID)
                        } else {
                            text.trim_end_matches(|c: char| c.is_ascii_digit() || c == '-').to_owned()
                        };
                        found.push(Target { handle: h, group });
                    } else {
                        CloseHandle(h);
                    }
                }
            }
            ok = Thread32Next(snap, &mut e) != 0;
        }
        CloseHandle(snap);
    }
    found
}

/// The stack of a stopped thread into `out` (innermost first); how many frames.
///
/// # Safety
/// `ctx` holds the thread's registers; the thread stays stopped.
unsafe fn walk(ctx: &mut CONTEXT, out: &mut [u64; DEPTH]) -> usize {
    let mut n = 0;
    while n < DEPTH && ctx.Rip != 0 {
        out[n] = ctx.Rip;
        n += 1;
        let mut base = 0u64;
        // SAFETY: a plain lookup of the image's unwind data.
        let entry: *mut IMAGE_RUNTIME_FUNCTION_ENTRY = unsafe { RtlLookupFunctionEntry(ctx.Rip, &mut base, std::ptr::null_mut()) };
        if entry.is_null() {
            // A leaf: its return address is on top of the stack.
            if ctx.Rsp == 0 {
                break;
            }
            // SAFETY: the stopped thread's stack, in our process.
            ctx.Rip = unsafe { (ctx.Rsp as *const u64).read() };
            ctx.Rsp += 8;
        } else {
            let mut data: *mut core::ffi::c_void = std::ptr::null_mut();
            let mut frame = 0u64;
            // SAFETY: the unwind of a frame of the stopped thread, by its image's data.
            unsafe { RtlVirtualUnwind(0, base, ctx.Rip, entry, ctx, &mut data, &mut frame, std::ptr::null_mut()) };
        }
    }
    n
}

fn run(a: &Asked) {
    let targets = targets(&a.prefixes);
    tracing::info!(threads = targets.len(), seconds = a.seconds, "sampler: sampling the layer's threads (VICTORY_SAMPLER)");
    let most = (a.seconds as usize * 2000 * targets.len().max(1)).min(4_000_000);
    let mut frames: Vec<u64> = Vec::with_capacity(most * 8);
    // (group, start in `frames`, frames)
    let mut stacks: Vec<(u16, u32, u8)> = Vec::with_capacity(most);
    let groups: Vec<String> = {
        let mut g: Vec<String> = targets.iter().map(|t| t.group.clone()).collect();
        g.sort();
        g.dedup();
        g
    };
    let group_of: Vec<u16> = targets.iter().map(|t| groups.iter().position(|g| *g == t.group).unwrap_or(0) as u16).collect();
    let mut buf = [0u64; DEPTH];
    let end = std::time::Instant::now() + std::time::Duration::from_secs(a.seconds);
    let mut taken = 0u64;
    while std::time::Instant::now() < end && stacks.len() + targets.len() < most {
        for (i, t) in targets.iter().enumerate() {
            // SAFETY: a thread of ours, stopped while its registers and stack are read; nothing
            // allocated meanwhile (`buf` and the vectors' room are made already).
            let n = unsafe {
                if SuspendThread(t.handle) == u32::MAX {
                    continue;
                }
                let mut ctx: CONTEXT = std::mem::zeroed();
                ctx.ContextFlags = CONTEXT_CONTROL_AMD64 | CONTEXT_INTEGER_AMD64;
                let n = if GetThreadContext(t.handle, &mut ctx) != 0 { walk(&mut ctx, &mut buf) } else { 0 };
                ResumeThread(t.handle);
                n
            };
            if n > 0 && frames.len() + n <= frames.capacity() {
                stacks.push((group_of[i], frames.len() as u32, n as u8));
                frames.extend_from_slice(&buf[..n]);
                taken += 1;
            }
        }
        std::thread::sleep(std::time::Duration::from_micros(500));
    }
    for t in &targets {
        // SAFETY: handles we opened.
        unsafe { CloseHandle(t.handle) };
    }
    tracing::info!(samples = taken, "sampler: done, naming the addresses");
    write_out(a, &groups, &stacks, &frames);
}

fn names(addresses: impl Iterator<Item = u64>) -> HashMap<u64, String> {
    let mut named = HashMap::new();
    // SAFETY: the process's own symbol handler, on this thread only.
    unsafe {
        let process = GetCurrentProcess();
        SymSetOptions(SYMOPT_UNDNAME | SYMOPT_DEFERRED_LOADS);
        SymInitializeW(process, std::ptr::null(), 1);
        const MAX_NAME: usize = 512;
        #[repr(C)]
        struct Room {
            info: SYMBOL_INFOW,
            more: [u16; MAX_NAME],
        }
        let mut room: Box<Room> = Box::new(std::mem::zeroed());
        for addr in addresses {
            if named.contains_key(&addr) {
                continue;
            }
            room.info.SizeOfStruct = size_of::<SYMBOL_INFOW>() as u32;
            room.info.MaxNameLen = MAX_NAME as u32;
            let mut disp = 0u64;
            let name = if SymFromAddrW(process, addr, &mut disp, &mut room.info) != 0 {
                let len = (room.info.NameLen as usize).min(MAX_NAME);
                String::from_utf16_lossy(std::slice::from_raw_parts(room.info.Name.as_ptr(), len))
            } else {
                format!("{addr:#x}")
            };
            named.insert(addr, name);
        }
    }
    named
}

fn write_out(a: &Asked, groups: &[String], stacks: &[(u16, u32, u8)], frames: &[u64]) {
    let named = names(frames.iter().copied());
    let clean = |s: &str| s.replace("victory_gpu::", "").replace("victory_hle::", "hle::");
    let mut text = String::new();
    let mut folded: HashMap<String, u64> = HashMap::new();
    for (g, group) in groups.iter().enumerate() {
        let mine: Vec<&(u16, u32, u8)> = stacks.iter().filter(|s| s.0 as usize == g).collect();
        if mine.is_empty() {
            continue;
        }
        let total = mine.len() as f64;
        let mut incl: HashMap<String, u64> = HashMap::new();
        let mut top: HashMap<String, u64> = HashMap::new();
        for &&(_, at, n) in &mine {
            let f = &frames[at as usize..at as usize + n as usize];
            let names: Vec<String> = f.iter().map(|x| clean(named.get(x).map_or("?", String::as_str))).collect();
            *top.entry(names[0].clone()).or_default() += 1;
            let mut seen = std::collections::HashSet::new();
            for nm in &names {
                if seen.insert(nm.clone()) {
                    *incl.entry(nm.clone()).or_default() += 1;
                }
            }
            let line: Vec<&str> = std::iter::once(group.as_str()).chain(names.iter().rev().map(String::as_str)).collect();
            *folded.entry(line.join(";")).or_default() += 1;
        }
        let mut incl: Vec<_> = incl.into_iter().collect();
        incl.sort_by_key(|e| std::cmp::Reverse(e.1));
        let mut top: Vec<_> = top.into_iter().collect();
        top.sort_by_key(|e| std::cmp::Reverse(e.1));
        text.push_str(&format!("== {group}: {} samples\n-- inclusive\n", mine.len()));
        for (k, v) in incl.iter().take(70) {
            text.push_str(&format!("{:6.2}%  {k}\n", 100.0 * *v as f64 / total));
        }
        text.push_str("-- self (top of stack)\n");
        for (k, v) in top.iter().take(45) {
            text.push_str(&format!("{:6.2}%  {k}\n", 100.0 * *v as f64 / total));
        }
        text.push('\n');
    }
    // The executable's base, for naming its addresses afterwards (`cdb -z`, where it lies at
    // 0x140000000) when the symbol handler here could not.
    // SAFETY: a plain query of our own image.
    let base = unsafe { windows_sys::Win32::System::LibraryLoader::GetModuleHandleW(std::ptr::null()) } as u64;
    text.insert_str(0, &format!("base {base:#x}
"));
    let _ = std::fs::write(&a.file, text);
    if let Ok(mut f) = std::fs::File::create(format!("{}.folded", a.file)) {
        for (k, v) in folded {
            let _ = writeln!(f, "{k} {v}");
        }
    }
    tracing::info!(file = %a.file, "sampler: written");
}
