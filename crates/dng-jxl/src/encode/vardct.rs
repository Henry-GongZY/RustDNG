//! VarDCT (frequency-domain lossy) frame writer.
//!
//! MVP subset (see VARDCT_ENCODE_PLAN.md §1): fixed 8x8 DCT blocks, all
//! default dequantization/context bundles, filters disabled, adaptive LF
//! smoothing skipped via frame flag, single-pass.
//!
//! Bit layout per section mirrors the `jxl-oxide` readers this output is
//! validated against:
//! - `LfGlobal`:  jxl-frame-0.12.1/src/data/lf_global.rs:51-167
//!   (`LfChannelDequantization` -> `LfGlobalVarDct`{Quantizer, HfBlockContext,
//!   LfChannelCorrelation} -> `GlobalModular`).
//!   NOTE: for a VarDCT frame without extra channels, `GlobalModular` reads
//!   only the ma-config bool + MaConfig — `Modular::parse` with zero
//!   channels consumes no bits at all (jxl-modular-0.10.0/src/lib.rs:43-46),
//!   so no ModularHeader is written here.
//! - `LfGroup`:   jxl-frame-0.12.1/src/data/lf_group.rs:35-129:
//!   `LfCoeff` (extra_precision + modular [Y, X, B] — channel order per
//!   jxl-vardct-0.10.1/src/lf.rs:158) then `HfMetadata` (nb_blocks + modular
//!   [x_from_y, b_from_y, block_info_raw, sharpness] — hf_metadata.rs:82-104).
//! - `HfGlobal`:  jxl-frame-0.12.1/src/data/hf_global.rs:54-86:
//!   `DequantMatrixSet` (all_default) -> `num_hf_presets`
//!   (`num_groups.next_power_of_two().trailing_zeros()` bits — 0 bits for a
//!   single group) -> `HfPass` (`used_orders` U32 selector 2 -> 0, no
//!   permutation tree, then the 495*presets*clusters entropy config).
//! - `PassGroup`: jxl-vardct-0.10.1/src/hf_coeff.rs:23-257. Per block in
//!   raster order, channels processed as [Y, X, B] (`hf_coeff.rs:144`).
//!
//! Chroma-from-luma (jxl-render-0.11.3/src/vardct/mod.rs:538-597): with the
//! all-default `LfChannelCorrelation` and zero `x_from_y`/`b_from_y` grids,
//! `kx = 0` and `kb = 1.0`, i.e. the decoder computes `B += Y` on both the
//! LF image and the HF coefficient grid. The encoder therefore subtracts
//! the (reconstructed) Y from B before quantization.
//!
//! LF dequantization (jxl-render vardct/mod.rs:381-406 `copy_lf_dequant`,
//! call sites util.rs:278-296): `value = q * m_lf * 512 / (global_scale *
//! quant_lf)` with `m_x_lf = 1/32`, `m_y_lf = 1/4`, `m_b_lf = 1/2` (default
//! `LfChannelDequantization`, jxl-vardct lf.rs:11-16).

use super::bitwriter::{write_u32_spec, BitWriter};
use super::color_xyb;
use super::entropy::{encode_uint, IntegerConfig};
use super::frame;
use super::headers::{
    write_image_metadata_vardct, write_signature, write_size_header, BitDepthSpec, ColourSpec,
};
use super::modular;
use crate::{JxlError, JxlImage};

/// Quantizer bundle specs (jxl-vardct-0.10.1/src/lf.rs:19-23).
const GLOBAL_SCALE_U32: [(u32, usize); 4] = [(1, 11), (2049, 11), (4097, 12), (8193, 16)];
const QUANT_LF_U32: [(u32, usize); 4] = [(16, 0), (1, 5), (1, 8), (1, 16)];

/// HF coefficient token config. `split_exponent = 5` (split = 32): any i32
/// zigzag token (up to 2^31) maps to token <= 58, so the uniform prefix-code
/// alphabet never exceeds 64 symbols (plan §Phase 4 item 3).
const AC_INT_CONFIG: IntegerConfig = IntegerConfig::simple(5);

/// Number of entropy distributions in `HfPass::hf_dist`:
/// `495 * num_hf_presets * num_block_clusters` with the all-default
/// `HfBlockContext` (15 clusters) and a single preset
/// (jxl-vardct hf_pass.rs:66-69, hf_coeff.rs:75).
const HF_DIST_COUNT: u32 = 495 * 15;

/// `DCT8_NATURAL_ORDER` for (8, 8) blocks — const port of
/// `jxl-vardct-0.10.1/src/hf_pass.rs:156-196` `const_compute_natural_order`
/// (`BLOCK_SIZES[0]`). Entry 0 is the DC position `(0, 0)`; the decoder
/// places scanned entry `(e0, e1)` at coefficient-grid row `e0`, column
/// `e1` (the `need_transpose` swap, dct_select.rs:142-154 + hf_coeff.rs
/// :231-236), which for the raster layout `row = vertical frequency v,
/// column = horizontal frequency u` is exactly `(v, u) = (e0, e1)`.
const DCT8_NATURAL_ORDER: [(u16, u16); 64] = {
    let (bw, bh) = (8usize, 8usize);
    let y_scale = bw / bh; // 1
    let lbw = bw / 8; // 1
    let lbh = bh / 8; // 1
    let mut ret = [(0u16, 0u16); 64];
    let mut idx = 0usize;
    while idx < lbw * lbh {
        let x = idx % lbw;
        let y = idx / lbw;
        ret[idx] = (x as u16, y as u16);
        idx += 1;
    }
    let mut dist = 1usize;
    while dist < 2 * bw {
        let margin = dist.saturating_sub(bw);
        let mut order = margin;
        while order < dist - margin {
            let (x, y) = if dist % 2 == 1 {
                (order, dist - 1 - order)
            } else {
                (dist - 1 - order, order)
            };
            order += 1;
            if x < lbw && y < lbw {
                continue;
            }
            if y % y_scale != 0 {
                continue;
            }
            ret[idx] = (x as u16, (y / y_scale) as u16);
            idx += 1;
        }
        dist += 1;
    }
    ret
};

/// Raster index (`v * 8 + u`) of AC scan position `p` (0..63).
#[inline]
fn scan_raster_index(p: usize) -> usize {
    let (e0, e1) = DCT8_NATURAL_ORDER[p + 1];
    e0 as usize * 8 + e1 as usize
    // NOTE: verified empirically against jxl-oxide — the scanned entry
    // (e0, e1) lands at coefficient-grid buffer index e0*8 + e1
    // (hf_coeff.rs:230-241 swaps dx/dy for Dct8, and jxl-grid's
    // `get(x, y) = buf[y * width + x]`).
}

/// Geometric band interpolation (`jxl-vardct dequant.rs:162-179`).
fn interpolate_band(pos: f32, max: f32, bands: &[f32]) -> f32 {
    let scaled_pos = pos * (bands.len() - 1) as f32 / max;
    let scaled_index = scaled_pos as usize;
    let frac = scaled_pos - scaled_index as f32;
    let a = bands[scaled_index];
    let b = bands[scaled_index + 1];
    a * (b / a).powf(frac)
}

/// Default Dct8 quantization weights for one channel
/// (`jxl-vardct dequant.rs:189-218` `dct_quant_weights` + the `need_recip`
/// reciprocal pass at dequant.rs:388-392). Output is raster-order
/// `1 / weight` with `weight(y, x) = f(distance(y/7, x/7))`; the matrix is
/// symmetric, so the decoder's transposed lookup
/// (`dequant_hf_varblock_grouped` uses `get_transposed` for Dct8,
/// jxl-render vardct/mod.rs:506-514) selects identical values.
fn dct8_dequant_weights(params: &[f32; 6]) -> [f32; 64] {
    // bands[i] = bands[i-1] * mult(params[i]), mult(x) = x > 0 ? 1+x :
    // 1/(1-x) (dequant.rs:190-204, 181-187).
    let mut bands = [0.0f32; 6];
    bands[0] = params[0];
    for i in 1..6 {
        let p = params[i];
        let mult = if p > 0.0 { 1.0 + p } else { 1.0 / (1.0 - p) };
        bands[i] = bands[i - 1] * mult;
    }
    let mut out = [0.0f32; 64];
    for y in 0..8u32 {
        for x in 0..8u32 {
            let dx = x as f32 / 7.0;
            let dy = y as f32 / 7.0;
            let distance = (dx * dx + dy * dy).sqrt();
            let weight = interpolate_band(distance, std::f32::consts::SQRT_2 + 1e-6, &bands);
            out[(y * 8 + x) as usize] = 1.0 / weight;
        }
    }
    out
}

/// Default Dct8 dequant-matrix parameters per VarDCT channel [X, Y, B]
/// (`jxl-vardct dequant.rs:80-84`: the `Dct` param lists in declaration
/// order map to channels 0/1/2 = X/Y/B).
const DCT8_PARAMS: [[f32; 6]; 3] = [
    [3150.0, 0.0, -0.4, -0.4, -0.4, -2.0],
    [560.0, 0.0, -0.3, -0.3, -0.3, -0.3],
    [512.0, -2.0, -1.0, 0.0, -1.0, -2.0],
];

/// Dct8 dequantization matrices scaled by `scale` (weights multiplied),
/// per VarDCT channel [X, Y, B].
///
/// Mirrors the decoder's parameter pipeline exactly: every parameter is
/// quantized to f16 (`read_f16_as_f32`, dequant.rs:462-476), the first
/// parameter of each channel is multiplied by 64 on the decoder side (so
/// the encoder writes `p0 / 64`), and the bands chain via `mult` before
/// the reciprocal pass (dequant.rs:190-218, 388-392).
fn scaled_dct8_matrices(scale: [f32; 3]) -> [[f32; 64]; 3] {
    let f16 = |x: f32| half::f16::from_f32(x).to_f32();
    let mut out = [[0.0f32; 64]; 3];
    for (ch, params) in DCT8_PARAMS.iter().enumerate() {
        let mut eff = *params;
        for p in eff.iter_mut().skip(1) {
            *p = f16(*p);
        }
        // Decoder: read f16(p0 / 64), then multiply by 64.
        eff[0] = f16(eff[0] * scale[ch] / 64.0) * 64.0;
        out[ch] = dct8_dequant_weights(&eff);
    }
    out
}

