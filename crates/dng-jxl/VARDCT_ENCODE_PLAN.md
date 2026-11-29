# Pure-Rust JPEG XL VarDCT 频域有损编码实施规划（面向轻量 Agent 执行版）

> **本文档目的**：指导新 Agent 在 `crates/dng-jxl` 中从零实现**纯 Rust、零 `unsafe`、兼容 `wasm32`** 的 JPEG XL **VarDCT 频域有损编码器**（仅作用于 `JxlEncodeOptions::quality < 100.0` 路径；`quality >= 100.0` 的无损 Modular 路径必须 100% 保持原样）。
>
> **阅读与执行铁律**：
> 1. **禁止一次改完所有模块**，必须严格按 **Phase 0 → Phase 1 → Phase 2 → Phase 3 → Phase 4 → Phase 5 → Phase 6** 顺序推进。
> 2. **禁止凭记忆猜比特流结构**：每写入一个 JXL 语法块前，必须先打开本机参考解码器源码逐行核对对应的 `parse` / `read` 函数，并在代码注释中注明对照文件与行号。
> 3. **每完成一个 Phase 必须立刻跑通单测再进入下一个 Phase**，不允许把未验证的代码带入下一阶段。

---

## 0. 真理参照源码与现有复用资产

### 0.1 本地唯一真理参考源码（`jxl-oxide` 0.11 已缓存在本机）

以下 crate 就是当前 `crates/dng-jxl/src/decode.rs` 在测试时实际运行的解码器，写码流时**逐字段按这些文件的读取顺序对齐**：

