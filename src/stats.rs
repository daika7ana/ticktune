//! Pure statistics and scan-grid maths. No platform calls, so this compiles and
//! is unit-tested on Linux.

/// Which point on the measured curve to recommend.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Prefer {
    /// Smallest `Sleep(1)` overshoot.
    Latency,
    /// Middle of the coarsest band that still lands inside the latency budget.
    Power,
}

/// Result of sampling `Sleep(1)` a number of times at one requested period.
#[derive(Clone, Debug)]
pub struct Stats {
    /// The requested period, in 100 ns units.
    pub period_100ns: u32,
    pub min_ms: f64,
    pub p50_ms: f64,
    pub p95_ms: f64,
    /// Worst sample; exposes preemption that percentiles hide.
    pub max_ms: f64,
    /// Fraction of samples that look preempted rather than timer-quantised.
    pub interference: f64,
}

/// A sample counts as interference when it overshoots p50 by this much. A
/// relative `4 x p50` bar would be 4 ms on a 1 ms row, hiding exactly the
/// 2-3 ms stalls worth reporting, and 2 ms on a 0.5 ms row.
const INTERFERENCE_MARGIN_MS: f64 = 1.0;

impl Stats {
    /// `samples` are slept durations in milliseconds; the slice is sorted in place.
    pub fn from_samples(period_100ns: u32, samples: &mut [f64]) -> Stats {
        samples.sort_by(|a, b| a.total_cmp(b));
        let n = samples.len();
        if n == 0 {
            return Stats {
                period_100ns,
                min_ms: 0.0,
                p50_ms: 0.0,
                p95_ms: 0.0,
                max_ms: 0.0,
                interference: 0.0,
            };
        }

        let pct = |p: f64| {
            let idx = (p * (n - 1) as f64).round() as usize;
            samples[idx.min(n - 1)]
        };

        let p50_ms = pct(0.50);
        let interference = if p50_ms <= 0.0 {
            0.0
        } else {
            let limit = p50_ms + INTERFERENCE_MARGIN_MS;
            samples.iter().filter(|&&s| s > limit).count() as f64 / n as f64
        };

        Stats {
            period_100ns,
            min_ms: samples[0],
            p50_ms,
            p95_ms: pct(0.95),
            max_ms: samples[n - 1],
            interference,
        }
    }

    /// Safe to recommend at all: low interference, no early wake-ups.
    ///
    /// The coarse pass only takes 200 samples, so 1 % would mean two hiccups
    /// reject the point; 2 % still catches a genuinely noisy run.
    pub fn usable(&self) -> bool {
        self.interference <= 0.02 && self.p50_ms >= 0.99 && self.p95_ms <= 2.5
    }

    /// Inside the latency budget, i.e. a candidate for `Prefer::Power`.
    pub fn within_budget(&self) -> bool {
        self.usable() && self.p50_ms <= 1.35 && self.p95_ms <= 2.0
    }
}

/// How close to the best median a point must be to count as the same setting.
/// The quantisation plateaus are ~0.5 ms apart, so this separates them easily.
pub const BAND_MARGIN_MS: f64 = 0.05;

/// Index of the usable point in `group` closest to the middle of its period
/// range. The edges of a plateau are marginal by definition, so the middle is
/// the value that reproduces across runs.
fn middle_of(points: &[Stats], group: &Plateau) -> Option<usize> {
    let mid = group.lo_100ns + (group.hi_100ns - group.lo_100ns) / 2;
    points[group.start..group.start + group.points]
        .iter()
        .enumerate()
        .filter(|(_, s)| s.usable())
        .map(|(k, s)| (group.start + k, s))
        .min_by_key(|(_, s)| s.period_100ns.abs_diff(mid))
        .map(|(index, _)| index)
}

fn median(mut values: Vec<f64>) -> f64 {
    values.sort_by(f64::total_cmp);
    values[values.len() / 2]
}

