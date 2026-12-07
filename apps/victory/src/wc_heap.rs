//! The title's write-combined heap committed as the title allocates from it
//! (`victory_hle::wcdemand`): the two entries of the heap's allocator class
//! detoured, from gamingwithhomie/larp (`apps/larp/src/hooks.rs`
//! `capacities`, `larp-game` `hooks.rs`; GPL-3.0-or-later). Build 1.0.2.1
//! (Xbox Series), whose bytes the detour compares before it writes.
//!
//! Why: the title commits the console's whole heap at its start (2.2 GB on a
//! Series X) and allocates about half of it; the rest was commit charge the
//! PC's page file had to back. `VICTORY_WC_ON_DEMAND=0`: as before.

use std::sync::atomic::{AtomicUsize, Ordering};

use crate::heap_table::Function;

/// `g_mem_wc_heap_allocator`, the heap's allocator object.
const ALLOCATOR: usize = 0x71C_2808;
/// `xmem_extheap_alloc_vfn(allocator, size, align) -> address`: four pushes
/// and the frame's allocation.
const ALLOC: Function = Function { rva: 0x221_A620, entry: &[0x41, 0x56, 0x56, 0x57, 0x53, 0x48, 0x83, 0xEC, 0x28], rip_relative: &[] };
/// `xmem_extheap_free_vfn(allocator, address)`: three pushes and the frame's
/// allocation.
const FREE: Function = Function { rva: 0x53E_A000, entry: &[0x56, 0x57, 0x53, 0x48, 0x83, 0xEC, 0x20], rip_relative: &[] };

/// The two entries as they were.
static ALLOC_ORIGINAL: AtomicUsize = AtomicUsize::new(0);
static FREE_ORIGINAL: AtomicUsize = AtomicUsize::new(0);

/// In place of the allocator's alloc: the function as it was, then the
/// pages of what it handed out are committed (if the allocator is the
/// write-combined heap's), before its caller has the address.
extern "system" fn alloc(allocator: u64, size: u64, align: u64) -> u64 {
    // SAFETY: the function as it was, with its arguments.
    let original: extern "system" fn(u64, u64, u64) -> u64 =
        unsafe { std::mem::transmute(ALLOC_ORIGINAL.load(Ordering::Acquire)) };
    let at = original(allocator, size, align);
    victory_hle::wcdemand::allocated(allocator as usize, at as usize, size as usize);
    at
}

/// In place of the allocator's free: the pages only this allocation holds
/// are given back, then the function as it was.
extern "system" fn free(allocator: u64, at: u64) -> u64 {
    victory_hle::wcdemand::freeing(allocator as usize, at as usize);
    // SAFETY: the function as it was, with its arguments; its `rax` is passed back.
    let original: extern "system" fn(u64, u64) -> u64 =
        unsafe { std::mem::transmute(FREE_ORIGINAL.load(Ordering::Acquire)) };
    original(allocator, at)
}

/// Detours both entries in the image at `base` and arms the heap's
/// reservation without its commit; with either missing the heap stays the
/// title's own commit. Call before the title runs.
pub fn install(base: usize) {
    if !victory_hle::wcdemand::on() {
        return;
    }
    let entries = [
        ("xmem_extheap_alloc_vfn", &ALLOC, alloc as *const () as usize, &ALLOC_ORIGINAL),
        ("xmem_extheap_free_vfn", &FREE, free as *const () as usize, &FREE_ORIGINAL),
    ];
    // The alloc first: alone it commits pages that are committed already.
    for (name, f, hook, original) in entries {
        // SAFETY: the image is mapped at `base` and no title code runs yet; the
        // detour compares the function's first bytes before it writes.
        if let Err(e) = unsafe { victory_loader::detour::detour(base + f.rva, f.entry, f.rip_relative, hook, original) } {
            tracing::warn!("hook: {name} at title+{:#x} not placed: {e}; the write-combined heap is committed whole", f.rva);
            return;
        }
    }
    victory_hle::wcdemand::arm(base + ALLOCATOR);
    tracing::info!("hook: the write-combined heap is reserved and committed as the title allocates from it (VICTORY_WC_ON_DEMAND=0: whole)");
}
