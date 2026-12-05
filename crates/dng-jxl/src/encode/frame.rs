//! Frame header + TOC writers, matching the `jxl-frame` bundle parsers for
//! simple modular and VarDCT still frames.

use super::bitwriter::{write_u32_spec, BitWriter};
use crate::JxlError;

/// `FrameFlags::SKIP_ADAPTIVE_LF_SMOOTHING` (jxl-frame-0.12.1/src/header.rs:452).
///
/// The encoder does not model the decoder-side adaptive LF smoothing
/// (jxl-render `vardct/mod.rs:186-194` applies it only when this flag is
/// clear), so it is always set: the quantized LF image is decoded exactly
/// as written.
pub const FLAG_SKIP_ADAPTIVE_LF_SMOOTHING: u64 = 0x80;

/// Write the FrameHeader for a regular VarDCT still frame with
/// `xyb_encoded = true`.
///
/// Field order mirrors `jxl-frame-0.12.1/src/header.rs:9-134`
/// `FrameHeader::parse`. Notable conditional-field consequences:
/// - `do_ycbcr` is `cond(!all_default && !xyb_encoded)` — not read.
/// - `group_size_shift` is `cond(encoding == Encoding::Modular)` — not
///   read; the VarDct default (1) pins `group_dim` to 256 (header.rs:31,
///   header.rs:299-301).
/// - `x_qm_scale` (3 bits) / `b_qm_scale` (3 bits) ARE read for
///   `xyb_encoded && VarDct` (header.rs:32-39); defaults 3 and 2.
/// - `upsampling` / `passes` / `have_crop` / blending / `is_last` / `name`
///   are all read for non-all-default normal frames.
pub fn write_frame_header_vardct(w: &mut BitWriter, alpha: bool) {
    // Channel quantization multipliers: x_qm_scale = 3, b_qm_scale = 2 (the
    // jxl-render vardct/mod.rs:452-456 defaults). Fine per-channel tuning is
    // done through the custom dequant-matrix weights instead.
    const X_QM_SCALE: u32 = 3;
    const B_QM_SCALE: u32 = 2;
    debug_assert!((1..=7).contains(&X_QM_SCALE));
    debug_assert!((1..=7).contains(&B_QM_SCALE));
    // all_default = false.
    w.write_bits(0, 1);
    // frame_type: Bundle(FrameType), 2 bits, RegularFrame = 0.
    w.write_bits(0, 2);
    // encoding: 1 bit — VarDct = 0.
    w.write_bits(0, 1);
    // flags: Bundle(FrameFlags) = U64 (bitstream.rs:246-261 read_u64:
    // selector 0 -> 0 bits; selector 2 -> u(8) + 17).
    let flags = FLAG_SKIP_ADAPTIVE_LF_SMOOTHING; // 0x80
    debug_assert!((17..=272).contains(&flags));
    w.write_bits(2, 2); // selector 2: 8-bit payload + 17
    w.write_bits(flags - 17, 8);
    // do_ycbcr: cond(!all_default && !xyb_encoded) — skipped (xyb_encoded).
    // jpeg_upsampling: cond(do_ycbcr && ...) — skipped.
    // upsampling: U32(1, 2, 4, 8) -> selector 0.
    w.write_bits(0, 2);
    // ec_upsampling: one per extra channel, U32(1, 2, 4, 8) selector 0.
    if alpha {
        w.write_bits(0, 2);
    }
    // group_size_shift: cond(encoding == Modular) — skipped for VarDct;
    // default 1 -> group_dim = 128 << 1 = 256.
    // x_qm_scale: u(3) (default 3, header.rs:206-212).
    w.write_bits(X_QM_SCALE as u64, 3);
    // b_qm_scale: u(3) (default 2).
    w.write_bits(B_QM_SCALE as u64, 3);
    // passes: num_passes = U32(1, 2, 3, 4 + u(3)) -> selector 0 (1 pass);
    // num_ds/shift/downsample/last_pass all cond(num_passes != 1) — skipped.
    w.write_bits(0, 2);
    // lf_level: cond(LfFrame) — skipped.
    // have_crop = false.
    w.write_bits(0, 1);
    // x0/y0/width/height: cond(have_crop) — skipped.
    // blending_info: Bundle(BlendingInfo):
    //   mode = Bundle(BlendMode): read_u32(0, 1, 2, 3 + U(2)) -> Replace = 0
    //   selector 0; alpha_channel/clamp cond(Blend|MulAdd|Mul) — skipped;
    //   source cond(!resets_canvas(Replace, no-crop canvas)) — skipped.
    w.write_bits(0, 2);
    // ec_blending_info: one per extra channel (mode Replace, selector 0).
    if alpha {
        w.write_bits(0, 2);
    }
    // duration / timecode: cond(animation) — skipped.
    // is_last = true.
    w.write_bits(1, 1);
    // save_as_reference: cond(!all_default && !LfFrame && !is_last) — skipped.
    // resets_canvas: cond(false) — no bits.
    // save_before_ct: cond(!all_default && (ReferenceOnly || (resets_canvas
    // && (!is_last && ...)))) — is_last = true -> skipped.
    // name: Bundle(Name): len = U32(0, u(4), 16 + u(5), 48 + u(10))
    // selector 0, no bytes.
    w.write_bits(0, 2);
    // restoration_filter: Bundle(RestorationFilter):
    //   all_default = false (filter.rs:163-168 RestorationFilter bundle).
    w.write_bits(0, 1);
    //   gab: Bundle(Gabor) — gab_enabled = false (rest skipped,
    //   filter.rs:20-24).
    w.write_bits(0, 1);
    //   epf: Bundle(EdgePreservingFilter) — iters = u(2) = 0 (rest skipped).
    w.write_bits(0, 2);
    //   extensions: u64 0 (2-bit selector 0).
    w.write_bits(0, 2);
    // extensions: u64 0 (2-bit selector 0).
    w.write_bits(0, 2);
}