/// Write the DequantMatrixSet bundle for the scaled Dct8 matrices:
/// `all_default = false`, entry 0 (Dct8) as encoding mode 6 with the
/// scaled parameters, remaining entries as mode 0 (defaults, no further
/// bits) (jxl-vardct dequant.rs:441-574, 595-618).
fn write_dequant_matrix_set(w: &mut BitWriter, scale: [f32; 3]) {
    w.write_bits(0, 1); // all_default = false
    let f16_bits = |x: f32| half::f16::from_f32(x).to_bits() as u64;
    // All 17 DCT_SELECT_LIST entries are parsed (dequant.rs:595-618);
    // entry 0 is Dct8.
    for idx in 0..17 {
        if idx == 0 {
            w.write_bits(6, 3); // encoding mode 6: Dct(read_dct_params)
            w.write_bits(5, 4); // num_params - 1 (6 params)
            for (ch, ch_params) in DCT8_PARAMS.iter().enumerate() {
                let mut eff = *ch_params;
                for p in eff.iter_mut().skip(1) {
                    *p = half::f16::from_f32(*p).to_f32();
                }
                eff[0] = half::f16::from_f32(eff[0] * scale[ch] / 64.0).to_f32();
                for p in eff {
                    w.write_bits(f16_bits(p), 16);
                }
            }
        } else {
            w.write_bits(0, 3); // encoding mode 0: default params
        }
    }
}

/// Decoder-side single-coefficient dequantization, mirroring
/// `jxl-render vardct/mod.rs:516-531`: `|q| <= 1` scales by the channel
/// quant bias, `|q| > 1` subtracts `quant_bias_numerator / q`, then
/// multiplies the dequant matrix element and the `mul` factor.
fn dequantize_coefficient(q: i32, m: f32, mul: f32, bias: f32, numerator: f32) -> f32 {
    if q == 0 {
        return 0.0;
    }
    let qf = q as f32;
    let base = if qf.abs() <= 1.0 {
        qf * bias
    } else {
        qf - numerator / qf
    };
    base * m * mul
}

/// Quantize one coefficient to the integer whose decoder-side
/// reconstruction (`dequantize_coefficient`) is closest to `target`.
fn quantize_coefficient(target: f32, m: f32, mul: f32, bias: f32, numerator: f32) -> i32 {
    let a = target.abs();
    if a == 0.0 || !a.is_finite() {
        return 0;
    }
    let step = m * mul;
    let k_est = a / step;
    // deq(k) = k - numerator/k ~ k for large k, so search a small window
    // around the estimate; the bias step makes |q| = 1 special.
    let lo = ((k_est.floor() as i64) - 2).max(0);
    let hi = ((k_est.ceil() as i64) + 2).min(i32::MAX as i64);
    let mut best_k = 0i64;
    let mut best_err = f32::INFINITY;
    for k in lo..=hi {
        let kf = k as f32;
        let deq = if kf <= 1.0 {
            kf * bias
        } else {
            kf - numerator / kf
        } * step;
        let err = (deq - a).abs();
        if err < best_err {
            best_err = err;
            best_k = k;
        }
    }
    let q = best_k as i32;
    if target < 0.0 {
        -q
    } else {
        q
    }
}

/// Quality-derived VarDCT quantization parameters.
///
/// `distance` follows the DNG SDK curve (`dng_jxl.cpp:3329`
/// `JXLQualityToDistance`, table index = quality clamped to 1..13 on the
/// SDK's 1..13 scale). `global_scale` scales the all-default Dct8
/// dequantization matrices (larger = coarser HF steps:
/// `step = weight * global_scale / 65536 / qm_scale`), and `quant_lf`
/// sharpens the DC steps (`step = m_lf * 512 / (global_scale * quant_lf)`).
#[derive(Debug, Clone, Copy)]
pub struct VardctParams {
    pub distance: f32,
    pub global_scale: u32,
    pub quant_lf: u32,
    /// Dct8 dequant-matrix band scale per VarDCT channel [X, Y, B] (weights
    /// multiplied by this; steps divided by it). X/B default matrices are
    /// very low-pass and their errors are amplified up to ~60x through the
    /// inverse OpsinInverseMatrix rows, so their scales run ahead of Y's.
    pub matrix_scale: [f32; 3],
}

/// Map a 0..=100 quality to VarDCT quantization parameters.
///
/// Quality >= 100 never reaches this function (lossless modular path).
///
/// Scaling relations (jxl-render vardct/mod.rs:507-531):
/// - HF step per unit q: `step = (1 / weight) * 65536 / (global_scale *
///   qm_scale)` — larger `global_scale` or smaller dequant-matrix weights
///   mean finer quantization.
/// - LF (DC) step: `m_lf * 512 / (global_scale * quant_lf)`.
///
/// The all-default Dct8 matrices plus the U32-bounded `global_scale`
/// (max 73728) cannot reach the fineness high qualities need (XYB X/B
/// errors are amplified ~60x through the inverse OpsinInverseMatrix
/// rows), so — like libjxl — the Dct8 matrix is written as a CUSTOM
/// (encoding mode 6) parameter set whose first band weight is scaled by
/// `matrix_scale = MATRIX_SCALE_K / distance`, keeping `global_scale`
/// fixed at an operating point where every quality level is representable.
/// Steps then scale exactly linearly with distance.
pub fn vardct_params(quality: f32) -> VardctParams {
    // dng_jxl.cpp:3329 table (quality 1..13 -> distance).
    const DISTANCE_TABLE: [f32; 14] = [
        0.0, 8.0, 6.0, 5.0, 4.0, 3.0, 2.0, 1.6, 1.3, 1.0, 0.7, 0.4, 0.1, 0.0,
    ];
    let q01 = (quality / 100.0).clamp(0.001, 0.999) * 12.0 + 1.0; // 1..13
    let idx = q01.round() as usize;
    let distance = DISTANCE_TABLE[idx.min(13)].max(0.05);

    // Fixed HF operating point: Y k=1 step with the unscaled matrix would
    // be 65536 / (560 * 20000) ~ 0.00586 XYB units.
    const GLOBAL_SCALE: u32 = 20000;
    // Matrix weight scales: steps scale as 1/scale; calibrated so
    // distance 0.4 gives a Y k=1 step of ~0.0015 and finer X/B steps to
    // offset their linear-domain amplification.
    const MATRIX_SCALE_K: f32 = 1.5627;
    let matrix_scale = [
        MATRIX_SCALE_K * 4.0 / distance,
        MATRIX_SCALE_K / distance,
        MATRIX_SCALE_K * 3.0 / distance,
    ];
    // DC step = 128 / (20000 * 3) ~ 0.00213, independent of distance (DC
    // bits are cheap via the gradient predictor and DC errors are the most
    // visible).
    let quant_lf = 3;
    VardctParams {
        distance,
        global_scale: GLOBAL_SCALE,
        quant_lf,
        matrix_scale,
    }
}

/// VarDCT frame geometry: 256x256 pass groups over 2048x2048 LF groups
/// (group_dim = 128 << group_size_shift with the VarDct default
/// group_size_shift = 1 — jxl-frame header.rs:299-301).
pub(crate) struct VardctGeometry {
    pub width: u32,
    pub height: u32,
    pub padded_width: u32,
    pub padded_height: u32,
    /// Global block grid size (8x8 blocks over the padded dims).
    pub bw: u32,
    pub bh: u32,
    pub num_groups: u32,
    pub groups_per_row: u32,
    pub num_lf_groups: u32,
    pub lf_groups_per_row: u32,
}

pub(crate) fn vardct_geometry(width: u32, height: u32) -> Result<VardctGeometry, JxlError> {
    if width == 0 || height == 0 {
        return Err(JxlError::BadGeometry("empty image".into()));
    }
    let padded_width = width.next_multiple_of(8);
    let padded_height = height.next_multiple_of(8);
    Ok(VardctGeometry {
        width,
        height,
        padded_width,
        padded_height,
        bw: padded_width / 8,
        bh: padded_height / 8,
        num_groups: width.div_ceil(256) * height.div_ceil(256),
        groups_per_row: width.div_ceil(256),
        num_lf_groups: width.div_ceil(2048) * height.div_ceil(2048),
        lf_groups_per_row: width.div_ceil(2048),
    })
}

/// Extract interleaved samples as per-channel f32 planes (native domain:
/// sRGB-encoded for integer depths, linear for f32) and convert to XYB.
pub(crate) fn xyb_planes(img: &JxlImage, geom: &VardctGeometry) -> Result<[Vec<f32>; 3], JxlError> {
    if img.channels != 3 && img.channels != 4 {
        return Err(JxlError::Unsupported(format!(
            "VarDCT: channels = {} (RGB/RGBA only; gray uses the modular path)",
            img.channels
        )));
    }
    let w = img.width as usize;
    let c = img.channels as usize;
    let pw = geom.padded_width as usize;
    let ph = geom.padded_height as usize;
    let mut planes: [Vec<f32>; 3] = [vec![0.0; pw * ph], vec![0.0; pw * ph], vec![0.0; pw * ph]];

    let sample = |ch: usize, i: usize| -> f32 {
        match img.bits {
            8 => img.data[i * c + ch] as f32 / 255.0,
            16 => {
                let off = (i * c + ch) * 2;
                let b = &img.data[off..off + 2];
                u16::from_le_bytes([b[0], b[1]]) as f32 / 65535.0
            }
            32 => {
                let off = (i * c + ch) * 4;
                let mut b = [0u8; 4];
                b.copy_from_slice(&img.data[off..off + 4]);
                f32::from_le_bytes(b)
            }
            v => unreachable!("validated bit depth {v}"),
        }
    };

    for y in 0..ph {
        let sy = (y as u32).min(geom.height - 1) as usize;
        for x in 0..pw {
            let sx = (x as u32).min(geom.width - 1) as usize;
            let i = sy * w + sx;
            let o = y * pw + x;
            let (r, g, b) = (sample(0, i), sample(1, i), sample(2, i));
            let xyb = if img.bits == 32 {
                // f32 sources are linear-light (ColourSpec::RgbLinear).
                color_xyb::linear_rgb_to_xyb(r, g, b)
            } else {
                let lr = color_xyb::srgb_to_linear(r);
                let lg = color_xyb::srgb_to_linear(g);
                let lb = color_xyb::srgb_to_linear(b);
                color_xyb::linear_rgb_to_xyb(lr, lg, lb)
            };
            planes[0][o] = xyb[0];
            planes[1][o] = xyb[1];
            planes[2][o] = xyb[2];
        }
    }
    Ok(planes)
}