fn plateau_from_slice(points: &[Stats], start: usize, end: usize) -> Plateau {
    let p50s = points[start..end].iter().map(|s| s.p50_ms).collect();
    Plateau {
        start,
        lo_100ns: points[start].period_100ns,
        hi_100ns: points[end - 1].period_100ns,
        p50_ms: median(p50s),
        points: end - start,
    }
}

/// Tolerance on `p50 + p95` inside the winning latency plateau (~6 us each on
/// p50 and p95). Flat plateaus stay intact under normal jitter, while linear
/// `2 x period` ramps narrow to their low end and exclude p95-spiking edges.
const LATENCY_BAND_MARGIN_MS: f64 = 0.012;

fn narrow_latency_band(points: &[Stats], group: Plateau) -> Plateau {
    let slice = &points[group.start..group.start + group.points];
    let Some(min_score) = slice
        .iter()
        .filter(|s| s.usable())
        .map(|s| s.p50_ms + s.p95_ms)
        .min_by(f64::total_cmp)
    else {
        return group;
    };
    let limit = min_score + LATENCY_BAND_MARGIN_MS;

    let mut best: Option<(Plateau, f64)> = None;
    let mut i = group.start;
    let end = group.start + group.points;
    while i < end {
        let s = &points[i];
        if !s.usable() || s.p50_ms + s.p95_ms > limit {
            i += 1;
            continue;
        }
        let run_start = i;
        while i < end {
            let cur = &points[i];
            if !cur.usable() || cur.p50_ms + cur.p95_ms > limit {
                break;
            }
            i += 1;
        }
        if i - run_start > 1 {
            let sub = plateau_from_slice(points, run_start, i);
            let p50s = points[run_start..i].iter().map(|p| p.p50_ms).collect();
            let p95s = points[run_start..i].iter().map(|p| p.p95_ms).collect();
            let score = median(p50s) + median(p95s);
            if best.is_none_or(|(_, b_score)| score < b_score) {
                best = Some((sub, score));
            }
        }
    }

    best.map_or(group, |(sub, _)| sub)
}

/// Index of the recommended point and the plateau it belongs to.
///
/// Inside the fast band every period measures the same, so the argmin is noise.
/// Score each plateau by `median(usable p50) + median(usable p95)` so clean
/// two-tick plateaus beat bimodal knife-edge points whose p95 jumps by a full
/// tick, and prefer multi-point plateaus over isolated lucky points (falling
/// back to single-point plateaus only if none have multiple usable points).
/// Narrow the winning plateau to the lowest contiguous sub-band within
/// `LATENCY_BAND_MARGIN_MS` of its best `p50 + p95` so linear ramps land near
/// their clean floor instead of halfway up a 50 us plateau, then recommend the
/// middle of that band.
pub fn choose_band(points: &[Stats]) -> Option<(usize, Plateau)> {
    let mut candidates: Vec<(Plateau, usize, f64)> = plateaus(points)
        .into_iter()
        .filter_map(|g| {
            let mut p50s = Vec::new();
            let mut p95s = Vec::new();
            for s in &points[g.start..g.start + g.points] {
                if s.usable() {
                    p50s.push(s.p50_ms);
                    p95s.push(s.p95_ms);
                }
            }
            let usable_count = p50s.len();
            if usable_count == 0 {
                return None;
            }
            let score = median(p50s) + median(p95s);
            Some((g, usable_count, score))
        })
        .collect();

    if candidates.iter().any(|(_, count, _)| *count > 1) {
        candidates.retain(|(_, count, _)| *count > 1);
    }

    let (group, _, _) = candidates.into_iter().min_by(|a, b| a.2.total_cmp(&b.2))?;
    let group = narrow_latency_band(points, group);
    let index = middle_of(points, &group)?;
    Some((index, group))
}

