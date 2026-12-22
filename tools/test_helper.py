#!/usr/bin/env python3
# SPDX-License-Identifier: Apache-2.0
# Copyright (C) 2026 MOSSLS

"""Comprehensive test suite for effectcraft-helper-mos-deflicker (`mos.deflicker`).

Checks:
1. `hello` + `describe` in both `MOS_LANG=zh` and `MOS_LANG=en` (schema, names, groups, popups).
2. `padding` + `ping` responses.
3. `mix=0` bit-exact identity (verifies zero `input_at` callbacks are sent).
4. Mocked multi-frame `input_at` exchange:
   - Global Exposure Stabilize reduces global flicker variance sharply.
   - Local Motion-Adaptive reduces local banding flicker and prevents ghosting on moving subjects.
   - Amplified Diff ×8 and Motion Mask output modes produce expected visual diagnostics.
   - Different-extent neighbor `ImageRef` (`origin` / `scale`) alignment.
   - Concurrent nested `Render` (different instance), `Padding`, and `Ping` mid-wait.
   - Same-instance recursion guard (returns original pixels, no infinite `input_at` storm).
   - `image: null` graceful fallback (all null -> original frame unchanged).
   - Short `input_at` timeout graceful fallback (`MOS_DEFLICKER_INPUT_TIMEOUT=0.2`).
   - `frame_range` clamping (never requests `t` outside `[start, end]`).
   - Saves visual sample PNGs to `tests/out/`.
5. Real `effectcraft-cli` E2E multi-frame render (3+ frames) with `mos.deflicker`.
"""

import json
import math
import os
import struct
import subprocess
import sys
import tempfile
from pathlib import Path
from typing import Dict, List, Optional, Tuple

from PIL import Image

MAGIC = "@ec-helper "
REPO_ROOT = Path(__file__).resolve().parent.parent
OUT_DIR = REPO_ROOT / "tests" / "out"
EFFECT_ID = "mos.deflicker"
EC_CLI = Path("/run/media/koggua/43B58C294509EAD9/ruanjian/EffectCraft/effectcraft-cli")


class HelperClient:
    def __init__(self, binary: Path, env_extra: Optional[Dict[str, str]] = None) -> None:
        self.binary = binary
        self.tmpdir = tempfile.TemporaryDirectory(prefix="mos-deflicker-test-")
        self.frames_path = Path(self.tmpdir.name) / "frames.bin"
        self.frames_path.write_bytes(b"")
        env = os.environ.copy()
        env["EFFECTCRAFT_HELPER_STATE_DIR"] = self.tmpdir.name
        if env_extra:
            env.update(env_extra)
        self.proc = subprocess.Popen(
            [str(binary), "--effectcraft-helper"],
            stdin=subprocess.PIPE,
            stdout=subprocess.PIPE,
            stderr=subprocess.PIPE,
            text=True,
            bufsize=1,
            env=env,
        )
        assert self.proc.stdin is not None and self.proc.stdout is not None
        self.next_offset = 0

    def send(self, obj: dict) -> None:
        assert self.proc.stdin is not None
        self.proc.stdin.write(json.dumps(obj) + "\n")
        self.proc.stdin.flush()

    def recv(self) -> dict:
        assert self.proc.stdout is not None
        while True:
            line = self.proc.stdout.readline()
            if not line:
                stderr = self.proc.stderr.read() if self.proc.stderr else ""
                raise RuntimeError(f"helper exited unexpectedly; stderr={stderr!r}")
            if line.startswith(MAGIC):
                return json.loads(line[len(MAGIC):])

    def hello(self) -> dict:
        self.send({"op": "hello", "version": 1, "frames": str(self.frames_path)})
        reply = self.recv()
        assert reply["op"] == "hello", f"bad hello reply: {reply}"
        assert reply["version"] == 1
        assert reply["loads"] == []
        return reply

    def alloc_image(
        self,
        width: int,
        height: int,
        pixels: List[float],
        origin: Tuple[float, float] = (0.0, 0.0),
        scale: float = 1.0,
    ) -> dict:
        assert len(pixels) == width * height * 4
        raw = struct.pack(f"<{len(pixels)}f", *pixels)
        offset = self.next_offset
        with self.frames_path.open("r+b") as f:
            f.seek(offset)
            f.write(raw)
        self.next_offset += len(raw)
        return {
            "offset": offset,
            "width": width,
            "height": height,
            "origin": [origin[0], origin[1]],
            "scale": scale,
        }

    def read_image(self, ref: dict) -> List[float]:
        n = ref["width"] * ref["height"] * 4
        with self.frames_path.open("rb") as f:
            f.seek(ref["offset"])
            raw = f.read(n * 4)
        assert len(raw) == n * 4
        return list(struct.unpack(f"<{n}f", raw))

    def read_bytes(self, ref: dict) -> bytes:
        n = ref["width"] * ref["height"] * 4 * 4
        with self.frames_path.open("rb") as f:
            f.seek(ref["offset"])
            return f.read(n)

    def close(self) -> None:
        try:
            self.send({"op": "shutdown"})
            self.proc.wait(timeout=5)
        except Exception:
            self.proc.kill()
            self.proc.wait(timeout=5)
        finally:
            self.tmpdir.cleanup()


