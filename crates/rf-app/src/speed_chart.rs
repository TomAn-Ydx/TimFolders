//! The speed graph inside a Status Center card: which speed samples say, and the curve they
//! draw. Pure numbers here — the drawing lives in `status_center::render_details`.
//!
//! Samples are (when, work done) pairs, work in real units (bytes or items). The graph shows a
//! fixed time window: while the operation is younger than the window the curve fills the plot
//! from the left; once past it, the window slides and old data leaves at the left while new data
//! enters at the right.

use std::time::Instant;

/// The window the graph shows, in seconds (the curve fills it, then scrolls through it).
pub const WINDOW: f64 = 35.0;
/// Samples older than this are dropped (the window plus room for the spline's left anchor).
pub const KEEP: f64 = WINDOW + 10.0;
/// A hard ceiling on the buffer, so a tick storm cannot grow it without bound.
pub const MAX_SAMPLES: usize = 900;
/// Minimum spacing between stored work samples (seconds): faster ticks fold into the next
/// sample, so a burst cannot flood the buffer or make the graph jitter.
pub const SAMPLE_INTERVAL: f64 = 0.1;
/// The trailing window (seconds) the current speed is averaged over.
pub const SMOOTH_WIN: f64 = 1.0;
/// Spacing between the curve's points (seconds): one averaged point per second.
const POINT_STEP: f64 = 1.0;

#[derive(Clone, Copy)]
pub struct Sample {
    pub t: Instant,
    /// Work done by then, in the operation's unit (bytes or items); monotonic.
    pub work: f64,
}

impl Sample {
    pub fn new(t: Instant, work: f64) -> Self {
        Self { t, work }
    }
}

/// Catmull-Rom spline interpolation so the line curves smoothly like the reference.
pub fn catmull_rom(pts: &[(f64, f64)], samples_per_seg: usize) -> Vec<(f64, f64)> {
    if pts.len() < 2 {
        return pts.to_vec();
    }
    let mut out = Vec::new();
    for i in 0..pts.len() - 1 {
        let p0 = if i == 0 { &pts[i] } else { &pts[i - 1] };
        let p1 = &pts[i];
        let p2 = &pts[i + 1];
        let p3 = if i + 2 >= pts.len() { &pts[i + 1] } else { &pts[i + 2] };
        for s in 0..samples_per_seg {
            let u = s as f64 / samples_per_seg as f64;
            let u2 = u * u;
            let u3 = u2 * u;
            let x = 0.5 * ((2.0 * p1.0) + (-p0.0 + p2.0) * u + (2.0 * p0.0 - 5.0 * p1.0 + 4.0 * p2.0 - p3.0) * u2 + (-p0.0 + 3.0 * p1.0 - 3.0 * p2.0 + p3.0) * u3);
            let y = 0.5 * ((2.0 * p1.1) + (-p0.1 + p2.1) * u + (2.0 * p0.1 - 5.0 * p1.1 + 4.0 * p2.1 - p3.1) * u2 + (-p0.1 + 3.0 * p1.1 - 3.0 * p2.1 + p3.1) * u3);
            out.push((x, y.max(0.0)));
        }
    }
    let last = pts.last().unwrap();
    out.push((last.0, last.1));
    out
}

/// The average speed over roughly the last `win` seconds. It uses the real timestamps of
/// the samples (not when the UI happened to process them), and counts idle time since the
/// last tick so a stalled transfer's speed falls to zero. Coarse ticks (sparser than `win`)
/// use the previous sample so their rate is not lost between rare updates.
pub fn smooth_rate(samples: &[Sample], now: Instant, win: f64) -> f64 {
    let Some(last_idx) = samples.partition_point(|s| s.t <= now).checked_sub(1) else { return 0.0 };
    let end = &samples[last_idx];
    let mut start_idx = last_idx;
    while start_idx > 0 && end.t.saturating_duration_since(samples[start_idx - 1].t).as_secs_f64() <= win {
        start_idx -= 1;
    }
    if start_idx == last_idx && last_idx > 0 {
        start_idx = last_idx - 1;
    }
    let first = &samples[start_idx];
    let dt = now.saturating_duration_since(first.t).as_secs_f64();
    if dt <= 0.0 {
        return 0.0;
    }
    ((end.work - first.work) / dt).max(0.0)
}