- **VarDCT 核心解码**：`C:\Users\Henrygongzy\.cargo\registry\src\rsproxy.cn-e3de039b2554c837\jxl-vardct-0.10.1\src\`
  - `lf.rs`：`LfChannelDequantization`、`Quantizer`、`LfChannelCorrelation`、`HfBlockContext`、`LfCoeff`
  - `hf_metadata.rs`：`HfMetadata`（4 个 Modular 子通道与 `nb_blocks` 头）
  - `hf_pass.rs`：`HfPass`（`used_orders`、`hf_dist` 分布数 `495 * num_hf_presets * num_block_clusters`）
  - `hf_coeff.rs`：`write_hf_coeff`（`nonzeros` 预测、AC 扫描、上下文索引、`unpack_signed`）
  - `dequant.rs`：`DequantMatrixSet`（内置默认 `Dct8` 量化矩阵生成公式）
  - `dct_select.rs`：`TransformType::Dct8` 参数
- **帧头与 Section 容器**：`C:\Users\Henrygongzy\.cargo\registry\src\rsproxy.cn-e3de039b2554c837\jxl-frame-0.12.1\src\`
  - `header.rs`：`FrameHeader`（`encoding = VarDct` 时的 `x_qm_scale` / `b_qm_scale` 等条件字段）
  - `data/toc.rs`：`Toc::parse`（单 entry `All` vs 多 entry `LfGlobal -> LfGroup* -> HfGlobal -> PassGroup*`）
  - `data/lf_global.rs`：`LfGlobal`、`LfGlobalVarDct`、`GlobalModular`
  - `data/lf_group.rs`：`LfGroup`
  - `data/hf_global.rs`：`HfGlobal`（注意第 73 行 `num_hf_presets` 的比特宽度！）
  - `data/pass_group.rs`：`decode_pass_group`（注意第 88 行 LF 通道顺序 `[1, 0, 2]`！）
- **色彩空间 XYB 参照**：`C:\Users\Henrygongzy\.cargo\registry\src\rsproxy.cn-e3de039b2554c837\jxl-color-0.10.2\src\`
  - `xyb.rs`：XYB 逆变换公式及偏置（编码端必须严格为其数学逆）
  - `header.rs`：`OpsinInverseMatrix` 默认常量
- **熵编码与置换**：`C:\Users\Henrygongzy\.cargo\registry\src\rsproxy.cn-e3de039b2554c837\jxl-coding-0.6.0\src\`
  - `prefix.rs`：`Histogram::parse`
  - `lib.rs`：`Decoder::parse`、`read_clusters`
- **Adobe DNG SDK 质量曲线参考**：
  - `vendor/extracted/dng_sdk_1_7_1/dng_sdk/source/dng_jxl.cpp`（`JXLQualityToDistance`，约第 3329 行）

### 0.2 仓库中已有可复用组件（禁止重写轮子）

- `crates/dng-jxl/src/encode/bitwriter.rs`
  - `BitWriter`（LSB-first bit 写入）、`write_u32_spec`、`zero_pad_to_byte`、`zigzag`。
- `crates/dng-jxl/src/encode/entropy.rs`
  - `IntegerConfig`、`encode_uint`、`write_entropy_config`、`write_token`、`write_uniform_prefix_histogram`。
  - **重要限制**：当前 `write_uniform_prefix_histogram` 断言 `alphabet_size <= 64`（仅用于单码长 Brotli 前缀码）。在 Phase 3–4 务必通过选择合适的 `IntegerConfig`（如 `split_exponent = 3` 或 `4`）让字母表大小保持在 `<= 64`；到 Phase 5 再扩展为通用 Huffman 前缀码以支持更高压缩率。
- `crates/dng-jxl/src/encode/modular.rs`
  - `write_ma_config`、`write_modular_header`、`write_residuals`、`write_full_stream`、`scan_max_residual`。
  - **关键技巧**：`write_residuals` 支持传入异构尺寸的多个平面（`dims: &[(u32, u32)]`），因此 `LfGroup` 中的 **LF 图像 3 通道** 与 **HfMetadata 4 通道** 都可直接复用它写出！
- `crates/dng-jxl/src/encode/headers.rs` & `crates/dng-jxl/src/encode/frame.rs`
  - 负责文件头、图像元数据、帧头与 TOC。

---

## 1. 最小可行子集锁定（MVP Spec Lock，防踩坑核心）

在整个 Phase 1–4 阶段，新 Agent **必须**把 VarDCT 编码策略锁死在下列最小子集内，**禁止私自开启未列出的特性**：

1. **变换块尺寸**：全图统一固定 **`8×8` DCT (`TransformType::Dct8`)**。
   - 不实现 `DCT16x16`、`DCT32x32`、`DCT2x2`、`DCT4x4`、`AFV`、`Hornuss` 或自适应块选择。
2. **默认标志位一律选 `all_default = true` / 最小配置**：
   - `ImageMetadata`：`xyb_encoded = true`、`default_m = true`（使用默认 `OpsinInverseMatrix`）、`ColourEncoding::Srgb`（或 `RgbLinear` 先统一转到线性 RGB 再转 XYB）。
   - `FrameHeader`：`encoding = VarDct (0)`、`flags = 0`、`do_ycbcr = false`、`upsampling = 1`、`group_size_shift = 1`（每 group `256×256`）、`passes.num_passes = 1`、`restoration_filter` 关闭（`gab = false, epf = 0`）。
   - `LfChannelDequantization`：`all_default = true`（1 bit `1`）。
   - `HfBlockContext`：`all_default = true`（1 bit `1`，固定 `num_block_clusters = 15`）。
   - `LfChannelCorrelation`：`all_default = true`（1 bit `1`；若需更稳健也可先试默认 `84 / 0.0 / 1.0` 并令 `x_from_y` / `b_from_y` 全写 `0`）。
   - `DequantMatrices`：`all_default = true`（1 bit `1`，使用内置标准 `Dct8` 量化矩阵）。
   - `HfPass`：`used_orders = 0`（写 `U32(0x5F, 0x13, 0x00, U(13))` 的 selector `2`，即 `0b10` 2 bits，直接启用默认 `NATURAL_ORDER`，零置换树开销！）。
3. **色彩与通道分支边界**：
   - `quality >= 100.0`：**完全保留原有 Modular 无损路径**（零改动）。
   - `quality < 100.0`：
     - `channels == 3 || channels == 4`：走 XYB VarDCT（`channels == 4` 时第 4 通道 Alpha 作为 ExtraChannel 走 Modular，或者 Phase 6 再合入）。
     - `channels == 1`（灰度）：可先保留原量化 Modular 或在编码前扩为 3 通道 / 后期单独支持；Phase 1–5 聚焦 RGB 3 通道。
4. **高频踩坑提示（对照 `jxl-oxide` 已确认的细节）**：
   - **坑 1（`HfGlobal::num_hf_presets` 编码方式）**：在 `hf_global.rs:73-74`，它**不是** `U32`，而是读取 `num_groups.next_power_of_two().trailing_zeros()` 个比特（即 `num_groups == 1` 时为 **0 bit**，`num_groups == 2` 时为 1 bit），值为 `num_hf_presets - 1`（写 `0` 即 `num_hf_presets = 1`）。
   - **坑 2（单 group 时的 TOC 与流结构）**：当 `num_groups == 1 && num_passes == 1`（图像 `<= 256×256`）时，`Toc` 只有 **1 个 entry (`TocGroupKind::All`)**。这意味着 `LfGlobal`、`LfGroup(0)`、`HfGlobal`、`PassGroup(0,0)` 必须写入**同一个 `BitWriter` 里且中间不补零对齐字节**！只有当 `num_groups > 1` 时，才拆成 `1 + num_lf_groups + 1 + num_groups` 个独立字节对齐 section。
   - **坑 3（`LfCoeff` 的通道顺序）**：在 `lf.rs:158` 和 `pass_group.rs:88`，VarDCT LF 图像按 **`[Y, X, B]`（索引 `[1, 0, 2]`）** 存储，而不是 `[X, Y, B]`！必须严格把 Y 放 channel 0、X 放 channel 1、B 放 channel 2。
   - **坑 4（`HfPass::hf_dist` 分布数量）**：总分布数为 `495 * num_hf_presets * hf_block_ctx.num_block_clusters`（当 `HfBlockContext` 用 `all_default = true` 且 `num_hf_presets = 1` 时为 `495 * 1 * 15 = 7425`）。复用 `entropy::write_entropy_config(w, 7425, ...)` 时，`simple = 1` + `nbits = 0` 只需 3 bits 即可让全部 7425 个分布共享 cluster 0。
   - **坑 5（JXL 2D DCT 的归一化尺度与矩阵方向）**：JXL 的 `DCT8x8` 缩放系数及行列顺序与 `libjpeg` 略有差异，**必须直接对照 `jxl-vardct-0.10.1` 的 `idct2d` 验证严格互逆，不能套用网上找的普通 JPEG DCT 公式**。

---

## 2. 分阶段详细执行计划

### Phase 0：只读核对清单（写任何代码前先完成）

- **目标**：确认每个参照文件的确切行号与数值常量，不修改任何代码。
- **操作**：
  1. 读取 `jxl-color-0.10.2/src/xyb.rs`、`header.rs`，记录默认 `opsin_bias`、`OpsinInverseMatrix` 与 `intensity_target`（通常为 `255.0`）的精确值。
  2. 读取 `jxl-vardct-0.10.1/src/hf_coeff.rs`、`dct_select.rs`、`dequant.rs`、`lf.rs`，记录：
     - `DCT8x8` 缩放系数与 `NATURAL_ORDER` 排列。
     - `Dct8` 默认量化矩阵生成方式。
     - `nonzeros` 预测值算法与 AC 系数 context 编号公式（`0..495`）。
  3. 跑一次基线测试确认环境健康：`cargo test -p dng-jxl`。

---

### Phase 1：纯数学核——XYB 色彩正变换 + 8×8 正向 DCT（独立单测，零码流代码）

- **目标**：把数值计算完全做对，确保正逆变换误差 `< 1e-4`。
- **改动文件**：
  - 新建 `crates/dng-jxl/src/encode/color_xyb.rs`
  - 新建 `crates/dng-jxl/src/encode/dct8x8.rs`
  - 编辑 `crates/dng-jxl/src/encode/mod.rs`（仅添加模块导出）
- **实现要求**：
  1. `color_xyb.rs`：
     - 实现 `srgb_to_linear(f32) -> f32`、`linear_to_srgb(f32) -> f32`（用于测试对比）。
     - 按 `jxl-color-0.10.2/src/xyb.rs` 的精确逆过程实现 `linear_rgb_to_xyb(r: f32, g: f32, b: f32) -> [f32; 3]`（注意 `intensity_target` 默认 `255.0` 时 `itscale = 1.0`；前向先用 `OpsinAbsorbance` 矩阵 + 立方根 `cbrt` 减 `cbrt(ob)` 再做 `(L-M)/2, (L+M)/2, S` 变换，并在模块测试中对照 `xyb.rs` 的 `run_generic` 校验精确互逆）。
  2. `dct8x8.rs`：
     - 实现 `fdct8x8(block: &[f32; 64]) -> [f32; 64]`（与 `jxl-vardct` IDCT 严格互逆）。
     - 在模块内写一个测试专用 `idct8x8_ref`（直接照搬 `jxl-vardct` / `jxl-render` 的 8×8 IDCT 实现）。
- **验收标准（进入 Phase 2 前必须 100% 通过）**：
  - `cargo test -p dng-jxl` 新增通过以下纯数学单测：
    - `xyb_roundtrip_matches_jxl_color_inverse`：测试黑/白/灰/纯红绿蓝/随机 RGB 值，正转再经 `xyb.rs` 逆公式恢复后最大误差 `< 1e-4`。
    - `dct8x8_roundtrip_matches_idct`：测试全常数块（检查 DC 值及其余 63 项接近 0）、单位脉冲、高频棋盘格、随机 8×8 块，正转+逆转误差 `< 1e-5`。

---

### Phase 2：`ImageMetadata`（`xyb_encoded`）+ `FrameHeader`（`VarDct`）写头

- **目标**：让 `jxl-oxide` 的 `ImageHeader` 和 `FrameHeader` 解析器能无错解析 VarDCT 帧头。
- **改动文件**：
  - `crates/dng-jxl/src/encode/headers.rs`
  - `crates/dng-jxl/src/encode/frame.rs`
- **实现要求**：
  1. 在 `headers.rs` 新增 `write_image_metadata_vardct(w, bit_depth, alpha, colour)`：
     - `xyb_encoded = true`（`1` bit）。
     - 当 `colour == ColourSpec::Srgb` 时同样可正确写出；注意 `default_m = true`（1 bit `1`），保证 `jxl-color` 使用默认 `OpsinInverseMatrix` 与 `opsin_bias`。
  2. 对照 `jxl-frame-0.12.1/src/header.rs` 的 `FrameHeader::parse`，在 `frame.rs` 新增 `write_frame_header_vardct(w, alpha)`：
     - `encoding = 0` (`VarDct`)
     - 注意写入 `x_qm_scale`（3 bits，默认值 `3` 或对照 `FrameHeader`）和 `b_qm_scale`（3 bits，默认值 `2`）——仅当 `!all_default && xyb_encoded && encoding == VarDct` 时存在！
     - `restoration_filter` 关闭（`all_default = false`, `gab = false`, `epf = 0`, `extensions = 0`）。
- **验收标准**：
  - 在测试中使用 `jxl-frame` / `jxl-image` 直接 parse（或者配合 `jxl_image_info`），断言解析出的宽高、`xyb_encoded == true`、`encoding == VarDct`、零 extra bit 错位。

---

### Phase 3：纯 DC 低频闭环（AC 全为 0，打通 `LfGlobal` + `LfGroup` + `HfMetadata` + 占位 `HfGlobal`/`PassGroup`）

- **目标**：先只编 DC（每个 8×8 块的平均值），让全图 63 个 AC 系数全为 0，用 `crate::decode_jxl` 验证解码成功且图像呈准确的 8×8 块均值（纯色图无误差）！
- **改动文件**：
  - 新建 `crates/dng-jxl/src/encode/vardct.rs`
- **实现要求**：
  1. 先专注单 group 尺寸（`width <= 256 && height <= 256`），按 JXL `TocGroupKind::All` 将以下 4 段连续写入同一个 `BitWriter`（**内部段与段之间不要调用 `zero_pad_to_byte`**！）：
     - **段 A：`LfGlobal`**（对照 `jxl-frame/src/data/lf_global.rs`）：
       1. `LfChannelDequantization`：`1` bit (`all_default = true`)。
       2. `Quantizer`：`global_scale`（使用合适的 quantization scale）、`quant_lf`（selector `0` -> `16`，或对照 `lf.rs:21-22`）。
       3. `HfBlockContext`：`1` bit (`all_default = true`，固定 `num_block_clusters = 15`)。
       4. `LfChannelCorrelation`：`1` bit (`all_default = true`)。
       5. `GlobalModular`：写出一个最简 `MaConfig`（供后续 `LfCoeff` 与 `HfMetadata` 共享 `global_ma_config`！）+ 空 `ModularHeader`（仅含 `use_global_tree=true`, `wp default=true`, `nb_transforms=0`）。*注意：在全局 tree 中写出梯度预测器（可复用 `modular::write_ma_config`），并将 `alphabet` 设为能覆盖 LF DC 与 `HfMetadata` 残差的值（`<= 64`）。*
     - **段 B：`LfGroup(0)`**（对照 `jxl-frame/src/data/lf_group.rs` 与 `jxl-vardct/src/lf.rs`, `hf_metadata.rs`）：
       1. `LfCoeff`：`extra_precision = 0`（2 bits `0`）+ 调用 `modular::write_modular_header` 与 `modular::write_residuals` 写入 `[Y, X, B]` 顺序（**通道 0=Y, 1=X, 2=B**！）的量化 LF DC 图（尺寸 `(width.div_ceil(8), height.div_ceil(8))`）。
       2. `HfMetadata`：
          - `nb_blocks`：写 `(bw * bh).next_power_of_two().trailing_zeros()` bits，值为 `bw * bh - 1`（因为每个块都是 1×1 个 8×8 `Dct8` 块，共 `bw * bh` 块）。
          - 复用 `modular::write_modular_header` + `modular::write_residuals` 写出 4 个平面：
            - Plane 0 (`x_from_y`, `(width.div_ceil(64), height.div_ceil(64))`)：全 `0`。
            - Plane 1 (`b_from_y`, `(width.div_ceil(64), height.div_ceil(64))`)：全 `0`。
            - Plane 2 (`block_info_raw`, `(bw * bh, 2)`)：第 0 行全写 `0`（`Dct8`），第 1 行全写 `hf_mul`（例如全 `1`）。
            - Plane 3 (`sharpness`, `(bw, bh)`)：全 `0`。
     - **段 C：`HfGlobal`**（对照 `jxl-frame/src/data/hf_global.rs` 与 `jxl-vardct/src/hf_pass.rs`）：
       1. `DequantMatrices`：`1` bit (`all_default = true`)。
       2. `num_hf_presets`：`num_groups == 1` 时为 0 bits（自动得 `1`）。
       3. `HfPass`：
          - `used_orders = 0`：写 selector `2`（`0b10`，2 bits）。
          - `hf_dist`：`write_entropy_config(w, 495 * 1 * 15, alphabet, &AC_INT_CONFIG)`（Phase 3 时所有 `nonzeros` 均为 0，只要 `alphabet = 8` 即可！）。
     - **段 D：`PassGroup(0, 0)`**（对照 `jxl-vardct/src/hf_coeff.rs`）：
       - 按行优先遍历全部 `bw * bh` 个 8×8 块，每个块的 `Y`、`X`、`B`（注意 `hf_coeff.rs` 里通道遍历顺序！）写出 `nonzeros = 0` token，无 AC 系数。
- **验收标准**：
  - 编写测试：输入 `16×16` 纯常量图（例如全像素 `(120, 180, 60)`），经 Phase 3 VarDCT 编码后调用 `crate::decode_jxl`：
    - 解码不报错！
    - 解码像素与原始纯色最大差 `< 3`（纯量化误差范围内）。
  - 输入 `64×64` 渐变图，解码不报错，呈现预期 `8×8` 分块均值效果。

---

### Phase 4：接入 8×8 DCT 量化与 AC 系数写出（先保持均匀前缀码）

- **目标**：在 Phase 3 已验证的框架上，填入真实的 63 个高频 AC 系数，使细节纹理得以还原。
- **改动文件**：`crates/dng-jxl/src/encode/vardct.rs`。
- **实现要求**：
  1. 从 `jxl-vardct-0.10.1/src/dequant.rs` 提取默认 `Dct8` 的量化权重表 `q_table[3][64]`，按 `global_scale` 和 `hf_mul` 算出每个系数的真实量化步长，对 `fdct8x8` 输出的 `ac[1..64]` 做 `round(coeff / step)` 量化（注意系数除以或乘以的符号/尺度必须与 `jxl-vardct` 解量化公式互逆！）。
  2. 对照 `jxl-vardct-0.10.1/src/hf_coeff.rs`：
     - **务必逐行核对**每个 8×8 块内的处理顺序（是逐块 `for y { for x { for c in [Y, X, B] } }` 还是逐通道？`hf_coeff.rs` 是真理！）。
     - 计算每个通道块的 `nonzeros` 个数（即按 Z 字顺序最后一个非零之前有多少个非零系数，注意 `jxl-vardct` `nonzeros` 计数规则与 pred 计算方式：基于左块和上块 `nonzeros` 均值！）。
     - 按自然顺序 `NATURAL_ORDER[1..64]` 逐个写入 AC 系数的 `pack_signed(val)`（`zigzag`）token，直到写满 `nonzeros` 个非零系数即停止该块该通道的编码！
  3. 确保 `AC_INT_CONFIG` 的 `split_exponent`（如 `IntegerConfig::simple(4)` 或 `simple(5)`）能覆盖最大 AC zigzag token 且使 `alphabet_size <= 64`（若单图极端 AC 极大，可将字母表计算上限 clamp 或在 `split_exponent = 5` 下覆盖到 `2^16` 也仅需 `32 + 12 = 44 <= 64` 个符号！）。
- **验收标准**：
  - 对 `16×16`、`64×64`、`256×256` 棋盘格、对角渐变、高频正弦波图像调用 VarDCT 编码并用 `crate::decode_jxl` 解码：
    - 重建图 MAE 比 Phase 3 显著大幅下降（`quality = 85` 时对 `gradient_u8` MAE 应 `< 4.0`）。
    - 验证单调性：`quality = 90` 的重构误差 `<` `quality = 50` 的重构误差。

---

### Phase 5：通用直方图 & Huffman 前缀码（实现高压缩率）

- **目标**：把 `entropy.rs` 从"固定均匀等长前缀码"升级为"基于实际频次统计的 Canonical Huffman 前缀码"，让 `quality < 100` 的 VarDCT 输出体积**显著小于** `quality = 100` 的无损 Modular。
- **改动文件**：`crates/dng-jxl/src/encode/entropy.rs`、`crates/dng-jxl/src/encode/vardct.rs`。
- **实现要求**：
  1. **强烈建议先不修改 `write_uniform_prefix_histogram` 的原有行为**，新增独立函数（如 `HistogramStats`、`build_code_lengths`、`write_huffman_config_and_histogram`、`write_huffman_token`）。
  2. 两遍编码模式（Two-pass）：
     - Pass 1（收集阶段）：遍历所有待编码 token，只统计 `(token, rest, rest_bits)` 中 `token` 在各 cluster 的出现频次 `freqs[sym]`。
     - 计算限制最大码长 `<= 15` 的规范 Huffman 码长（可用简单可靠的 Package-Merge 或基于权重的安全深度限制算法；注意非零码长必须满足 Kraft 和 $\sum 2^{-L_i} = 1$，恰好 1 个非零符号时必须走 `count == 1` 的单符号路径！）。
     - 按 `jxl-coding-0.6.0/src/prefix.rs` 的 `Histogram::parse` 格式写入：
       - 二级 code-length-code（可支持 0..15 及 RLE 0/重复码 `16`/`17`，或最简版直接用有效码长覆盖写完所有非零符号），再将每个符号按 **LSB-first bit-reversed canonical code**（即 `reverse_bits(code, len)`）写出。
  3. Pass 2（写入阶段）：回放 token 列表写出真实变长码 + `rest` extra bits。
- **验收标准**：
  - **必须先做独立单元闭环**：在 `entropy.rs` 测试直接写入 5000 个偏态分布随机整数（如几何分布/Zipf 分布），直接调用 `jxl_coding::Decoder::parse` + `read_uint` 验证 **5000/5000 全量精确还原**，通过后再接到 `vardct.rs`！
  - 在 `vardct.rs` 接入后，验证 `256×256` 平滑渐变或自然纹理图在 `quality = 75` 下，VarDCT 字节数明显小于同图 `quality = 100` 无损 Modular。

---

### Phase 6：多 Group（`> 256×256`）、非 8 倍数边缘对齐、Alpha、质量曲线与全仓回归

- **目标**：完善所有边界条件并接入 `crates/dng-jxl/src/encode/mod.rs` 正式路径。
- **改动文件**：
  - `crates/dng-jxl/src/encode/mod.rs`
  - `crates/dng-jxl/src/tests.rs`
  - `crates/dng-jxl/PORTING_NOTES.md`
- **实现要求**：
  1. **非 8 的倍数宽高（如 `13×17`、`300×200`）**：
     - 对图像右下边界按边缘像素重复填充到 `padded_w = width.next_multiple_of(8)`、`padded_h = height.next_multiple_of(8)`，再切分 `8×8` 块、LF `2048×2048` group、`256×256` pass group。
  2. **多 Group TOC（`num_groups > 1`）**：
     - 按 `toc.rs` 顺序生成独立字节 section：`LfGlobal`、`LfGroup(0..num_lf_groups)`、`HfGlobal`、`PassGroup(0..num_groups)`。
     - 注意检查 `HfGlobal` 的 `num_hf_presets` 比特数（`ceil(log2(num_groups))` bits，写 `0`）以及各 `LfGroup` 共享的 `global_ma_config`!
  3. **Alpha（`channels == 4`）与输入深度（`8/16/32`）**：
     - 8/16-bit 整数归一到 `[0.0, 1.0]` 后走 XYB VarDCT；32-bit float 直接传入 `linear_rgb_to_xyb`（并在 `ImageMetadata` 中用对应 `BitDepthSpec`）。
     - 若有 Alpha 通道（`channels == 4`），Alpha 作为 1 个 extra channel 在 `GlobalModular`（或按 group 切分写入 Modular extra channel 流）写出，RGB 3 通道走 VarDCT。
  4. **质量映射与路由切换**：
     - 参考 `dng_jxl.cpp:3329` 的 `JXLQualityToDistance` 将 `opts.quality < 100.0` 映射为 JXL `distance` 与 `global_scale`。
     - `opts.quality >= 100.0` 继续走原无损 Modular。
- **验收标准（全量命令必须全部零警告零失败）**：
  - `cargo test -p dng-jxl`（补全非 8 倍数、多 group `300×300`、8/16/32-bit、RGB/RGBA、BMFF 容器 `exif/xmp/icc` 下的 VarDCT 往返测试，且与旧 `lossy_quality_produces_smaller_or_equal_and_approximate` 断言压缩体积减小）。
  - `cargo test -p dng-sdk`（确认 DNG / TIFF Lossy JXL 测试全部无回归）。
  - `cargo clippy --workspace --all-targets -- -D warnings`
  - `cargo check --target wasm32-unknown-unknown -p dng-sdk --lib --examples`

---

## 3. 给执行 Agent 的约束模板（启动新对话时直接附带）

> 请读取 `crates/dng-jxl/VARDCT_ENCODE_PLAN.md` 并严格从 **Phase X** 开始执行：
> - 每次写比特前先读取本机 `jxl-vardct-0.10.1` / `jxl-frame-0.12.1` / `jxl-color-0.10.2` / `jxl-coding-0.6.0` 源码核对读取顺序，注释标明来源文件与行号；
> - 严格遵守第 1 节的 MVP 子集锁死（固定 8×8 DCT、关闭滤波、使用默认矩阵/上下文表、Phase 3–4 先用固定前缀码）；
> - 严禁改动 `quality >= 100.0` 无损路径与公共 API 签名；
> - 本次只完成当前 Phase 及对应单测并通过 `cargo test -p dng-jxl`，验证无误后再继续下一个 Phase。
