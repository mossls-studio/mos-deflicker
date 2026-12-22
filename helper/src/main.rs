// SPDX-License-Identifier: Apache-2.0
// Copyright (C) 2026 MOSSLS

//! effectcraft-helper-mos-deflicker: EffectCraft external effect helper providing
//! `mos_去闪烁` / `mos_deflicker` (`mos.deflicker`) with API 2 `input_at` callbacks.
//!
//! Protocol: docs/external-helpers.md (version 1). Requests are JSON lines on stdin, replies
//! are JSON lines on stdout prefixed with `@ec-helper `. Pixels live in the frame exchange
//! file named by `hello` as premultiplied RGBA f32.

mod engine;
mod lang;
mod manifest;

use engine::{FrameMeta, NeighborFrame};
use manifest::{EFFECT_ID, HELPER_VERSION};
use serde::{Deserialize, Serialize};
use serde_json::json;
use std::fs::{File, OpenOptions};
use std::io::{BufRead, BufReader, Read, Seek, SeekFrom, Write};
use std::sync::mpsc::{self, Receiver, RecvTimeoutError};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

const MAGIC: &str = "@ec-helper ";
const PROTOCOL_VERSION: u32 = 1;
const MAX_NESTING_DEPTH: u32 = 16;
const MAX_IMAGE_PIXELS: u64 = 1u64 << 28;

#[derive(Clone, Copy, Debug, Deserialize, Serialize)]
struct ImageRef {
    offset: u64,
    width: u32,
    height: u32,
    #[serde(default)]
    origin: [f64; 2],
    #[serde(default = "one")]
    scale: f64,
}

fn one() -> f64 {
    1.0
}

#[derive(Debug, Deserialize)]
#[serde(tag = "op", rename_all = "snake_case")]
#[allow(dead_code)]
enum Req {
    Hello {
        version: u32,
        frames: String,
    },
    Describe,
    Load {
        path: String,
    },
    Padding {
        effect: String,
        instance: u64,
        time: f64,
        scale: f64,
        layer_size: [f64; 2],
        flat: Vec<f64>,
        #[serde(default)]
        texts: Vec<String>,
    },
    Render {
        effect: String,
        instance: u64,
        time: f64,
        frame: ImageRef,
        layer_size: [f64; 2],
        flat: Vec<f64>,
        #[serde(default)]
        texts: Vec<String>,
        #[serde(default)]
        frame_rate: f64,
        #[serde(default)]
        frame_range: Option<(f64, f64)>,
    },
    Image {
        image: Option<ImageRef>,
    },
    Params {
        #[serde(default)]
        values: Option<(Vec<f64>, Vec<String>)>,
    },
    Destroy {
        instance: u64,
    },
    Ping,
    Shutdown,
}

struct RenderArgs {
    instance: u64,
    time: f64,
    frame: ImageRef,
    layer_size: [f64; 2],
    flat: Vec<f64>,
    texts: Vec<String>,
    frame_rate: f64,
    frame_range: Option<(f64, f64)>,
}

struct Host {
    out: Arc<Mutex<std::io::Stdout>>,
    rx: Receiver<Result<Req, String>>,
    frames: Option<File>,
    depth: u32,
    active_instances: Vec<(u64, i64)>,
    shutting_down: bool,
}

fn time_key(time: f64) -> i64 {
    if time.is_finite() {
        (time * 1_000_000.0).round().clamp(i64::MIN as f64, i64::MAX as f64) as i64
    } else {
        0
    }
}

