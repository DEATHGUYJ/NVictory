# GPU pull: the card copies changed title pages itself (`VICTORY_GPU_PULL`, branch `memory-model`)

## Why

On an RTX 3080 with a Ryzen 5 5600T (12 threads), idle in the world of the first mission, the
submitting thread is the frame's limit (about 33 ms of work in a 40 ms frame). Its biggest single
cost is bringing copies of title memory up to date: the CPU copies what the title wrote into a
copy's CPU side, then from there to an upload, then the card copies it up.

A census of `Shadow::take` (2026-12-02) found that work concentrated: one title buffer of about
174 MB (CPU-written, read by the card, its first 27 MB GPU-read-only) took 44 % of all copying,
about 23 MB a frame. Skipping its copies outright (a test, wrong picture) cut the submitting
thread's preparing from about 33 to 20 ms a frame.

The buffer is two runs of one page-pool section (27 MB at offset 0x9e00000, then 147 MB at 0). It
cannot be one buffer placed in place (two runs; tile mappings into opened heaps remove the
device), but each run can be opened as a heap on a view of ours (`inplace::region_for`) and used
as a source of the card's copies. The in-place probe on the 3080: the card reads what the CPU
wrote there with no call in between, and copies 64 MB out of such a heap in 2.7 ms.

## What changes

For a copy that pulls (`Shadow::pull`, set at its making when every run of it opens):

1. A refresh of a range the write watch or guards say changed does not copy it on the CPU
   (`Shadow::take`). The range is noted as pulled (`Card::pulled`), like a dirty range.
2. The submission that takes the copy's dirty ranges takes its pulled ranges too
   (`card_dirty`), and its list of copies into the card's memory copies each pulled range from
   the run's placed buffer into the card side, ahead of the title's lists, in queue order.
3. The CPU side of a pulled range is left stale.

## Rules

- **Only pages no shader writes.** A 64 KiB page any submission declares shader-written
  (`gpu_writes`, `shader_writes`) is never pulled again (sticky, `Shadow::pull_written`). At that
  moment, if it had been pulled, its CPU side is copied from title memory and the page is marked
  dirty, so the card side and the CPU side agree before any shader writes it: the CPU side is
  the merge base of copy-back for written pages, and stays exact for them.
- **Nothing reads a pulled page's CPU side.** Its readers are the dirty sends (`send_own`,
  `card_take`), the change compare in `take`, landing (`take_landed`, `card_merge_relay`), the
  title bytes under flights' writes, and the upload checker. All but the last deal with written
  pages or dirty ranges only, which a pulled page never is.
- **The mapping holds.** The title addresses must keep showing the same section pages. A change
  of the views over the copy (`views generation`) is checked at every take of pulled ranges; on a
  change pulling stops for good for that copy: its whole CPU side is copied from title memory and
  marked dirty, and it goes on as any copy.
- **Timing.** A pulled range is read when the card runs the copy, not when the submission is
  prepared. The console's card reads title memory when it runs too, and the title orders its
  writes against its fences, which signal behind our lists. What the layer delays (the line,
  flights, the sender) delays the copy with the lists that read it.

## Checks

- Unit tests where pure (page marks, demotion).
- World and cutscene runs, two a side, screenshots at the same moments, flicker bursts.
- Not the upload checker (`VICTORY_UPCOPY_CHECK`): it rests on a copy's CPU side holding what
  its card side holds, which a pulled page's CPU side by design does not.
- `VICTORY_GPU_PULL=0`: as before (the code's default; the NVIDIA launcher sets 1).

## Measured (2026-12-02, RTX 3080, Ryzen 5 5600T, Series S, DLSS Quality)

| | pull | as before |
|---|---|---|
| Idle in the world, fps (three runs each) | 25.3, 25.1, 26.0 | 24.6, 24.5, 24.8 |
| Frames over 50 ms | 12-14 % | 17-18 % |
| Cutscene, fps | 25.9 | 25.7, 26.1 |

About 70 MB a frame copied up by the card in about 770 copies; our upload lists' card time 1.9
against 1.7 ms. Screenshots as before; no flicker in bursts of 60 grabs at two points of the
cutscene. No page of the hot buffer went back to the CPU's way (its shader writes lie elsewhere).
