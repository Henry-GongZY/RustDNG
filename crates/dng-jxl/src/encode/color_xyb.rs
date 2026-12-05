//! XYB colour-space forward transform (linear RGB -> XYB), the exact
//! mathematical inverse of `jxl-color`'s decoder-side XYB -> linear RGB
//! pipeline. Also carries the f16-quantized quantization-bias constants
//! shared with the VarDCT dequantization writer.
//!
//! Decoder reference (jxl-color-0.10.2):
//! - `src/xyb.rs:35-59` `run_generic`: XYB -> absorbance values:
//!   `g_l = Y + X - cbrt(ob)`, output `(g³ + ob) * itscale` per channel with
//!   `itscale = 255.0 / intensity_target` (`= 1.0` for the default
//!   `intensity_target = 255.0`, `src/header.rs:326`).
//! - `src/convert.rs:271-289` `ColorTransform::with_builder` (XYB source):
//!   ops are `XybToMixedLms` (= `xyb::run`) then `Matrix(oim.inv_mat)`
//!   (`src/ciexyz.rs:30-36` row-major `matmul3vec`), yielding linear sRGB.
//! - `src/header.rs:638-654` default `OpsinInverseMatrix`. All fields are
//!   F16 (`read_f16_as_f32`), so the encoder quantizes every constant to
//!   f16 (IEEE round-to-nearest-even via the `half` crate) before use —
//!   otherwise the roundtrip inherits up to ~2e-3 relative error.
//! - `src/tf/srgb.rs`: sRGB transfer curve. The decoder applies a fast
//!   polynomial approximation (`linear_to_srgb`); the standard piecewise
//!   formula below differs by ~1e-4, negligible next to u8 quantization.

use std::sync::OnceLock;

/// Default `OpsinInverseMatrix::inv_mat` (jxl-color header.rs:642-646).
const INV_MAT_SPEC: [f64; 9] = [
    11.031566901960783,
    -9.866943921568629,
    -0.16462299647058826,
    -3.254147380392157,
    4.418770392156863,
    -0.16462299647058826,
    -3.6588512862745097,
    2.7129230470588235,
    1.9459282392156863,
];

/// Default `OpsinInverseMatrix::opsin_bias` (jxl-color header.rs:647).
const OPSIN_BIAS_SPEC: [f64; 3] = [-0.0037930732552754493; 3];

/// Default `OpsinInverseMatrix::quant_bias` (jxl-color header.rs:648-652),
/// per VarDCT channel [X, Y, B].
const QUANT_BIAS_SPEC: [f64; 3] = [
    1.0 - 0.05465007330715401,
    1.0 - 0.07005449891748593,
    1.0 - 0.049935103337343655,
];

/// Default `OpsinInverseMatrix::quant_bias_numerator` (jxl-color
/// header.rs:653).
const QUANT_BIAS_NUMERATOR_SPEC: f64 = 0.145;

/// Default `ToneMapping::intensity_target` (jxl-color header.rs:326); the
/// codestream always leaves the tone-mapping bundle at its default, so
/// `itscale = 255 / 255 = 1.0`.
const INTENSITY_TARGET: f32 = 255.0;

/// Quantize exactly like the decoder's `read_f16_as_f32` roundtrip.
fn f16(x: f64) -> f32 {
    half::f16::from_f32(x as f32).to_f32()
}

/// f16-quantized quantization bias per VarDCT channel [X, Y, B]
/// (`jxl-render vardct/mod.rs:485-531` dequantizes `|q| <= 1` coefficients
/// with `q * quant_bias[channel]`).
pub fn quant_bias() -> [f32; 3] {
    static BIAS: OnceLock<[f32; 3]> = OnceLock::new();
    *BIAS.get_or_init(|| QUANT_BIAS_SPEC.map(f16))
}

/// f16-quantized quantization bias numerator (`q -= numerator / q` for
/// `|q| > 1`, `jxl-render vardct/mod.rs:526-529`).
pub fn quant_bias_numerator() -> f32 {
    static NUM: OnceLock<f32> = OnceLock::new();
    *NUM.get_or_init(|| f16(QUANT_BIAS_NUMERATOR_SPEC))
}

struct XybConstants {
    /// Forward matrix: (L, M, S) = forward_mat x (r, g, b); the exact
    /// inverse of the decoder's f16-rounded `inv_mat`.
    forward_mat: [f32; 9],
    /// f16-rounded `inv_mat` (decoder-side matrix, used by the roundtrip
    /// tests).
    #[cfg_attr(not(test), allow(dead_code))]
    inv_mat: [f32; 9],
    opsin_bias: [f32; 3],
    cbrt_opsin_bias: [f32; 3],
}

fn xyb_constants() -> &'static XybConstants {
    static XYB: OnceLock<XybConstants> = OnceLock::new();
    XYB.get_or_init(|| {
        let inv_mat: [f32; 9] = INV_MAT_SPEC.map(f16);
        let opsin_bias: [f32; 3] = OPSIN_BIAS_SPEC.map(f16);
        let forward_mat = matinv(&inv_mat);
        XybConstants {
            forward_mat,
            inv_mat,
            cbrt_opsin_bias: opsin_bias.map(|v| v.cbrt()),
            opsin_bias,
        }
    })
}