/// Write the FrameHeader for a regular modular still frame.
///
/// `alpha` controls the ec_blending_info count (one entry per extra
/// channel).
pub fn write_frame_header(w: &mut BitWriter, alpha: bool) {
    // all_default = false.
    w.write_bits(0, 1);
    // frame_type: Bundle(FrameType) — 2 bits, RegularFrame = 0.
    w.write_bits(0, 2);
    // encoding: 1 bit — Modular = 1.
    w.write_bits(1, 1);
    // flags: Bundle(FrameFlags) = u64 0 (2-bit selector 0).
    w.write_bits(0, 2);
    // do_ycbcr: cond(!all_default && !xyb_encoded) = false.
    w.write_bits(0, 1);
    // encoded_color_channels: computed, no bits.
    // jpeg_upsampling: cond(do_ycbcr && ...) — skipped.
    // upsampling: U32(1, 2, 4, 8) -> selector 0.
    w.write_bits(0, 2);
    // ec_upsampling: one per extra channel, U32(1, 2, 4, 8) selector 0.
    if alpha {
        w.write_bits(0, 2);
    }
    // group_size_shift = u(2): 1 -> group_dim 256.
    w.write_bits(1, 2);
    // x_qm_scale / b_qm_scale: cond(!all_default && xyb && VarDct) — skipped.
    // passes: num_passes = U32(1, 2, 3, 4 + u(3)) -> selector 0; rest
    // skipped (num_passes == 1).
    w.write_bits(0, 2);
    // lf_level: cond(LfFrame) — skipped.
    // have_crop = false.
    w.write_bits(0, 1);
    // x0/y0/width/height: cond(have_crop) — skipped.
    // blending_info: Bundle(BlendingInfo):
    //   mode = Bundle(BlendMode): read_u32(0,1,2,3+U(2)) -> Replace=0 selector 0.
    w.write_bits(0, 2);
    //   alpha_channel / clamp: cond(Blend || MulAdd || Mul) — skipped.
    //   source: cond(!resets_canvas(mode, no-crop canvas)) — resets_canvas
    //   is true for Replace + full canvas -> skipped.
    // ec_blending_info: one per extra channel, same encoding.
    if alpha {
        w.write_bits(0, 2); // mode Replace
    }
    // duration / timecode: cond(animation) — skipped.
    // is_last = true.
    w.write_bits(1, 1);
    // save_as_reference: cond(!all_default && !LfFrame && !is_last) — skipped.
    // resets_canvas: cond(false) — no bits.
    // save_before_ct: cond(!all_default && (ReferenceOnly || (resets_canvas
    // && (!is_last && ...)))) — false -> skipped.
    // name: Bundle(Name): len = U32(0, u(4), 16 + u(5), 48 + u(10)) selector 0.
    w.write_bits(0, 2);
    // restoration_filter: all_default = false;
    w.write_bits(0, 1);
    //   gab: gab_enabled = false.
    w.write_bits(0, 1);
    //   epf: iters = u(2) = 0 (disabled).
    w.write_bits(0, 2);
    //   extensions: u64 0 (2-bit selector 0).
    w.write_bits(0, 2);
    // extensions: u64 0 (2-bit selector 0).
    w.write_bits(0, 2);
}

