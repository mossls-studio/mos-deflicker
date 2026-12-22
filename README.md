# mos_去闪烁 / mos_deflicker

EffectCraft 外部效果辅助程序（`mos.deflicker`，分类 `MOS 修复 / MOS Repair`），版本 **v1.0.0**。

- 对应 AE 原插件：BCC 闪烁修复器 (`BCC3Flicker Fixer`)
- 状态：**v1.0.0 已实现（纯 Rust 引擎 + API 2 `input_at` 回调协议 + 单元/Mock/E2E 测试）**
- 依赖：零额外第三方图像处理 crate，仅 `serde` / `serde_json` 及其传递依赖，多线程通过 `std::thread::scope` 并行。

## 功能与参数

通过 EffectCraft API 2 的 `input_at` 回调获取前后邻帧（自动按 `frame_range` 钳制与去重，并支持邻帧与当前帧不同 `origin` / `scale` 时的双线性对齐重采样；遇 `image: null` 或超时安全跳过；内建 `MAX_NESTING_DEPTH = 16` 与同实例递归防护）：

| 参数 | 类型 | 说明 |
|---|---|---|
| `mode` | popup | `0` 全局曝光稳定 (`Global Exposure Stabilize`) / `1` 局部运动自适应 (`Local Motion-Adaptive`) |
| `window_frames` | slider (int) | 每侧时间窗口帧数 `1..4`（默认 `2`） |
| `strength` | slider | 去闪烁强度 `0..100%`（默认 `100%`） |
| `motion_threshold` | slider | 运动保护阈值 `0..100%`（默认 `20%`，超阈值区域硬拒绝以防鬼影） |
| `highlight_protect` | slider | 高光保护 `0..100%`（默认 `50%`，平滑衰减 HDR/高光区曝光修正） |
| `output_mode` | popup | `0` 去闪烁结果 / `1` 差异放大 ×8 / `2` 运动遮罩 |
| `mix` | slider | 总体混合 `0..100%`（`0%` 为 bit-exact 恒等输出并跳过 `input_at`） |

## 目录结构

```text
mos_去闪烁/
  helper/
    Cargo.toml        固定版本离线可构建配置
    Cargo.lock        依赖锁定文件
    src/engine.rs     纯 Rust 核心去闪烁算法（无 serde/IO/lang 依赖）+ 单元测试
    src/manifest.rs   API 2 Manifest 与参数解析
    src/lang.rs       mos-suite.json 与环境变量双语本地化
    src/i18n.json     中英文界面文案
    src/main.rs       Helper Protocol v1 壳（多线程 stdin + input_at 嵌套回调循环）
  tools/
    test_helper.py    协议/双语/多帧 Mock 回调/递归防护/EffectCraft CLI E2E 验证脚本
  tests/out/          测试输出样例 PNG（git 忽略）
```

## 构建与测试

```bash
# 单元测试
cargo test --manifest-path helper/Cargo.toml --offline

# Release 构建并输出到 dist/
cargo build --release --manifest-path helper/Cargo.toml --offline
mkdir -p dist && cp helper/target/release/effectcraft-helper-mos-deflicker dist/

# 完整协议 + 多帧 Mock + effectcraft-cli E2E 测试
python3 tools/test_helper.py dist/effectcraft-helper-mos-deflicker
```

## 许可

Apache-2.0，见 `LICENSE`。