/// 3x3 row-major matrix inverse, ported verbatim from
/// `jxl-color-0.10.2/src/ciexyz.rs:39-54` `matinv`.
fn matinv(mat: &[f32; 9]) -> [f32; 9] {
    let det = mat[0] * (mat[4] * mat[8] - mat[5] * mat[7])
        + mat[1] * (mat[5] * mat[6] - mat[3] * mat[8])
        + mat[2] * (mat[3] * mat[7] - mat[4] * mat[6]);
    [
        (mat[4] * mat[8] - mat[5] * mat[7]) / det,
        (mat[7] * mat[2] - mat[8] * mat[1]) / det,
        (mat[1] * mat[5] - mat[2] * mat[4]) / det,
        (mat[5] * mat[6] - mat[3] * mat[8]) / det,
        (mat[8] * mat[0] - mat[6] * mat[2]) / det,
        (mat[2] * mat[3] - mat[0] * mat[5]) / det,
        (mat[3] * mat[7] - mat[4] * mat[6]) / det,
        (mat[6] * mat[1] - mat[7] * mat[0]) / det,
        (mat[0] * mat[4] - mat[1] * mat[3]) / det,
    ]
}

/// Forward XYB transform of linear-light sRGB samples: returns `[X, Y, B]`.
///
/// Exact inverse of the decoder chain `xyb::run` + `Matrix(inv_mat)`
/// (jxl-color xyb.rs:35-59, convert.rs:271-289). `intensity_target` is the
/// codestream default (255.0) so `itscale == 1.0`.
pub fn linear_rgb_to_xyb(r: f32, g: f32, b: f32) -> [f32; 3] {
    let c = xyb_constants();
    let m = &c.forward_mat;

    // Absorbance values (decoder calls these Mixed LMS): the inverse of the
    // decoder's `Matrix(inv_mat)` step.
    let l = m[0] * r + m[1] * g + m[2] * b;
    let m_abs = m[3] * r + m[4] * g + m[5] * b;
    let s = m[6] * r + m[7] * g + m[8] * b;

    // Inverse of `run_generic`: value = (g³ + ob) * itscale  =>
    // g = cbrt(value / itscale - ob).  itscale = 255/255 = 1.
    let itscale = 255.0 / INTENSITY_TARGET;
    let g_l = (l / itscale - c.opsin_bias[0]).cbrt();
    let g_m = (m_abs / itscale - c.opsin_bias[1]).cbrt();
    let g_s = (s / itscale - c.opsin_bias[2]).cbrt();

    // Inverse of the decoder's L/M/S decorrelation matrix [1,1,0;-1,1,0;0,0,1]:
    // `Y + X = g_l + cbrt(ob)`, `Y - X = g_m + cbrt(ob)`, `B = g_s + cbrt(ob)`.
    let l_sum = g_l + c.cbrt_opsin_bias[0];
    let m_sum = g_m + c.cbrt_opsin_bias[1];
    [
        (l_sum - m_sum) / 2.0,
        (l_sum + m_sum) / 2.0,
        g_s + c.cbrt_opsin_bias[2],
    ]
}

/// sRGB electro-optical transfer -> linear light (IEC 61966-2-1). Used for
/// 8/16-bit integer sources before the XYB transform.
pub fn srgb_to_linear(v: f32) -> f32 {
    let a = v.abs();
    let lin = if a <= 0.04045 {
        a / 12.92
    } else {
        ((a + 0.055) / 1.055).powf(2.4)
    };
    lin.copysign(v)
}

/// Linear light -> sRGB electro-optical transfer.
pub fn linear_to_srgb(v: f32) -> f32 {
    let a = v.abs();
    let enc = if a <= 0.0031308 {
        a * 12.92
    } else {
        1.055 * a.powf(1.0 / 2.4) - 0.055
    };
    enc.copysign(v)
}

