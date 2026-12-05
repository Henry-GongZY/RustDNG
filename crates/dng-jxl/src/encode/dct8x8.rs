//! 8x8 forward DCT, the exact inverse of `jxl-render`'s inverse DCT used
//! for `TransformType::Dct8` VarDCT blocks.
//!
//! Decoder reference (jxl-render-0.11.3):
//! - `src/vardct/generic/transform.rs:221-223` `transform_dct`: Dct8 blocks
//!   run `dct_2d(coeff, DctDirection::Inverse)`.
//! - `src/vardct/generic/dct.rs:93-107,132-141` `dct_2d`: 1D DCT on every
//!   row, in-place transpose, 1D DCT on every row again, transpose back.
//! - `src/vardct/generic/dct.rs:144-172` `dct4` butterflies and
//!   `dct.rs:203-246` the n=8 butterfly (forward + inverse branches).
//!
//! The basis is the orthonormal DCT-II/III pair (per the crate's own tests
//! in `dct.rs:295-435`):
//! - forward:  `c[k] = (1/8) * sum_n f[n] * cos(pi*(2n+1)*k/16) * (sqrt(2)
//!   if k > 0)`
//! - inverse:  `f[n] = c[0] + sum_{k>0} sqrt(2) * c[k] *
//!   cos(pi*(2n+1)*k/16)`
//!
//! NOTE (plan Pitfall 5): this differs from libjpeg's non-orthonormal
//! scaling; the coefficients below are ported verbatim from `dct.rs` rather
//! than derived from generic formulas, so the forward transform here is the
//! precise floating-point inverse of the reference decoder's IDCT.

/// Row-major 8x8 block: `block[y * 8 + x]`, `y` = row (vertical), `x` =
/// column (horizontal).
pub type Block8x8 = [f32; 64];

/// Forward 8x8 DCT matching `jxl-render`'s `dct_2d(.., Forward)` on an 8x8
/// subgrid (rows, transpose, rows, transpose back).
pub fn fdct8x8(block: &Block8x8) -> Block8x8 {
    let mut out = *block;
    // Row pass (horizontal DCT along x).
    for y in 0..8 {
        let row = &mut out[y * 8..][..8];
        let mut scratch = [0.0f32; 8];
        dct8(row, &mut scratch, Direction::Forward);
    }
    transpose(&mut out);
    // Column pass: after transposing, columns of the original block are
    // rows; the second row pass is another horizontal DCT over what are now
    // the original y values.
    for y in 0..8 {
        let row = &mut out[y * 8..][..8];
        let mut scratch = [0.0f32; 8];
        dct8(row, &mut scratch, Direction::Forward);
    }
    transpose(&mut out);
    out
}