/// Per-block DC targets (orthonormal DCT DC coefficient = block mean).
/// Planes are indexed [channel][block] with channel order [X, Y, B].
fn block_means(planes: &[Vec<f32>; 3], geom: &VardctGeometry) -> [Vec<f32>; 3] {
    let (pw, bw, bh) = (
        geom.padded_width as usize,
        geom.bw as usize,
        geom.bh as usize,
    );
    let mut dc: [Vec<f32>; 3] = [Vec::new(), Vec::new(), Vec::new()];
    for ch in 0..3 {
        for by in 0..bh {
            for bx in 0..bw {
                let mut sum = 0.0f32;
                for y in 0..8 {
                    let row = by * 8 + y;
                    for x in 0..8 {
                        sum += planes[ch][row * pw + bx * 8 + x];
                    }
                }
                dc[ch].push(sum / 64.0);
            }
        }
    }
    dc
}

/// Quantize the LF (DC) image exactly inverting the decoder's
/// `copy_lf_dequant` + `chroma_from_luma_lf` (kb = 1.0 with the default
/// correlation bundle). Returns the [Y, X, B]-ordered quantized planes.
fn quantize_lf(dc: &[Vec<f32>; 3], params: &VardctParams) -> [Vec<i32>; 3] {
    // scale = m_lf * 512 / (global_scale * quant_lf); q = target / scale.
    let denom = (params.global_scale * params.quant_lf) as f32;
    let step_x = 16.0 / denom; // m_x_lf (1/32) * 512
    let step_y = 128.0 / denom; // m_y_lf (1/4) * 512
    let step_b = 256.0 / denom; // m_b_lf (1/2) * 512

    let n = dc[0].len();
    let mut q_y = Vec::with_capacity(n);
    let mut q_x = Vec::with_capacity(n);
    let mut q_b = Vec::with_capacity(n);
    for i in 0..n {
        let qy = (dc[1][i] / step_y).round() as i32;
        let yr = qy as f32 * step_y;
        let qx = (dc[0][i] / step_x).round() as i32;
        // Decoder: B_lf += 1.0 * Y_lf (chroma_from_luma_lf, kb = 1.0).
        let qb = ((dc[2][i] - yr) / step_b).round() as i32;
        q_y.push(qy);
        q_x.push(qx);
        q_b.push(qb);
    }
    [q_y, q_x, q_b]
}

/// Walk the HF token stream in the decoder's order (raster blocks, channels
/// [Y, X, B] — hf_coeff.rs:98-144) invoking `f` with each hybrid-uint token
/// (symbol + extra bits). Used for the frequency-collection pass and the
/// token-writing pass of the two-pass Huffman encoder.
fn walk_hf_tokens(
    q_scan: &[Vec<[i32; 63]>; 3],
    n_blocks: usize,
    config: &IntegerConfig,
    mut f: impl FnMut(u32, u64, usize),
) {
    for block in 0..n_blocks {
        for &c in &[1usize, 0, 2] {
            // Y (ch 1), X (ch 0), B (ch 2).
            let qs = &q_scan[c][block];
            let mut remaining = 0usize;
            let mut last_pos = 0usize;
            for (p, &v) in qs.iter().enumerate() {
                if v != 0 {
                    remaining += 1;
                    last_pos = p;
                }
            }
            let enc = encode_uint(config, remaining as u32);
            f(enc.token, enc.rest, enc.rest_bits);
            if remaining == 0 {
                continue;
            }
            // is_prev init: (non_zeros <= num_blocks * 4) as u32 for Dct8
            // (hf_coeff.rs:204); contexts only matter for cluster selection,
            // which is always cluster 0 here.
            for p in 0..=last_pos {
                let v = qs[p];
                let enc = encode_uint(config, super::bitwriter::zigzag(v));
                f(enc.token, enc.rest, enc.rest_bits);
                if v != 0 {
                    remaining -= 1;
                    if remaining == 0 {
                        break;
                    }
                }
            }
        }
    }
}

/// LF group block-grid rectangle: (bx0, by0, bw, bh) in 8x8 blocks within
/// the global (padded) block grid. LF groups are 2048x2048 pixels
/// (= 256x256 blocks), clipped to the image (jxl-frame header.rs
/// :321-348 `lf_group_size_for`).
fn lf_group_rect(geom: &VardctGeometry, idx: u32) -> (u32, u32, u32, u32) {
    let col = idx % geom.lf_groups_per_row;
    let row = idx / geom.lf_groups_per_row;
    let bx0 = col * 256;
    let by0 = row * 256;
    let bw = 256.min(geom.bw.saturating_sub(bx0)).max(1);
    let bh = 256.min(geom.bh.saturating_sub(by0)).max(1);
    (bx0, by0, bw, bh)
}

/// Pass-group pixel rectangle (x0, y0, w, h), clipped to the UNPADDED image
/// (jxl-frame header.rs:317-348 `group_size_for`). Alpha channel group
/// slices use these unpadded dims; the HF block range derives from the
/// global padded block grid (block_left = lf_col * 32, pass_group.rs:69-84).
fn group_rect(geom: &VardctGeometry, idx: u32) -> (u32, u32, u32, u32) {
    let col = idx % geom.groups_per_row;
    let row = idx / geom.groups_per_row;
    let x0 = col * 256;
    let y0 = row * 256;
    let w = 256.min(geom.width.saturating_sub(x0)).max(1);
    let h = 256.min(geom.height.saturating_sub(y0)).max(1);
    (x0, y0, w, h)
}

/// Slice a rectangular region (row-major, `stride` elements per row) out of
/// a plane.
fn rect_slice(plane: &[i32], stride: u32, x0: u32, y0: u32, w: u32, h: u32) -> Vec<i32> {
    let stride = stride as usize;
    let mut out = Vec::with_capacity((w * h) as usize);
    for y in 0..h as usize {
        let base = (y0 as usize + y) * stride + x0 as usize;
        out.extend_from_slice(&plane[base..base + w as usize]);
    }
    out
}

/// Block-grid rectangle slice of a per-block plane (row-major over the
/// global block grid).
fn block_rect_slice(
    plane: &[i32],
    bw_global: u32,
    bx0: u32,
    by0: u32,
    bw: u32,
    bh: u32,
) -> Vec<i32> {
    rect_slice(plane, bw_global, bx0, by0, bw, bh)
}

/// Write the LfGroup(i) section body (jxl-frame lf_group.rs:35-129):
/// `LfCoeff` (extra_precision + modular [Y, X, B] planes) followed by
/// `HfMetadata` (nb_blocks + modular [x_from_y, b_from_y, block_info_raw,
/// sharpness] planes).
fn write_lf_group_section(
    sec: &mut BitWriter,
    geom: &VardctGeometry,
    lf_q: &[Vec<i32>; 3],
    lf_group_idx: u32,
    alphabet: u32,
) -> Result<(), JxlError> {
    let (bx0, by0, bw, bh) = lf_group_rect(geom, lf_group_idx);
    // LF group pixel dims (clipped, unpadded-derived — matches
    // lf_group_size_for since ceil(padded/8) == ceil(unpadded/8)).
    let lfw = bw * 8;
    let lfh = bh * 8;

    // LfCoeff (jxl-vardct lf.rs:138-182).
    sec.write_bits(0, 2); // extra_precision = 0
    modular::write_modular_header(sec); // use_global_tree, wp default, 0 transforms
    let lf_planes: [Vec<i32>; 3] = [
        block_rect_slice(&lf_q[0], geom.bw, bx0, by0, bw, bh),
        block_rect_slice(&lf_q[1], geom.bw, bx0, by0, bw, bh),
        block_rect_slice(&lf_q[2], geom.bw, bx0, by0, bw, bh),
    ];
    let lf_refs: Vec<&[i32]> = vec![&lf_planes[0], &lf_planes[1], &lf_planes[2]];
    let lf_dims: Vec<(u32, u32)> = vec![(bw, bh); 3];
    modular::write_residuals(sec, alphabet, &lf_refs, &lf_dims);

    // HfMetadata (jxl-vardct hf_metadata.rs:55-104).
    let nb_blocks = (bw * bh) as usize;
    let nb_bits = (nb_blocks as u32).next_power_of_two().trailing_zeros() as usize;
    sec.write_bits((nb_blocks as u64) - 1, nb_bits); // nb_blocks - 1
    modular::write_modular_header(sec);
    // Chroma-from-luma grids: ((lf_width + 63) / 64, (lf_height + 63) / 64)
    // (hf_metadata.rs:85-89) — all zeros with the default correlation.
    let cfl_w = lfw.div_ceil(64).max(1);
    let cfl_h = lfh.div_ceil(64).max(1);
    let zero_cfl = vec![0i32; (cfl_w * cfl_h) as usize];
    // block_info_raw: ONE channel of dims (nb_blocks, 2): row 0 = the
    // TransformType per varblock (Dct8 = 0), row 1 = hf_mul - 1 (hf_mul = 1).
    let block_info_raw = vec![0i32; nb_blocks * 2];
    let sharpness = vec![0i32; nb_blocks];
    let hf_refs: Vec<&[i32]> = vec![
        &zero_cfl,       // x_from_y
        &zero_cfl,       // b_from_y
        &block_info_raw, // (nb_blocks, 2)
        &sharpness,      // (bw, bh)
    ];
    let hf_dims: Vec<(u32, u32)> = vec![
        (cfl_w, cfl_h),
        (cfl_w, cfl_h),
        (nb_blocks as u32, 2),
        (bw, bh),
    ];
    modular::write_residuals(sec, alphabet, &hf_refs, &hf_dims);
    Ok(())
}

