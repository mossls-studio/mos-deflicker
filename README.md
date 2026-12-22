# mos_去闪烁 / mos_deflicker

EffectCraft 外部效果辅助程序规划仓库（`mos.deflicker`，分类 `MOS 修复 / MOS Repair`）。

- 对应 AE 原插件：BCC 闪烁修复器 (`BCC3Flicker Fixer`)
- 状态：**仅初始化仓库脚手架，尚未实现渲染与 Helper 二进制**
- 目标：基于相邻帧回调（API 2 `input_at`）的时域去闪烁修复。

## 目录结构

```text
mos_去闪烁/
  helper/src/   Rust 外部助手源码（渲染算法与 EffectCraft 协议层解耦）
  tools/        自测与验证脚本
  tests/        测试用例与样例输出（tests/out/ 不入库）
```

## 开发约定

- 遵循 `MOS Suite` 约定：运行时按 `mos-suite.json`（`schema: 2`）本地化中文/英文名称与参数；参考 `vfx/mos_打光/helper/src/lang.rs` 的 Linux/便携版路径查找顺序
- 将核心算法模块与 Helper 协议壳（`main.rs`）分离，便于未来适配 EffectCraft 新协议/ABI 版本
- 依赖与产物（`target/`、`dist/`、模型权重、密钥文件）不入库

## 许可

AGPL-3.0-or-later，见 `LICENSE`。