/// `Prefer::Power`: the middle of the coarsest contiguous in-budget sub-run
/// within a plateau.
///
/// Plateaus that cross the budget boundary are trimmed to their contiguous
/// `within_budget` sub-runs rather than dropped wholesale, while single-point
/// sub-runs are still excluded so isolated noisy samples above a slow band
/// cannot win.
pub fn choose_power_band(points: &[Stats]) -> Option<(usize, Plateau)> {
    let mut best: Option<Plateau> = None;
    for g in plateaus(points) {
        let mut i = g.start;
        let end = g.start + g.points;
        while i < end {
            if !points[i].within_budget() {
                i += 1;
                continue;
            }
            let run_start = i;
            while i < end && points[i].within_budget() {
                i += 1;
            }
            if i - run_start > 1 {
                let sub = plateau_from_slice(points, run_start, i);
                if best.is_none_or(|b| sub.hi_100ns > b.hi_100ns) {
                    best = Some(sub);
                }
            }
        }
    }
    let group = best?;
    let index = middle_of(points, &group)?;
    Some((index, group))
}

/// A run of consecutive measured points that behave the same.
#[derive(Clone, Copy, Debug)]
pub struct Plateau {
    /// Scan-order index of the first point in the run.
    pub start: usize,
    pub lo_100ns: u32,
    pub hi_100ns: u32,
    /// Median p50 of the run, in milliseconds.
    pub p50_ms: f64,
    pub points: usize,
}

/// Collapse the measured curve into plateaus for display.
///
/// Points arrive in scan order, which is period order, so a plateau is a
/// contiguous run whose p50 span stays within `BAND_MARGIN_MS`. Tracking the
/// running min and max (not the first point) keeps a monotonic drift from
/// hiding inside one plateau.
pub fn plateaus(points: &[Stats]) -> Vec<Plateau> {
    let mut out = Vec::new();
    let mut i = 0;
    while i < points.len() {
        let mut lo = points[i].p50_ms;
        let mut hi = lo;
        let mut j = i + 1;
        while j < points.len() {
            let v = points[j].p50_ms;
            let next_lo = lo.min(v);
            let next_hi = hi.max(v);
            if next_hi - next_lo > BAND_MARGIN_MS {
                break;
            }
            lo = next_lo;
            hi = next_hi;
            j += 1;
        }
        out.push(plateau_from_slice(points, i, j));
        i = j;
    }
    out
}

/// What a two-process measurement says about `GlobalTimerResolutionRequests`.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Verdict {
    /// A process that requested nothing saw the finer tick.
    Global,
    /// A process that requested nothing kept the coarse tick.
    PerProcess,
    /// The baseline was already fine, so nothing can be concluded.
    Inconclusive,
}

/// Compare a no-request baseline against a child process measured while this
/// process held the finest request.
///
/// `coarsest_ms` is the platform's no-request tick. A baseline far below it
/// means the machine already holds a fine request, so the child's sleep cannot
/// be attributed to this process. Otherwise the ratio is the discriminator: a
/// child that is clearly faster than the baseline proves the request crossed
/// into it.
pub fn classify_global(baseline_ms: f64, child_ms: f64, coarsest_ms: f64) -> Verdict {
    if baseline_ms < coarsest_ms * 0.75 {
        Verdict::Inconclusive
    } else if child_ms <= baseline_ms * 0.75 {
        Verdict::Global
    } else {
        Verdict::PerProcess
    }
}

/// Timer units per millisecond: 100 ns each.
const UNITS_PER_MS: f64 = 10_000.0;

/// Convert a period in 100 ns units to milliseconds.
pub fn ms(period_100ns: u32) -> f64 {
    period_100ns as f64 / UNITS_PER_MS
}

/// Milliseconds for a raw tick delta, e.g. between two `QueryPerformanceCounter`
/// reads. Subtract the counters **before** scaling: `counter * 1000.0` leaves
/// f64's exact integer range after ~10 days of uptime at 10 MHz, which would
/// quantise a 1 ms sample to whole milliseconds.
pub fn ticks_to_ms(delta_ticks: i64, freq_hz: i64) -> f64 {
    delta_ticks as f64 * 1000.0 / freq_hz as f64
}

