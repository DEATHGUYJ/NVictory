//! A benchmark run ([`victory_core::bench`], `VICTORY_BENCH=nort|rt`): the
//! frames presented are timed from the first one (with a route,
//! `VICTORY_BENCH_ROUTE`, from the route's start), and when
//! `VICTORY_BENCH_MINUTES` are up the figures go to `bench_stats.txt` in
//! `VICTORY_BENCH_DIR` and the game ends.
//!
//! Ported from lobomfz/VIctory-xmem 293c6cc8b and #554 (82b99a685), without
//! the end screenshot (our runs take their own).

use std::path::PathBuf;
use std::sync::Mutex;
use std::time::{Duration, Instant};

use victory_core::bench::{self, Recorder};

/// The longest a benchmark run waits for its route to start.
const ROUTE_WAIT: Duration = Duration::from_secs(600);

#[derive(Default)]
struct Run {
    /// The first frame presented, while waiting for the route.
    first: Option<Instant>,
    started: Option<Instant>,
    last: Option<Instant>,
    sampled: Option<Instant>,
    frames: Recorder,
    vram_peak: u64,
    ram_peak: u64,
}

static RUN: Mutex<Option<Run>> = Mutex::new(None);

fn with<T>(f: impl FnOnce(&mut Run) -> T) -> T {
    let mut run = RUN.lock().unwrap_or_else(|e| e.into_inner());
    f(run.get_or_insert_with(Run::default))
}

/// Whether the run's time is up.
pub(crate) fn due() -> bool {
    if !bench::running() {
        return false;
    }
    let time = Duration::from_secs(60 * bench::minutes());
    with(|r| r.started.is_some_and(|s| s.elapsed() >= time))
}

/// A frame was presented; `memory` (video memory and the process's own, in
/// bytes) is asked once a second.
pub(crate) fn presented(memory: impl FnOnce() -> (u64, u64)) {
    if !bench::running() {
        return;
    }
    let now = Instant::now();
    with(|r| {
        if r.started.is_none() && bench::route().is_some() && !bench::route_started() {
            if now.duration_since(*r.first.get_or_insert(now)) < ROUTE_WAIT {
                return;
            }
            tracing::warn!("benchmark: the route did not start in {} s; timing the run from now", ROUTE_WAIT.as_secs());
            bench::set_route_started();
        }
        r.started.get_or_insert(now);
        if let Some(last) = r.last.replace(now) {
            r.frames.add(now.duration_since(last).as_secs_f64());
        }
        if r.sampled.is_none_or(|s| now.duration_since(s) >= Duration::from_secs(1)) {
            r.sampled = Some(now);
            let (vram, ram) = memory();
            r.vram_peak = r.vram_peak.max(vram);
            r.ram_peak = r.ram_peak.max(ram);
        }
    });
}

/// Writes the figures and ends the game.
pub(crate) fn finish() -> ! {
    let folder = PathBuf::from(std::env::var_os("VICTORY_BENCH_DIR").unwrap_or_default());
    let mut text = String::new();
    let route = bench::route();
    if let Some(route) = route {
        text.push_str(&format!("route={}\n", route.name()));
    }
    with(|r| {
        let summary = match route {
            Some(_) => r.frames.summary_skipping(0.0),
            None => r.frames.summary(),
        };
        if let Some(s) = summary {
            text.push_str(&format!(
                "seconds={:.0}\nframes={}\naverage={:.1}\nlow_1pct={:.1}\nlowest={:.1}\nhighest={:.1}\n\
                 mean_ms={:.1}\nmedian_ms={:.1}\np99_ms={:.1}\nover_50ms_pct={:.1}\nover_100ms_pct={:.1}\n",
                s.seconds,
                s.frames,
                s.average,
                s.low_1pct,
                s.lowest,
                s.highest,
                s.mean_ms,
                s.median_ms,
                s.p99_ms,
                s.over_50ms,
                s.over_100ms
            ));
        }
        let gb = |b: u64| b as f64 / f64::from(1u32 << 30);
        text.push_str(&format!("vram_gb={:.1}\nram_gb={:.1}\n", gb(r.vram_peak), gb(r.ram_peak)));
    });
    tracing::info!("benchmark figures: {}", text.replace('\n', " "));
    if let Err(e) = std::fs::write(folder.join("bench_stats.txt"), &text) {
        tracing::warn!(error = %e, "benchmark: figures not written");
    }
    tracing::info!(folder = %folder.display(), "benchmark: done, closing");
    std::process::exit(0);
}
