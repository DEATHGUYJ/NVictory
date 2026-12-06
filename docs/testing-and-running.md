# Testing and running a game (NVictory, `combined` branch)

For the target PC: Windows 10/11 x64, RTX 3080 12 GB, Ryzen 5 5600T, 32 GB RAM. This branch is
trustno1-coder/VIctory-NVIDIA (on foxhound) with NVictory's additions. It has **not been run on that
PC yet**.

You need your own copy of the title, already on your disk. This repository has no game files and
this guide does not cover how to get them.

## 1. Before you start

| Check | How |
|---|---|
| Driver | A current NVIDIA driver. Note the version: you will report it. |
| Page file | 32-48 GB or more, on the SSD (System Properties, Advanced, Performance, Virtual memory). With 32 GB of RAM this is what turns an out-of-memory crash into a slowdown. |
| HAGS | Hardware-accelerated GPU scheduling on (Settings, Display, Graphics). Frame generation needs it. |
| Free RAM | Close the browser and other programs. Run from a normal window, not as administrator. |

## 2. Get the program

**Ready build (no Rust needed).** On GitHub: the **Actions** tab, the newest **Build** run on
`combined`, **Artifacts**. Unzip it outside the game folder, then in PowerShell in that folder:

```powershell
Get-ChildItem -Recurse | Unblock-File       # Windows blocks downloaded scripts otherwise
.\Get-NVIDIA-DLSS.cmd                        # once: NVIDIA's DLSS files (about 70 MB), from NVIDIA
```

**Building it yourself.** Rust and the Visual Studio Build Tools ("Desktop development with C++"),
then `git clone -b combined https://github.com/DEATHGUYJ/NVictory`, `cd NVictory`,
`.\Get-NVIDIA-DLSS.cmd`. The launcher builds the layer the first time.

**Frame generation on the 3080** is AMD's FSR 3 (2x). It needs AMD's FidelityFX DLLs
(`amd_fidelityfx_loader_dx12.dll`, `amd_fidelityfx_framegeneration_dx12.dll`) in a `fidelityfx`
folder next to `victory.exe`, or `VICTORY_FIDELITYFX_DIR`. Without them the game runs without frame
generation.

## 3. Run

```powershell
powershell -ExecutionPolicy Bypass -File scripts\play-nvidia.ps1 -Exe 'D:\MyCopy\game_scarlett_master.exe'
```

- **F1** in the game: settings menu (DLSS, frame generation, frame rate cap, console profile, picture
  size). "SAVE AND RESTART NOW" applies them.
- **F3**: stats panel (frame rate, frame time, draws, GPU and CPU busy, RAM and VRAM).
- Logs: `%LOCALAPPDATA%\victory\logs\victory-nvidia-<date>.log`, written by the launcher every run.

**Order for the first sessions.** Change one thing at a time.

| Step | Options | What you learn |
|---|---|---|
| 1 | `-SeriesS -Dlss quality` | Boots? Lightest profile. |
| 2 | (defaults: Series X, 2560x1440, DLSS Quality) | The real target. Frame rate in the F3 panel. |
| 3 | `-Preload` once | Every shader made first: fewer stutters afterwards. |
| 4 | F1: frame generation on (FSR 3) | Needs the FidelityFX DLLs. Watch VRAM in F3. |
| 5 | `-More @{VICTORY_JOIN_PARTS='8'}` | Whether 8 join parts beat the 4 NVictory picks on 12 threads. |

## 4. A single frame, and a timed period of play

**Timed play.** `scripts\test-run.ps1` runs the launcher for a set time, asks the game to close (so
the end-of-run lines print), stops it after 30 seconds if it does not, and prints the lines to send.

```powershell
scripts\test-run.ps1 -Exe 'D:\MyCopy\game_scarlett_master.exe'                   # 5 minutes
scripts\test-run.ps1 -Exe ... -Minutes 30                                         # soak
scripts\test-run.ps1 -Exe ... -Options '-SeriesS' -More @{VICTORY_JOIN_PARTS='8'}  # same options as the launcher
```

Play in the same place, the same route, each time. Note the start time and when anything looked
wrong. Quit from the game's menu where you can.

| Run | Length | Purpose |
|---|---|---|
| Boot | until the menu | Starts? Adapter, DLSS and driver lines. |
| Short | 5 minutes in one scene | Frame rate, first stutter. |
| Soak | 30 minutes | RAM and VRAM growth, device loss, long-run stutter. |
| Capture | one frame | Where a slow frame spends its time (below). |

### Benchmark runs

For comparing two builds or two switches, a fixed route is steadier than play by hand. Start the game
from a save in the world with these switches (with `scripts\test-run.ps1 ... -More @{...}`):

| Switch | What it does |
|---|---|
| `VICTORY_BENCH=nort` | Benchmark mode. |
| `VICTORY_BENCH_ROUTE=downtown` or `drive` | `downtown`: a flight 40 m up over a 2.4 km square of the city at 30 m/s. `drive`: the game drives a loop in the hills with traffic (it waits up to 180 s for the ground to load). |
| `VICTORY_BENCH_MINUTES=<n>` | Minutes timed from the route's start (15 s after the world appears). |
| `VICTORY_BENCH_DIR=<folder>` | Where `bench_stats.txt` is written. |

`downtown` first holds the player at its corner (45 m up, by the airport) while the area streams in,
up to 45 s, then puts the player in a car there and starts the clock. The first 30 s of the route are
left out of its figures (streaming and first use, as lobomfz/VIctory-xmem does since `24abbb25c`).
`route_status` in the figures says how the route went: `ran`; `stopped` (counted up to the stop);
`failed` (the run was timed as a normal one); `failed_after_setup` (with `route_invalid=1`: the
world was changed and the figures compare with nothing). Count only runs that say `ran`.

When the time is up the game writes `bench_stats.txt` and closes itself. It holds the route and
seconds, average fps, 1 % low, the slowest and quickest second, mean, median and 99th-percentile frame
time in ms, the share of frames over 50 ms and over 100 ms, and peak video and process memory.

To compare A and B, run them in turn (A, B, A, B, ...) in one session, three runs a side or more: from
one day to the next the same build moved by about 1 fps here, more than most single changes.

**One frame.** Record it in a `diag` build and replay it without the game: see [replay.md](replay.md)
and foxhound's notes in [README-foxhound.md](README-foxhound.md).

## 5. What to send back

1. The whole log file, the driver version, and the options or F1 settings used.
2. The frame rate from the F3 panel in a fixed place.
3. The line "errors the graphics driver reported to the system since the start", if it appears.
4. Peak RAM and VRAM (F3 panel or Task Manager).
5. What looked wrong on screen, and roughly where.

## 6. Troubleshooting

| Symptom | Try |
|---|---|
| Out of memory | Page file. Series S (`-SeriesS`). Close other programs. |
| Device lost / driver reset | Leave frame generation off. Keep the log: the driver watch logs the driver's own error and switches the indirect-window path off. |
| Frame generation shows nothing | HAGS on, window focused, FidelityFX DLLs present. On a full 12 GB card, VRAM may be past the budget: Series S or a lower picture size. |
| Stutter on a new build | `-Preload` once. |
| Scripts blocked | `Get-ChildItem -Recurse \| Unblock-File`, or start with `powershell -ExecutionPolicy Bypass -File ...`. |