fn main() {
    log_line(&format!(
        "start: pid {}, input_at timeout {} s",
        std::process::id(),
        input_timeout().as_secs()
    ));
    let mut host = Host {
        out: Arc::new(Mutex::new(std::io::stdout())),
        rx: spawn_reader(),
        frames: None,
        depth: 0,
        active_instances: Vec::new(),
        shutting_down: false,
    };

    loop {
        if host.shutting_down {
            break;
        }
        let req = match host.rx.recv() {
            Ok(Ok(r)) => r,
            Ok(Err(e)) => {
                log_line(&format!("bad request: {e}"));
                continue;
            }
            Err(_) => break,
        };
        match req {
            Req::Hello { version, frames } => {
                if version != PROTOCOL_VERSION {
                    host.send(json!({
                        "op": "error",
                        "message": format!("this helper speaks protocol {PROTOCOL_VERSION}, not {version}")
                    }));
                    break;
                }
                match OpenOptions::new().read(true).write(true).open(&frames) {
                    Ok(f) => {
                        host.frames = Some(f);
                        log_line(&format!("hello: frames={frames}"));
                        host.send(json!({
                            "op": "hello",
                            "version": PROTOCOL_VERSION,
                            "name": lang::effect_name(),
                            "helper_version": HELPER_VERSION,
                            "loads": []
                        }));
                    }
                    Err(e) => {
                        host.send(json!({
                            "op": "error",
                            "message": format!("can't open the frame exchange file: {e}")
                        }));
                        break;
                    }
                }
            }
            Req::Describe => {
                let mut m = manifest::manifest();
                lang::localize_manifest(&mut m);
                host.send(json!({
                    "op": "effects",
                    "effects": [{"manifest": m, "padding": false}],
                    "errors": []
                }));
            }
            Req::Load { path } => {
                log_line(&format!("load (ignored): {path}"));
                host.send(json!({
                    "op": "effects",
                    "effects": [],
                    "errors": ["this helper does not load files"]
                }));
            }
            Req::Padding { flat, scale, .. } => {
                let px = manifest::padding_from_flat(&flat, scale);
                host.send(json!({"op": "padding", "pixels": px}));
            }
            Req::Render {
                effect,
                instance,
                time,
                frame,
                layer_size,
                flat,
                texts,
                frame_rate,
                frame_range,
            } => {
                if effect != EFFECT_ID {
                    host.send(json!({
                        "op": "error",
                        "message": format!("unknown effect `{effect}`")
                    }));
                    continue;
                }
                let args = RenderArgs {
                    instance,
                    time,
                    frame,
                    layer_size,
                    flat,
                    texts,
                    frame_rate,
                    frame_range,
                };
                match host.render_frame(&args) {
                    Ok(()) => {
                        if host.shutting_down {
                            break;
                        }
                        host.send(json!({"op": "done"}));
                    }
                    Err(e) => {
                        log_line(&format!("render error: {e}"));
                        host.send(json!({"op": "error", "message": e}));
                    }
                }
            }
            Req::Image { .. } | Req::Params { .. } => {
                log_line("unexpected image/params reply outside wait loop");
            }
            Req::Destroy { .. } => {}
            Req::Ping => host.send(json!({"op": "pong"})),
            Req::Shutdown => break,
        }
    }
}

impl Host {
    fn send(&self, v: serde_json::Value) {
        if let Ok(mut out) = self.out.lock() {
            let _ = writeln!(out, "{MAGIC}{v}");
            let _ = out.flush();
        }
    }

    fn answer_padding(&self, flat: &[f64], scale: f64) {
        self.send(json!({
            "op": "padding",
            "pixels": manifest::padding_from_flat(flat, scale)
        }));
    }

    fn validate_image_ref(r: &ImageRef) -> Result<(usize, usize, usize), String> {
        let w = r.width as u64;
        let h = r.height as u64;
        let pixels = w
            .checked_mul(h)
            .ok_or_else(|| "image dimensions overflow".to_string())?;
        if pixels > MAX_IMAGE_PIXELS {
            return Err(format!("image too large: {}x{}", r.width, r.height));
        }
        let n_floats = (pixels as usize)
            .checked_mul(4)
            .ok_or_else(|| "image byte size overflow".to_string())?;
        Ok((r.width as usize, r.height as usize, n_floats))
    }

    fn read_image(&mut self, r: &ImageRef) -> Result<Vec<f32>, String> {
        let (_, _, n) = Self::validate_image_ref(r)?;
        let mut out = vec![0.0f32; n];
        if n == 0 {
            return Ok(out);
        }
        let file = self.frames.as_mut().ok_or("no frame exchange file")?;
        file.seek(SeekFrom::Start(r.offset))
            .map_err(|e| e.to_string())?;
        #[cfg(target_endian = "little")]
        {
            let byte_slice =
                unsafe { std::slice::from_raw_parts_mut(out.as_mut_ptr() as *mut u8, n * 4) };
            file.read_exact(byte_slice).map_err(|e| e.to_string())?;
        }
        #[cfg(not(target_endian = "little"))]
        {
            let mut tmp = vec![0u8; n * 4];
            file.read_exact(&mut tmp).map_err(|e| e.to_string())?;
            for (dst, chunk) in out.iter_mut().zip(tmp.chunks_exact(4)) {
                *dst = f32::from_le_bytes([chunk[0], chunk[1], chunk[2], chunk[3]]);
            }
        }
        Ok(out)
    }