/// TOC section kinds in original (non-permuted) order for a modular frame
/// with one pass.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SectionKind {
    LfGlobal,
    LfGroup(u32),
    HfGlobal,
    PassGroup(u32),
}

/// Compute the section list for the given image/frame geometry.
pub fn section_list(width: u32, height: u32) -> Vec<SectionKind> {
    let group_dim = 256u32;
    let lf_group_dim = group_dim * 8;
    let num_groups = width.div_ceil(group_dim) * height.div_ceil(group_dim);
    let num_lf_groups = width.div_ceil(lf_group_dim) * height.div_ceil(lf_group_dim);

    if num_groups == 1 {
        // Single TOC entry containing everything.
        return vec![SectionKind::LfGlobal]; // only kind used for accounting
    }

    let mut out = vec![SectionKind::LfGlobal];
    for i in 0..num_lf_groups {
        out.push(SectionKind::LfGroup(i));
    }
    out.push(SectionKind::HfGlobal);
    for g in 0..num_groups {
        out.push(SectionKind::PassGroup(g));
    }
    out
}

/// Write the TOC for the given section byte sizes.
pub fn write_toc(w: &mut BitWriter, sizes: &[u32]) {
    // num_groups == 1 && num_passes == 1 -> 1 entry, else
    // 1 + num_lf_groups + 1 + num_groups entries (single pass).
    debug_assert!(!sizes.is_empty());
    // permutated_toc = false.
    w.write_bits(0, 1);
    w.zero_pad_to_byte();
    for &size in sizes {
        // U32(U(10), 1024 + U(14), 17408 + U(22), 4211712 + U(30)).
        write_u32_spec(w, [(0, 10), (1024, 14), (17408, 22), (4211712, 30)], size)
            .expect("section size out of range");
    }
    w.zero_pad_to_byte();
}

/// Number of TOC entries for the section list.
pub fn toc_entry_count(width: u32, height: u32) -> usize {
    let group_dim = 256u32;
    let lf_group_dim = group_dim * 8;
    let num_groups = width.div_ceil(group_dim) * height.div_ceil(group_dim);
    let num_lf_groups = width.div_ceil(lf_group_dim) * height.div_ceil(lf_group_dim);
    if num_groups == 1 {
        1
    } else {
        (1 + num_lf_groups + 1 + num_groups) as usize
    }
}

/// Compute per-section group geometry.
pub struct GroupGeometry {
    pub num_groups: u32,
    pub groups_per_row: u32,
    pub num_lf_groups: u32,
}

pub fn group_geometry(width: u32, height: u32) -> GroupGeometry {
    let group_dim = 256u32;
    GroupGeometry {
        num_groups: width.div_ceil(group_dim) * height.div_ceil(group_dim),
        groups_per_row: width.div_ceil(group_dim),
        num_lf_groups: width.div_ceil(group_dim * 8) * height.div_ceil(group_dim * 8),
    }
}

pub fn check_writable(width: u32, height: u32) -> Result<(), JxlError> {
    let _ = write_u32_spec; // keep import
    if width == 0 || height == 0 {
        return Err(JxlError::BadGeometry("empty image".into()));
    }
    Ok(())
}

#[cfg(test)]
mod vardct_header_tests {
    use super::*;
    use crate::encode::headers::{
        write_image_metadata, write_image_metadata_vardct, write_signature, write_size_header,
        BitDepthSpec, ColourSpec,
    };
    use jxl_frame::header::Encoding;
    use jxl_oxide_common::Bundle;

    /// Build signature + SizeHeader + ImageMetadata + FrameHeader for a
    /// VarDCT frame and append a 32-bit sentinel; the reference parsers
    /// must consume every written bit exactly (sentinel reads back).
    fn build_stream(width: u32, height: u32, alpha: bool, bits: u32) -> Vec<u8> {
        let mut w = BitWriter::new();
        write_signature(&mut w);
        write_size_header(&mut w, width, height).expect("size header");
        write_image_metadata_vardct(
            &mut w,
            &BitDepthSpec {
                bits_per_sample: bits,
                exponent_bits: if bits == 32 { 8 } else { 0 },
            },
            alpha,
            if bits == 32 {
                ColourSpec::RgbLinear
            } else {
                ColourSpec::Srgb
            },
        )
        .expect("image metadata");
        w.zero_pad_to_byte();
        write_frame_header_vardct(&mut w, alpha);
        w.write_bits(0xA5A5A5A5, 32);
        w.finish()
    }