def make_solid(w: int, h: int, r: float, g: float, b: float, a: float = 1.0) -> List[float]:
    return [r * a, g * a, b * a, a] * (w * h)


def make_scene(w: int, h: int, bg_top: float, bg_bot: float, sq_x: int, sq_color=(0.95, 0.95, 0.95)) -> List[float]:
    px = [0.0] * (w * h * 4)
    sq_w = max(8, w // 7)
    y0, y1 = h // 4, (3 * h) // 4
    for y in range(h):
        bg = bg_top if y < h // 2 else bg_bot
        # Subtle spatial gradient so saved visual PNGs look clear and textured.
        grad = 0.85 + 0.30 * (y / max(1, h - 1))
        br, bg_c, bb = bg * grad * 0.95, bg * grad, bg * grad * 1.05
        for x in range(w):
            i = (y * w + x) * 4
            if y0 <= y < y1 and sq_x <= x < sq_x + sq_w:
                px[i] = sq_color[0]
                px[i + 1] = sq_color[1]
                px[i + 2] = sq_color[2]
                px[i + 3] = 1.0
            else:
                px[i] = br
                px[i + 1] = bg_c
                px[i + 2] = bb
                px[i + 3] = 1.0
    return px


def save_png(path: Path, w: int, h: int, pixels: List[float]) -> None:
    data = bytearray(w * h * 4)
    for i in range(w * h):
        a = max(0.0, min(1.0, pixels[i * 4 + 3]))
        for c in range(3):
            v = pixels[i * 4 + c] / a if a > 1e-6 else 0.0
            if not math.isfinite(v):
                v = 0.0
            data[i * 4 + c] = int(round(max(0.0, min(1.0, v)) * 255.0))
        data[i * 4 + 3] = int(round(a * 255.0))
    img = Image.frombytes("RGBA", (w, h), bytes(data))
    path.parent.mkdir(parents=True, exist_ok=True)
    img.save(path)


def variance(vals: List[float]) -> float:
    m = sum(vals) / len(vals)
    return sum((v - m) ** 2 for v in vals) / len(vals)


def validate_manifest(m: dict, expected_name: str, expected_cat: str) -> None:
    assert m["api"] == 2
    assert m["id"] == EFFECT_ID
    assert m["name"] == expected_name, f"got name={m['name']!r}"
    assert m["category"] == expected_cat, f"got category={m['category']!r}"
    assert isinstance(m["description"], str) and len(m["description"]) > 10
    params = m["params"]
    assert len(params) == 7
    ids = set()
    for p in params:
        pid = p["id"]
        assert pid not in ids
        ids.add(pid)
        assert p["name"]
        assert p["group"]
        if p["type"] == "slider":
            assert p["min"] <= p["default"] <= p["max"]
            if "sliderMin" in p and "sliderMax" in p:
                assert p["sliderMin"] <= p["sliderMax"]
        elif p["type"] == "popup":
            assert isinstance(p["default"], int)
            assert 0 <= p["default"] < len(p["options"])
        else:
            raise AssertionError(f"unexpected param type: {p['type']}")


def test_i18n_and_describe(binary: Path) -> None:
    manifests = {}
    for lang, name, cat in [
        ("zh", "mos_去闪烁", "MOS 修复"),
        ("en", "mos_deflicker", "MOS Repair"),
    ]:
        cli = HelperClient(binary, {"MOS_LANG": lang})
        try:
            hello = cli.hello()
            assert hello["name"] == name, f"hello name mismatch: {hello}"
            cli.send({"op": "describe"})
            desc = cli.recv()
            assert desc["op"] == "effects"
            assert desc["errors"] == []
            assert len(desc["effects"]) == 1
            eff = desc["effects"][0]
            assert eff["padding"] is False
            m = eff["manifest"]
            validate_manifest(m, name, cat)
            manifests[lang] = m

            cli.send({
                "op": "padding",
                "effect": EFFECT_ID,
                "instance": 1,
                "time": 0.0,
                "scale": 1.0,
                "layer_size": [192.0, 108.0],
                "flat": [0, 2, 100, 20, 50, 0, 100],
                "texts": [],
            })
            pad = cli.recv()
            assert pad == {"op": "padding", "pixels": 0}, pad

            cli.send({"op": "ping"})
            assert cli.recv() == {"op": "pong"}
        finally:
            cli.close()

    # Check matching param IDs, groups, and popup option counts between zh & en.
    zh_p = manifests["zh"]["params"]
    en_p = manifests["en"]["params"]
    assert [p["id"] for p in zh_p] == [p["id"] for p in en_p]
    for zp, ep in zip(zh_p, en_p):
        assert zp["type"] == ep["type"]
        assert zp["name"] != ep["name"]
        assert zp["group"] != ep["group"]
        if zp["type"] == "popup":
            assert len(zp["options"]) == len(ep["options"])
    print("[PASS] hello + describe (zh/en) + padding + ping")


def run_render_with_mock_host(
    cli: HelperClient,
    frame_ref: dict,
    time_s: float,
    fps: float,
    frame_range: Optional[List[float]],
    flat: List[float],
    on_input_at,
    instance: int = 1,
) -> Tuple[List[float], dict]:
    cli.send({
        "op": "render",
        "effect": EFFECT_ID,
        "instance": instance,
        "time": time_s,
        "frame": frame_ref,
        "layer_size": [float(frame_ref["width"]), float(frame_ref["height"])],
        "flat": flat,
        "texts": [],
        "frame_rate": fps,
        "frame_range": frame_range,
    })
    requested_times: List[float] = []
    while True:
        msg = cli.recv()
        if msg["op"] == "input_at":
            t = msg["time"]
            requested_times.append(t)
            reply = on_input_at(t)
            if reply is not None:
                cli.send(reply)
        elif msg["op"] == "done":
            return requested_times, msg
        elif msg["op"] == "error":
            raise AssertionError(f"helper returned error: {msg}")
        else:
            raise AssertionError(f"unexpected message during render: {msg}")


def test_mix_zero_identity(binary: Path) -> None:
    cli = HelperClient(binary)
    try:
        cli.hello()
        px = [float("nan"), 1.75, -0.5, 0.5, 0.1, 0.2, 0.3, 1.0] * 32
        ref = cli.alloc_image(8, 8, px)
        before = cli.read_bytes(ref)

        def fail_if_called(t: float):
            raise AssertionError(f"mix=0 must not request input_at (got t={t})")

        reqs, _ = run_render_with_mock_host(
            cli, ref, 0.5, 10.0, [0.0, 1.0], [1, 3, 100, 20, 50, 0, 0], fail_if_called
        )
        assert reqs == []
        assert cli.read_bytes(ref) == before
    finally:
        cli.close()
    print("[PASS] mix=0 bit-exact identity (skips input_at)")


def test_global_deflicker_and_clamping(binary: Path) -> None:
    w, h = 64, 36
    fps = 10.0
    lumas = [0.24, 0.58, 0.26, 0.56, 0.25, 0.57]
    frames = [make_solid(w, h, l, l, l, 1.0) for l in lumas]
    cli = HelperClient(binary)
    try:
        cli.hello()
        frame_refs = [cli.alloc_image(w, h, f) for f in frames]
        out_lumas = []
        flat = [0, 2, 100, 20, 50, 0, 100]  # Global Exposure, window=2, strength=100%

        for idx, t in enumerate([i / fps for i in range(len(lumas))]):
            work_ref = cli.alloc_image(w, h, frames[idx])

            def answer(req_t: float):
                assert 0.0 <= req_t <= (len(lumas) - 1) / fps, f"clamping failed: {req_t}"
                ni = max(0, min(len(lumas) - 1, int(round(req_t * fps))))
                return {"op": "image", "image": frame_refs[ni]}

            reqs, _ = run_render_with_mock_host(
                cli, work_ref, t, fps, [0.0, (len(lumas) - 1) / fps], flat, answer
            )
            assert len(reqs) >= 2
            out = cli.read_image(work_ref)
            assert all(math.isfinite(v) for v in out)
            out_lumas.append(out[0])

        v_in = variance(lumas)
        v_out = variance(out_lumas)
        assert v_out < v_in * 0.12, f"global flicker variance did not drop enough: {v_in} -> {v_out}"
        print(f"[PASS] global exposure deflicker (var {v_in:.5f} -> {v_out:.5f}, {(1 - v_out/v_in)*100:.1f}% drop) + frame_range clamp")
    finally:
        cli.close()


def test_local_motion_adaptive_and_outputs(binary: Path) -> None:
    w, h = 160, 90
    fps = 24.0
    sq_positions = [12, 36, 62, 88, 114]
    # Opposite-phase top/bottom banding keeps global mean nearly flat so local deflicker shines.
    phases = [(0.48, 0.34), (0.34, 0.48), (0.48, 0.34), (0.34, 0.48), (0.48, 0.34)]
    frames = [
        make_scene(w, h, top, bot, sx, (0.96, 0.92, 0.85))
        for (top, bot), sx in zip(phases, sq_positions)
    ]

    cli = HelperClient(binary)
    try:
        cli.hello()
        nb_refs = [cli.alloc_image(w, h, f) for f in frames]
        cur_idx = 2
        cur_t = cur_idx / fps

        def answer(req_t: float):
            ni = max(0, min(len(frames) - 1, int(round(req_t * fps))))
            return {"op": "image", "image": nb_refs[ni]}

        # Save original center frame
        save_png(OUT_DIR / "deflicker_input_center.png", w, h, frames[cur_idx])

        # Mode 1: Local Motion-Adaptive Result on both frame 1 (odd phase) and frame 2 (even phase)
        flat_local = [1, 2, 100, 20, 0, 0, 100]
        work_local_prev = cli.alloc_image(w, h, frames[1])
        run_render_with_mock_host(cli, work_local_prev, 1.0 / fps, fps, [0.0, 4.0 / fps], flat_local, answer)
        out_local_prev = cli.read_image(work_local_prev)

        work_local = cli.alloc_image(w, h, frames[cur_idx])
        run_render_with_mock_host(cli, work_local, cur_t, fps, [0.0, 4.0 / fps], flat_local, answer)
        out_local = cli.read_image(work_local)
        assert all(math.isfinite(v) for v in out_local)
        save_png(OUT_DIR / "deflicker_local_result.png", w, h, out_local)

        # Temporal flicker |frame2 - frame1| at static top & bottom pixels must drop sharply.
        top_i = (8 * w + 4) * 4 + 1
        bot_i = ((h - 8) * w + 4) * 4 + 1
        orig_top_delta = abs(frames[cur_idx][top_i] - frames[1][top_i])
        new_top_delta = abs(out_local[top_i] - out_local_prev[top_i])
        orig_bot_delta = abs(frames[cur_idx][bot_i] - frames[1][bot_i])
        new_bot_delta = abs(out_local[bot_i] - out_local_prev[bot_i])
        assert new_top_delta < orig_top_delta * 0.45, (
            f"top temporal flicker did not compress: {orig_top_delta:.3f} -> {new_top_delta:.3f}"
        )
        assert new_bot_delta < orig_bot_delta * 0.45, (
            f"bottom temporal flicker did not compress: {orig_bot_delta:.3f} -> {new_bot_delta:.3f}"
        )

        # Moving square center must remain sharp without ghosting
        sq_cx = sq_positions[cur_idx] + max(8, w // 7) // 2
        sq_cy = h // 2
        orig_sq = frames[cur_idx][(sq_cy * w + sq_cx) * 4]
        new_sq = out_local[(sq_cy * w + sq_cx) * 4]
        assert abs(new_sq - orig_sq) < 0.01, f"moving square ghosted: orig={orig_sq:.3f}, new={new_sq:.3f}"

        # Output Mode 1: Amplified Diff ×8
        work_diff = cli.alloc_image(w, h, frames[cur_idx])
        flat_diff = [1, 2, 100, 20, 0, 1, 100]
        run_render_with_mock_host(cli, work_diff, cur_t, fps, [0.0, 4.0 / fps], flat_diff, answer)
        out_diff = cli.read_image(work_diff)
        save_png(OUT_DIR / "deflicker_diff_x8.png", w, h, out_diff)
        bg_diff_val = out_diff[(8 * w + 4) * 4 + 1]
        sq_diff_val = out_diff[(sq_cy * w + sq_cx) * 4]
        assert bg_diff_val > 0.15, f"diff x8 should highlight background correction: got {bg_diff_val}"
        assert sq_diff_val < 0.08 and sq_diff_val < bg_diff_val * 0.25, (
            f"diff x8 should stay low on rejected moving square: sq={sq_diff_val}, bg={bg_diff_val}"
        )

        # Output Mode 2: Motion Mask
        work_mask = cli.alloc_image(w, h, frames[cur_idx])
        flat_mask = [1, 2, 100, 20, 0, 2, 100]
        run_render_with_mock_host(cli, work_mask, cur_t, fps, [0.0, 4.0 / fps], flat_mask, answer)
        out_mask = cli.read_image(work_mask)
        save_png(OUT_DIR / "deflicker_motion_mask.png", w, h, out_mask)
        assert out_mask[(sq_cy * w + sq_cx) * 4] > 0.95
        assert out_mask[(8 * w + 4) * 4] < 0.15

        print(
            f"[PASS] local motion-adaptive (top delta {orig_top_delta:.3f}->{new_top_delta:.3f}, "
            f"bot delta {orig_bot_delta:.3f}->{new_bot_delta:.3f}, sq={new_sq:.3f}) + diff×8 + motion mask"
        )
    finally:
        cli.close()


def test_callbacks_edge_cases(binary: Path) -> None:
    w, h = 24, 24
    # 1) Different extent neighbor (scale=0.5, origin shifted) + nested Render + Padding + Ping mid-wait
    cli = HelperClient(binary)
    try:
        cli.hello()
        cur_px = make_solid(w, h, 0.50, 0.50, 0.50, 1.0)
        cur_ref = cli.alloc_image(w, h, cur_px, origin=(4.0, 4.0), scale=1.0)
        nb_px = make_solid(16, 16, 0.30, 0.30, 0.30, 1.0)
        nb_ref = cli.alloc_image(16, 16, nb_px, origin=(0.0, 0.0), scale=0.5)
        nested_px = make_solid(8, 8, 0.60, 0.60, 0.60, 1.0)
        nested_ref = cli.alloc_image(8, 8, nested_px)

        injected = {"done": False, "same_inst_guard": False}
        cli.send({
            "op": "render",
            "effect": EFFECT_ID,
            "instance": 10,
            "time": 0.5,
            "frame": cur_ref,
            "layer_size": [24.0, 24.0],
            "flat": [0, 1, 100, 20, 0, 0, 100],
            "texts": [],
            "frame_rate": 10.0,
            "frame_range": [0.0, 1.0],
        })

        seen_pong = False
        seen_pad = False
        seen_nested_done = False
        seen_guard_done = False
        nested_before = cli.read_bytes(nested_ref)
        while True:
            msg = cli.recv()
            if msg["op"] == "input_at":
                if not injected["done"]:
                    injected["done"] = True
                    # Send ping, padding, nested render (different instance), AND same-instance guard test!
                    cli.send({"op": "ping"})
                    cli.send({
                        "op": "padding",
                        "effect": EFFECT_ID,
                        "instance": 10,
                        "time": 0.5,
                        "scale": 1.0,
                        "layer_size": [24.0, 24.0],
                        "flat": [0, 1, 100, 20, 0, 0, 100],
                        "texts": [],
                    })
                    # Different instance with mix=0 -> nested done without disturbing outer wait.
                    cli.send({
                        "op": "render",
                        "effect": EFFECT_ID,
                        "instance": 99,
                        "time": 0.5,
                        "frame": nested_ref,
                        "layer_size": [8.0, 8.0],
                        "flat": [0, 1, 100, 20, 0, 0, 0],
                        "texts": [],
                        "frame_rate": 10.0,
                        "frame_range": [0.0, 1.0],
                    })
                    # Same instance with mix=100 -> must trigger recursion guard immediately (no input_at!).
                    cli.send({
                        "op": "render",
                        "effect": EFFECT_ID,
                        "instance": 10,
                        "time": 0.4,
                        "frame": nested_ref,
                        "layer_size": [8.0, 8.0],
                        "flat": [0, 1, 100, 20, 0, 0, 100],
                        "texts": [],
                        "frame_rate": 10.0,
                        "frame_range": [0.0, 1.0],
                    })
                cli.send({"op": "image", "image": nb_ref})
            elif msg["op"] == "pong":
                seen_pong = True
            elif msg["op"] == "padding":
                assert msg["pixels"] == 0
                seen_pad = True
            elif msg["op"] == "done":
                if not seen_nested_done:
                    seen_nested_done = True
                elif not seen_guard_done:
                    seen_guard_done = True
                    assert cli.read_bytes(nested_ref) == nested_before
                else:
                    break
            else:
                raise AssertionError(f"unexpected msg: {msg}")

        assert seen_pong and seen_pad and seen_nested_done and seen_guard_done
        out = cli.read_image(cur_ref)
        # Pixel inside overlapping layer area should stabilize down from 0.50 toward 0.30.
        v = out[(12 * w + 12) * 4]
        assert math.isfinite(v) and 0.32 < v < 0.48, f"aligned extent render unexpected: {v}"
        print("[PASS] extent alignment (origin/scale) + concurrent ping/padding/nested render + recursion guard")
    finally:
        cli.close()

    # 2) image: null graceful fallback (returns exact original frame)
    cli = HelperClient(binary)
    try:
        cli.hello()
        orig = make_solid(12, 12, 0.42, 0.37, 0.51, 0.8)
        ref = cli.alloc_image(12, 12, orig)
        before = cli.read_bytes(ref)
        run_render_with_mock_host(
            cli, ref, 0.5, 10.0, [0.0, 1.0], [1, 2, 100, 20, 50, 0, 100], lambda _t: {"op": "image", "image": None}
        )
        assert cli.read_bytes(ref) == before
        print("[PASS] image: null graceful fallback")
    finally:
        cli.close()

    # 3) timeout graceful fallback (MOS_DEFLICKER_INPUT_TIMEOUT=0.2)
    cli = HelperClient(binary, {"MOS_DEFLICKER_INPUT_TIMEOUT": "0.2"})
    try:
        cli.hello()
        orig = make_solid(12, 12, 0.44, 0.22, 0.66, 1.0)
        ref = cli.alloc_image(12, 12, orig)
        before = cli.read_bytes(ref)
        reqs, _ = run_render_with_mock_host(
            cli, ref, 0.5, 10.0, [0.0, 1.0], [0, 1, 100, 20, 50, 0, 100], lambda _t: None
        )
        assert len(reqs) == 2
        assert cli.read_bytes(ref) == before
        print("[PASS] input_at timeout graceful fallback")
    finally:
        cli.close()


def test_effectcraft_cli_e2e(binary: Path) -> None:
    if not EC_CLI.is_file():
        print(f"[SKIP] effectcraft-cli not found at {EC_CLI}")
        return

    OUT_DIR.mkdir(parents=True, exist_ok=True)
    for stale in list(OUT_DIR.glob("ec_e2e*.png")) + list(OUT_DIR.glob("ec_e2e*RenderLog.txt")):
        stale.unlink()

    before_pattern = OUT_DIR / "ec_e2e_before.png"
    after_pattern = OUT_DIR / "ec_e2e_after.png"
    commands = [
        {"command": "comp.new", "params": {"name": "DeflickerE2E", "width": 160, "height": 90, "frameRate": 10, "duration": 0.6}},
        {"command": "layer.newSolid", "params": {"name": "Bg", "color": "#808080", "width": 160, "height": 90}},
        {"command": "effect.apply", "params": {"effect": "Exposure"}},
        {"command": "prop.setExpression", "params": {
            "path": "effects/#1/master.exposure",
            "expression": "(Math.round(time * 10) % 2 === 0) ? -0.8 : 0.8",
        }},
        {"command": "renderQueue.add", "params": {
            "comp": "DeflickerE2E",
            "format": "png",
            "output": str(before_pattern),
            "timeSpan": "custom",
            "start": 0.0,
            "end": 0.5,
        }},
        {"command": "renderQueue.render", "params": {"wait": True}},
        {"command": "effect.apply", "params": {"effect": EFFECT_ID}},
        {"command": "renderQueue.add", "params": {
            "comp": "DeflickerE2E",
            "format": "png",
            "output": str(after_pattern),
            "timeSpan": "custom",
            "start": 0.0,
            "end": 0.5,
        }},
        {"command": "renderQueue.render", "params": {"wait": True}},
    ]
    env = os.environ.copy()
    env["EFFECTCRAFT_HELPERS"] = "1"
    env["EFFECTCRAFT_HELPER_PATH"] = str(binary)
    proc = subprocess.run(
        [str(EC_CLI), "run", "--commands", "-"],
        input="\n".join(json.dumps(c) for c in commands) + "\n",
        text=True,
        capture_output=True,
        env=env,
        timeout=60,
    )
    if proc.returncode != 0:
        raise RuntimeError(
            f"effectcraft-cli E2E failed (exit {proc.returncode})\n"
            f"stdout:\n{proc.stdout}\nstderr:\n{proc.stderr}"
        )
    before_frames = sorted(OUT_DIR.glob("ec_e2e_before_*.png"))
    after_frames = sorted(OUT_DIR.glob("ec_e2e_after_*.png"))
    assert len(before_frames) >= 4 and len(after_frames) == len(before_frames), (
        f"unexpected frame counts: before={before_frames}, after={after_frames}"
    )
    b_vals, a_vals = [], []
    for bp, ap in zip(before_frames, after_frames):
        assert bp.stat().st_size > 100 and ap.stat().st_size > 100
        with Image.open(bp) as im:
            assert im.size == (160, 90)
            b_vals.append(float(im.getpixel((80, 45))[0]))
        with Image.open(ap) as im:
            assert im.size == (160, 90)
            a_vals.append(float(im.getpixel((80, 45))[0]))
    v_before = variance(b_vals)
    v_after = variance(a_vals)
    assert v_after < v_before * 0.10, (
        f"live EffectCraft deflicker did not reduce variance: {b_vals} ({v_before:.1f}) -> {a_vals} ({v_after:.1f})"
    )
    print(
        f"[PASS] effectcraft-cli E2E live input_at ({len(after_frames)} frames, "
        f"px {b_vals} -> {a_vals}, var {v_before:.1f} -> {v_after:.1f}, {(1 - v_after / v_before) * 100:.1f}% drop)"
    )


def main() -> None:
    if len(sys.argv) != 2:
        print(f"usage: {sys.argv[0]} <path-to-effectcraft-helper-mos-deflicker>", file=sys.stderr)
        sys.exit(2)
    binary = Path(sys.argv[1]).resolve()
    assert binary.is_file(), f"binary not found: {binary}"

    test_i18n_and_describe(binary)
    test_mix_zero_identity(binary)
    test_global_deflicker_and_clamping(binary)
    test_local_motion_adaptive_and_outputs(binary)
    test_callbacks_edge_cases(binary)
    test_effectcraft_cli_e2e(binary)
    print("ALL TESTS PASSED")


if __name__ == "__main__":
    main()
