# The heap feed (`VICTORY_HEAP_FEED`, off)

An experiment ported from [gamingwithhomie/larp](https://github.com/gamingwithhomie/larp)
(GPL-3.0-or-later, as this tree), measured on an RTX 3080 and left off: it did not make the game
faster here.

## What it is

The title keeps a 174 MB graphics heap (`0xAE00000` bytes: its frame heaps, transient pages,
material constants, record pool and instance lists). With `VICTORY_GPU_PULL=1` the layer keeps that
heap's copy in the card's memory, asks the write watch which of its pages the title wrote, and has
the card copy those pages up from the title's own: about 45 to 60 MB a frame on the downtown route.

larp hooks 17 of the title's own functions (its cache write-backs, the frame heaps' flip, the enqueues
of its command lists with their transient pages, its material and record-pool writers, the views'
instance lists) and turns each call into the byte range it wrote. The heap is then brought up to date
from those announcements alone, without the write watch.

The parts in this tree:

| File | What it holds |
|---|---|
| `crates/victory-loader/src/detour.rs` | larp's detour: a jump over a function's first instructions to a hook, the function still callable. The first bytes are compared with the image before anything is written, so another build of the game is refused, not broken. |
| `apps/victory/src/heap_table.rs` | Where those functions are and how the title lays out the heap, for this build. All 53 function entries of larp's table match this `game_scarlett_master.exe` byte for byte. |
| `apps/victory/src/heap_events.rs` | The 17 hooks, nearly as larp has them (its diagnostics-only table-slot hooks left out). They include larp's fix for the hang after the binoculars scene (larp #103). |
| `crates/victory-gpu/src/heapfeed.rs` | What the layer does with the announcements: counts them, checks them (below) and, with the feed on, hands them to the heap's copy. |
| `crates/victory-gpu/src/shadow.rs` (`update_ranges`, `nothing_new`) | The copy that holds the heap's whole span takes the announced ranges there instead of asking the write watch; outside the span, and over ranges shaders are writing, it works as before. |

## Switches

- `VICTORY_HEAP_CHECK=1`: the hooks go in and are heard, nothing the card gets changes. A model of the
  heap as the announcements carried it is compared with title memory at every flip, and each run of
  bytes that differs is followed until an announcement covers it. Slow (the whole heap is read each
  flip): for finding out, not for play.
- `VICTORY_HEAP_FEED=1`: the heap's copy is brought up to date from the announcements alone.

Both say `heap feed` in the log every 300 flips: ranges and megabytes announced, by kind.

## What was measured

Series X profile, 2560x1440 with DLSS Balanced, the downtown benchmark route, three minutes a run:

- Announced: 23 to 32 MB a flip, mostly write-backs (6,000 to 10,000 a flip) and released transient
  pages.
- The check: about 80 % of the byte runs that differ at a flip are covered by an announcement soon
  after; 250 to 380 small runs a flip (6 to 10 KB, all in frame heap 1) are not announced within two
  flips.
- Four pairs, run in turn: feed 16.18 fps, without 16.10 (1 % low 7.25 against 7.05). No gain.
- One feed run in seven stopped making frames twelve seconds before its route's end; no run without
  it did that day. The four measured pairs ran with the title's watchdog and
  `VICTORY_STACKS_AT_KILL=1`, so a stall would have named where the threads were; none stalled.

Why no gain: the write watch's asking for this heap was a small part of the asking (8.9 to 8.5 ms
a frame), the announcements are coarser than the watch's pages (more was copied, not less), and the
card's idle gaps stayed at about 27 ms a frame. What cut those gaps in the one test that did
(`VICTORY_PORT_CONSTANTS=1`, the heap read in place) was taking the card's copies away, not the CPU's
asking.

larp itself goes further: it copies the announced bytes on the CPU at once and sends them on the
card's copy queue, beside the frame's work. That part is not ported; it is what would have to pay.