/// Convert milliseconds to timer units, rounding to the nearest one. Values
/// outside the `u32` range saturate, which the caller's range check rejects.
pub fn period_from_ms(ms: f64) -> u32 {
    (ms * UNITS_PER_MS).round() as u32
}

/// The one line `measure` prints. `verify-global` parses it back out of a
/// child's stdout, so the format lives next to its parser instead of in two
/// files that can drift apart.
pub fn summary_line(p50_ms: f64, p95_ms: f64, interference: f64) -> String {
    format!(
        "p50={p50_ms:.3} p95={p95_ms:.3} interference={:.1}%",
        interference * 100.0
    )
}

/// Read the p50 back out of `summary_line`'s output.
pub fn parse_p50(text: &str) -> Option<f64> {
    text.split_whitespace()
        .find_map(|w| w.strip_prefix("p50="))
        .and_then(|v| v.parse().ok())
}

/// Coarse scan step: 10 us.
pub const COARSE_STEP_100NS: u32 = 100;
/// Dense scan step: one representable timer unit (100 ns). The knee where
/// `Sleep(1)` drops from three ticks to two is under 1 us wide on recent
/// builds, so a coarser step can walk straight over it.
pub const FINE_STEP_100NS: u32 = 1;
/// How far above `finest` the dense sweep reaches: 50 us. Every knee measured
/// so far sits 2-11 us above `finest`, but there is no API for it, so this is
/// a fixed window rather than one anchored on a coarse winner: outside the
/// knee every coarse row measures the same, so that winner is noise.
pub const DENSE_SPAN_100NS: u32 = 500;
/// Nothing above 1 ms is worth scanning: `Sleep(1)` already takes 2 ticks there.
pub const MAX_USEFUL_100NS: u32 = 10_000;

fn grid(lo: u32, hi: u32, step: u32) -> Vec<u32> {
    let mut v = Vec::new();
    let mut p = lo;
    while p <= hi {
        v.push(p);
        match p.checked_add(step) {
            Some(next) => p = next,
            None => break,
        }
    }
    v
}

/// Coarse sweep from after the dense window up to `min(1 ms, coarsest)`.
pub fn coarse_grid(finest: u32, coarsest: u32) -> Vec<u32> {
    let lo = finest.saturating_add(DENSE_SPAN_100NS + COARSE_STEP_100NS);
    grid(lo, coarsest.min(MAX_USEFUL_100NS), COARSE_STEP_100NS)
}

