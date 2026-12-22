// SPDX-License-Identifier: Apache-2.0
// Copyright (C) 2026 MOSSLS

//! EffectCraft API 2 manifest and flat parameter decoding for `mos.deflicker`.

use crate::engine::{self, Mode, OutputMode, Params};
use serde_json::{json, Value};

pub const EFFECT_ID: &str = "mos.deflicker";
pub const HELPER_VERSION: &str = "1.0.0";

// Flat parameter indices (all 7 params take 1 slot each; no text/hidden params).
pub const IDX_MODE: usize = 0;
pub const IDX_WINDOW_FRAMES: usize = 1;
pub const IDX_STRENGTH: usize = 2;
pub const IDX_MOTION_THRESHOLD: usize = 3;
pub const IDX_HIGHLIGHT_PROTECT: usize = 4;
pub const IDX_OUTPUT_MODE: usize = 5;
pub const IDX_MIX: usize = 6;

pub fn manifest() -> Value {
    json!({
        "api": 2,
        "id": EFFECT_ID,
        "name": "mos_去闪烁",
        "category": "MOS 修复",
        "version": HELPER_VERSION,
        "author": "MOSSLS",
        "description": "Temporal deflicker using API 2 input_at neighbor frames with global exposure stabilization and local motion-adaptive blending.",
        "params": [
            {
                "id": "mode",
                "name": "去闪烁模式",
                "group": "核心参数",
                "type": "popup",
                "default": 0,
                "options": ["全局曝光稳定", "局部运动自适应"]
            },
            {
                "id": "window_frames",
                "name": "时间窗口（每侧帧数）",
                "group": "核心参数",
                "type": "slider",
                "integer": true,
                "default": 2,
                "min": 1,
                "max": 4,
                "sliderMin": 1,
                "sliderMax": 4,
                "decimals": 0
            },
            {
                "id": "strength",
                "name": "去闪烁强度 %",
                "group": "核心参数",
                "type": "slider",
                "default": 100.0,
                "min": 0.0,
                "max": 100.0,
                "sliderMin": 0.0,
                "sliderMax": 100.0,
                "decimals": 1
            },
            {
                "id": "motion_threshold",
                "name": "运动阈值 %",
                "group": "自适应与保护",
                "type": "slider",
                "default": 20.0,
                "min": 0.0,
                "max": 100.0,
                "sliderMin": 0.0,
                "sliderMax": 100.0,
                "decimals": 1
            },
            {
                "id": "highlight_protect",
                "name": "高光保护 %",
                "group": "自适应与保护",
                "type": "slider",
                "default": 50.0,
                "min": 0.0,
                "max": 100.0,
                "sliderMin": 0.0,
                "sliderMax": 100.0,
                "decimals": 1
            },
            {
                "id": "output_mode",
                "name": "输出模式",
                "group": "输出",
                "type": "popup",
                "default": 0,
                "options": ["去闪烁结果", "差异放大 ×8", "运动遮罩"]
            },
            {
                "id": "mix",
                "name": "总体混合 %",
                "group": "输出",
                "type": "slider",
                "default": 100.0,
                "min": 0.0,
                "max": 100.0,
                "sliderMin": 0.0,
                "sliderMax": 100.0,
                "decimals": 1
            }
        ]
    })
}

fn get_f64(flat: &[f64], idx: usize, default: f64) -> f64 {
    match flat.get(idx).copied() {
        Some(v) if v.is_finite() => v,
        _ => default,
    }
}

pub fn parse_params(
    flat: &[f64],
    _texts: &[String],
    _origin: [f64; 2],
    _layer_size: [f64; 2],
    _scale: f64,
) -> Params {
    let mode = match get_f64(flat, IDX_MODE, 0.0).round() as i64 {
        1 => Mode::LocalMotionAdaptive,
        _ => Mode::GlobalExposure,
    };
    let window_frames = get_f64(flat, IDX_WINDOW_FRAMES, 2.0)
        .round()
        .clamp(1.0, 4.0) as u32;
    let strength = (get_f64(flat, IDX_STRENGTH, 100.0).clamp(0.0, 100.0) / 100.0) as f32;
    let motion_threshold =
        (get_f64(flat, IDX_MOTION_THRESHOLD, 20.0).clamp(0.0, 100.0) / 100.0) as f32;
    let highlight_protect =
        (get_f64(flat, IDX_HIGHLIGHT_PROTECT, 50.0).clamp(0.0, 100.0) / 100.0) as f32;
    let output_mode = match get_f64(flat, IDX_OUTPUT_MODE, 0.0).round() as i64 {
        1 => OutputMode::AmplifiedDiff,
        2 => OutputMode::MotionMask,
        _ => OutputMode::Result,
    };
    let mix = (get_f64(flat, IDX_MIX, 100.0).clamp(0.0, 100.0) / 100.0) as f32;

    Params {
        mode,
        window_frames,
        strength,
        motion_threshold,
        highlight_protect,
        output_mode,
        mix,
    }
}

pub fn padding_from_flat(flat: &[f64], scale: f64) -> u32 {
    let params = parse_params(flat, &[], [0.0, 0.0], [0.0, 0.0], scale);
    engine::padding(&params, scale)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn manifest_sliders_and_popups_valid() {
        let m = manifest();
        assert_eq!(m["api"], 2);
        assert_eq!(m["id"], EFFECT_ID);
        let params = m["params"].as_array().expect("params array");
        assert_eq!(params.len(), 7);
        for p in params {
            let ty = p["type"].as_str().unwrap();
            match ty {
                "slider" => {
                    let min = p["min"].as_f64().unwrap();
                    let def = p["default"].as_f64().unwrap();
                    let max = p["max"].as_f64().unwrap();
                    assert!(min <= def && def <= max, "bad slider bounds on {}", p["id"]);
                    if let (Some(smin), Some(smax)) =
                        (p.get("sliderMin").and_then(Value::as_f64), p.get("sliderMax").and_then(Value::as_f64))
                    {
                        assert!(smin <= smax, "bad sliderMin/sliderMax on {}", p["id"]);
                    }
                }
                "popup" => {
                    let opts = p["options"].as_array().unwrap();
                    let def = p["default"].as_i64().unwrap();
                    assert!(def >= 0 && (def as usize) < opts.len());
                }
                _ => panic!("unexpected param type {ty}"),
            }
        }
    }

    #[test]
    fn parse_handles_defaults_and_non_finite() {
        let p = parse_params(&[1.0, f64::NAN, 75.0, 15.0, 40.0, 2.0, 0.0], &[], [0.0; 2], [100.0; 2], 1.0);
        assert_eq!(p.mode, Mode::LocalMotionAdaptive);
        assert_eq!(p.window_frames, 2);
        assert!((p.strength - 0.75).abs() < 1e-6);
        assert!((p.motion_threshold - 0.15).abs() < 1e-6);
        assert!((p.highlight_protect - 0.40).abs() < 1e-6);
        assert_eq!(p.output_mode, OutputMode::MotionMask);
        assert_eq!(p.mix, 0.0);
        assert_eq!(padding_from_flat(&[], 2.0), 0);
    }
}