/// The average rate over `win` seconds ending at `t`, from the samples at or before `t`.
fn rate_until(samples: &[Sample], t: Instant, win: f64) -> f64 {
    let Some(last_idx) = samples.partition_point(|s| s.t <= t).checked_sub(1) else { return 0.0 };
    if last_idx == 0 {
        return 0.0;
    }
    let end = &samples[last_idx];
    let mut start_idx = last_idx;
    while start_idx > 0 && end.t.saturating_duration_since(samples[start_idx - 1].t).as_secs_f64() <= win {
        start_idx -= 1;
    }
    if start_idx == last_idx {
        start_idx = last_idx - 1;
    }
    let first = &samples[start_idx];
    let dt = end.t.saturating_duration_since(first.t).as_secs_f64();
    if dt <= 0.0 {
        return 0.0;
    }
    ((end.work - first.work) / dt).max(0.0)
}

/// The average speed since the first sample: everything gained, over everything spent.
pub fn average_rate(samples: &[Sample]) -> f64 {
    let (Some(first), Some(last)) = (samples.first(), samples.last()) else { return 0.0 };
    let dt = last.t.saturating_duration_since(first.t).as_secs_f64();
    if dt <= 0.0 {
        return 0.0;
    }
    ((last.work - first.work) / dt).max(0.0)
}

/// The curve's points inside the window: one averaged point per second (a trailing
/// `SMOOTH_WIN` average, so chunk noise does not make the curve jump), plus the current
/// speed at `now`. Returns the window's ends (seconds since the first sample) and the points
/// as (seconds since the first sample, speed).
pub fn graph_points(samples: &[Sample], now: Instant, cur: f64) -> (f64, f64, Vec<(f64, f64)>) {
    let Some(first) = samples.first() else { return (0.0, WINDOW, Vec::new()) };
    let epoch = first.t;
    let elapsed = now.saturating_duration_since(epoch).as_secs_f64();
    // filling: the window is fixed from the start; scrolling: it slides with the clock
    let x1 = WINDOW.max(elapsed);
    let x0 = x1 - WINDOW;
    let mut pts: Vec<(f64, f64)> = Vec::new();
    let mut rel = (x0 / POINT_STEP).ceil() * POINT_STEP;
    while rel < elapsed - 0.5 {
        if rel >= 0.0 {
            let t = epoch + std::time::Duration::from_secs_f64(rel);
            pts.push((rel, rate_until(samples, t, SMOOTH_WIN)));
        }
        rel += POINT_STEP;
    }
    if x0 <= 0.0 && pts.first().is_none_or(|p| p.0 > 1e-6) && elapsed > 0.0 {
        pts.insert(0, (0.0, 0.0));
    }
    pts.push((elapsed, cur.max(0.0)));
    (x0, x1, pts)
}

/// A round axis step (1, 2 or 5 times a power of ten) at or above `v`.
pub fn nice_step(v: f64) -> f64 {
    if v <= 0.0 {
        return 1.0;
    }
    let exp = (v.log10().floor()) as i32;
    let base = 10f64.powi(exp);
    let m = v / base;
    let mul = if m <= 1.0 { 1.0 } else if m <= 2.0 { 2.0 } else if m <= 5.0 { 5.0 } else { 10.0 };
    mul * base
}

/// The axis top: whole steps covering `max`, with a step of `nice_step(max / 4)`.
pub fn axis(max: f64) -> (f64, f64) {
    let step = nice_step((max * 1.1).max(1.0) / 4.0);
    let top = step * ((max * 1.1) / step).ceil();
    (step, top.max(step))
}