    fn write_image(&mut self, r: &ImageRef, px: &[f32]) -> Result<(), String> {
        let (_, _, n) = Self::validate_image_ref(r)?;
        if px.len() < n {
            return Err("write_image buffer smaller than image ref".to_string());
        }
        if n == 0 {
            return Ok(());
        }
        let file = self.frames.as_mut().ok_or("no frame exchange file")?;
        file.seek(SeekFrom::Start(r.offset))
            .map_err(|e| e.to_string())?;
        #[cfg(target_endian = "little")]
        {
            let byte_slice =
                unsafe { std::slice::from_raw_parts(px.as_ptr() as *const u8, n * 4) };
            file.write_all(byte_slice).map_err(|e| e.to_string())?;
        }
        #[cfg(not(target_endian = "little"))]
        {
            let mut tmp = vec![0u8; n * 4];
            for (dst, &v) in tmp.chunks_exact_mut(4).zip(px[..n].iter()) {
                dst.copy_from_slice(&v.to_le_bytes());
            }
            file.write_all(&tmp).map_err(|e| e.to_string())?;
        }
        Ok(())
    }

    fn render_frame(&mut self, args: &RenderArgs) -> Result<(), String> {
        let tk = time_key(args.time);
        let same_instance_active = self
            .active_instances
            .iter()
            .any(|&(inst, _)| inst == args.instance);

        // Guard against unbounded nested recursion or same-instance `input_at` storms:
        // leave the frame untouched (original pixels) and reply `done`.
        if self.depth >= MAX_NESTING_DEPTH || (self.depth >= 1 && same_instance_active) {
            log_line(&format!(
                "recursion guard triggered: depth={}, instance={}, time={:.4}, same_inst={}",
                self.depth, args.instance, args.time, same_instance_active
            ));
            return Ok(());
        }

        self.depth += 1;
        self.active_instances.push((args.instance, tk));
        let res = self.render_inner(args);
        self.active_instances.pop();
        self.depth -= 1;
        res
    }

    fn render_inner(&mut self, args: &RenderArgs) -> Result<(), String> {
        let started = Instant::now();
        let (w, h, _) = Self::validate_image_ref(&args.frame)?;
        let params = manifest::parse_params(
            &args.flat,
            &args.texts,
            args.frame.origin,
            args.layer_size,
            args.frame.scale,
        );

        // Bit-exact identity when mix == 0 (or Result mode with strength == 0): skip `input_at`
        // and leave the frame exchange bytes completely untouched.
        if !engine::needs_neighbors(&params) {
            log_line(&format!(
                "render {}x{} inst={} t={:.4}: skip input_at (identity)",
                w, h, args.instance, args.time
            ));
            return Ok(());
        }

        let mut px = self.read_image(&args.frame)?;
        let meta = FrameMeta {
            width: w,
            height: h,
            origin: args.frame.origin,
            scale: args.frame.scale,
        };

        let requests = engine::neighbor_times(
            args.time,
            args.frame_rate,
            args.frame_range,
            params.window_frames,
        );
        log_line(&format!(
            "render {}x{} depth={} inst={} t={:.4} fps={:.3} range={:?} neighbors={}",
            w,
            h,
            self.depth,
            args.instance,
            args.time,
            engine::safe_fps(args.frame_rate),
            args.frame_range,
            requests.len()
        ));

        let mut neighbors = Vec::with_capacity(requests.len());
        for (req_t, offset_frames) in requests {
            if self.shutting_down {
                break;
            }
            if let Some(nb) = self.ask_input_at(req_t, offset_frames) {
                neighbors.push(nb);
            }
        }
        if self.shutting_down {
            return Ok(());
        }

        engine::render(&mut px, meta, &neighbors, &params)?;
        self.write_image(&args.frame, &px)?;
        log_line(&format!(
            "render {}x{} inst={} got {}/{} neighbors in {} ms",
            w,
            h,
            args.instance,
            neighbors.len(),
            params.window_frames * 2,
            started.elapsed().as_millis()
        ));
        Ok(())
    }

