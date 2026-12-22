// SPDX-License-Identifier: Apache-2.0
// Copyright (C) 2026 MOSSLS

//! Pure-Rust temporal deflicker engine (`mos.deflicker`).
//!
//! Strictly decoupled from protocol, JSON, I/O, and localization so the core algorithm can be
//! reused directly inside EffectCraft plugins/extensions.

const MIN_ALPHA: f32 = 1e-6;
const STAT_MIN_ALPHA: f32 = 0.05;
const STAT_MIN_LUMA: f32 = 1e-4;
const HIGHLIGHT_KNEE_LO: f32 = 0.70;
const HIGHLIGHT_KNEE_HI: f32 = 1.35;
const MAX_GAIN_LOG: f64 = 2.995732273553991; // ln(20.0) ~= ±4.32 stops
const TRIM_FRACTION: f64 = 0.20;
const DIFF_GAIN: f32 = 8.0;
const PARALLEL_MIN_PIXELS: usize = 4096;
const PARALLEL_MIN_ROWS: usize = 16;
const MAX_THREADS: usize = 16;
const SAMPLE_TARGET: usize = 65_536;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Mode {
    GlobalExposure = 0,
    LocalMotionAdaptive = 1,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum OutputMode {
    Result = 0,
    AmplifiedDiff = 1,
    MotionMask = 2,
}

#[derive(Clone, Copy, Debug)]
pub struct Params {
    pub mode: Mode,
    pub window_frames: u32,
    /// Normalized 0.0..=1.0
    pub strength: f32,
    /// Normalized 0.0..=1.0
    pub motion_threshold: f32,
    /// Normalized 0.0..=1.0
    pub highlight_protect: f32,
    pub output_mode: OutputMode,
    /// Normalized 0.0..=1.0
    pub mix: f32,
}

impl Default for Params {
    fn default() -> Self {
        Self {
            mode: Mode::GlobalExposure,
            window_frames: 2,
            strength: 1.0,
            motion_threshold: 0.20,
            highlight_protect: 0.50,
            output_mode: OutputMode::Result,
            mix: 1.0,
        }
    }
}

#[derive(Clone, Copy, Debug)]
pub struct FrameMeta {
    pub width: usize,
    pub height: usize,
    pub origin: [f64; 2],
    pub scale: f64,
}

#[derive(Clone, Debug)]
pub struct NeighborFrame {
    pub offset_frames: f64,
    pub meta: FrameMeta,
    pub pixels: Vec<f32>,
}

enum AlignedPixels<'a> {
    Borrowed(&'a [f32]),
    Owned(Vec<f32>),
}

impl<'a> AlignedPixels<'a> {
    fn as_slice(&self) -> &[f32] {
        match self {
            AlignedPixels::Borrowed(s) => s,
            AlignedPixels::Owned(v) => v.as_slice(),
        }
    }
}

struct PreparedNeighbor<'a> {
    temporal_weight: f32,
    log_luma: Option<f64>,
    pixels: AlignedPixels<'a>,
}

/// Deflicker never expands outside layer bounds.
pub fn padding(_params: &Params, _scale: f64) -> u32 {
    0
}

/// Returns whether rendering needs neighbor frames via `input_at`.
pub fn needs_neighbors(params: &Params) -> bool {
    if params.mix <= 0.0 {
        return false;
    }
    if params.output_mode == OutputMode::Result && params.strength <= 0.0 {
        return false;
    }
    true
}

/// Normalizes an incoming frame rate safely.
pub fn safe_fps(frame_rate: f64) -> f64 {
    if frame_rate.is_finite() && frame_rate > 0.1 {
        frame_rate
    } else {
        30.0
    }
}

/// Computes deterministic, clamped, deduplicated neighbor timestamps `(time_sec, offset_frames)`.
pub fn neighbor_times(
    time: f64,
    frame_rate: f64,
    frame_range: Option<(f64, f64)>,
    window_frames: u32,
) -> Vec<(f64, f64)> {
    if !time.is_finite() {
        return Vec::new();
    }
    let fps = safe_fps(frame_rate);
    let win = window_frames.clamp(1, 4) as i32;
    let eps = (1e-4 / fps).max(1e-7);

    let bounds = frame_range.and_then(|(a, b)| {
        if a.is_finite() && b.is_finite() {
            Some(if a <= b { (a, b) } else { (b, a) })
        } else {
            None
        }
    });

    let mut out: Vec<(f64, f64)> = Vec::with_capacity((win * 2) as usize);
    for k in -win..=win {
        if k == 0 {
            continue;
        }
        let mut t = time + (k as f64) / fps;
        if let Some((lo, hi)) = bounds {
            t = t.clamp(lo, hi);
        }
        if (t - time).abs() <= eps {
            continue;
        }
        if out.iter().any(|&(prev_t, _)| (t - prev_t).abs() <= eps) {
            continue;
        }
        out.push((t, (t - time) * fps));
    }
    out
}