/// The plot as an SVG document (viewBox 300×96, stretched to the element): gridlines, the
/// banded-gradient fill under the curve, the glowing curve, the dashed guide and the current
/// point. SVG keeps it crisp at any scale and theme, without touching the paint layer.
pub fn svg(curve: &[(f64, f64)], x0: f64, x1: f64, top: f64, lx: f64, ly: f64, step: f64, line: u32, fill_end: u32, muted: u32) -> String {
    const W: f64 = 300.0;
    const H: f64 = 96.0;
    let x_at = |v: f64| (v - x0) / (x1 - x0).max(1e-9) * W;
    let y_at = |v: f64| H - (v / top.max(1e-9)).clamp(0.0, 1.0) * H;
    let hex = |c: u32| format!("#{:06X}", c);
    let mut s = String::with_capacity(2048);
    s.push_str(&format!(
        "<svg xmlns=\"http://www.w3.org/2000/svg\" viewBox=\"0 0 {W} {H}\" preserveAspectRatio=\"none\">",
    ));
    // gridlines at every step
    let mut gv = step;
    while gv < top {
        let y = y_at(gv).round();
        s.push_str(&format!("<line x1=\"0\" y1=\"{y}\" x2=\"{W}\" y2=\"{y}\" stroke=\"{}\" stroke-opacity=\"0.35\" stroke-width=\"1\" vector-effect=\"non-scaling-stroke\" />", hex(muted)));
        gv += step;
    }
    if curve.len() >= 2 {
        let pts: Vec<String> = curve.iter().map(|&(x, y)| format!("{:.1},{:.1}", x_at(x), y_at(y))).collect();
        let line_pts = pts.join(" ");
        // the fill: the curve closed down to the floor, a gradient fading from the line's color
        let first_x = x_at(curve[0].0);
        let last_x = x_at(curve[curve.len() - 1].0);
        s.push_str(&format!(
            "<defs><linearGradient id=\"fg\" x1=\"0\" y1=\"0\" x2=\"0\" y2=\"1\">\
             <stop offset=\"0\" stop-color=\"{}\" stop-opacity=\"0.38\" />\
             <stop offset=\"1\" stop-color=\"{}\" stop-opacity=\"0.05\" /></linearGradient></defs>",
            hex(line),
            hex(fill_end)
        ));
        s.push_str(&format!("<path d=\"M {line_pts} L {last_x:.1},{H} L {first_x:.1},{H} Z\" fill=\"url(#fg)\" stroke=\"none\" />"));
        // the curve, with a glow under it
        for (width, opacity) in [(5.0f64, 0.10f64), (3.0, 0.22), (1.6, 1.0)] {
            s.push_str(&format!(
                "<polyline points=\"{line_pts}\" fill=\"none\" stroke=\"{}\" stroke-opacity=\"{opacity}\" stroke-width=\"{width}\" stroke-linejoin=\"round\" stroke-linecap=\"round\" vector-effect=\"non-scaling-stroke\" />",
                hex(line)
            ));
        }
        // the dashed guide under the current point, and the point itself. The dashes are
        // drawn segment by segment: tiny-skia's own dashing fails on this path under the
        // stretched viewBox and floods the log with "path dashing failed".
        let cx = x_at(lx).round();
        let gy = y_at(ly);
        let mut dy = H;
        while dy > gy + 0.5 {
            let d1 = (dy - 4.0).max(gy);
            s.push_str(&format!(
                "<line x1=\"{cx}\" y1=\"{dy:.1}\" x2=\"{cx}\" y2=\"{d1:.1}\" stroke=\"{}\" stroke-opacity=\"0.7\" stroke-width=\"1.5\" vector-effect=\"non-scaling-stroke\" />",
                hex(muted)
            ));
            dy -= 8.0;
        }
        s.push_str(&format!(
            "<circle cx=\"{cx}\" cy=\"{:.1}\" r=\"4\" fill=\"{}\" />",
            y_at(ly),
            hex(line)
        ));
    }
    s.push_str("</svg>");
    s
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::Duration;

    fn at(base: Instant, secs: f64) -> Instant {
        base + Duration::from_secs_f64(secs)
    }

    #[test]
    fn the_spline_passes_through_its_points() {
        let pts = vec![(0.0, 125.0), (5.0, 215.0), (10.0, 520.0)];
        let curve = catmull_rom(&pts, 1);
        // one sample per segment: the segment starts land exactly on the points
        for (i, p) in pts.iter().enumerate() {
            let (x, y) = curve[i];
            assert!((x - p.0).abs() < 1e-9 && (y - p.1).abs() < 1e-9, "segment {i}: {x}, {y}");
        }
        assert_eq!(curve.last(), Some(&(10.0, 520.0)));
        // and a straight line stays straight
        let line = vec![(0.0, 10.0), (1.0, 10.0), (2.0, 10.0)];
        for (_, y) in catmull_rom(&line, 4) {
            assert!((y - 10.0).abs() < 1e-9);
        }
        assert!(catmull_rom(&[(0.0, 1.0)], 8).len() == 1);
    }

    #[test]
    fn rates_average_and_smooth() {
        let base = Instant::now();
        let s: Vec<Sample> = (0..=4).map(|i| Sample::new(at(base, i as f64), i as f64 * 10.0)).collect();
        assert_eq!(smooth_rate(&s, at(base, 4.0), 2.0), 10.0);
        assert_eq!(average_rate(&s), 10.0);
        // a burst of fine-grained ticks adds up to the real rate over the window, never a
        // spike from one chunk landing: 100 units/s, sampled every 50 ms
        let fine: Vec<Sample> = (0..=20).map(|i| Sample::new(at(base, i as f64 * 0.05), i as f64 * 5.0)).collect();
        let cur = smooth_rate(&fine, at(base, 1.0), SMOOTH_WIN);
        assert!((cur - 100.0).abs() < 1e-9, "{cur}");
        // a stalled transfer's speed decays with the idle time
        let stalled = smooth_rate(&fine, at(base, 3.0), SMOOTH_WIN);
        assert!(stalled < 50.0, "{stalled}");
        // no span, no rate
        assert_eq!(average_rate(&[Sample::new(base, 5.0)]), 0.0);
        assert_eq!(smooth_rate(&[], base, 2.0), 0.0);
    }

    #[test]
    fn the_curve_is_resampled_and_averaged() {
        let base = Instant::now();
        // 10 s of 50 ms ticks whose size alternates (20 and 60 units/s); the 1 s averages
        // should sit near the mean of 40 units/s, not jump to the individual tick rates
        let mut work = 0.0;
        let mut samples = vec![Sample::new(base, 0.0)];
        for i in 1..=200 {
            work += if i % 2 == 0 { 1.0 } else { 3.0 };
            samples.push(Sample::new(at(base, i as f64 * 0.05), work));
        }
        let (x0, x1, pts) = graph_points(&samples, at(base, 10.0), 40.0);
        assert_eq!((x0, x1), (0.0, WINDOW));
        // one point per second, plus the endpoint: no 50 ms spike soup
        assert!(pts.len() <= 12, "{}", pts.len());
        for w in pts.windows(2) {
            assert!(w[1].0 - w[0].0 > 0.4, "points are spaced out: {:?}", w);
        }
        for &(_, v) in &pts[1..] {
            assert!((5.0..=80.0).contains(&v), "averaged speed stays sane: {v}");
        }
    }

    #[test]
    fn the_window_fills_then_scrolls() {
        let base = Instant::now();
        // young operation: the window starts at the first sample and reaches WINDOW
        let s = vec![Sample::new(base, 0.0), Sample::new(at(base, 5.0), 500.0)];
        let (x0, x1, pts) = graph_points(&s, at(base, 5.0), 100.0);
        assert_eq!((x0, x1), (0.0, WINDOW));
        assert_eq!(pts.last(), Some(&(5.0, 100.0)));
        // past it: the window slides, old segments leave
        let (x0, x1, pts) = graph_points(&s, at(base, 40.0), 0.0);
        assert!((x0 - 5.0).abs() < 1e-9 && (x1 - 40.0).abs() < 1e-9);
        assert!(pts.iter().all(|(t, _)| *t >= 5.0 - 1e-9));
    }

    #[test]
    fn the_svg_stays_finite_and_complete() {
        let pts = vec![(0.0, 100.0), (5.0, 200.0), (10.0, 150.0), (15.0, 300.0)];
        let curve = catmull_rom(&pts, 4);
        let s = svg(&curve, 0.0, 30.0, 400.0, 15.0, 300.0, 100.0, 0x38D9FF, 0x6366F1, 0x94A3B8);
        assert!(s.starts_with("<svg") && s.ends_with("</svg>"));
        assert!(!s.contains("NaN"), "no NaN in {s}");
        assert!(s.contains("polyline") && s.contains("circle") && s.contains("linearGradient"));
        // the guide is hand-drawn dashes: tiny-skia must never be asked to dash anything
        assert!(!s.contains("stroke-dasharray"));
        // no curve yet: the grid alone
        let empty = svg(&[], 0.0, 30.0, 400.0, 0.0, 0.0, 100.0, 0x38D9FF, 0x6366F1, 0x94A3B8);
        assert!(!empty.contains("polyline"));
    }

    #[test]
    fn the_plot_svg_rasterizes() {
        // the real usvg renderer, exactly the route the element takes: if the string has
        // anything the rasterizer chokes on, this fails instead of painting nothing
        let pts: Vec<(f64, f64)> = (0..24).map(|i| (i as f64 * 1.3, 20.0 + (i as f64 * 53.0) % 97.0)).collect();
        let curve = catmull_rom(&pts, 4);
        let s = svg(&curve, 0.0, 30.0, 120.0, 29.0, 90.0, 30.0, 0x005FB8, 0x6366F1, 0x64748B);
        let r = gpui_kit::SvgRenderer::new(std::sync::Arc::new(()));
        let _ = r.render_single_frame(s.as_bytes(), 2.0).expect("the plot SVG must rasterize");
    }

    #[test]
    fn axes_land_on_round_numbers() {
        assert_eq!(nice_step(133.0), 200.0);
        assert_eq!(nice_step(48.0), 50.0);
        assert_eq!(nice_step(9.0), 10.0);
        let (step, top) = axis(485.0);
        assert_eq!((step, top), (200.0, 600.0));
        let (step, top) = axis(2.0);
        assert!(step > 0.0 && top >= 2.0 * 1.1 - 1e-9);
    }
}