    /// Asks the host for the effect's input at layer time `time`, serving nested `Render`,
    /// `Padding`, and `Ping` requests while waiting. Returns `None` cleanly on `image: null`
    /// or timeout so callers skip that neighbor without failing the whole frame.
    fn ask_input_at(&mut self, time: f64, offset_frames: f64) -> Option<NeighborFrame> {
        let mut deadline = Instant::now() + input_timeout();
        self.send(json!({"op": "input_at", "time": time}));

        loop {
            let now = Instant::now();
            let left = match deadline.checked_duration_since(now) {
                Some(d) if !d.is_zero() => d,
                _ => {
                    log_line(&format!("input_at t={time:.4}: timed out, skipping neighbor"));
                    return None;
                }
            };
            let req = match self.rx.recv_timeout(left) {
                Ok(r) => r,
                Err(RecvTimeoutError::Timeout) => {
                    log_line(&format!("input_at t={time:.4}: recv timeout, skipping neighbor"));
                    return None;
                }
                Err(RecvTimeoutError::Disconnected) => {
                    log_line(&format!("input_at t={time:.4}: stdin closed"));
                    self.shutting_down = true;
                    return None;
                }
            };
            let req = match req {
                Ok(r) => r,
                Err(e) => {
                    log_line(&format!("bad request while waiting for input_at: {e}"));
                    continue;
                }
            };
            match req {
                Req::Image { image } => {
                    let r = match image {
                        Some(r) => r,
                        None => {
                            log_line(&format!("input_at t={time:.4}: host returned null"));
                            return None;
                        }
                    };
                    if r.width == 0 || r.height == 0 {
                        return None;
                    }
                    let px = match self.read_image(&r) {
                        Ok(p) => p,
                        Err(e) => {
                            log_line(&format!("input_at t={time:.4}: read failed: {e}"));
                            return None;
                        }
                    };
                    return Some(NeighborFrame {
                        offset_frames,
                        meta: FrameMeta {
                            width: r.width as usize,
                            height: r.height as usize,
                            origin: r.origin,
                            scale: r.scale,
                        },
                        pixels: px,
                    });
                }
                Req::Render {
                    effect,
                    instance,
                    time: nested_t,
                    frame,
                    layer_size,
                    flat,
                    texts,
                    frame_rate,
                    frame_range,
                } => {
                    let nested_start = Instant::now();
                    let out = if effect == EFFECT_ID {
                        let args = RenderArgs {
                            instance,
                            time: nested_t,
                            frame,
                            layer_size,
                            flat,
                            texts,
                            frame_rate,
                            frame_range,
                        };
                        self.render_frame(&args)
                    } else {
                        Err(format!("unknown effect `{effect}`"))
                    };
                    match out {
                        Ok(()) => self.send(json!({"op": "done"})),
                        Err(e) => self.send(json!({"op": "error", "message": e})),
                    }
                    // Exclude time spent actively servicing a nested render from the outer wait.
                    deadline += nested_start.elapsed();
                }
                Req::Padding { flat, scale, .. } => self.answer_padding(&flat, scale),
                Req::Ping => self.send(json!({"op": "pong"})),
                Req::Shutdown => {
                    self.shutting_down = true;
                    return None;
                }
                other => log_line(&format!("ignored while waiting for input_at: {other:?}")),
            }
        }
    }
}

/// Reads stdin on its own thread so `ask_input_at` can wait with a timeout.
fn spawn_reader() -> Receiver<Result<Req, String>> {
    let (tx, rx) = mpsc::channel();
    std::thread::spawn(move || {
        let stdin = std::io::stdin();
        let mut reader = BufReader::new(stdin);
        let mut line = String::new();
        loop {
            line.clear();
            match reader.read_line(&mut line) {
                Ok(0) => break,
                Ok(_) => {}
                Err(e) => {
                    let _ = tx.send(Err(e.to_string()));
                    break;
                }
            }
            let t = line.trim();
            if t.is_empty() {
                continue;
            }
            if tx
                .send(serde_json::from_str::<Req>(t).map_err(|e| format!("{e} in {t}")))
                .is_err()
            {
                break;
            }
        }
    });
    rx
}

fn input_timeout() -> Duration {
    let secs = std::env::var("MOS_DEFLICKER_INPUT_TIMEOUT")
        .ok()
        .and_then(|v| v.trim().parse::<f64>().ok())
        .filter(|v| v.is_finite() && *v > 0.0)
        .unwrap_or(20.0);
    Duration::from_secs_f64(secs.clamp(0.1, 120.0))
}

fn log_line(msg: &str) {
    if !debug_on() {
        return;
    }
    let path = std::env::temp_dir().join("effectcraft-mos-deflicker.log");
    if let Ok(mut f) = OpenOptions::new().create(true).append(true).open(path) {
        let _ = writeln!(f, "{msg}");
    }
}

fn debug_on() -> bool {
    static ON: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *ON.get_or_init(|| std::env::temp_dir().join("mos_deflicker_dump").exists())
}