#[inline]
fn clean(v: f32) -> f32 {
    if v.is_finite() {
        v
    } else {
        0.0
    }
}

#[inline]
fn safe_scale(scale: f64) -> f64 {
    if scale.is_finite() && scale > 1e-9 {
        scale
    } else {
        1.0
    }
}

#[inline]
fn luma709(r: f32, g: f32, b: f32) -> f32 {
    0.2126 * r.max(0.0) + 0.7152 * g.max(0.0) + 0.0722 * b.max(0.0)
}

#[inline]
fn smoothstep(edge0: f32, edge1: f32, x: f32) -> f32 {
    let denom = edge1 - edge0;
    if denom <= 1e-9 {
        return if x >= edge1 { 1.0 } else { 0.0 };
    }
    let t = ((x - edge0) / denom).clamp(0.0, 1.0);
    t * t * (3.0 - 2.0 * t)
}

/// Returns attenuation factor in `[0, 1]` where `1.0` applies full correction and `0.0` fully
/// protects bright highlights / HDR speculars from exposure or temporal shifts.
#[inline]
fn highlight_factor(luma: f32, protect: f32) -> f32 {
    if protect <= 0.0 || luma <= HIGHLIGHT_KNEE_LO {
        return 1.0;
    }
    let t = smoothstep(HIGHLIGHT_KNEE_LO, HIGHLIGHT_KNEE_HI, luma);
    (1.0 - protect * t).clamp(0.0, 1.0)
}

#[inline]
fn temporal_weight(offset_frames: f64, window_frames: u32) -> f64 {
    let sigma = (window_frames.max(1) as f64).max(1.0);
    let d = if offset_frames.is_finite() {
        offset_frames
    } else {
        sigma
    };
    (-0.5 * (d / sigma) * (d / sigma)).exp().max(1e-4)
}

#[inline]
fn unpremul(pr: f32, pg: f32, pb: f32, pa: f32) -> (f32, f32, f32, f32) {
    let a = clean(pa).clamp(0.0, 1.0);
    if a > MIN_ALPHA {
        (clean(pr) / a, clean(pg) / a, clean(pb) / a, a)
    } else {
        (0.0, 0.0, 0.0, 0.0)
    }
}

fn thread_count(width: usize, height: usize) -> usize {
    if height < PARALLEL_MIN_ROWS || width.saturating_mul(height) < PARALLEL_MIN_PIXELS {
        return 1;
    }
    std::thread::available_parallelism()
        .map(|n| n.get())
        .unwrap_or(1)
        .clamp(1, MAX_THREADS)
        .min(height)
}

fn extents_match(a: &FrameMeta, b: &FrameMeta) -> bool {
    a.width == b.width
        && a.height == b.height
        && (a.origin[0] - b.origin[0]).abs() <= 1e-6
        && (a.origin[1] - b.origin[1]).abs() <= 1e-6
        && (safe_scale(a.scale) - safe_scale(b.scale)).abs() <= 1e-6
}