/// In-place transpose of an 8x8 block (mirrors `dct_2d`'s swap loops,
/// `dct.rs:99-107`).
fn transpose(block: &mut Block8x8) {
    for dy in 0..8 {
        for dx in (dy + 1)..8 {
            block.swap(dy * 8 + dx, dx * 8 + dy);
        }
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Direction {
    Forward,
    /// Only exercised by the test-suite's reference IDCT (the production
    /// encoder path never needs the inverse transform).
    #[cfg_attr(not(test), allow(dead_code))]
    Inverse,
}

/// Port of `jxl-render`'s 1D `dct` n=8 branch (`dct.rs:203-246`).
fn dct8(io: &mut [f32], _scratch: &mut [f32; 8], direction: Direction) {
    debug_assert_eq!(io.len(), 8);
    // sec_half(8) = SEC_HALF_SMALL[1] (dct_common.rs:15-20).
    // Precision kept identical to the reference table (f32-rounded at use).
    #[allow(clippy::excessive_precision)]
    const SEC: [f32; 4] = [
        0.5097955791041592,
        0.6013448869350453,
        0.8999762231364156,
        2.5629154477415055,
    ];
    match direction {
        Direction::Forward => {
            let input0 = [
                (io[0] + io[7]) / 2.0,
                (io[1] + io[6]) / 2.0,
                (io[2] + io[5]) / 2.0,
                (io[3] + io[4]) / 2.0,
            ];
            let input1 = [
                (io[0] - io[7]) * SEC[0] / 2.0,
                (io[1] - io[6]) * SEC[1] / 2.0,
                (io[2] - io[5]) * SEC[2] / 2.0,
                (io[3] - io[4]) * SEC[3] / 2.0,
            ];
            let output0 = dct4(input0, Direction::Forward);
            for (idx, v) in output0.into_iter().enumerate() {
                io[idx * 2] = v;
            }
            let mut output1 = dct4(input1, Direction::Forward);
            output1[0] *= std::f32::consts::SQRT_2;
            for idx in 0..3 {
                io[idx * 2 + 1] = output1[idx] + output1[idx + 1];
            }
            io[7] = output1[3];
        }
        Direction::Inverse => {
            let input0 = [io[0], io[2], io[4], io[6]];
            let input1 = [
                io[1] * std::f32::consts::SQRT_2,
                io[3] + io[1],
                io[5] + io[3],
                io[7] + io[5],
            ];
            let output0 = dct4(input0, Direction::Inverse);
            let output1 = dct4(input1, Direction::Inverse);
            for (idx, &sec) in SEC.iter().enumerate() {
                let r = output1[idx] * sec;
                io[idx] = output0[idx] + r;
                io[7 - idx] = output0[idx] - r;
            }
        }
    }
}

/// Port of `jxl-render`'s `dct4` (`dct.rs:144-172`).
fn dct4(input: [f32; 4], direction: Direction) -> [f32; 4] {
    let sec0 = 0.5411961;
    let sec1 = 1.306563;

    match direction {
        Direction::Forward => {
            let sum03 = input[0] + input[3];
            let sum12 = input[1] + input[2];
            let tmp0 = (input[0] - input[3]) * sec0;
            let tmp1 = (input[1] - input[2]) * sec1;
            let out0 = (tmp0 + tmp1) / 4.0;
            let out1 = (tmp0 - tmp1) / 4.0;

            [
                (sum03 + sum12) / 4.0,
                out0 * std::f32::consts::SQRT_2 + out1,
                (sum03 - sum12) / 4.0,
                out1,
            ]
        }
        Direction::Inverse => {
            let tmp0 = input[1] * std::f32::consts::SQRT_2;
            let tmp1 = input[1] + input[3];
            let out0 = (tmp0 + tmp1) * sec0;
            let out1 = (tmp0 - tmp1) * sec1;
            let sum02 = input[0] + input[2];
            let sub02 = input[0] - input[2];

            [sum02 + out0, sub02 + out1, sub02 - out1, sum02 - out0]
        }
    }
}

/// Test-only inverse DCT (the decoder's exact `dct_2d(.., Inverse)`),
/// used by the vardct roundtrip diagnostics.
#[cfg(test)]
pub(crate) fn idct8x8_for_test(block: &Block8x8) -> Block8x8 {
    let mut out = *block;
    for y in 0..8 {
        let mut scratch = [0.0f32; 8];
        dct8(&mut out[y * 8..][..8], &mut scratch, Direction::Inverse);
    }
    transpose(&mut out);
    for y in 0..8 {
        let mut scratch = [0.0f32; 8];
        dct8(&mut out[y * 8..][..8], &mut scratch, Direction::Inverse);
    }
    transpose(&mut out);
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Reference inverse 8x8 DCT, ported verbatim from
    /// `jxl-render-0.11.3/src/vardct/generic/dct.rs` (`dct_2d` +
    /// 1D `dct`, Inverse direction) — the transform the decoder actually
    /// runs on Dct8 blocks.
    fn idct8x8_ref(block: &Block8x8) -> Block8x8 {
        let mut out = *block;
        for y in 0..8 {
            let mut scratch = [0.0f32; 8];
            dct8(&mut out[y * 8..][..8], &mut scratch, Direction::Inverse);
        }
        transpose(&mut out);
        for y in 0..8 {
            let mut scratch = [0.0f32; 8];
            dct8(&mut out[y * 8..][..8], &mut scratch, Direction::Inverse);
        }
        transpose(&mut out);
        out
    }

    fn lcg(state: &mut u64) -> f32 {
        *state = state
            .wrapping_mul(6364136223846793005)
            .wrapping_add(1442695040888963407);
        ((*state >> 33) as u32) as f32 / u32::MAX as f32 * 2.0 - 1.0
    }

    #[test]
    fn dct8x8_roundtrip_matches_idct() {
        let mut state = 0xDEADBEEFCAFEBABEu64;

        // Constant block: DC must carry the full value, AC ~ 0.
        let constant = [0.7f32; 64];
        let coeff = fdct8x8(&constant);
        assert!(
            (coeff[0] - 0.7).abs() < 1e-5,
            "constant block DC {} != 0.7",
            coeff[0]
        );
        for &v in &coeff[1..] {
            assert!(v.abs() < 1e-5, "constant block AC {v} not ~0");
        }

        // Unit impulse.
        let mut impulse = [0.0f32; 64];
        impulse[3 * 8 + 5] = 1.0;
        let coeff = fdct8x8(&impulse);
        let rec = idct8x8_ref(&coeff);
        for (i, &v) in rec.iter().enumerate() {
            let expected = if i == 3 * 8 + 5 { 1.0 } else { 0.0 };
            assert!(
                (v - expected).abs() < 1e-5,
                "impulse roundtrip {i}: {v} != {expected}"
            );
        }

        // High-frequency checkerboard: energy must concentrate at the
        // (u=7, v=7) corner and the reconstruction must roundtrip.
        let checker: Block8x8 = std::array::from_fn(|i| {
            let (y, x) = (i / 8, i % 8);
            if (x + y) % 2 == 0 {
                1.0
            } else {
                -1.0
            }
        });
        let coeff = fdct8x8(&checker);
        assert!(coeff[0].abs() < 1e-5, "checkerboard DC {} != 0", coeff[0]);
        let corner = coeff[7 * 8 + 7];
        assert!(
            corner.abs() > 0.5,
            "checkerboard corner coefficient {corner} too small"
        );
        for (i, &v) in coeff.iter().enumerate() {
            if i != 7 * 8 + 7 {
                assert!(
                    v.abs() <= corner.abs(),
                    "checkerboard coefficient {i} = {v} exceeds corner |{corner}|"
                );
            }
        }
        let rec = idct8x8_ref(&coeff);
        for (i, (&orig, &rec)) in checker.iter().zip(&rec).enumerate() {
            assert!(
                (orig - rec).abs() < 1e-5,
                "checkerboard roundtrip {i}: {rec} != {orig}"
            );
        }

        // Random blocks, both composition orders.
        for _ in 0..64 {
            let block: Block8x8 = std::array::from_fn(|_| lcg(&mut state) * 3.0);
            let coeff = fdct8x8(&block);
            let rec = idct8x8_ref(&coeff);
            for (i, (&orig, &rec)) in block.iter().zip(&rec).enumerate() {
                assert!(
                    (orig - rec).abs() < 1e-5,
                    "random fdct->idct roundtrip {i}: {rec} != {orig}"
                );
            }
            let block2: Block8x8 = std::array::from_fn(|_| lcg(&mut state) * 3.0);
            let rec2 = fdct8x8(&idct8x8_ref(&block2));
            for (i, (&orig, &rec)) in block2.iter().zip(&rec2).enumerate() {
                assert!(
                    (orig - rec).abs() < 1e-5,
                    "random idct->fdct roundtrip {i}: {rec} != {orig}"
                );
            }
        }
    }

    #[test]
    fn fdct_matches_orthonormal_dct2_definition() {
        // c[u][v] = (1/64) sum_{x,y} f[y][x] * B_u(x) * B_v(y),
        // B_0 = 1, B_k(n) = sqrt(2) * cos(pi*(2n+1)*k/16).
        // (Layout: row index = vertical frequency v, column index =
        // horizontal frequency u.)
        let mut state = 0x1234567890ABCDEFu64;
        for _ in 0..16 {
            let block: Block8x8 = std::array::from_fn(|_| lcg(&mut state));
            let coeff = fdct8x8(&block);
            for v in 0..8u32 {
                for u in 0..8u32 {
                    let mut expected = 0.0f64;
                    for y in 0..8u32 {
                        for x in 0..8u32 {
                            let bu = if u == 0 {
                                1.0
                            } else {
                                std::f64::consts::SQRT_2
                                    * ((u as f64 * (2.0 * x as f64 + 1.0) / 8.0)
                                        * std::f64::consts::FRAC_PI_2)
                                        .cos()
                            };
                            let bv = if v == 0 {
                                1.0
                            } else {
                                std::f64::consts::SQRT_2
                                    * ((v as f64 * (2.0 * y as f64 + 1.0) / 8.0)
                                        * std::f64::consts::FRAC_PI_2)
                                        .cos()
                            };
                            expected += block[(y * 8 + x) as usize] as f64 * bu * bv;
                        }
                    }
                    expected /= 64.0;
                    let actual = coeff[(v * 8 + u) as usize] as f64;
                    assert!(
                        (expected - actual).abs() < 1e-4,
                        "coefficient (u={u}, v={v}): {actual} != {expected}"
                    );
                }
            }
        }
    }
}