/// Test-only decoder-side XYB -> linear RGB (ports `xyb::run` + the
/// `inv_mat` multiply), for roundtrip diagnostics against jxl-oxide.
#[cfg(test)]
pub(crate) fn decode_xyb_for_test(x: f32, y: f32, b: f32) -> [f32; 3] {
    let c = xyb_constants();
    let ob = c.opsin_bias;
    let itscale = 255.0 / INTENSITY_TARGET;
    let cbrt_ob = ob.map(|v| v.cbrt());

    let g_l = y + x - cbrt_ob[0];
    let g_m = y - x - cbrt_ob[1];
    let g_s = b - cbrt_ob[2];

    let l = (g_l * g_l).mul_add(g_l, ob[0]) * itscale;
    let m = (g_m * g_m).mul_add(g_m, ob[1]) * itscale;
    let s = (g_s * g_s).mul_add(g_s, ob[2]) * itscale;

    let inv = &c.inv_mat;
    [
        inv[0] * l + inv[1] * m + inv[2] * s,
        inv[3] * l + inv[4] * m + inv[5] * s,
        inv[6] * l + inv[7] * m + inv[8] * s,
    ]
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Ported verbatim from `jxl-color-0.10.2/src/xyb.rs:35-59`
    /// (`run_generic`) — the decoder-side XYB -> absorbance step — followed
    /// by the decoder's `Matrix(inv_mat)` (convert.rs:271-289,
    /// ciexyz.rs:30-36). Uses the crate's f16-rounded constants, exactly as
    /// the real decoder does.
    fn decode_xyb_ref(x: f32, y: f32, b: f32) -> [f32; 3] {
        let c = xyb_constants();
        let ob = c.opsin_bias;
        let itscale = 255.0 / INTENSITY_TARGET;
        let cbrt_ob = ob.map(|v| v.cbrt());

        let g_l = y + x - cbrt_ob[0];
        let g_m = y - x - cbrt_ob[1];
        let g_s = b - cbrt_ob[2];

        let l = (g_l * g_l).mul_add(g_l, ob[0]) * itscale;
        let m = (g_m * g_m).mul_add(g_m, ob[1]) * itscale;
        let s = (g_s * g_s).mul_add(g_s, ob[2]) * itscale;

        let inv = &c.inv_mat;
        [
            inv[0] * l + inv[1] * m + inv[2] * s,
            inv[3] * l + inv[4] * m + inv[5] * s,
            inv[6] * l + inv[7] * m + inv[8] * s,
        ]
    }

    /// Simple deterministic LCG so the test has no external dependencies.
    fn lcg(state: &mut u64) -> f32 {
        *state = state
            .wrapping_mul(6364136223846793005)
            .wrapping_add(1442695040888963407);
        let v = ((*state >> 33) as u32) as f32 / u32::MAX as f32;
        v * 2.0 - 1.0
    }

    #[test]
    fn xyb_roundtrip_matches_jxl_color_inverse() {
        let mut cases: Vec<(f32, f32, f32)> = vec![
            (0.0, 0.0, 0.0),
            (1.0, 1.0, 1.0),
            (0.5, 0.5, 0.5),
            (0.1, 0.1, 0.1),
            (0.9, 0.9, 0.9),
            (1.0, 0.0, 0.0),
            (0.0, 1.0, 0.0),
            (0.0, 0.0, 1.0),
            (0.25, 0.5, 0.75),
            (0.73, 0.11, 0.42),
        ];
        let mut state = 0x9E3779B97F4A7C15u64;
        for _ in 0..256 {
            let r = (lcg(&mut state) + 1.0) / 2.0;
            let g = (lcg(&mut state) + 1.0) / 2.0;
            let b = (lcg(&mut state) + 1.0) / 2.0;
            cases.push((r, g, b));
        }

        let mut max_err = 0.0f32;
        for (r, g, b) in cases {
            let [x, y, bx] = linear_rgb_to_xyb(r, g, b);
            let [r2, g2, b2] = decode_xyb_ref(x, y, bx);
            for (orig, rec) in [(r, r2), (g, g2), (b, b2)] {
                let err = (orig - rec).abs();
                max_err = max_err.max(err);
                assert!(
                    err < 1e-4,
                    "xyb roundtrip error {err} for ({r}, {g}, {b}) -> ({r2}, {g2}, {b2})"
                );
            }
        }
        assert!(max_err < 1e-4);
    }

    #[test]
    fn forward_mat_is_inverse_of_inv_mat() {
        let c = xyb_constants();
        // identity checks on unit vectors and a few mixed vectors
        for vec in [
            [1.0, 0.0, 0.0],
            [0.0, 1.0, 0.0],
            [0.0, 0.0, 1.0],
            [0.3, 0.7, 0.1],
        ] {
            let through = [
                c.forward_mat[0] * vec[0] + c.forward_mat[1] * vec[1] + c.forward_mat[2] * vec[2],
                c.forward_mat[3] * vec[0] + c.forward_mat[4] * vec[1] + c.forward_mat[5] * vec[2],
                c.forward_mat[6] * vec[0] + c.forward_mat[7] * vec[1] + c.forward_mat[8] * vec[2],
            ];
            let back = [
                c.inv_mat[0] * through[0] + c.inv_mat[1] * through[1] + c.inv_mat[2] * through[2],
                c.inv_mat[3] * through[0] + c.inv_mat[4] * through[1] + c.inv_mat[5] * through[2],
                c.inv_mat[6] * through[0] + c.inv_mat[7] * through[1] + c.inv_mat[8] * through[2],
            ];
            for (orig, rec) in vec.iter().zip(back) {
                assert!(
                    (orig - rec).abs() < 1e-5,
                    "matinv mismatch {vec:?} -> {through:?} -> {back:?}"
                );
            }
        }
    }

    #[test]
    fn srgb_tf_roundtrip() {
        for i in 0..=255u32 {
            let v = i as f32 / 255.0;
            let lin = srgb_to_linear(v);
            let back = linear_to_srgb(lin);
            assert!((v - back).abs() < 1e-5, "srgb tf roundtrip {v} -> {back}");
        }
    }
}