fn align_neighbor<'a>(cur: &FrameMeta, nb: &'a NeighborFrame) -> AlignedPixels<'a> {
    let expected = nb.meta.width.saturating_mul(nb.meta.height).saturating_mul(4);
    if extents_match(cur, &nb.meta) && nb.pixels.len() >= expected {
        return AlignedPixels::Borrowed(&nb.pixels[..expected]);
    }

    let cw = cur.width;
    let ch = cur.height;
    let nw = nb.meta.width;
    let nh = nb.meta.height;
    let mut out = vec![0.0f32; cw.saturating_mul(ch).saturating_mul(4)];
    if nw == 0 || nh == 0 || nb.pixels.len() < nw.saturating_mul(nh).saturating_mul(4) {
        return AlignedPixels::Owned(out);
    }

    let cs = safe_scale(cur.scale);
    let ns = safe_scale(nb.meta.scale);
    let co = cur.origin;
    let no = nb.meta.origin;
    let src = &nb.pixels[..nw * nh * 4];
    let n_threads = thread_count(cw, ch);
    let rows_per_chunk = (ch + n_threads - 1) / n_threads;

    let process_chunk = |y_start: usize, chunk: &mut [f32]| {
        let rows = chunk.len() / (cw * 4);
        for ry in 0..rows {
            let by = y_start + ry;
            let ly = (by as f64 + 0.5 - co[1]) / cs - 0.5;
            let ny = (ly + 0.5) * ns + no[1] - 0.5;
            if ny <= -1.0 || ny >= nh as f64 {
                continue;
            }
            let y0f = ny.floor();
            let fy = (ny - y0f) as f32;
            let y0 = y0f as isize;
            let y1 = y0 + 1;
            let row_out = &mut chunk[ry * cw * 4..(ry + 1) * cw * 4];
            for bx in 0..cw {
                let lx = (bx as f64 + 0.5 - co[0]) / cs - 0.5;
                let nx = (lx + 0.5) * ns + no[0] - 0.5;
                if nx <= -1.0 || nx >= nw as f64 {
                    continue;
                }
                let x0f = nx.floor();
                let fx = (nx - x0f) as f32;
                let x0 = x0f as isize;
                let x1 = x0 + 1;

                let sample = |sx: isize, sy: isize| -> [f32; 4] {
                    if sx < 0 || sy < 0 || sx >= nw as isize || sy >= nh as isize {
                        return [0.0; 4];
                    }
                    let idx = (sy as usize * nw + sx as usize) * 4;
                    [
                        clean(src[idx]),
                        clean(src[idx + 1]),
                        clean(src[idx + 2]),
                        clean(src[idx + 3]).clamp(0.0, 1.0),
                    ]
                };

                let p00 = sample(x0, y0);
                let p10 = sample(x1, y0);
                let p01 = sample(x0, y1);
                let p11 = sample(x1, y1);
                let w00 = (1.0 - fx) * (1.0 - fy);
                let w10 = fx * (1.0 - fy);
                let w01 = (1.0 - fx) * fy;
                let w11 = fx * fy;
                let dst = &mut row_out[bx * 4..bx * 4 + 4];
                for c in 0..4 {
                    dst[c] = clean(p00[c] * w00 + p10[c] * w10 + p01[c] * w01 + p11[c] * w11);
                }
                dst[3] = dst[3].clamp(0.0, 1.0);
            }
        }
    };

    if n_threads <= 1 {
        process_chunk(0, &mut out);
    } else {
        std::thread::scope(|s| {
            for (ci, chunk) in out.chunks_mut(rows_per_chunk * cw * 4).enumerate() {
                let y_start = ci * rows_per_chunk;
                s.spawn(move || process_chunk(y_start, chunk));
            }
        });
    }

    AlignedPixels::Owned(out)
}

fn collect_log_lumas(pixels: &[f32], width: usize, height: usize, step: usize) -> Vec<f64> {
    let mut vals = Vec::new();
    let step = step.max(1);
    let est = ((height + step - 1) / step).saturating_mul((width + step - 1) / step);
    vals.reserve(est.min(SAMPLE_TARGET * 2));

    let mut y = 0usize;
    while y < height {
        let row_off = y * width * 4;
        let mut x = 0usize;
        while x < width {
            let idx = row_off + x * 4;
            let a = clean(pixels[idx + 3]).clamp(0.0, 1.0);
            if a > STAT_MIN_ALPHA {
                let r = (clean(pixels[idx]) / a).max(0.0);
                let g = (clean(pixels[idx + 1]) / a).max(0.0);
                let b = (clean(pixels[idx + 2]) / a).max(0.0);
                let lum = luma709(r, g, b);
                if lum > STAT_MIN_LUMA && lum.is_finite() {
                    vals.push((lum as f64).ln());
                }
            }
            x += step;
        }
        y += step;
    }
    vals
}

/// Computes the trimmed-mean log-luminance of a frame, ignoring transparent and near-black pixels.
fn robust_log_luma(pixels: &[f32], width: usize, height: usize) -> Option<f64> {
    let total = width.saturating_mul(height);
    if total == 0 || pixels.len() < total.saturating_mul(4) {
        return None;
    }
    let step = if total <= SAMPLE_TARGET {
        1
    } else {
        ((total as f64 / SAMPLE_TARGET as f64).sqrt().ceil() as usize).max(1)
    };
    let mut vals = collect_log_lumas(pixels, width, height, step);
    if vals.len() < 64 && step > 1 {
        vals = collect_log_lumas(pixels, width, height, 1);
    }
    if vals.is_empty() {
        return None;
    }
    vals.sort_unstable_by(|a, b| a.total_cmp(b));
    let n = vals.len();
    let trim = ((n as f64 * TRIM_FRACTION).floor() as usize).min((n.saturating_sub(1)) / 2);
    let slice = &vals[trim..n - trim];
    let sum: f64 = slice.iter().copied().sum();
    let mean = sum / slice.len() as f64;
    mean.is_finite().then_some(mean)
}