    #[test]
    fn vardct_headers_parse_with_reference_parsers() {
        for (width, height, alpha, bits) in [
            (16u32, 16u32, false, 8u32),
            (100, 64, false, 8),
            (300, 200, true, 8),
            (256, 256, false, 16),
            (13, 17, true, 32),
        ] {
            let bytes = build_stream(width, height, alpha, bits);
            let mut bs = jxl_bitstream::Bitstream::new(&bytes);

            let header = jxl_image::ImageHeader::parse(&mut bs, ()).expect("image header");
            assert_eq!(header.size.width, width);
            assert_eq!(header.size.height, height);
            assert!(header.metadata.xyb_encoded, "xyb_encoded must be true");
            assert_eq!(header.metadata.bit_depth.bits_per_sample(), bits);
            assert_eq!(header.metadata.ec_info.len(), usize::from(alpha));

            let _ = bs.zero_pad_to_byte();
            let frame = jxl_frame::FrameHeader::parse(&mut bs, &header).expect("frame header");
            assert!(matches!(frame.encoding, Encoding::VarDct));
            assert_eq!(frame.x_qm_scale, 3);
            assert_eq!(frame.b_qm_scale, 2);
            assert!(frame.flags.skip_adaptive_lf_smoothing());
            assert!(!frame.flags.noise());
            assert!(!frame.flags.patches());
            assert!(!frame.flags.splines());
            assert_eq!(frame.group_dim(), 256);
            assert_eq!(
                frame.num_groups(),
                width.div_ceil(256) * height.div_ceil(256)
            );
            assert_eq!(frame.passes.num_passes, 1);
            assert!(frame.is_last);
            assert!(!frame.have_crop);
            assert!(!frame.restoration_filter.gab.enabled());
            assert!(matches!(
                frame.restoration_filter.epf,
                jxl_frame::filter::EdgePreservingFilter::Disabled
            ));

            // Sentinel: proves the writers and the reference parser agree
            // bit-for-bit with no misalignment.
            assert_eq!(bs.read_bits(32).expect("sentinel"), 0xA5A5A5A5);
        }
    }

    #[test]
    fn modular_headers_still_parse_with_reference_parsers() {
        // Guard against regressions in the pre-existing modular writers.
        let mut w = BitWriter::new();
        write_signature(&mut w);
        write_size_header(&mut w, 32, 32).expect("size header");
        write_image_metadata(
            &mut w,
            &BitDepthSpec {
                bits_per_sample: 8,
                exponent_bits: 0,
            },
            false,
            ColourSpec::Srgb,
        )
        .expect("image metadata");
        w.zero_pad_to_byte();
        write_frame_header(&mut w, false);
        w.write_bits(0x5A5A5A5A, 32);
        let bytes = w.finish();

        let mut bs = jxl_bitstream::Bitstream::new(&bytes);
        let header = jxl_image::ImageHeader::parse(&mut bs, ()).expect("image header");
        assert!(!header.metadata.xyb_encoded);
        let _ = bs.zero_pad_to_byte();
        let frame = jxl_frame::FrameHeader::parse(&mut bs, &header).expect("frame header");
        assert!(matches!(frame.encoding, Encoding::Modular));
        assert_eq!(frame.group_size_shift, 1);
        assert_eq!(bs.read_bits(32).expect("sentinel"), 0x5A5A5A5A);
    }

    #[test]
    fn skip_adaptive_flag_value_encodes_via_u64() {
        // read_u64 selector 2: value = u(8) + 17 (jxl-bitstream
        // bitstream.rs:246-261). 0x80 must round-trip through that encoding.
        assert_eq!(FLAG_SKIP_ADAPTIVE_LF_SMOOTHING, 0x80);
        let mut w = BitWriter::new();
        w.write_bits(2, 2);
        w.write_bits(FLAG_SKIP_ADAPTIVE_LF_SMOOTHING - 17, 8);
        let bytes = w.finish();
        let mut bs = jxl_bitstream::Bitstream::new(&bytes);
        assert_eq!(bs.read_u64().expect("u64"), FLAG_SKIP_ADAPTIVE_LF_SMOOTHING);
    }
}
