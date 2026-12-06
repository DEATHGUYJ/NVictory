//! A benchmark run ([`victory_core::bench`], `VICTORY_BENCH=nort|rt`): the
//! frames presented are timed from the first one (with a route,
//! `VICTORY_BENCH_ROUTE`, from the route's start), and when
//! `VICTORY_BENCH_MINUTES` are up the figures go to `bench_stats.txt` in
//! `VICTORY_BENCH_DIR` and the game ends.
//!
//! A route's first [`bench::ROUTE_SKIPPED_SECONDS`] (streaming and first use)
//! are left out of its figures, a route stopped early is counted up to its
//! stop, and one that failed is said in the figures (`route_status`).
//!
//! Ported from lobomfz/VIctory-xmem 293c6cc8b, #554 (82b99a685) and
//! 24abbb25c, without the end screenshot (our runs take their own); the
//! frame-time and long-frame figures are this tree's.

use std::path::PathBuf;
use std::sync::Mutex;
use std::time::{Duration, Instant};

use victory_core::bench::{self, Recorder, Route, RouteState};

/// The longest a benchmark run waits for its route to start.
const ROUTE_WAIT: Duration = Duration::from_secs(600);

#[derive(Default)]
struct Run {
    /// The first frame presented, while waiting for the route.
    first: Option<Instant>,
    started: Option<Instant>,
    /// Seconds into the run at which the route was found stopped.
    route_stopped_at: Option<f64>,
    last: Option<Instant>,
    sampled: Option<Instant>,
    frames: Recorder,
    vram_peak: u64,
    ram_peak: u64,
}

/// What a run's figures are of, by its route and how the route ended.
#[derive(Debug, PartialEq)]
struct RouteAccounting {
    /// The route ran: its figures are the route's.
    ran: bool,
    /// The route asked for did not run.
    failed: bool,
    /// It failed after changing the world: the figures compare with nothing.
    invalid: bool,
    status: &'static str,
    /// Seconds left out at the start.
    skip: f64,
    /// Seconds after which frames are left out (a route stopped early).
    end: Option<f64>,
}

/// The accounting for a requested route and its final state.
fn route_accounting(route: Option<Route>, state: RouteState, stopped_at: Option<f64>) -> RouteAccounting {
    let none = RouteAccounting { ran: false, failed: false, invalid: false, status: "none", skip: 0.0, end: None };
    if route.is_none() {
        return none;
    }
    match state {
        RouteState::Pending | RouteState::Failed => RouteAccounting { failed: true, status: "failed", ..none },
        RouteState::FailedAfterSetup => {
            RouteAccounting { failed: true, invalid: true, status: "failed_after_setup", ..none }
        }
        RouteState::Running => RouteAccounting { ran: true, status: "ran", skip: bench::ROUTE_SKIPPED_SECONDS, ..none },
        RouteState::Stopped => RouteAccounting {
            ran: true,
            status: "stopped",
            skip: if stopped_at.is_some_and(|stopped| stopped < bench::ROUTE_SKIPPED_SECONDS) {
                0.0
            } else {
                bench::ROUTE_SKIPPED_SECONDS
            },
            end: stopped_at,
            ..none
        },
    }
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
    let route = bench::route();
    with(|r| {
        if r.started.is_none() {
            if route.is_some() && bench::route_state() == RouteState::Pending {
                if now.duration_since(*r.first.get_or_insert(now)) < ROUTE_WAIT {
                    return;
                }
                tracing::warn!(
                    "benchmark: the route did not start in {} s; timing a normal run from now",
                    ROUTE_WAIT.as_secs()
                );
                bench::set_route_state(RouteState::Failed);
            }
            r.started = Some(now);
        }
        if route.is_some()
            && r.route_stopped_at.is_none()
            && bench::route_state() == RouteState::Stopped
            && let Some(started) = r.started
        {
            r.route_stopped_at = Some(now.duration_since(started).as_secs_f64());
        }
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
    let state = bench::route_state();
    with(|r| {
        if state == RouteState::Stopped
            && r.route_stopped_at.is_none()
            && let Some(started) = r.started
        {
            r.route_stopped_at = Some(started.elapsed().as_secs_f64());
        }
        let accounting = route_accounting(route, state, r.route_stopped_at);
        if let (true, Some(route)) = (accounting.ran, route) {
            text.push_str(&format!("route={}\n", route.name()));
            text.push_str(&format!("route_status={}\n", accounting.status));
            if let Some(stopped) = r.route_stopped_at {
                text.push_str(&format!("route_stopped_at={stopped:.1}\n"));
            }
            text.push_str(&format!("route_skip={:.0}\n", accounting.skip));
        } else if accounting.failed {
            text.push_str("route_failed=1\n");
            text.push_str(&format!("route_status={}\n", accounting.status));
            if accounting.invalid {
                text.push_str("route_invalid=1\n");
            }
        }
        let summary = if accounting.ran {
            r.frames.summary_between(accounting.skip, accounting.end)
        } else {
            r.frames.summary()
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

#[cfg(test)]
mod tests {
    use super::{RouteAccounting, route_accounting};
    use victory_core::bench::{ROUTE_SKIPPED_SECONDS, Route, RouteState};

    #[test]
    fn a_route_is_counted_as_it_ended() {
        let ran = route_accounting(Some(Route::Downtown), RouteState::Running, None);
        assert!(ran.ran && !ran.failed);
        assert_eq!(ran.skip, ROUTE_SKIPPED_SECONDS);
        let failed = route_accounting(Some(Route::Downtown), RouteState::Failed, None);
        assert_eq!((failed.ran, failed.failed, failed.status), (false, true, "failed"));
        let invalid = route_accounting(Some(Route::Downtown), RouteState::FailedAfterSetup, None);
        assert!(invalid.invalid);
        // Stopped before the skip ended: nothing is left out at the start.
        let early = route_accounting(Some(Route::Downtown), RouteState::Stopped, Some(10.0));
        assert_eq!((early.skip, early.end), (0.0, Some(10.0)));
        let late = route_accounting(Some(Route::Downtown), RouteState::Stopped, Some(100.0));
        assert_eq!((late.skip, late.end), (ROUTE_SKIPPED_SECONDS, Some(100.0)));
        let none = route_accounting(None, RouteState::Pending, None);
        assert_eq!(
            none,
            RouteAccounting { ran: false, failed: false, invalid: false, status: "none", skip: 0.0, end: None }
        );
    }
}