/// Write the PassGroup(g) section body (jxl-frame pass_group.rs:33-138):
/// HF preset selector (0 bits for a single preset), HF coefficient tokens
/// for the group's blocks, then — for multi-group frames with an extra
/// channel — the local modular stream carrying the group's alpha slice
/// (`decode_pass_group_modular`, pass_group.rs:141-168; stream empty for
/// RGB-only frames).
fn write_pass_group_section(
    sec: &mut BitWriter,
    geom: &VardctGeometry,
    q_scan: &[Vec<[i32; 63]>; 3],
    ac_code: &super::entropy::HuffmanCode,
    group_idx: u32,
    alphabet: u32,
    alpha: Option<&[i32]>,
) -> Result<(), JxlError> {
    // hfp preset selector: 0 bits (single preset).
    let (x0, _y0, gw, gh) = group_rect(geom, group_idx);
    let bx0 = x0 / 8;
    let by0 = _y0 / 8;
    let bw_g = 32.min(geom.bw.saturating_sub(bx0)).max(1);
    let bh_g = 32.min(geom.bh.saturating_sub(by0)).max(1);

    // HF coefficient tokens: raster order within the group's block subgrid
    // (hf_coeff.rs:98-144), channels [Y, X, B] per block.
    let block_tokens = |sec: &mut BitWriter, global_block: usize| {
        for &c in &[1usize, 0, 2] {
            let qs = &q_scan[c][global_block];
            let mut remaining = 0usize;
            let mut last_pos = 0usize;
            for (p, &v) in qs.iter().enumerate() {
                if v != 0 {
                    remaining += 1;
                    last_pos = p;
                }
            }
            let enc = encode_uint(&AC_INT_CONFIG, remaining as u32);
            super::entropy::write_huffman_token(sec, ac_code, enc.token, enc.rest, enc.rest_bits);
            if remaining == 0 {
                continue;
            }
            for p in 0..=last_pos {
                let v = qs[p];
                let enc = encode_uint(&AC_INT_CONFIG, super::bitwriter::zigzag(v));
                super::entropy::write_huffman_token(
                    sec,
                    ac_code,
                    enc.token,
                    enc.rest,
                    enc.rest_bits,
                );
                if v != 0 {
                    remaining -= 1;
                    if remaining == 0 {
                        break;
                    }
                }
            }
        }
    };
    {
        let walk = |sec: &mut BitWriter| {
            for by in 0..bh_g {
                for bx in 0..bw_g {
                    let global_block = ((by0 + by) * geom.bw + bx0 + bx) as usize;
                    block_tokens(sec, global_block);
                }
            }
        };
        walk(sec);
    }

    // Extra-channel group stream (multi-group frames only; for single-group
    // frames the alpha channel is decoded in the GlobalModular stream).
    if let (Some(alpha), true) = (alpha, geom.num_groups > 1) {
        modular::write_modular_header(sec);
        let slice = rect_slice(alpha, geom.width, x0, _y0, gw, gh);
        let refs: Vec<&[i32]> = vec![&slice];
        let dims: Vec<(u32, u32)> = vec![(gw, gh)];
        modular::write_residuals(sec, alphabet, &refs, &dims);
    }
    Ok(())
}

/// Write the VarDCT frame body sections and return them in TOC order.
///
/// For `num_groups == 1 && num_passes == 1` everything lives in one
/// `TocGroupKind::All` section (jxl-frame toc.rs:185-211) written as one
/// continuous bitstream — LfGlobal, LfGroup, HfGlobal, PassGroup
/// concatenated with NO byte padding between them. Multi-group frames use
/// `1 + num_lf_groups + 1 + num_groups` byte-aligned sections in TOC order
/// (toc.rs:222-240).
pub(crate) fn write_vardct_frame(
    geom: &VardctGeometry,
    planes: &[Vec<f32>; 3],
    alpha: Option<&[i32]>,
    params: &VardctParams,
) -> Result<Vec<Vec<u8>>, JxlError> {
    let dc = block_means(planes, geom);
    let lf_q = quantize_lf(&dc, params);

    // ----- HF coefficient quantization (jxl-render vardct pipeline) -----
    // Per block: 8x8 FDCT per channel, then quantization that exactly
    // inverts the decoder's `dequant_hf_varblock_grouped` +
    // `chroma_from_luma_hf_grouped` (kb = 1.0, kx = 0 with the default
    // correlation bundle and zero CfL grids).
    let matrices = scaled_dct8_matrices(params.matrix_scale);
    let denom = params.global_scale as f32;
    // qm_scale = [0.8^(x_qm_scale-2), 1, 0.8^(b_qm_scale-2)] with the
    // header defaults x_qm_scale = 3, b_qm_scale = 2 (jxl-render
    // vardct/mod.rs:452-456); hf_mul = 1.
    let mul = [65536.0 * 0.8 / denom, 65536.0 / denom, 65536.0 / denom];
    let bias = color_xyb::quant_bias();
    let numerator = color_xyb::quant_bias_numerator();

    let n_blocks = (geom.bw * geom.bh) as usize;
    let pw = geom.padded_width as usize;
    // Quantized AC in raster order per channel [X, Y, B]:
    // q_raster[c][block][v * 8 + u]; slot 0 (DC) is unused — the decoder
    // overwrites the DC coefficient from the LF image
    // (transform_common.rs:44-49).
    let mut q_raster: [Vec<[i32; 64]>; 3] = [
        Vec::with_capacity(n_blocks),
        Vec::with_capacity(n_blocks),
        Vec::with_capacity(n_blocks),
    ];
    for by in 0..geom.bh as usize {
        for bx in 0..geom.bw as usize {
            let mut samples = [[0.0f32; 64]; 3];
            for ch in 0..3 {
                for y in 0..8 {
                    let row = (by * 8 + y) * pw + bx * 8;
                    for x in 0..8 {
                        samples[ch][y * 8 + x] = planes[ch][row + x];
                    }
                }
            }
            let fx = super::dct8x8::fdct8x8(&samples[0]);
            let fy = super::dct8x8::fdct8x8(&samples[1]);
            let fb = super::dct8x8::fdct8x8(&samples[2]);

            // Y first: B's chroma-from-luma subtracts the *reconstructed*
            // Y coefficients (decoder adds them back after dequant).
            let mut qy = [0i32; 64];
            let mut y_rec = [0.0f32; 64];
            for k in 1..64 {
                qy[k] = quantize_coefficient(fy[k], matrices[1][k], mul[1], bias[1], numerator);
                y_rec[k] =
                    dequantize_coefficient(qy[k], matrices[1][k], mul[1], bias[1], numerator);
            }
            let mut qx = [0i32; 64];
            let mut qb = [0i32; 64];
            for k in 1..64 {
                qx[k] = quantize_coefficient(fx[k], matrices[0][k], mul[0], bias[0], numerator);
                // Decoder: B_ac += 1.0 * Y_ac (chroma_from_luma_hf_grouped).
                qb[k] = quantize_coefficient(
                    fb[k] - y_rec[k],
                    matrices[2][k],
                    mul[2],
                    bias[2],
                    numerator,
                );
            }
            q_raster[0].push(qx);
            q_raster[1].push(qy);
            q_raster[2].push(qb);
        }
    }

    // Convert to AC scan order per channel and track the maximum zigzag
    // token for the prefix-code alphabet.
    let mut q_scan: [Vec<[i32; 63]>; 3] = [
        Vec::with_capacity(n_blocks),
        Vec::with_capacity(n_blocks),
        Vec::with_capacity(n_blocks),
    ];
    let mut max_token = 1u32;
    for c in 0..3 {
        for block in &q_raster[c] {
            let mut s = [0i32; 63];
            for (p, slot) in s.iter_mut().enumerate() {
                *slot = block[scan_raster_index(p)];
                max_token = max_token.max(super::bitwriter::zigzag(*slot));
            }
            q_scan[c].push(s);
        }
    }
    // Huffman prefix-code alphabet for the AC token stream (all contexts
    // share one cluster). The exact (non-power-of-two) size works with the
    // Huffman histogram writer; alphabet_size(63) keeps the non_zeros token
    // range covered even for all-zero AC images.
    let ac_alphabet = AC_INT_CONFIG
        .alphabet_size(max_token)
        .max(AC_INT_CONFIG.alphabet_size(63));
    let mut ac_freqs = vec![0u64; ac_alphabet as usize];
    walk_hf_tokens(&q_scan, n_blocks, &AC_INT_CONFIG, |sym, _, _| {
        ac_freqs[sym as usize] += 1;
    });
    let ac_code = super::entropy::build_huffman_code(&ac_freqs, 15);

    // ----- Shared modular residual alphabet -----
    // Must cover every stream that uses the global MA tree: LfCoeff +
    // HfMetadata planes of every LF group, and the alpha channel stream(s).
    let mut max_residual = 1u32;
    for i in 0..geom.num_lf_groups {
        let (bx0, by0, bw, bh) = lf_group_rect(geom, i);
        let lf_slices: [Vec<i32>; 3] = [
            block_rect_slice(&lf_q[0], geom.bw, bx0, by0, bw, bh),
            block_rect_slice(&lf_q[1], geom.bw, bx0, by0, bw, bh),
            block_rect_slice(&lf_q[2], geom.bw, bx0, by0, bw, bh),
        ];
        let lf_refs: Vec<&[i32]> = vec![&lf_slices[0], &lf_slices[1], &lf_slices[2]];
        let lf_dims: Vec<(u32, u32)> = vec![(bw, bh); 3];
        max_residual = max_residual.max(modular::scan_max_residual(&lf_refs, &lf_dims));

        let nb_blocks = (bw * bh) as usize;
        let cfl_w = (bw * 8).div_ceil(64).max(1);
        let cfl_h = (bh * 8).div_ceil(64).max(1);
        let zero_cfl = vec![0i32; (cfl_w * cfl_h) as usize];
        let block_info_raw = vec![0i32; nb_blocks * 2];
        let sharpness = vec![0i32; nb_blocks];
        let hf_refs: Vec<&[i32]> = vec![&zero_cfl, &zero_cfl, &block_info_raw, &sharpness];
        let hf_dims: Vec<(u32, u32)> = vec![
            (cfl_w, cfl_h),
            (cfl_w, cfl_h),
            (nb_blocks as u32, 2),
            (bw, bh),
        ];
        max_residual = max_residual.max(modular::scan_max_residual(&hf_refs, &hf_dims));
    }
    if let Some(alpha) = alpha {
        if geom.num_groups == 1 {
            // Whole plane in the GlobalModular stream (channels <= group_dim
            // are decoded globally — jxl-modular image.rs:184-207).
            let refs: Vec<&[i32]> = vec![alpha];
            let dims: Vec<(u32, u32)> = vec![(geom.width, geom.height)];
            max_residual = max_residual.max(modular::scan_max_residual(&refs, &dims));
        } else {
            for g in 0..geom.num_groups {
                let (x0, y0, gw, gh) = group_rect(geom, g);
                let slice = rect_slice(alpha, geom.width, x0, y0, gw, gh);
                let refs: Vec<&[i32]> = vec![&slice];
                let dims: Vec<(u32, u32)> = vec![(gw, gh)];
                max_residual = max_residual.max(modular::scan_max_residual(&refs, &dims));
            }
        }
    }

    // ----- Sections -----
    let mut sections: Vec<Vec<u8>> = Vec::new();
    if geom.num_groups == 1 {
        // Single `All` section: continuous bitstream, no inter-section
        // padding (toc.rs:185-211).
        let mut single = BitWriter::new();
        let alphabet = write_lf_global_content(
            &mut single,
            params,
            max_residual,
            alpha,
            geom.num_groups == 1,
            (geom.width, geom.height),
        )?;
        write_lf_group_section(&mut single, geom, &lf_q, 0, alphabet)?;
        write_hf_global_content(
            &mut single,
            geom,
            params.matrix_scale,
            ac_alphabet,
            &ac_code,
        )?;
        write_pass_group_section(&mut single, geom, &q_scan, &ac_code, 0, alphabet, alpha)?;
        sections.push(single.finish());
    } else {
        let mut lf_global = BitWriter::new();
        let alphabet = write_lf_global_content(
            &mut lf_global,
            params,
            max_residual,
            alpha,
            false,
            (geom.width, geom.height),
        )?;
        sections.push(lf_global.finish());
        for i in 0..geom.num_lf_groups {
            let mut sec = BitWriter::new();
            write_lf_group_section(&mut sec, geom, &lf_q, i, alphabet)?;
            sections.push(sec.finish());
        }
        let mut hf_global = BitWriter::new();
        write_hf_global_content(
            &mut hf_global,
            geom,
            params.matrix_scale,
            ac_alphabet,
            &ac_code,
        )?;
        sections.push(hf_global.finish());
        for g in 0..geom.num_groups {
            let mut sec = BitWriter::new();
            write_pass_group_section(&mut sec, geom, &q_scan, &ac_code, g, alphabet, alpha)?;
            sections.push(sec.finish());
        }
    }
    Ok(sections)
}