/// Dense sweep where the tick knee lives, one unit at a time, starting at
/// `finest`. Exhaustive over the window, so no value the kernel accepts is
/// skipped and the result does not depend on a noisy coarse ranking.
pub fn dense_grid(finest: u32, coarsest: u32) -> Vec<u32> {
    let hi = finest
        .saturating_add(DENSE_SPAN_100NS)
        .min(coarsest)
        .min(MAX_USEFUL_100NS);
    grid(finest, hi, FINE_STEP_100NS)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn approx(a: f64, b: f64, eps: f64) -> bool {
        (a - b).abs() <= eps
    }

    /// Synthetic point with only the fields the rules read.
    fn stat(period_100ns: u32, p50: f64, p95: f64, interference: f64) -> Stats {
        Stats {
            period_100ns,
            min_ms: p50,
            p50_ms: p50,
            p95_ms: p95,
            max_ms: p95,
            interference,
        }
    }

    #[test]
    fn percentiles_nearest_rank() {
        let mut s: Vec<f64> = (1..=11).map(|v| v as f64).collect();
        let st = Stats::from_samples(5000, &mut s);
        assert_eq!(st.min_ms, 1.0);
        assert_eq!(st.max_ms, 11.0);
        assert_eq!(st.p50_ms, 6.0);
        assert_eq!(st.p95_ms, 11.0);
        // Sorted in place, ascending.
        assert!(s.windows(2).all(|w| w[0] <= w[1]));
    }

    #[test]
    fn empty_input_is_zero() {
        let mut empty: [f64; 0] = [];
        let e = Stats::from_samples(5120, &mut empty);
        assert_eq!(e.p50_ms, 0.0);
        assert!(!e.usable());

        // A period of 0 must not be used as a divisor anywhere.
        let mut c = [1.5];
        let s = Stats::from_samples(0, &mut c);
        assert_eq!(s.p50_ms, 1.5);
    }

    #[test]
    fn interference_counts_outliers_only() {
        let mut samples = vec![1.0; 20];
        samples.push(50.0);
        let st = Stats::from_samples(5000, &mut samples);
        assert_eq!(st.p50_ms, 1.0);
        assert!(approx(st.interference, 1.0 / 21.0, 1e-12));
        assert!(!st.usable());

        // Non-outlier spread contributes nothing.
        let mut clean = vec![1.0, 1.1, 1.2, 1.3, 1.4];
        assert_eq!(Stats::from_samples(5000, &mut clean).interference, 0.0);

        // An absolute margin, so a one-tick tail on a 1 ms row is not
        // interference while a 2.5 ms stall is.
        let mut tail = vec![1.017; 19];
        tail.push(1.5);
        assert_eq!(Stats::from_samples(5114, &mut tail).interference, 0.0);
        tail[19] = 2.5;
        let st = Stats::from_samples(5114, &mut tail);
        assert!(approx(st.interference, 1.0 / 20.0, 1e-12));
    }

    #[test]
    fn band_is_the_plateau_and_the_middle_wins() {
        let stats = vec![
            stat(5000, 1.505, 1.51, 0.0),
            stat(5100, 1.510, 1.52, 0.0),
            stat(5106, 1.026, 1.52, 0.0),
            stat(5110, 1.017, 1.52, 0.0), // best p50
            stat(5120, 1.022, 1.52, 0.0),
            stat(5132, 1.028, 1.52, 0.0),
            stat(5133, 1.513, 1.52, 0.0),
            stat(5200, 1.518, 1.52, 0.0),
        ];
        let (index, band) = choose_band(&stats).unwrap();
        assert_eq!((band.lo_100ns, band.hi_100ns, band.points), (5106, 5132, 4));
        assert_eq!(stats[index].period_100ns, 5120); // middle 5119, nearest measured
        assert!(stats[index].p50_ms < 1.1);

        // A single usable point is its own band.
        let lone = vec![stat(5000, 1.4, 1.6, 0.0), stat(6000, 1.2, 1.5, 0.0)];
        let (index, band) = choose_band(&lone).unwrap();
        assert_eq!((band.lo_100ns, band.hi_100ns, band.points), (6000, 6000, 1));
        assert_eq!(index, 1);

        let none = vec![stat(5000, 0.5, 0.6, 0.0)];
        assert!(choose_band(&none).is_none());
    }

    #[test]
    fn band_never_spans_a_gap() {
        // A stray fast-looking point far above the plateau must not widen the
        // band and claim every period in between is equivalent.
        let stats = vec![
            stat(5000, 1.505, 1.51, 0.0),
            stat(5106, 1.017, 1.52, 0.0),
            stat(5110, 1.020, 1.52, 0.0),
            stat(5200, 1.519, 1.52, 0.0),
            stat(5400, 1.030, 1.40, 0.0), // isolated, low p50
        ];
        let (_, band) = choose_band(&stats).unwrap();
        assert_eq!((band.lo_100ns, band.hi_100ns), (5106, 5110));
    }

    #[test]
    fn plateaus_collapse_the_curve() {
        let mut points = Vec::new();
        for p in (5000..5106).step_by(10) {
            points.push(stat(p, 1.505, 1.51, 0.0));
        }
        for p in 5106..=5132 {
            points.push(stat(p, 1.017, 1.52, 0.0));
        }
        for p in (5133..=5200).step_by(10) {
            points.push(stat(p, 1.518, 1.52, 0.0));
        }
        let g = plateaus(&points);
        assert_eq!(g.len(), 3);
        assert_eq!(
            (g[1].start, g[1].lo_100ns, g[1].hi_100ns, g[1].points),
            (11, 5106, 5132, 27)
        );
        assert_eq!(g[2].lo_100ns, 5133);
        assert_eq!(g.iter().map(|p| p.points).sum::<usize>(), points.len());
    }

    #[test]
    fn plateau_tracks_running_span_not_the_first_point() {
        // A 0.06 ms drift is a change of setting, not one plateau.
        let drift: Vec<Stats> = (0..11)
            .map(|k| stat(5000 + k, 1.00 + 0.006 * k as f64, 1.2, 0.0))
            .collect();
        assert!(plateaus(&drift).len() > 1);

        // A V shape that ends where it started is still a 0.10 ms spread.
        let v = vec![
            stat(5000, 1.00, 1.2, 0.0),
            stat(5001, 1.10, 1.2, 0.0),
            stat(5002, 1.00, 1.2, 0.0),
        ];
        assert!(plateaus(&v).len() > 1);
    }

    #[test]
    fn power_takes_the_middle_of_the_coarsest_band_in_budget() {
        let stats = vec![
            stat(5000, 1.505, 1.51, 0.0), // over budget
            stat(6000, 1.100, 1.20, 0.0),
            stat(6100, 1.105, 1.20, 0.0),
            stat(6200, 1.110, 1.20, 0.0), // coarsest in-budget band, middle 6100
            stat(7000, 1.400, 1.50, 0.0), // usable, p50 over budget
        ];
        let (index, band) = choose_power_band(&stats).unwrap();
        assert_eq!((band.lo_100ns, band.hi_100ns), (6000, 6200));
        assert_eq!(stats[index].period_100ns, 6100);
        assert!(stats[index].within_budget());

        // Nothing within budget.
        let none = vec![stat(5000, 1.50, 1.6, 0.0), stat(6000, 1.45, 1.5, 0.0)];
        assert!(choose_power_band(&none).is_none());

        // An isolated in-budget point above a slow band is noise, not a setting;
        // picking it by period (the old rule) would recommend 5400.
        let gap = vec![
            stat(5000, 1.505, 1.51, 0.0),
            stat(5106, 1.017, 1.52, 0.0),
            stat(5110, 1.020, 1.52, 0.0),
            stat(5200, 1.519, 1.52, 0.0),
            stat(5400, 1.030, 1.40, 0.0),
        ];
        let (index, band) = choose_power_band(&gap).unwrap();
        assert_eq!((band.lo_100ns, band.hi_100ns), (5106, 5110));
        assert!(gap[index].within_budget());
        assert!(gap[index].period_100ns <= 5110);
    }

    #[test]
    fn tick_delta_converts_with_sub_millisecond_precision() {
        // A 1 ms delta at 10 MHz, as the sampler passes it.
        assert!((ticks_to_ms(10_000, 10_000_000) - 1.0).abs() < 1e-9);
        assert!((ticks_to_ms(5_119, 10_000_000) - 0.5119).abs() < 1e-9);
    }

    #[test]
    fn period_from_ms_rounds_to_units() {
        assert_eq!(period_from_ms(0.5119), 5119);
        assert_eq!(period_from_ms(0.5), 5000);
        assert_eq!(period_from_ms(15.625), 156_250);
        // Below half a unit rounds to 0; `apply` rejects that with its own message.
        assert_eq!(period_from_ms(0.00001), 0);
        assert!((ms(5119) - 0.5119).abs() < 1e-9);
    }

    #[test]
    fn summary_line_parses_back() {
        let line = summary_line(1.017, 1.517, 0.015);
        assert_eq!(parse_p50(&line), Some(1.017));
        // A child that prints more than one line still parses.
        assert_eq!(
            parse_p50(&format!("note: something\n{line}\n")),
            Some(1.017)
        );
        assert_eq!(parse_p50("median=1.017"), None);
        assert_eq!(parse_p50("p50=notanumber"), None);
    }

    #[test]
    fn global_verdict_is_relative_to_the_baseline() {
        assert_eq!(classify_global(15.6, 1.0, 15.625), Verdict::Global);
        assert_eq!(classify_global(15.6, 15.6, 15.625), Verdict::PerProcess);
        // Below the platform tick something already holds a fine request, so
        // the child's sleep says nothing about this process's request.
        assert_eq!(classify_global(2.0, 2.0, 15.625), Verdict::Inconclusive);
        assert_eq!(classify_global(2.0, 1.0, 15.625), Verdict::Inconclusive);
        assert_eq!(classify_global(1.0, 1.0, 15.625), Verdict::Inconclusive);
        assert_eq!(classify_global(1.5, 1.5, 15.625), Verdict::Inconclusive);
        // 0.5116 ms tick: Sleep(1) lands on 2 or 3 ticks, and 3 ticks is
        // 1.518 ms - a baseline that used to slip past the 1.5 ms guard and
        // produce a confident, wrong "per-process".
        assert_eq!(classify_global(1.518, 1.505, 15.625), Verdict::Inconclusive);
    }

    #[test]
    fn dense_window_covers_the_lower_band() {
        let d = dense_grid(5000, 20_000);
        assert_eq!(d.len(), 501);
        assert_eq!(d.first(), Some(&5000));
        assert_eq!(d.last(), Some(&5500));
        assert!(d.windows(2).all(|w| w[1] - w[0] == FINE_STEP_100NS));

        // Clamped at the useful maximum on a machine with a high floor.
        let top = dense_grid(9800, 20_000);
        assert_eq!(top.last(), Some(&MAX_USEFUL_100NS));
        assert_eq!(top.len(), 201);

        // Floor above the useful maximum: nothing to sweep.
        assert!(dense_grid(20_000, 156_250).is_empty());
    }

    #[test]
    fn coarse_grid_starts_after_the_dense_window() {
        let c = coarse_grid(5000, 20_000);
        assert_eq!(c.first(), Some(&5600));
        assert_eq!(c.last(), Some(&10_000)); // 10_000 lands on the step
        assert!(c.windows(2).all(|w| w[1] - w[0] == COARSE_STEP_100NS));

        let off_step = coarse_grid(5000, 7250);
        assert_eq!(off_step.last(), Some(&7200)); // hi not included
        assert!(!off_step.contains(&7250));

        // No room left between the dense window and the ceiling.
        assert!(coarse_grid(5000, 5500).is_empty());
    }

    #[test]
    fn dense_grid_covers_the_tick_knee() {
        // Builds 26200/26300 put the knee 18-25 units above the floor; the
        // machine measured here put it at 5106-5132.
        let d = dense_grid(5000, 20_000);
        assert!(d.contains(&5018) && d.contains(&5023));
        assert!(d.contains(&5106) && d.contains(&5132));
    }

    #[test]
    fn global_verdict_has_three_outcomes() {
        assert_eq!(classify_global(15.6, 1.02, 15.625), Verdict::Global);
        assert_eq!(classify_global(15.6, 1.43, 15.625), Verdict::Global);
        assert_eq!(classify_global(15.6, 15.5, 15.625), Verdict::PerProcess);
        // Something already holds a fine request: no conclusion possible.
        assert_eq!(classify_global(1.02, 1.02, 15.625), Verdict::Inconclusive);
    }

    #[test]
    fn latency_prefers_clean_plateau_over_bimodal_knife_edge() {
        let mut points = Vec::new();
        // 3-tick floor.
        for p in 5000..=5014 {
            points.push(stat(p, 1.488, 1.488, 0.0));
        }
        // Bimodal knife-edge barcode: alternating 1.003/1.504 and 1.504/1.504,
        // plus one lucky 1-point clean sample inside the barcode.
        for p in 5015..=5065 {
            if p == 5024 {
                points.push(stat(p, 1.003, 1.004, 0.0));
            } else if p % 3 == 0 {
                points.push(stat(p, 1.003, 1.504, 0.0));
            } else {
                points.push(stat(p, 1.504, 1.504, 0.0));
            }
        }
        // Clean 2-tick plateau.
        for p in 5066..=5080 {
            let p50 = 1.013 + (p - 5066) as f64 * 0.002;
            points.push(stat(p, p50, p50 + 0.001, 0.0));
        }
        let (index, band) = choose_band(&points).unwrap();
        assert_eq!((band.lo_100ns, band.hi_100ns), (5066, 5069));
        assert_eq!(points[index].period_100ns, 5067);
    }

    #[test]
    fn latency_narrows_linear_ramp_past_p95_cliff() {
        let mut points = Vec::new();
        // 3-tick floor.
        for p in 5000..=5025 {
            let p50 = 1.500 + (p - 5000) as f64 * 0.0003;
            points.push(stat(p, p50, p50 + 0.001, 0.0));
        }
        // Transition edge: low p50, but p95 still jumps to 3 ticks.
        for p in 5026..=5029 {
            points.push(stat(p, 1.006, 1.508, 0.0));
        }
        // Clean linear 2 * period ramp across 248 points.
        for p in 5030..=5277 {
            let p50 = 2.0 * ms(p);
            points.push(stat(p, p50, p50 + 0.001, 0.0));
        }
        let (index, band) = choose_band(&points).unwrap();
        assert_eq!(band.lo_100ns, 5030);
        assert!(band.hi_100ns <= 5065);
        assert!(points[index].period_100ns >= 5030 && points[index].period_100ns <= 5065);
        assert!(points[index].p95_ms < 1.015);
    }

    #[test]
    fn latency_keeps_fast_band_when_no_clean_alternative_exists() {
        let mut points = Vec::new();
        for p in (5000..5106).step_by(10) {
            points.push(stat(p, 1.505, 1.510, 0.0));
        }
        for p in 5106..=5132 {
            points.push(stat(p, 1.017, 1.517, 0.0));
        }
        for p in (5133..=5200).step_by(10) {
            points.push(stat(p, 1.518, 1.520, 0.0));
        }
        let (index, band) = choose_band(&points).unwrap();
        assert_eq!((band.lo_100ns, band.hi_100ns), (5106, 5132));
        assert_eq!(points[index].period_100ns, 5119);
    }

    #[test]
    fn power_uses_in_budget_subrun_when_plateau_crosses_budget() {
        let points = vec![
            // Lower plateau wholly within budget.
            stat(6200, 1.220, 1.230, 0.0),
            stat(6300, 1.240, 1.250, 0.0),
            stat(6400, 1.260, 1.270, 0.0),
            // Next plateau crosses the 1.35 ms budget at 6800.
            stat(6600, 1.312, 1.320, 0.0),
            stat(6700, 1.333, 1.340, 0.0),
            stat(6800, 1.355, 1.360, 0.0),
            // Isolated 1-point in-budget sub-run before going over budget.
            stat(6900, 1.340, 1.345, 0.0),
            stat(7000, 1.380, 1.390, 0.0),
        ];
        let (index, band) = choose_power_band(&points).unwrap();
        assert_eq!((band.lo_100ns, band.hi_100ns, band.points), (6600, 6700, 2));
        assert_eq!(points[index].period_100ns, 6600);
    }
}
