<div align="center">

# RustDNG

**Adobe DNG SDK 1.7.1 rewritten in 100% pure Rust.**  
*100% 纯 Rust 重写的 Adobe DNG SDK 1.7.1 完整实现。*

[![CI](https://github.com/Henry-GongZY/RustDNG/actions/workflows/ci.yml/badge.svg)](https://github.com/Henry-GongZY/RustDNG/actions/workflows/ci.yml)
![Rust](https://img.shields.io/badge/Rust-2021%20Edition-orange?logo=rust)
![Pure Rust](https://img.shields.io/badge/Pure%20Rust-Zero%20C%2FC%2B%2B%20Deps-brightgreen)
![WebAssembly](https://img.shields.io/badge/WASM-wasm32%20Ready-654FF0?logo=webassembly)
![DNG Spec](https://img.shields.io/badge/DNG%20Spec-1.7.1-blue)

[English](#english) · [简体中文](#简体中文)

</div>

---

<a id="english"></a>

## English

**RustDNG** is a ground-up, **100% pure-Rust** port of the Adobe DNG SDK 1.7.1. No C/C++ linking, no `bindgen`, no `*-sys` crates — every external dependency of the original C++ SDK (`libjpeg`, `libjxl`, Adobe XMP Toolkit, `zlib`) is replaced by a pure-Rust crate or a pure-Rust codec implementation written specifically for this project.

### Key Highlights

- **Full DNG 1.7.1 Pipeline**: End-to-end IFD parsing, raw stage-1/2/3 processing, opcode lists 1/2/3 (lens correction, gain maps, warp, vignette, trim), color profiles, tone curves, `ProfileGainTableMap` (v1/v2), and rendering (`DngRender`).
- **DNG 1.7 / 1.7.1 Advanced Features**:
  - `MaskedRGBTables` (`f16`/`f32` LUT decoding, encoding, fingerprinting, and rendering integration).
  - `SemanticMask`, `GainMap`, `PreviewList`, `DepthMap`, and `EnhancedImage` SubIFDs (read & write).
  - **BigTIFF** (`> 4 GiB` 64-bit offsets via `allow_big_tiff`), **ISO-BMFF** container output (`write_jxl_bmff_container`), and full **`WriteTIFF`** (`write_tiff_with_extras` with resolution tags, Adobe `8BIM` / thumbnail `tcAdobeData`, GainMap SubIFD, and BigTIFF).
- **Pure-Rust JPEG XL (`dng-jxl`)**:
  - Decode via `jxl-oxide` (8/16/24/32-bit integer and `f32`, gray/RGB/RGBA, bare codestream & BMFF containers).
  - Hand-written pure-Rust encoder supporting **bit-exact lossless Modular** (`quality = 100`) and **frequency-domain VarDCT lossy** (`quality < 100`, XYB + 8×8 DCT + Huffman) modes.
- **Parallel & WebAssembly Ready**:
  - Multi-threaded tile decoding, cross-IFD batch reading (`DngReadImage::read_multiple`), and parallel rendering on native targets.
  - Compiles cleanly to `wasm32-unknown-unknown` and `wasm32-wasip1` with zero C dependencies.

### Workspace Crates

| Crate | Replaces | Summary |
|---|---|---|
| [`dng-core`](crates/dng-core) | SDK foundation | Streams, IFDs, TIFF directory (32-bit & BigTIFF), pixel buffers, color/matrix math, resampling, MD5 fingerprints, zlib glue (47 modules) |
| [`dng-jpeg`](crates/dng-jpeg) | `libjpeg` | Pure-Rust baseline JPEG encode/decode facade (`jpeg-encoder` + `zune-jpeg`) |
| [`dng-jxl`](crates/dng-jxl) | `libjxl` | `jxl-oxide` decode + hand-written pure-Rust **Modular lossless & VarDCT lossy** encoder + BMFF container |
| [`dng-xmp`](crates/dng-xmp) | XMP Toolkit | Full XMP data model, RDF/XML parser/serializer, and packet protocol (`quick-xml`) |
| [`dng-sdk`](crates/dng-sdk) | DNG SDK core | `DngNegative`, EXIF, IPTC, XMP sync, opcodes, big tables, previews, lossless JPEG (34892), read/write, and render pipeline |
| [`dng-validate`](crates/dng-validate) | `dng_validate` | CLI validation, inspection, and rendering tool |

### Build & Test

```sh
# Build all workspace crates
cargo build --workspace

# Run tests across the workspace
cargo test --workspace

# Strict lint check (matches CI)
cargo clippy --all-targets -- -D warnings

# Validate and optionally render a DNG file
cargo run -p dng-validate -- <file.dng>
cargo run -p dng-validate -- --render <file.dng>
```

### WebAssembly

All library crates (`dng-core`, `dng-jpeg`, `dng-jxl`, `dng-xmp`, `dng-sdk`) build cleanly for `wasm32-unknown-unknown` and `wasm32-wasip1`:

```sh
rustup target add wasm32-unknown-unknown wasm32-wasip1

# Check library compatibility
cargo check --target wasm32-unknown-unknown -p dng-sdk --lib --examples

# Build and run the in-memory WASI smoke test
cargo build --release --target wasm32-wasip1 --example wasm_smoke -p dng-sdk
wasmtime target/wasm32-wasip1/release/examples/wasm_smoke.wasm
```

> **Note on WASM threading**: On `wasm32`, `jxl-oxide`'s `rayon` feature is disabled and multi-threaded task schedulers fall back deterministically to serial execution. Use in-memory streams (`DngMemoryStream` / `DngStream::from_static`) instead of `dng_file_stream`.

### Architecture & Conventions

- Module names follow the C++ SDK (`dng_negative.cpp` → `dng_negative.rs`, `dng_negative` → `DngNegative`, `ParseTag` → `parse_tag`), preserving DNG tag constants (`tcNewSubFileType`, `ccDeflate`, `ccJXL`, etc.).
- C++ exceptions map to `Result<T, DngError>`.
- See [ARCHITECTURE.md](ARCHITECTURE.md) and each crate's `PORTING_NOTES.md` for module-level design details.

---

<a id="简体中文"></a>

## 简体中文

**RustDNG** 是基于 Adobe DNG SDK 1.7.1 从零构建的 **100% 纯 Rust** 重写实现。项目**无任何 C/C++ 链接、无 `bindgen`、无 `*-sys` 依赖**——原版 SDK 依赖的 `libjpeg`、`libjxl`、Adobe XMP Toolkit 与 `zlib` 均已替换为纯 Rust crate 或专为本项目手写的纯 Rust 编解码器。

### 核心特性

- **完整 DNG 1.7.1 处理管线**：涵盖 IFD 解析、Stage 1/2/3 原始数据处理、OpcodeList 1/2/3（镜头畸变校正、暗角径向增益、几何 Warp、裁剪等）、相机色彩配置、ToneCurve、`ProfileGainTableMap`（v1/v2）以及完整渲染输出（`DngRender`）。
- **DNG 1.7 / 1.7.1 新特性支持**：
  - `MaskedRGBTables`（`f16`/`f32` LUT 解码、编码、MD5 指纹计算及渲染管线接入）。
  - `SemanticMask`（语义遮罩）、`GainMap`（增益图）、`PreviewList`、`DepthMap`（深度图）与 `EnhancedImage`（增强图像）SubIFD 的完整读写支持。
  - **BigTIFF**（`allow_big_tiff` 支持 >4 GiB 64 位偏移）、**ISO-BMFF** 容器封装（`write_jxl_bmff_container`）及完整 **`WriteTIFF`**（`write_tiff_with_extras` 支持分辨率、Adobe `8BIM`/缩略图 `tcAdobeData`、GainMap SubIFD 与 BigTIFF）。
- **纯 Rust JPEG XL 编解码（`dng-jxl`）**：
  - 解码基于 `jxl-oxide`（支持 8/16/24/32-bit 整数与 `f32`、灰度/RGB/RGBA、裸码流与 BMFF 容器）。
  - 手写纯 Rust 编码器支持 **无损 Modular**（`quality = 100`）与 **频域 VarDCT 有损**（`quality < 100`，XYB 色彩空间 + 8×8 DCT + Canonical Huffman）双模式。
- **多线程并行与 WebAssembly 原生支持**：
  - 原生平台支持多 tile 并行解码、跨 IFD 并行批量读取（`DngReadImage::read_multiple`）与多线程并行渲染。
  - 无缝编译至 `wasm32-unknown-unknown` 与 `wasm32-wasip1`。

### Workspace Crate 结构

| Crate | 对应原版组件 | 核心职责 |
|---|---|---|
| [`dng-core`](crates/dng-core) | SDK 基础层 | 流 I/O、IFD/TIFF 目录（32-bit 与 BigTIFF）、像素缓冲、矩阵与色彩空间、重采样、MD5 指纹、zlib 适配（共 47 个模块） |
| [`dng-jpeg`](crates/dng-jpeg) | `libjpeg` | 纯 Rust 基线 JPEG 编解码门面（`jpeg-encoder` + `zune-jpeg`） |
| [`dng-jxl`](crates/dng-jxl) | `libjxl` | `jxl-oxide` 解码 + 手写纯 Rust **Modular 无损 & VarDCT 有损**编码器 + BMFF 容器 |
| [`dng-xmp`](crates/dng-xmp) | XMP Toolkit | 完整 XMP 数据模型、RDF/XML 解析序列化及 Packet 协议（`quick-xml`） |
| [`dng-sdk`](crates/dng-sdk) | DNG SDK 主体 | `DngNegative`、EXIF、IPTC、XMP 同步、Opcodes、BigTables、预览图、无损 JPEG (34892)、读写与渲染管线 |
| [`dng-validate`](crates/dng-validate) | `dng_validate` | CLI DNG 校验、检查与渲染输出工具 |

### 构建与测试

```sh
# 构建整个工作区
cargo build --workspace

# 运行全量测试
cargo test --workspace

# 严格模式 Clippy 检查（与 CI 一致）
cargo clippy --all-targets -- -D warnings

# 校验 / 渲染 DNG 文件
cargo run -p dng-validate -- <file.dng>
cargo run -p dng-validate -- --render <file.dng>
```

### WebAssembly 构建

所有核心库 crate（`dng-core`、`dng-jpeg`、`dng-jxl`、`dng-xmp`、`dng-sdk`）均可零 C 依赖编译到 `wasm32`：

```sh
rustup target add wasm32-unknown-unknown wasm32-wasip1

# 检查 wasm32-unknown-unknown 编译兼容性
cargo check --target wasm32-unknown-unknown -p dng-sdk --lib --examples

# 构建并运行 WASI 内存端到端冒烟测试
cargo build --release --target wasm32-wasip1 --example wasm_smoke -p dng-sdk
wasmtime target/wasm32-wasip1/release/examples/wasm_smoke.wasm
```

> **WASM 环境说明**：`wasm32` 目标下自动禁用 `jxl-oxide` 的 `rayon` 特性，多线程调度会确定性回退为串行执行；请使用内存流（`DngMemoryStream` / `DngStream::from_static`）替代文件流 `dng_file_stream`。

---

## License & Attribution / 开源协议与声明

- **RustDNG** is a Rust translation (derivative work) of the Adobe DNG SDK 1.7.1 and is distributed under the **Adobe DNG SDK License Agreement** ([LICENSE](LICENSE), [LICENSE-ADOBE-DNG-SDK.txt](LICENSE-ADOBE-DNG-SDK.txt)). Every ported `.rs` file preserves the Adobe copyright notice (§2). Use, modification, redistribution, and sublicensing are permitted under §1; commercial distribution triggers the indemnification clause (§5).
- The original C++ SDK (`vendor/`, **not included in this repository**) and the DNG Specification PDF remain under the same Adobe agreement — download them from Adobe's [DNG page](https://helpx.adobe.com/camera-raw/desktop/dng-and-file-formats/digital-negative.html).
- Pure-Rust upstream dependencies (`half`, `flate2`/`miniz_oxide`, `crc32fast`, `quick-xml`, `jpeg-encoder`, `zune-jpeg`, `jxl-oxide`) are licensed under their respective permissive licenses (MIT / Apache-2.0; see [NOTICE.md](NOTICE.md)).
- **Trademark Disclaimer**: RustDNG is not affiliated with or endorsed by Adobe. "Adobe" and "DNG" are trademarks of Adobe Systems Incorporated.