/// LfGlobal section content (lf_global.rs:51-167): LfChannelDequantization
/// (all_default), LfGlobalVarDct (Quantizer, HfBlockContext,
/// LfChannelCorrelation), then GlobalModular: ma_config + MaConfig and —
/// when an extra channel exists — the ModularHeader plus (single-group
/// frames only, where the channel fits one group) the global channel data.
/// Returns the shared modular residual alphabet.
fn write_lf_global_content(
    w: &mut BitWriter,
    params: &VardctParams,
    max_residual: u32,
    alpha: Option<&[i32]>,
    alpha_global: bool,
    alpha_dims: (u32, u32),
) -> Result<u32, JxlError> {
    // flags == skip_adaptive only: no patches/splines/noise bundles.
    w.write_bits(1, 1); // LfChannelDequantization: all_default
    write_u32_spec(w, GLOBAL_SCALE_U32, params.global_scale)?;
    write_u32_spec(w, QUANT_LF_U32, params.quant_lf)?;
    w.write_bits(1, 1); // HfBlockContext: all_default (15 clusters)
    w.write_bits(1, 1); // LfChannelCorrelation: all_default (kx=0, kb=1)
    let alphabet = modular::write_ma_config(w, max_residual);
    if let Some(alpha) = alpha {
        // Channels non-empty -> the decoder always reads a ModularHeader
        // (jxl-modular lib.rs:43-46 via GlobalModular::parse).
        modular::write_modular_header(w);
        if alpha_global {
            // Channels fitting one group are decoded in the global stream
            // (jxl-modular image.rs:184-207 prepare_gmodular).
            let refs: Vec<&[i32]> = vec![alpha];
            let dims: Vec<(u32, u32)> = vec![alpha_dims];
            modular::write_residuals(w, alphabet, &refs, &dims);
        }
    }
    Ok(alphabet)
}

/// HfGlobal section content (hf_global.rs:54-86): DequantMatrixSet
/// (all_default), num_hf_presets, HfPass (used_orders + Huffman hf_dist).
fn write_hf_global_content(
    w: &mut BitWriter,
    geom: &VardctGeometry,
    matrix_scale: [f32; 3],
    ac_alphabet: u32,
    ac_code: &super::entropy::HuffmanCode,
) -> Result<(), JxlError> {
    write_dequant_matrix_set(w, matrix_scale);
    // num_hf_presets: read_bits(num_groups.next_power_of_two()
    // .trailing_zeros()) + 1 — writing 0 yields 1 preset (hf_global.rs:72-74).
    let preset_bits = geom.num_groups.next_power_of_two().trailing_zeros() as usize;
    w.write_bits(0, preset_bits);
    // HfPass (hf_pass.rs:34-76): used_orders = U32(0x5F, 0x13, 0x00, U(13))
    // selector 2 -> 0; no permutation decoder follows.
    w.write_bits(2, 2);
    super::entropy::write_entropy_config_huffman(
        w,
        HF_DIST_COUNT,
        ac_alphabet,
        &AC_INT_CONFIG,
        ac_code,
    )
}

/// Extract the alpha (4th channel) plane as modular samples (raw integer
/// values, or f32 bit patterns for float sources — same convention as the
/// lossless modular path).
fn extract_alpha(img: &JxlImage) -> Vec<i32> {
    let n = (img.width * img.height) as usize;
    let mut out = Vec::with_capacity(n);
    match img.bits {
        8 => {
            for i in 0..n {
                out.push(img.data[i * 4 + 3] as i32);
            }
        }
        16 => {
            for i in 0..n {
                let off = (i * 4 + 3) * 2;
                let b = &img.data[off..off + 2];
                out.push(u16::from_le_bytes([b[0], b[1]]) as i32);
            }
        }
        32 => {
            for i in 0..n {
                let off = (i * 4 + 3) * 4;
                let mut b = [0u8; 4];
                b.copy_from_slice(&img.data[off..off + 4]);
                out.push(f32::from_le_bytes(b).to_bits() as i32);
            }
        }
        v => unreachable!("validated bit depth {v}"),
    }
    out
}