/// Runs temporal deflicker in place on `pixels` (premultiplied RGBA `f32`).
pub fn render(
    pixels: &mut [f32],
    cur_meta: FrameMeta,
    neighbors: &[NeighborFrame],
    params: &Params,
) -> Result<(), String> {
    let w = cur_meta.width;
    let h = cur_meta.height;
    let n_floats = w
        .checked_mul(h)
        .and_then(|px| px.checked_mul(4))
        .ok_or_else(|| "frame dimensions overflow".to_string())?;
    if pixels.len() < n_floats {
        return Err(format!(
            "frame buffer too small: got {}, need {}",
            pixels.len(),
            n_floats
        ));
    }
    if w == 0 || h == 0 {
        return Ok(());
    }

    let mix = params.mix.clamp(0.0, 1.0);
    if mix <= 0.0 {
        // Exact bit-for-bit identity.
        return Ok(());
    }

    let strength = params.strength.clamp(0.0, 1.0);
    let threshold = params.motion_threshold.clamp(0.0, 1.0);
    let protect = params.highlight_protect.clamp(0.0, 1.0);

    if params.output_mode == OutputMode::Result && (strength <= 0.0 || neighbors.is_empty()) {
        // Graceful bit-exact fallback when no correction or no neighbors are available.
        return Ok(());
    }

    // Special case: diagnostic modes with zero neighbors cleanly show zero diff / zero motion.
    if neighbors.is_empty() {
        let out_slice = &mut pixels[..n_floats];
        for px in out_slice.chunks_exact_mut(4) {
            let a = clean(px[3]).clamp(0.0, 1.0);
            if mix >= 1.0 {
                px[0] = 0.0;
                px[1] = 0.0;
                px[2] = 0.0;
                px[3] = a;
            } else {
                let inv = 1.0 - mix;
                px[0] = clean(px[0]) * inv;
                px[1] = clean(px[1]) * inv;
                px[2] = clean(px[2]) * inv;
                px[3] = a;
            }
        }
        return Ok(());
    }

    let src_copy = pixels[..n_floats].to_vec();
    let cur_log = robust_log_luma(&src_copy, w, h);

    // Align neighbors and measure their exposure.
    let mut prepared: Vec<PreparedNeighbor<'_>> = Vec::with_capacity(neighbors.len());
    for nb in neighbors {
        let aligned = align_neighbor(&cur_meta, nb);
        let nb_log = robust_log_luma(aligned.as_slice(), w, h);
        let tw = temporal_weight(nb.offset_frames, params.window_frames) as f32;
        prepared.push(PreparedNeighbor {
            temporal_weight: tw,
            log_luma: nb_log,
            pixels: aligned,
        });
    }

    // Weighted target log-luminance across current frame + valid neighbors.
    let (target_log, has_global) = if let Some(cl) = cur_log {
        let mut wsum = 1.0f64;
        let mut lsum = cl;
        for nb in &prepared {
            if let Some(nl) = nb.log_luma {
                let tw = nb.temporal_weight as f64;
                wsum += tw;
                lsum += tw * nl;
            }
        }
        (lsum / wsum, wsum > 1.0)
    } else {
        (0.0, false)
    };

    let delta_cur = if has_global {
        (target_log - cur_log.unwrap()).clamp(-MAX_GAIN_LOG, MAX_GAIN_LOG)
    } else {
        0.0
    };
    let delta_neighbors: Vec<f64> = prepared
        .iter()
        .map(|nb| {
            if has_global {
                if let Some(nl) = nb.log_luma {
                    (target_log - nl).clamp(-MAX_GAIN_LOG, MAX_GAIN_LOG)
                } else {
                    0.0
                }
            } else {
                0.0
            }
        })
        .collect();

    let use_local = params.mode == Mode::LocalMotionAdaptive;
    let need_motion = use_local || params.output_mode == OutputMode::MotionMask;
    // In Motion Mask mode, compare exposure-aligned frames at full alignment strength so users
    // can inspect motion even while dragging `strength` down.
    let align_strength = if params.output_mode == OutputMode::MotionMask {
        1.0f64
    } else {
        strength as f64
    };

    let nb_slices: Vec<&[f32]> = prepared.iter().map(|n| n.pixels.as_slice()).collect();
    let nb_weights: Vec<f32> = prepared.iter().map(|n| n.temporal_weight).collect();
    let n_threads = thread_count(w, h);
    let rows_per_chunk = (h + n_threads - 1) / n_threads;
    let out_mode = params.output_mode;
    let out_slice = &mut pixels[..n_floats];

    let process_chunk = |y_start: usize, dst_chunk: &mut [f32]| {
        let rows = dst_chunk.len() / (w * 4);
        let soft_lo = 0.65 * threshold;
        for ry in 0..rows {
            let y = y_start + ry;
            let row_base = y * w * 4;
            let out_row = &mut dst_chunk[ry * w * 4..(ry + 1) * w * 4];
            for x in 0..w {
                let idx = row_base + x * 4;
                let orig_pr = clean(src_copy[idx]);
                let orig_pg = clean(src_copy[idx + 1]);
                let orig_pb = clean(src_copy[idx + 2]);
                let orig_pa = clean(src_copy[idx + 3]).clamp(0.0, 1.0);
                let (cr, cg, cb, ca) = unpremul(orig_pr, orig_pg, orig_pb, orig_pa);

                let (mut rr, mut rg, mut rb) = if ca <= MIN_ALPHA {
                    (0.0f32, 0.0f32, 0.0f32)
                } else {
                    let lc = luma709(cr, cg, cb);
                    let hf_c = highlight_factor(lc, protect);
                    let gc = if has_global && strength > 0.0 {
                        (hf_c as f64 * align_strength * delta_cur).exp() as f32
                    } else {
                        1.0
                    };
                    let sr = cr * gc;
                    let sg = cg * gc;
                    let sb = cb * gc;

                    if !need_motion {
                        (sr, sg, sb)
                    } else {
                        let ls = luma709(sr, sg, sb);
                        let mut nb_w_sum = 0.0f32;
                        let mut nr_acc = 0.0f32;
                        let mut ng_acc = 0.0f32;
                        let mut nb_acc = 0.0f32;
                        let mut tw_total = 0.0f32;
                        let mut match_tw_sum = 0.0f32;

                        for k in 0..nb_slices.len() {
                            let nbuf = nb_slices[k];
                            let tw = nb_weights[k];
                            let npr = clean(nbuf[idx]);
                            let npg = clean(nbuf[idx + 1]);
                            let npb = clean(nbuf[idx + 2]);
                            let npa = clean(nbuf[idx + 3]).clamp(0.0, 1.0);
                            let (nr0, ng0, nb0, na) = unpremul(npr, npg, npb, npa);

                            let ln0 = luma709(nr0, ng0, nb0);
                            let hf_n = highlight_factor(ln0, protect);
                            let gn = if has_global && align_strength > 0.0 {
                                (hf_n as f64 * align_strength * delta_neighbors[k]).exp() as f32
                            } else {
                                1.0
                            };
                            let nr = nr0 * gn;
                            let ng = ng0 * gn;
                            let nb_c = nb0 * gn;
                            let ln = luma709(nr, ng, nb_c);

                            let dl = (ln - ls).abs();
                            let dc = (nr - sr)
                                .abs()
                                .max((ng - sg).abs())
                                .max((nb_c - sb).abs());
                            let da = (na - ca).abs();
                            let denom = 1.0f32.max(ls.max(ln));
                            let dist = dl.max(dc) / denom + 1.5 * da;

                            let w_range = if threshold <= 0.0 || dist >= threshold {
                                0.0
                            } else {
                                1.0 - smoothstep(soft_lo, threshold, dist)
                            };

                            tw_total += tw;
                            match_tw_sum += tw * w_range;

                            if use_local && na > STAT_MIN_ALPHA && w_range > 0.0 {
                                let wk = tw * w_range;
                                nb_w_sum += wk;
                                nr_acc += wk * nr;
                                ng_acc += wk * ng;
                                nb_acc += wk * nb_c;
                            }
                        }

                        let motion = if tw_total > 1e-6 {
                            (1.0 - match_tw_sum / tw_total).clamp(0.0, 1.0)
                        } else {
                            0.0
                        };

                        match out_mode {
                            OutputMode::MotionMask => (motion, motion, motion),
                            _ if use_local && nb_w_sum > 1e-6 && strength > 0.0 => {
                                let mean_r = nr_acc / nb_w_sum;
                                let mean_g = ng_acc / nb_w_sum;
                                let mean_b = nb_acc / nb_w_sum;
                                let blend =
                                    (strength * hf_c * (nb_w_sum / (1.0 + nb_w_sum))).clamp(0.0, 1.0);
                                (
                                    sr + (mean_r - sr) * blend,
                                    sg + (mean_g - sg) * blend,
                                    sb + (mean_b - sb) * blend,
                                )
                            }
                            _ => (sr, sg, sb),
                        }
                    }
                };

                // Ensure finite output on all code paths.
                rr = clean(rr);
                rg = clean(rg);
                rb = clean(rb);

                let (out_pr, out_pg, out_pb) = match out_mode {
                    OutputMode::Result => (rr * ca, rg * ca, rb * ca),
                    OutputMode::AmplifiedDiff => {
                        let dr = ((rr - cr).abs() * DIFF_GAIN).clamp(0.0, 1.0);
                        let dg = ((rg - cg).abs() * DIFF_GAIN).clamp(0.0, 1.0);
                        let db = ((rb - cb).abs() * DIFF_GAIN).clamp(0.0, 1.0);
                        (dr * ca, dg * ca, db * ca)
                    }
                    OutputMode::MotionMask => (rr * ca, rg * ca, rb * ca),
                };

                let o = x * 4;
                if mix >= 1.0 {
                    out_row[o] = clean(out_pr);
                    out_row[o + 1] = clean(out_pg);
                    out_row[o + 2] = clean(out_pb);
                    out_row[o + 3] = orig_pa;
                } else {
                    let inv = 1.0 - mix;
                    out_row[o] = clean(orig_pr * inv + out_pr * mix);
                    out_row[o + 1] = clean(orig_pg * inv + out_pg * mix);
                    out_row[o + 2] = clean(orig_pb * inv + out_pb * mix);
                    out_row[o + 3] = orig_pa;
                }
            }
        }
    };

    if n_threads <= 1 {
        process_chunk(0, out_slice);
    } else {
        std::thread::scope(|s| {
            for (ci, chunk) in out_slice.chunks_mut(rows_per_chunk * w * 4).enumerate() {
                let y_start = ci * rows_per_chunk;
                s.spawn(move || process_chunk(y_start, chunk));
            }
        });
    }

    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn solid(w: usize, h: usize, r: f32, g: f32, b: f32, a: f32) -> Vec<f32> {
        let mut out = Vec::with_capacity(w * h * 4);
        for _ in 0..w * h {
            out.extend_from_slice(&[r * a, g * a, b * a, a]);
        }
        out
    }

    fn meta(w: usize, h: usize) -> FrameMeta {
        FrameMeta {
            width: w,
            height: h,
            origin: [0.0, 0.0],
            scale: 1.0,
        }
    }

    fn variance(vals: &[f32]) -> f32 {
        let mean = vals.iter().sum::<f32>() / vals.len() as f32;
        vals.iter().map(|v| (v - mean) * (v - mean)).sum::<f32>() / vals.len() as f32
    }

    #[test]
    fn neighbor_times_clamps_and_dedups() {
        let ts = neighbor_times(0.0, 10.0, Some((0.0, 0.2)), 2);
        assert_eq!(ts.len(), 2);
        assert!((ts[0].0 - 0.1).abs() < 1e-6);
        assert!((ts[1].0 - 0.2).abs() < 1e-6);

        let mid = neighbor_times(0.1, 10.0, Some((0.0, 0.2)), 2);
        assert_eq!(mid.len(), 2);
        assert!((mid[0].0 - 0.0).abs() < 1e-6);
        assert!((mid[1].0 - 0.2).abs() < 1e-6);

        let single = neighbor_times(0.5, 24.0, Some((0.5, 0.5)), 3);
        assert!(single.is_empty());

        let fallback_fps = neighbor_times(1.0, 0.0, None, 1);
        assert_eq!(fallback_fps.len(), 2);
        assert!((fallback_fps[0].0 - (1.0 - 1.0 / 30.0)).abs() < 1e-9);
        assert!((fallback_fps[1].0 - (1.0 + 1.0 / 30.0)).abs() < 1e-9);
    }

    #[test]
    fn mix_zero_is_bit_exact_and_skips_neighbors() {
        let p = Params {
            mix: 0.0,
            ..Params::default()
        };
        assert!(!needs_neighbors(&p));
        let mut px = vec![f32::NAN, 1.5, -0.25, 0.5, 0.1, 0.2, 0.3, 1.0];
        let orig_bits: Vec<u32> = px.iter().map(|v| v.to_bits()).collect();
        render(&mut px, meta(2, 1), &[], &p).unwrap();
        let after_bits: Vec<u32> = px.iter().map(|v| v.to_bits()).collect();
        assert_eq!(orig_bits, after_bits);
    }

    #[test]
    fn global_exposure_reduces_flicker_variance_sharply() {
        let lumas = [0.25f32, 0.55, 0.28, 0.58, 0.24, 0.54];
        let w = 32;
        let h = 32;
        let mut out_lumas = Vec::new();
        let params = Params {
            mode: Mode::GlobalExposure,
            window_frames: 2,
            strength: 1.0,
            highlight_protect: 0.5,
            output_mode: OutputMode::Result,
            mix: 1.0,
            ..Params::default()
        };
        for i in 0..lumas.len() {
            let mut cur = solid(w, h, lumas[i], lumas[i], lumas[i], 1.0);
            let mut nbs = Vec::new();
            for k in -2i32..=2 {
                if k == 0 {
                    continue;
                }
                let j = i as i32 + k;
                if j >= 0 && (j as usize) < lumas.len() {
                    nbs.push(NeighborFrame {
                        offset_frames: k as f64,
                        meta: meta(w, h),
                        pixels: solid(w, h, lumas[j as usize], lumas[j as usize], lumas[j as usize], 1.0),
                    });
                }
            }
            render(&mut cur, meta(w, h), &nbs, &params).unwrap();
            out_lumas.push(cur[0]);
        }
        let v_in = variance(&lumas);
        let v_out = variance(&out_lumas);
        assert!(v_out < v_in * 0.15, "expected sharp drop: in={v_in}, out={v_out}");
    }

    #[test]
    fn local_motion_adaptive_prevents_ghosting_and_deflickers_static() {
        let w = 64;
        let h = 32;
        let make_frame = |bg: f32, sq_x: usize| {
            let mut px = solid(w, h, bg, bg, bg, 1.0);
            for y in 8..24 {
                for x in sq_x..(sq_x + 10).min(w) {
                    let i = (y * w + x) * 4;
                    px[i] = 0.95;
                    px[i + 1] = 0.95;
                    px[i + 2] = 0.95;
                    px[i + 3] = 1.0;
                }
            }
            px
        };
        // Center frame (sq_x=28) with local flicker on background (0.48 vs 0.36).
        let mut cur = make_frame(0.48, 28);
        let nbs = vec![
            NeighborFrame { offset_frames: -2.0, meta: meta(w, h), pixels: make_frame(0.36, 4) },
            NeighborFrame { offset_frames: -1.0, meta: meta(w, h), pixels: make_frame(0.36, 16) },
            NeighborFrame { offset_frames: 1.0, meta: meta(w, h), pixels: make_frame(0.36, 40) },
            NeighborFrame { offset_frames: 2.0, meta: meta(w, h), pixels: make_frame(0.36, 52) },
        ];
        let p = Params {
            mode: Mode::LocalMotionAdaptive,
            window_frames: 2,
            strength: 1.0,
            motion_threshold: 0.20,
            highlight_protect: 0.50,
            output_mode: OutputMode::Result,
            mix: 1.0,
        };
        render(&mut cur, meta(w, h), &nbs, &p).unwrap();

        // Static background pixel at (2, 2) should drop noticeably from 0.48 toward 0.36.
        let bg_out = cur[(2 * w + 2) * 4];
        assert!(bg_out < 0.42, "background should stabilize: got {bg_out}");

        // Verify the moving square gets zero neighbor bleed: in GlobalExposure mode (which never
        // blends neighbor pixels) the exact same pixel receives the identical exposure-scaled value.
        let mut global_ref = make_frame(0.48, 28);
        let p_global = Params {
            mode: Mode::GlobalExposure,
            ..p
        };
        render(&mut global_ref, meta(w, h), &nbs, &p_global).unwrap();
        let sq_out = cur[(16 * w + 32) * 4];
        let sq_global = global_ref[(16 * w + 32) * 4];
        assert!(
            (sq_out - sq_global).abs() < 1e-6,
            "moving square must receive zero neighbor ghosting: local={sq_out}, global={sq_global}"
        );

        // Previous square position (20, 16) must NOT retain a bright trailing ghost.
        let trail_out = cur[(16 * w + 20) * 4];
        assert!(trail_out < 0.42, "no trailing ghost expected: got {trail_out}");

        // Motion mask should be ~1.0 on square (32, 16) and low on static corner (2, 2).
        let mut mask_buf = make_frame(0.48, 28);
        let pm = Params {
            output_mode: OutputMode::MotionMask,
            ..p
        };
        render(&mut mask_buf, meta(w, h), &nbs, &pm).unwrap();
        let m_bg = mask_buf[(2 * w + 2) * 4];
        let m_sq = mask_buf[(16 * w + 32) * 4];
        assert!(m_sq > 0.99 && m_bg < 0.15, "bad motion mask: bg={m_bg}, sq={m_sq}");
    }

    #[test]
    fn local_banding_flicker_stabilizes_with_zero_motion_ghost() {
        // Top half and bottom half flicker in opposite phase so global exposure stays constant.
        let w = 64;
        let h = 32;
        let make_banded = |top: f32, bot: f32, sq_x: usize| {
            let mut px = Vec::with_capacity(w * h * 4);
            for y in 0..h {
                let bg = if y < h / 2 { top } else { bot };
                for x in 0..w {
                    if (8..24).contains(&y) && (sq_x..sq_x + 10).contains(&x) {
                        px.extend_from_slice(&[0.95, 0.95, 0.95, 1.0]);
                    } else {
                        px.extend_from_slice(&[bg, bg, bg, 1.0]);
                    }
                }
            }
            px
        };
        let mut cur = make_banded(0.46, 0.34, 28);
        let nbs = vec![
            NeighborFrame { offset_frames: -2.0, meta: meta(w, h), pixels: make_banded(0.46, 0.34, 4) },
            NeighborFrame { offset_frames: -1.0, meta: meta(w, h), pixels: make_banded(0.34, 0.46, 16) },
            NeighborFrame { offset_frames: 1.0, meta: meta(w, h), pixels: make_banded(0.34, 0.46, 40) },
            NeighborFrame { offset_frames: 2.0, meta: meta(w, h), pixels: make_banded(0.46, 0.34, 52) },
        ];
        let p = Params {
            mode: Mode::LocalMotionAdaptive,
            window_frames: 2,
            strength: 1.0,
            motion_threshold: 0.20,
            highlight_protect: 0.0,
            output_mode: OutputMode::Result,
            mix: 1.0,
        };
        render(&mut cur, meta(w, h), &nbs, &p).unwrap();

        let top_out = cur[(2 * w + 2) * 4];
        let bot_out = cur[((h - 3) * w + 2) * 4];
        assert!(
            (top_out - bot_out).abs() < 0.06,
            "local banding flicker should compress sharply: top={top_out}, bot={bot_out}"
        );
        let sq_out = cur[(16 * w + 32) * 4];
        assert!(
            (sq_out - 0.95).abs() < 1e-4,
            "moving square must remain exactly 0.95 without ghosting: got {sq_out}"
        );
    }

    #[test]
    fn highlight_protect_preserves_hdr_speculars() {
        let w = 16;
        let h = 16;
        let make = |bg: f32, spec: f32| {
            let mut px = solid(w, h, bg, bg, bg, 1.0);
            let i = (8 * w + 8) * 4;
            px[i] = spec;
            px[i + 1] = spec;
            px[i + 2] = spec;
            px[i + 3] = 1.0;
            px
        };
        let mut cur = make(0.50, 2.5);
        let nbs = vec![NeighborFrame {
            offset_frames: 1.0,
            meta: meta(w, h),
            pixels: make(0.25, 2.5),
        }];
        let p = Params {
            mode: Mode::GlobalExposure,
            strength: 1.0,
            highlight_protect: 1.0,
            ..Params::default()
        };
        render(&mut cur, meta(w, h), &nbs, &p).unwrap();
        let spec_out = cur[(8 * w + 8) * 4];
        let bg_out = cur[0];
        assert!((spec_out - 2.5).abs() < 1e-4, "specular should be preserved: {spec_out}");
        assert!(bg_out < 0.42, "midtone should stabilize: {bg_out}");
    }

    #[test]
    fn aligns_neighbor_with_different_origin_and_scale() {
        // Current frame: 20x20 at scale 1.0 with origin [4, 4] (layer covers [-4..16]).
        // Neighbor frame: 10x10 at scale 0.5 with origin [0, 0] (layer covers [0..20]).
        let cur_meta = FrameMeta {
            width: 20,
            height: 20,
            origin: [4.0, 4.0],
            scale: 1.0,
        };
        let nb = NeighborFrame {
            offset_frames: 1.0,
            meta: FrameMeta {
                width: 10,
                height: 10,
                origin: [0.0, 0.0],
                scale: 0.5,
            },
            pixels: solid(10, 10, 0.30, 0.30, 0.30, 1.0),
        };
        let mut cur = solid(20, 20, 0.50, 0.50, 0.50, 1.0);
        // Put transparent border outside layer origin.
        for y in 0..4 {
            for x in 0..20 {
                let i = (y * 20 + x) * 4;
                cur[i..i + 4].copy_from_slice(&[0.0, 0.0, 0.0, 0.0]);
            }
        }
        render(&mut cur, cur_meta, &[nb], &Params::default()).unwrap();
        assert_eq!(cur[3], 0.0);
        let inside = cur[(10 * 20 + 10) * 4];
        assert!(inside.is_finite() && inside < 0.48 && inside > 0.32, "unexpected {inside}");
    }

    #[test]
    fn handles_nan_inf_and_premul_alpha_safely() {
        let mut cur = vec![
            0.25, 0.125, 0.0, 0.5, // premul half-alpha
            f32::NAN, f32::INFINITY, f32::NEG_INFINITY, 1.0,
            0.0, 0.0, 0.0, 0.0,
            0.4, 0.4, 0.4, 1.0,
        ];
        let nb = NeighborFrame {
            offset_frames: 1.0,
            meta: meta(2, 2),
            pixels: solid(2, 2, 0.2, 0.2, 0.2, 1.0),
        };
        let p = Params {
            mode: Mode::LocalMotionAdaptive,
            strength: 1.0,
            ..Params::default()
        };
        render(&mut cur, meta(2, 2), &[nb], &p).unwrap();
        assert!(cur.iter().all(|v| v.is_finite()));
        assert!((cur[3] - 0.5).abs() < 1e-6);
        assert_eq!(cur[11], 0.0);
    }

    #[test]
    fn amplified_diff_mode_reports_changes() {
        let mut cur = solid(8, 8, 0.50, 0.50, 0.50, 1.0);
        let nb = NeighborFrame {
            offset_frames: 1.0,
            meta: meta(8, 8),
            pixels: solid(8, 8, 0.30, 0.30, 0.30, 1.0),
        };
        let p = Params {
            output_mode: OutputMode::AmplifiedDiff,
            highlight_protect: 0.0,
            ..Params::default()
        };
        render(&mut cur, meta(8, 8), &[nb], &p).unwrap();
        assert!(cur[0] > 0.3, "amplified diff should be clearly visible, got {}", cur[0]);
    }
}