/// Encode a full VarDCT JPEG XL codestream (headers + frame) for `img`.
///
/// Quality < 100 only; the lossless modular path is untouched. RGB (3
/// channels) and RGBA (4 channels: alpha carried losslessly as a modular
/// extra channel) are supported.
pub(crate) fn encode_vardct_codestream(img: &JxlImage, quality: f32) -> Result<Vec<u8>, JxlError> {
    img.validate()?;
    if img.channels == 1 {
        // Grayscale stays on the modular path: VarDCT frames always encode
        // 3 color channels (frame header.rs:14-24 encoded_color_channels).
        return Err(JxlError::Unsupported(
            "VarDCT: grayscale routed to the modular path".into(),
        ));
    }
    let geom = vardct_geometry(img.width, img.height)?;
    let params = vardct_params(quality);
    let planes = xyb_planes(img, &geom)?;
    let alpha = if img.channels == 4 {
        Some(extract_alpha(img))
    } else {
        None
    };

    let bit_depth = BitDepthSpec {
        bits_per_sample: img.bits,
        exponent_bits: if img.bits == 32 { 8 } else { 0 },
    };
    let colour = if img.bits == 32 {
        ColourSpec::RgbLinear
    } else {
        ColourSpec::Srgb
    };

    let mut w = BitWriter::new();
    write_signature(&mut w);
    write_size_header(&mut w, img.width, img.height)?;
    write_image_metadata_vardct(&mut w, &bit_depth, alpha.is_some(), colour)?;
    w.zero_pad_to_byte();
    frame::write_frame_header_vardct(&mut w, alpha.is_some());

    let sections = write_vardct_frame(&geom, &planes, alpha.as_deref(), &params)?;
    let sizes: Vec<u32> = sections.iter().map(|s| s.len() as u32).collect();
    frame::write_toc(&mut w, &sizes);
    w.zero_pad_to_byte();
    let mut out = w.finish();
    for s in &sections {
        out.extend_from_slice(s);
    }

    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::decode_jxl;

    fn make_rgb(width: u32, height: u32, f: impl Fn(u32, u32) -> [u8; 3]) -> JxlImage {
        let mut data = Vec::with_capacity((width * height * 3) as usize);
        for y in 0..height {
            for x in 0..width {
                data.extend_from_slice(&f(x, y));
            }
        }
        JxlImage {
            width,
            height,
            channels: 3,
            bits: 8,
            data,
        }
    }

    /// Max per-pixel absolute difference across all channels (u8 domain).
    fn max_diff(a: &crate::JxlDecodedImage, b: &JxlImage) -> u32 {
        assert_eq!(a.data.len(), b.data.len());
        a.data
            .iter()
            .zip(&b.data)
            .map(|(&x, &y)| (i32::from(x) - i32::from(y)).unsigned_abs())
            .max()
            .unwrap()
    }

    fn mean_abs_error(a: &crate::JxlDecodedImage, b: &JxlImage) -> f64 {
        let sum: u64 = a
            .data
            .iter()
            .zip(&b.data)
            .map(|(&x, &y)| (i32::from(x) - i32::from(y)).unsigned_abs() as u64)
            .sum();
        sum as f64 / a.data.len() as f64
    }

    #[test]
    fn vardct_dc_only_constant_roundtrip() {
        // Plan Phase 3 acceptance: constant image decodes near-exactly.
        let img = make_rgb(16, 16, |_, _| [120, 180, 60]);
        let bytes = encode_vardct_codestream(&img, 85.0).expect("encode");
        let dec = decode_jxl(&bytes).expect("decode");
        assert_eq!(
            (dec.width, dec.height, dec.channels, dec.bits),
            (16, 16, 3, 8)
        );
        let diff = max_diff(&dec, &img);
        assert!(diff < 3, "constant image max diff {diff} >= 3");
    }

    #[test]
    fn vardct_dc_only_gradient_roundtrip() {
        // Plan Phase 3 acceptance: gradient decodes with expected 8x8
        // block-mean appearance (DC-only, no AC detail yet).
        let img = make_rgb(64, 64, |x, y| {
            [(x * 4) as u8, (y * 4) as u8, ((x + y) * 2) as u8]
        });
        let bytes = encode_vardct_codestream(&img, 85.0).expect("encode");
        let dec = decode_jxl(&bytes).expect("decode");
        assert_eq!((dec.width, dec.height), (64, 64));
        let mae = mean_abs_error(&dec, &img);
        let diff = max_diff(&dec, &img);
        // DC-only reconstruction of a 4-level/px gradient: block means
        // deviate from pixel values by up to ~half the within-block ramp
        // (~16 levels) plus ~2 levels of quantization/transfer error.
        assert!(mae < 20.0, "gradient MAE {mae} too large");
        assert!(diff < 64, "gradient max diff {diff} too large");
    }

    #[test]
    fn vardct_dc_only_odd_size_and_single_pixel() {
        // Edge padding: 13x17 and 1x1 must round-trip through the padding
        // path (decoded output is cropped back to the true size).
        let img = make_rgb(13, 17, |x, y| [((x * 17 + y * 5) % 256) as u8, 90, 30]);
        let bytes = encode_vardct_codestream(&img, 85.0).expect("encode");
        let dec = decode_jxl(&bytes).expect("decode");
        assert_eq!((dec.width, dec.height), (13, 17));

        let one = make_rgb(1, 1, |_, _| [200, 100, 50]);
        let bytes = encode_vardct_codestream(&one, 85.0).expect("encode");
        let dec = decode_jxl(&bytes).expect("decode");
        assert_eq!((dec.width, dec.height), (1, 1));
        eprintln!("1x1 decoded {:?} vs {:?}", &dec.data[..3], &one.data[..3]);
        assert!(max_diff(&dec, &one) < 3, "1x1 diff too large");
    }

    #[test]
    fn vardct_rejects_grayscale_only() {
        // Grayscale stays on the modular path (VarDCT always encodes 3
        // color channels).
        let gray = JxlImage {
            width: 16,
            height: 16,
            channels: 1,
            bits: 8,
            data: vec![0; 16 * 16],
        };
        assert!(encode_vardct_codestream(&gray, 85.0).is_err());
        let empty = JxlImage {
            width: 0,
            height: 0,
            channels: 3,
            bits: 8,
            data: vec![],
        };
        assert!(encode_vardct_codestream(&empty, 85.0).is_err());
    }

    // ----- Phase 6 acceptance (plan section Phase 6) -----

    fn make_rgba(width: u32, height: u32, f: impl Fn(u32, u32) -> [u8; 4]) -> JxlImage {
        let mut data = Vec::with_capacity((width * height * 4) as usize);
        for y in 0..height {
            for x in 0..width {
                data.extend_from_slice(&f(x, y));
            }
        }
        JxlImage {
            width,
            height,
            channels: 4,
            bits: 8,
            data,
        }
    }

    #[test]
    fn vardct_multigroup_roundtrip() {
        // 300x200: multiple 256x256 groups, non-multiple-of-8 edges.
        let img = make_rgb(300, 200, |x, y| {
            [
                ((x * 2 + y) % 256) as u8,
                (128 + (x % 64)) as u8,
                ((255 - y) % 256) as u8,
            ]
        });
        let bytes = encode_vardct_codestream(&img, 85.0).expect("encode");
        let dec = decode_jxl(&bytes).expect("decode");
        assert_eq!((dec.width, dec.height, dec.channels), (300, 200, 3));
        let mae = mean_abs_error(&dec, &img);
        assert!(mae < 8.0, "multigroup MAE {mae} too large");

        // 1000x600: multiple pass-group rows/columns.
        let big = make_rgb(1000, 600, |x, y| {
            [
                ((x % 64) * 4) as u8,
                ((y % 32) * 8) as u8,
                (((x + y) % 128) * 2) as u8,
            ]
        });
        let bytes = encode_vardct_codestream(&big, 85.0).expect("encode big");
        let dec = decode_jxl(&bytes).expect("decode big");
        assert_eq!((dec.width, dec.height), (1000, 600));
        let mae = mean_abs_error(&dec, &big);
        assert!(mae < 8.0, "big multigroup MAE {mae} too large");

        // Across the 2048 LF-group boundary.
        let wider = make_rgb(2100, 100, |x, y| {
            [((x % 50) * 5) as u8, 120, ((y * 2) % 256) as u8]
        });
        let bytes = encode_vardct_codestream(&wider, 85.0).expect("encode wider");
        let dec = decode_jxl(&bytes).expect("decode wider");
        assert_eq!(dec.width, 2100);
        let mae = mean_abs_error(&dec, &wider);
        assert!(mae < 8.0, "lf-boundary MAE {mae} too large");
    }

    #[test]
    fn vardct_rgba_alpha_lossless() {
        // Alpha is carried as a lossless modular extra channel; RGB is lossy.
        let img = make_rgba(100, 80, |x, y| {
            [
                ((x * 3) % 256) as u8,
                ((y * 5) % 256) as u8,
                ((x + y) % 256) as u8,
                match (x + y) % 7 {
                    0 => 0,
                    1 => 64,
                    2 => 128,
                    3 => 200,
                    4 => 255,
                    5 => 33,
                    _ => 244,
                },
            ]
        });
        let bytes = encode_vardct_codestream(&img, 85.0).expect("encode rgba");
        let dec = decode_jxl(&bytes).expect("decode rgba");
        assert_eq!(
            (dec.width, dec.height, dec.channels, dec.bits),
            (100, 80, 4, 8)
        );
        // Alpha must be bit-exact.
        for i in 0..(100 * 80) as usize {
            assert_eq!(
                dec.data[i * 4 + 3],
                img.data[i * 4 + 3],
                "alpha sample {i} not lossless"
            );
        }
        let mae = mean_abs_error(&dec, &img);
        assert!(mae < 8.0, "rgba MAE {mae} too large");

        // Multi-group RGBA: alpha split across group streams.
        let big = make_rgba(300, 200, |x, y| {
            [40, ((x * y) % 256) as u8, 90, ((x * 7 + y) % 256) as u8]
        });
        let bytes = encode_vardct_codestream(&big, 85.0).expect("encode rgba big");
        let dec = decode_jxl(&bytes).expect("decode rgba big");
        assert_eq!((dec.width, dec.height, dec.channels), (300, 200, 4));
        for i in 0..(300 * 200) as usize {
            assert_eq!(dec.data[i * 4 + 3], big.data[i * 4 + 3], "alpha {i}");
        }

        // 16-bit RGBA.
        let mut data = Vec::with_capacity((50 * 40 * 4 * 2) as usize);
        for y in 0..40u32 {
            for x in 0..50u32 {
                for v in [
                    ((x * 1311) % 65536) as u16,
                    ((y * 1639) % 65536) as u16,
                    ((x + y) * 524 % 65536) as u16,
                    ((x * 3 + y) % 65536) as u16,
                ] {
                    data.extend_from_slice(&v.to_le_bytes());
                }
            }
        }
        let img16 = JxlImage {
            width: 50,
            height: 40,
            channels: 4,
            bits: 16,
            data,
        };
        let bytes = encode_vardct_codestream(&img16, 85.0).expect("encode rgba16");
        let dec = decode_jxl(&bytes).expect("decode rgba16");
        assert_eq!((dec.channels, dec.bits), (4, 16));
        for i in 0..(50 * 40) as usize {
            let a_dec = u16::from_le_bytes([dec.data[i * 8 + 6], dec.data[i * 8 + 7]]);
            let a_src = u16::from_le_bytes([img16.data[i * 8 + 6], img16.data[i * 8 + 7]]);
            assert_eq!(a_dec, a_src, "16-bit alpha {i}");
        }
    }

    #[test]
    fn vardct_f32_linear_roundtrip() {
        // Float32 linear RGB through the XYB path (ColourSpec::RgbLinear).
        let mut data = Vec::with_capacity(32 * 32 * 3 * 4);
        for y in 0..32u32 {
            for x in 0..32u32 {
                let r = (x as f32 / 31.0).powf(2.2);
                let g = 0.25 + 0.5 * (y as f32 / 31.0);
                let b = ((x + y) % 16) as f32 / 64.0;
                data.extend_from_slice(&r.to_le_bytes());
                data.extend_from_slice(&g.to_le_bytes());
                data.extend_from_slice(&b.to_le_bytes());
            }
        }
        let img = JxlImage {
            width: 32,
            height: 32,
            channels: 3,
            bits: 32,
            data,
        };
        let bytes = encode_vardct_codestream(&img, 90.0).expect("encode f32");
        let dec = decode_jxl(&bytes).expect("decode f32");
        assert_eq!((dec.channels, dec.bits, dec.is_float), (3, 32, true));
        // MAE in float samples should be small at quality 90.
        let mut sum = 0.0f64;
        for i in 0..(32 * 32 * 3) as usize {
            let a = f32::from_le_bytes([
                dec.data[i * 4],
                dec.data[i * 4 + 1],
                dec.data[i * 4 + 2],
                dec.data[i * 4 + 3],
            ]);
            let b = f32::from_le_bytes([
                img.data[i * 4],
                img.data[i * 4 + 1],
                img.data[i * 4 + 2],
                img.data[i * 4 + 3],
            ]);
            sum += (a - b).abs() as f64;
        }
        let mae = sum / (32 * 32 * 3) as f64;
        assert!(mae < 0.02, "f32 MAE {mae} too large");
    }

    #[test]
    fn vardct_odd_multigroup_sizes() {
        // 300x201: multi-group + odd edges.
        let img = make_rgb(300, 201, |x, y| {
            [
                (x * 2 % 256) as u8,
                ((y * 3) % 256) as u8,
                (((x + y) * 2) % 256) as u8,
            ]
        });
        let bytes = encode_vardct_codestream(&img, 85.0).expect("encode");
        let dec = decode_jxl(&bytes).expect("decode");
        assert_eq!((dec.width, dec.height), (300, 201));
        let mae = mean_abs_error(&dec, &img);
        assert!(mae < 10.0, "odd multigroup MAE {mae} too large");
    }
    // ----- Phase 4 acceptance (plan §Phase 4) -----

    #[test]
    fn vardct_gradient_mae_below_4_at_quality_85() {
        // Plan: quality = 85 on gradient_u8 -> MAE < 4.0 (u8 levels).
        let img = make_rgb(64, 64, |x, y| {
            [(x * 4) as u8, (y * 4) as u8, ((x + y) * 2) as u8]
        });
        let bytes = encode_vardct_codestream(&img, 85.0).expect("encode");
        let dec = decode_jxl(&bytes).expect("decode");
        let mae = mean_abs_error(&dec, &img);
        assert!(mae < 4.0, "gradient MAE {mae} >= 4.0 at quality 85");
    }

    #[test]
    fn vardct_textures_roundtrip() {
        // Checkerboard (2px period), diagonal gradient, high-frequency
        // sine, and a 256x256 image (largest single-group size).
        let checker = make_rgb(64, 64, |x, _| {
            if x % 2 == 0 {
                [230, 25, 25]
            } else {
                [25, 25, 230]
            }
        });
        let bytes = encode_vardct_codestream(&checker, 85.0).expect("encode checker");
        let dec = decode_jxl(&bytes).expect("decode checker");
        let mae = mean_abs_error(&dec, &checker);
        assert!(mae < 40.0, "checkerboard MAE {mae} too large");

        let diagonal = make_rgb(64, 64, |x, y| {
            [
                ((x + y) * 2).min(255) as u8,
                128,
                255 - ((x + y) * 2).min(255) as u8,
            ]
        });
        let bytes = encode_vardct_codestream(&diagonal, 85.0).expect("encode diagonal");
        let dec = decode_jxl(&bytes).expect("decode diagonal");
        let mae = mean_abs_error(&dec, &diagonal);
        assert!(mae < 12.0, "diagonal gradient MAE {mae} too large");

        let sine = make_rgb(64, 64, |x, _| {
            let v = ((x as f32) / 3.0).sin() * 90.0 + 128.0;
            [v as u8, v as u8, v as u8]
        });
        let bytes = encode_vardct_codestream(&sine, 85.0).expect("encode sine");
        let dec = decode_jxl(&bytes).expect("decode sine");
        let mae = mean_abs_error(&dec, &sine);
        assert!(mae < 12.0, "sine MAE {mae} too large");

        let state = std::cell::Cell::new(0x1234_5678_9ABC_DEF0u64);
        let big = make_rgb(256, 256, |_, _| {
            let s = state.get();
            state.set(
                s.wrapping_mul(6364136223846793005)
                    .wrapping_add(1442695040888963407),
            );
            let v = (((s >> 33) as u32) % 256) as u8;
            [v, 128, 255 - v]
        });
        let bytes = encode_vardct_codestream(&big, 85.0).expect("encode 256x256");
        let dec = decode_jxl(&bytes).expect("decode 256x256");
        assert_eq!((dec.width, dec.height), (256, 256));
    }

    #[test]
    fn vardct_quality_is_monotonic() {
        // Plan: quality = 90 reconstruction error < quality = 50 error.
        let img = make_rgb(64, 64, |x, y| {
            [
                ((x * 3 + y) % 256) as u8,
                ((x + y * 2) % 256) as u8,
                ((x * y) % 256) as u8,
            ]
        });
        let hi = decode_jxl(&encode_vardct_codestream(&img, 90.0).unwrap()).unwrap();
        let lo = decode_jxl(&encode_vardct_codestream(&img, 50.0).unwrap()).unwrap();
        let mae_hi = mean_abs_error(&hi, &img);
        let mae_lo = mean_abs_error(&lo, &img);
        let q97 = decode_jxl(&encode_vardct_codestream(&img, 97.0).unwrap()).unwrap();
        let mae_97 = mean_abs_error(&q97, &img);
        assert!(
            mae_97 < mae_hi,
            "quality 97 MAE {mae_97} not better than 90 {mae_hi}"
        );
        assert!(
            mae_hi < mae_lo,
            "quality 90 MAE {mae_hi} not better than quality 50 MAE {mae_lo}"
        );
    }

    #[test]
    fn vardct_ac_scan_order_matches_natural_order() {
        // The const natural order must match a direct port of
        // hf_pass.rs:156-196 for (8, 8): DC first, then the JPEG-style
        // zigzag with even/odd distance alternation.
        let mut expected: Vec<(u16, u16)> = vec![(0, 0)];
        let bw = 8usize;
        for dist in 1..2 * bw {
            let margin = dist.saturating_sub(bw);
            for order in margin..(dist - margin) {
                let (x, y) = if dist % 2 == 1 {
                    (order, dist - 1 - order)
                } else {
                    (dist - 1 - order, order)
                };
                if x < 1 && y < 1 {
                    continue;
                }
                expected.push((x as u16, y as u16));
            }
        }
        let got: Vec<(u16, u16)> = DCT8_NATURAL_ORDER.to_vec();
        assert_eq!(got, expected);
        assert_eq!(got.len(), 64, "natural order must cover all 64 positions");
        let mut seen = [false; 64];
        for &(e0, e1) in &got {
            seen[e0 as usize * 8 + e1 as usize] = true;
        }
        assert!(
            seen.iter().all(|&s| s),
            "natural order has duplicate positions"
        );
        // Spot-check against the JPEG zigzag transposed:
        // scan position 1 must be (v=1, u=0) per the need_transpose swap.
        assert_eq!(DCT8_NATURAL_ORDER[1], (1, 0));
        assert_eq!(DCT8_NATURAL_ORDER[2], (0, 1));
    }

    #[test]
    fn vardct_dequant_matrix_matches_reference_formula() {
        // Y channel DC element must be 1/560 (params[0] band).
        let m = scaled_dct8_matrices([1.0; 3]);
        assert!((m[1][0] - 1.0 / 560.0).abs() < 1e-6);
        // X channel bands: params [3150, 0, -0.4, -0.4, -0.4, -2.0] with
        // mult(x) = x > 0 ? 1+x : 1/(1-x) shrink for negative params:
        // [3150, 3150, 2250, 1607.14, 1147.96, 382.65]; corner distance
        // sqrt(2) interpolates to the last band.
        let corner = m[0][63];
        assert!(
            (corner - 1.0 / 382.653).abs() < 0.005,
            "corner {corner} != ~{:.6}",
            1.0 / 382.653
        );
        // Symmetry (distance-based weights).
        for c in 0..3 {
            for i in 0..64 {
                let (y, x) = (i / 8, i % 8);
                assert!((m[c][i] - m[c][x * 8 + y]).abs() < 1e-6);
            }
        }
    }

    #[test]
    fn vardct_quantizer_inverts_dequantizer() {
        // For a range of targets and realistic steps, the quantized
        // coefficient's reconstruction must be within half a step-ish of
        // the target (the bias terms shift it slightly).
        let matrices = scaled_dct8_matrices([1.0; 3]);
        let bias = color_xyb::quant_bias();
        let numerator = color_xyb::quant_bias_numerator();
        for m in matrices.iter().flatten() {
            // mul values for global_scale 7000 / 2800 / 900 with the X/Y/B
            // qm scales.
            for mul in [65536.0 * 0.8 / 7000.0, 65536.0 / 2800.0, 65536.0 / 900.0] {
                let step = m * mul;
                let mut t = -3.0f32;
                while t <= 3.0 {
                    let q = quantize_coefficient(t, *m, mul, bias[0], numerator);
                    let rec = dequantize_coefficient(q, *m, mul, bias[0], numerator);
                    assert!(
                        (rec - t).abs() <= (step * 0.75).max(0.02),
                        "q={q} t={t} rec={rec} step={step}"
                    );
                    t += 0.037;
                }
            }
        }
    }

    #[test]
    fn vardct_local_reconstruction_matches_jxl_oxide() {
        let img = make_rgb(64, 64, |x, y| {
            [(x * 4) as u8, (y * 4) as u8, ((x + y) * 2) as u8]
        });
        let bytes = encode_vardct_codestream(&img, 85.0).expect("encode");
        let dec = decode_jxl(&bytes).expect("decode");

        let geom = vardct_geometry(64, 64).unwrap();
        let params = vardct_params(85.0);
        let planes = xyb_planes(&img, &geom).unwrap();
        let matrices = scaled_dct8_matrices(params.matrix_scale);
        let denom = params.global_scale as f32;
        let mul = [65536.0 * 0.8 / denom, 65536.0 / denom, 65536.0 / denom];
        let bias = color_xyb::quant_bias();
        let num = color_xyb::quant_bias_numerator();
        let lf_denom = (params.global_scale * params.quant_lf) as f32;
        let (step_x, step_y, step_b) = (16.0 / lf_denom, 128.0 / lf_denom, 256.0 / lf_denom);

        let pw = geom.padded_width as usize;
        let dc = block_means(&planes, &geom);
        let lf = quantize_lf(&dc, &params);

        let mut recon: [Vec<f32>; 3] = [
            vec![0.0; pw * geom.padded_height as usize],
            vec![0.0; pw * geom.padded_height as usize],
            vec![0.0; pw * geom.padded_height as usize],
        ];
        for by in 0..geom.bh as usize {
            for bx in 0..geom.bw as usize {
                let block = by * geom.bw as usize + bx;
                let mut samples = [[0.0f32; 64]; 3];
                for ch in 0..3 {
                    for y in 0..8 {
                        for x in 0..8 {
                            samples[ch][y * 8 + x] = planes[ch][(by * 8 + y) * pw + bx * 8 + x];
                        }
                    }
                }
                let fx = crate::encode::dct8x8::fdct8x8(&samples[0]);
                let fy = crate::encode::dct8x8::fdct8x8(&samples[1]);
                let fb = crate::encode::dct8x8::fdct8x8(&samples[2]);

                let mut grid = [[0.0f32; 64]; 3];
                // LF DC (decoder-side, after CfL for B).
                let lf_y = lf[0][block] as f32 * step_y;
                grid[0][0] = lf[1][block] as f32 * step_x;
                grid[1][0] = lf_y;
                grid[2][0] = lf[2][block] as f32 * step_b + lf_y;

                let mut qy = [0i32; 64];
                let mut y_rec = [0.0f32; 64];
                for k in 1..64 {
                    qy[k] = quantize_coefficient(fy[k], matrices[1][k], mul[1], bias[1], num);
                    y_rec[k] = dequantize_coefficient(qy[k], matrices[1][k], mul[1], bias[1], num);
                    grid[1][k] = y_rec[k];
                }
                for k in 1..64 {
                    let qx = quantize_coefficient(fx[k], matrices[0][k], mul[0], bias[0], num);
                    grid[0][k] = dequantize_coefficient(qx, matrices[0][k], mul[0], bias[0], num);
                    let qb = quantize_coefficient(
                        fb[k] - y_rec[k],
                        matrices[2][k],
                        mul[2],
                        bias[2],
                        num,
                    );
                    // Decoder adds the reconstructed Y back (HF chroma-from-luma).
                    grid[2][k] =
                        dequantize_coefficient(qb, matrices[2][k], mul[2], bias[2], num) + y_rec[k];
                }
                for ch in 0..3 {
                    let pix = crate::encode::dct8x8::idct8x8_for_test(&grid[ch]);
                    for y in 0..8 {
                        for x in 0..8 {
                            recon[ch][(by * 8 + y) * pw + bx * 8 + x] = pix[y * 8 + x];
                        }
                    }
                }
            }
        }

        // XYB -> linear -> sRGB -> u8, compare with jxl-oxide pixel output.
        let mut agree = 0u32;
        let mut max_local_vs_jxl = 0i32;
        for y in 0..64usize {
            for x in 0..64usize {
                let i = y * pw + x;
                let lin = color_xyb::decode_xyb_for_test(recon[0][i], recon[1][i], recon[2][i]);
                let si = y * 64 + x;
                for ch in 0..3 {
                    let local_u8 =
                        (color_xyb::linear_to_srgb(lin[ch]).clamp(0.0, 1.0) * 255.0).round() as i32;
                    let jxl_u8 = dec.data[si * 3 + ch] as i32;
                    let d = (local_u8 - jxl_u8).abs();
                    max_local_vs_jxl = max_local_vs_jxl.max(d);
                    if d <= 1 {
                        agree += 1;
                    }
                }
            }
        }
        eprintln!(
            "probe: local-vs-jxl max diff {max_local_vs_jxl}, pixels within 1: {agree}/12288"
        );
        assert!(
            max_local_vs_jxl <= 8,
            "local reconstruction diverges from jxl-oxide by {max_local_vs_jxl}"
        );
    }

    /// Plan Phase 5 acceptance: VarDCT output must be substantially smaller
    /// than the lossless modular output for the same image.
    #[test]
    fn vardct_smaller_than_lossless() {
        for (img, smooth) in [
            (
                make_rgb(64, 64, |x, y| {
                    [(x * 4) as u8, (y * 4) as u8, ((x + y) * 2) as u8]
                }),
                true,
            ),
            (
                make_rgb(64, 64, |x, y| {
                    [
                        ((x * 37 + y * 17) % 256) as u8,
                        ((x * 91 + y * 53) % 256) as u8,
                        ((x * 13 + y * 71) % 256) as u8,
                    ]
                }),
                false,
            ),
            (
                make_rgb(256, 256, |x, y| {
                    let s = ((x + y) % 64) as u8;
                    [s, 128, 255 - s]
                }),
                true,
            ),
        ] {
            let lossless = crate::encode::encode_jxl(
                &img,
                &crate::encode::JxlEncodeOptions {
                    quality: 100.0,
                    ..Default::default()
                },
            )
            .unwrap();
            let lossy = encode_vardct_codestream(&img, if smooth { 75.0 } else { 50.0 }).unwrap();
            // "明显小于": at least 2x smaller (actual gains are 4-14x).
            assert!(
                lossy.len() * 2 < lossless.len(),
                "vardct {} bytes not smaller than lossless {}",
                lossy.len(),
                lossless.len()
            );
            // And it still decodes.
            let dec = decode_jxl(&lossy).expect("decode");
            assert_eq!(dec.data.len(), img.data.len());
        }
    }

    #[test]
    fn vardct_f32_local_model_matches_decoder() {
        let w = 16u32;
        let h = 16u32;
        let mut data = Vec::with_capacity((w * h * 3 * 4) as usize);
        for y in 0..h {
            for x in 0..w {
                let r = (x as f32) / (w as f32 - 1.0);
                let g = (y as f32) / (h as f32 - 1.0);
                let b = 0.5f32;
                data.extend_from_slice(&r.to_le_bytes());
                data.extend_from_slice(&g.to_le_bytes());
                data.extend_from_slice(&b.to_le_bytes());
            }
        }
        let img = JxlImage {
            width: w,
            height: h,
            channels: 3,
            bits: 32,
            data,
        };
        let geom = vardct_geometry(16, 16).unwrap();
        let params = vardct_params(80.0);
        let planes = xyb_planes(&img, &geom).unwrap();

        // Local reconstruction with the encoder's exact quantization model.
        let matrices = scaled_dct8_matrices(params.matrix_scale);
        let denom = params.global_scale as f32;
        let qm = [0.8f32.powi(3 - 2), 1.0f32, 0.8f32.powi(2 - 2)];
        let mul = [
            65536.0 * qm[0] / denom,
            65536.0 / denom,
            65536.0 * qm[2] / denom,
        ];
        let bias = color_xyb::quant_bias();
        let num = color_xyb::quant_bias_numerator();
        let lf_denom = (params.global_scale * params.quant_lf) as f32;
        let (step_x, step_y, step_b) = (16.0 / lf_denom, 128.0 / lf_denom, 256.0 / lf_denom);
        let pw = geom.padded_width as usize;
        let dc = block_means(&planes, &geom);
        let lf = quantize_lf(&dc, &params);
        let n_blocks = (geom.bw * geom.bh) as usize;
        let mut recon: [Vec<f32>; 3] = [
            vec![0.0; pw * geom.padded_height as usize],
            vec![0.0; pw * geom.padded_height as usize],
            vec![0.0; pw * geom.padded_height as usize],
        ];
        for by in 0..geom.bh as usize {
            for bx in 0..geom.bw as usize {
                let block = by * geom.bw as usize + bx;
                let mut samples = [[0.0f32; 64]; 3];
                for ch in 0..3 {
                    for y in 0..8 {
                        for x in 0..8 {
                            samples[ch][y * 8 + x] = planes[ch][(by * 8 + y) * pw + bx * 8 + x];
                        }
                    }
                }
                let fx = crate::encode::dct8x8::fdct8x8(&samples[0]);
                let fy = crate::encode::dct8x8::fdct8x8(&samples[1]);
                let fb = crate::encode::dct8x8::fdct8x8(&samples[2]);
                let mut grid = [[0.0f32; 64]; 3];
                let lf_y = lf[0][block] as f32 * step_y;
                grid[0][0] = lf[1][block] as f32 * step_x;
                grid[1][0] = lf_y;
                grid[2][0] = lf[2][block] as f32 * step_b + lf_y;
                let mut y_rec = [0.0f32; 64];
                for k in 1..64 {
                    let q = quantize_coefficient(fy[k], matrices[1][k], mul[1], bias[1], num);
                    y_rec[k] = dequantize_coefficient(q, matrices[1][k], mul[1], bias[1], num);
                    grid[1][k] = y_rec[k];
                }
                for k in 1..64 {
                    let qx = quantize_coefficient(fx[k], matrices[0][k], mul[0], bias[0], num);
                    grid[0][k] = dequantize_coefficient(qx, matrices[0][k], mul[0], bias[0], num);
                    let qb = quantize_coefficient(
                        fb[k] - y_rec[k],
                        matrices[2][k],
                        mul[2],
                        bias[2],
                        num,
                    );
                    grid[2][k] =
                        dequantize_coefficient(qb, matrices[2][k], mul[2], bias[2], num) + y_rec[k];
                }
                for ch in 0..3 {
                    let pix = crate::encode::dct8x8::idct8x8_for_test(&grid[ch]);
                    for y in 0..8 {
                        for x in 0..8 {
                            recon[ch][(by * 8 + y) * pw + bx * 8 + x] = pix[y * 8 + x];
                        }
                    }
                }
            }
        }
        let bytes = encode_vardct_codestream(&img, 80.0).expect("encode");
        let dec = decode_jxl(&bytes).expect("decode");
        let mut max_local_vs_dec = [0.0f32; 3];
        let mut max_local_vs_src = [0.0f32; 3];
        let mut max_dec_vs_src = [0.0f32; 3];
        for yy in 0..16usize {
            for xx in 0..16usize {
                let i = yy * pw + xx;
                let lin = color_xyb::decode_xyb_for_test(recon[0][i], recon[1][i], recon[2][i]);
                let si = (yy * 16 + xx) * 3;
                for ch in 0..3 {
                    let got_dec = f32::from_le_bytes([
                        dec.data[(si + ch) * 4],
                        dec.data[(si + ch) * 4 + 1],
                        dec.data[(si + ch) * 4 + 2],
                        dec.data[(si + ch) * 4 + 3],
                    ]);
                    let src_v = f32::from_le_bytes([
                        img.data[(si + ch) * 4],
                        img.data[(si + ch) * 4 + 1],
                        img.data[(si + ch) * 4 + 2],
                        img.data[(si + ch) * 4 + 3],
                    ]);
                    max_local_vs_dec[ch] = max_local_vs_dec[ch].max((lin[ch] - got_dec).abs());
                    max_local_vs_src[ch] = max_local_vs_src[ch].max((lin[ch] - src_v).abs());
                    max_dec_vs_src[ch] = max_dec_vs_src[ch].max((got_dec - src_v).abs());
                }
            }
        }
        // The encoder's quantization model must predict the decoder's output
        // (any divergence means a bitstream-semantics bug).
        for ch in 0..3 {
            assert!(
                max_local_vs_dec[ch] <= 0.01,
                "local model diverges from decoder by {} on ch{ch}",
                max_local_vs_dec[ch]
            );
            assert!(
                max_dec_vs_src[ch] <= 0.05,
                "decode error {} too large on ch{ch}",
                max_dec_vs_src[ch]
            );
        }
        let _ = (n_blocks, bias, num);
    }
}
