// This file is part of RustDNG, a Rust translation (with modifications) of
// the Adobe DNG SDK 1.7.1 — derived from `dng_image_writer.cpp/.h`.
//
// Copyright 2006-2022 Adobe Systems Incorporated. All Rights Reserved.
// Rust translation and modifications: Copyright 2026 RustDNG contributors.
//
// NOTICE: Adobe permits you to use, modify, and distribute this file in
// accordance with the terms of the Adobe DNG SDK License Agreement
// accompanying this distribution (see LICENSE-ADOBE-DNG-SDK.txt).
//
//! Port of `dng_image_writer.cpp` / `dng_image_writer.h` — the DNG/TIFF
//! writer (`dng_image_writer`, `dng_basic_tag_set`, and the WriteDNG
//! pipeline).
//!
//! SCOPE NOTE: this port implements the complete WriteDNG / WriteTIFF core
//! pipeline — DNG-version selection, main/raw/exif IFD structure, the
//! `dng_basic_tag_set` strip/tile offset bookkeeping, image encoding via
//! ccUncompressed / ccDeflate / ccLosslessJPEG (ccJPEG 34892) / ccJXL, EXIF +
//! XMP + IPTC + opcode-list + big-table emission, `PreviewList`, `GainMap`
//! SubIFD, and `SemanticMask` SubIFDs (via `write_dng_with_extras`), plus
//! standalone `write_tiff` (uncompressed, deflate, lossy JPEG, JXL).
//!
//! Remaining intentional simplifications:
//! * Lossy JXL VarDCT encoding falls back to quantized modular JXL (`dng-jxl`).
//!
//! The public method names mirror the C++ (`WriteDNG`, `WriteDNGWithMetadata`,
//! `WriteDNGUncompressed`, `EncodeLosslessJPEG`, ...) in snake_case.

use dng_core::dng_exceptions::{bad_format, program_error};
use dng_core::dng_host::DngHost;
use dng_core::dng_image::DngImage;
use dng_core::dng_pixel_buffer::{DngPixelBuffer, PixelData};
use dng_core::dng_rational::{DngSRational, DngURational};
use dng_core::dng_rect::DngRect;
use dng_core::dng_stream::DngStream;
use dng_core::dng_string::DngString;
use dng_core::dng_tag_types::{ttByte, ttFloat, ttLong, ttShort, ttUndefined};
use dng_core::dng_tag_values::{
    ccDeflate, ccJPEG, ccJXL, ccLossyJPEG, ccUncompressed, cpFloatingPoint, cpHorizontalDifference,
    cpNullPredictor, dngVersion_1_1_0_0, dngVersion_1_4_0_0, dngVersion_1_5_0_0,
    dngVersion_1_6_0_0, dngVersion_1_7_0_0, pcInterleaved, piCFA, piDepth, piGainMap, piLinearRaw,
    piPhotometricMask, sfDepthMap, sfEnhancedImage, sfFloatingPoint, sfGainMap, sfPreviewImage,
    sfSemanticMask, sfUnsignedInteger,
};
use dng_core::dng_tags::{
    tcActiveArea, tcAnalogBalance, tcAsShotNeutral, tcAsShotWhiteXY, tcBaselineExposure,
    tcBaselineSharpness, tcBayerGreenSplit, tcBestQualityScale, tcBitsPerSample, tcBlackLevel,
    tcCFALayout, tcCFAPattern, tcCFAPlaneColor, tcCFARepeatPatternDim, tcCalibrationIlluminant1,
    tcCalibrationIlluminant2, tcCameraCalibration1, tcCameraCalibration2, tcColorMatrix1,
    tcColorMatrix2, tcColorimetricReference, tcCompression, tcDNGBackwardVersion, tcDNGVersion,
    tcDefaultCropOrigin, tcDefaultCropSize, tcDefaultScale, tcDepthFar, tcDepthFormat,
    tcDepthMeasureType, tcDepthNear, tcDepthUnits, tcEnhanceParams, tcExifIFD, tcForwardMatrix1,
    tcForwardMatrix2, tcIPTC_NAA, tcImageDescription, tcImageLength, tcImageWidth, tcMaskSubArea,
    tcMaskedAreas, tcNewSubFileType, tcNoiseProfile, tcNoiseReductionApplied, tcOpcodeList1,
    tcOpcodeList2, tcOpcodeList3, tcOrientation, tcPhotometricInterpretation,
    tcPlanarConfiguration, tcPredictor, tcProfileGainTableMap, tcProfileGainTableMap2,
    tcProfileName, tcRGBTables, tcRawDataUniqueID, tcSampleFormat, tcSamplesPerPixel,
    tcSemanticInstanceID, tcSemanticName, tcShadowScale, tcSoftware, tcStripByteCounts,
    tcStripOffsets, tcSubIFDs, tcTileByteCounts, tcTileLength, tcTileOffsets, tcTileWidth,
    tcUniqueCameraModel, tcWhiteLevel, tcXMP,
};
use dng_core::dng_tiff_directory::{
    TagBigUints, TagOwnedDataPtr, TagSRationalPtr, TagString, TagURationalPtr, TagUint16,
    TagUint16Ptr, TagUint32, TagUint32Ptr,
};
use dng_core::dng_types::{int32, real32, real64, uint16, uint32, uint64, uint8};
use dng_core::dng_utils::max_uint32;
use dng_core::DngResult;

use crate::dng_camera_profile::DngCameraProfileId;
use crate::dng_negative::DngNegative;

// ---------------------------------------------------------------------------
// Tag construction helpers
// ---------------------------------------------------------------------------

/// Helper: build an owned-data tag from a byte vector (the dng-core tag type
/// stores an `Arc<Vec<u8>>`; the C++ uses `tag_owned_data_ptr`).
#[allow(dead_code)]
pub(crate) fn owned_tag(code: uint32, tag_type: uint32, data: Vec<uint8>) -> TagOwnedDataPtr {
    let count = data.len() as uint32;

    TagOwnedDataPtr::new(
        code as uint16,
        tag_type as uint16,
        count,
        std::sync::Arc::new(data),
    )
}

/// Helper: build a u16-sequence tag.
#[allow(dead_code)]
fn u16s_tag(code: uint32, data: Vec<uint16>) -> TagUint16Ptr {
    TagUint16Ptr::new(code as uint16, data)
}

/// Helper: build a u32-sequence tag.
#[allow(dead_code)]
fn u32s_tag(code: uint32, data: Vec<uint32>) -> TagUint32Ptr {
    TagUint32Ptr::new(code as uint16, data)
}

/// Helper: build a u64-sequence tag (non-BigTIFF by default).
#[allow(dead_code)]
fn u64s_tag(code: uint32, data: Vec<uint64>) -> TagBigUints {
    TagBigUints::new(code as uint16, false, data)
}

/// Helper: string tag.
#[allow(dead_code)]
pub(crate) fn string_tag(code: uint32, s: DngString) -> TagString {
    TagString::new(code as uint16, s)
}

/// Helper: rational-sequence tag.
#[allow(dead_code)]
fn urationals_tag(code: uint32, data: Vec<(uint32, uint32)>) -> TagURationalPtr {
    TagURationalPtr::new(code as uint16, data)
}

/// `Set_real64 (x, 32768 * 32768)` style conversion used by the writer for
/// real64 → rational tag values.
#[allow(dead_code)]
fn urational_from_real64(x: real64) -> DngURational {
    let mut r = DngURational::new(0, 1);

    if x <= 0.0 {
        return r;
    }

    r.set_real64(x, 0);

    r
}

fn srational_from_real64(x: real64) -> DngSRational {
    let mut r = DngSRational::new(0, 1);
    r.set_real64(x, 10000);
    r
}

fn srational_matrix_tag(code: uint32, matrix: &dng_core::DngMatrix) -> TagSRationalPtr {
    let mut data = Vec::with_capacity((matrix.rows() * matrix.cols()) as usize);
    for r in 0..matrix.rows() {
        for c in 0..matrix.cols() {
            let sr = srational_from_real64(matrix.get(r as usize, c as usize));
            data.push((sr.n, sr.d));
        }
    }
    TagSRationalPtr::new(code as uint16, data)
}

// ---------------------------------------------------------------------------
// Image encoding helpers
// ---------------------------------------------------------------------------

/// Read a single-plane (or interleaved) u16 view of `image` as a flat sample
/// vector (row-major, interleaved by plane count).
#[allow(dead_code)]
fn image_samples_u16(image: &dyn DngImage, area: DngRect) -> DngResult<Vec<uint16>> {
    let planes = image.planes();

    let mut buffer = DngPixelBuffer::with_planar_config(
        area,
        0,
        planes,
        image.pixel_type(),
        pcInterleaved,
        DngPixelBuffer::allocate_data(area, planes, image.pixel_type())?,
    )?;

    image.get(&mut buffer, dng_core::dng_image::EdgeNone, 0, 0)?;

    let samples: Vec<uint16> = match &buffer.data {
        PixelData::U16(v) => v.clone(),
        PixelData::U8(v) => v.iter().map(|x| *x as uint16).collect(),
        PixelData::U32(v) => v.iter().map(|x| (*x & 0xFFFF) as uint16).collect(),
        _ => return Err(program_error()),
    };

    Ok(samples)
}

/// Read f32 samples from a float image.
#[allow(dead_code)]
fn image_samples_f32(image: &dyn DngImage, area: DngRect) -> DngResult<Vec<real32>> {
    let planes = image.planes();

    let sample_count = area.w() as usize * area.h() as usize * planes as usize;

    let mut buffer = DngPixelBuffer::with_planar_config(
        area,
        0,
        planes,
        ttFloat,
        pcInterleaved,
        PixelData::F32(vec![0.0; sample_count]),
    )?;

    image.get(&mut buffer, dng_core::dng_image::EdgeNone, 0, 0)?;

    match &buffer.data {
        PixelData::F32(v) => Ok(v.clone()),
        _ => Err(program_error()),
    }
}

/// Encode one tile/sub-area of a u16 image with the lossless JPEG encoder
/// (`dng_lossless_jpeg::encode_lossless_jpeg`).
#[allow(dead_code)]
fn encode_lossless_jpeg_tile(
    image: &dyn DngImage,
    area: DngRect,
    _plane: uint32,
    planes: uint32,
    bit_depth: uint32,
    stream: &mut DngStream,
) -> DngResult<()> {
    let samples = image_samples_u16(image, area)?;

    let cols = area.w() as uint32;
    let rows = area.h() as uint32;

    let src_channels = planes.max(1);

    encode_lossless(&samples, rows, cols, src_channels, bit_depth, stream)
}

/// `EncodeLosslessJPEG` — direct re-export wrapper (keeps the C++ name
/// greppable).
pub fn encode_lossless(
    src_data: &[uint16],
    src_rows: uint32,
    src_cols: uint32,
    src_channels: uint32,
    src_bit_depth: uint32,
    stream: &mut DngStream,
) -> DngResult<()> {
    crate::dng_lossless_jpeg::encode_lossless_jpeg(
        src_data,
        src_rows,
        src_cols,
        src_channels,
        src_bit_depth,
        (src_cols * src_channels.max(1)) as int32,
        src_channels.max(1) as int32,
        stream,
    )
}

/// Deflate-encode raw samples (zlib wrapper, matching the SDK's zlib use).
#[allow(dead_code)]
/// `EncodeDeltaBytes` (dng_image_writer.cpp:3553) — backward per-lane byte
/// deltas.
fn encode_delta_bytes(buf: &mut [uint8], cols: int32, channels: int32) {
    let channels = channels as usize;
    let cols = cols as usize;

    // Walk backward: buf[i] -= buf[i - channels], lanes of stride `channels`.

    for lane in 0..channels {
        for i in (0..cols).rev() {
            let pos = i * channels + lane;
            if pos >= channels {
                let prev = buf[pos - channels];
                buf[pos] = buf[pos].wrapping_sub(prev);
            }
        }
    }
}

/// `EncodeFPDelta` (dng_image_writer.cpp:3636) — little-endian byte-plane
/// split followed by `EncodeDeltaBytes`.
fn encode_fp_delta(
    interleaved: &[uint8],
    cols: usize,
    channels: usize,
    bytes_per_sample: usize,
) -> Vec<uint8> {
    let row_increment = cols * channels;

    let mut temp = vec![0u8; row_increment * bytes_per_sample];

    // Little-endian host byte order mapping (qDNGBigEndian branch reversed):
    // the least-significant byte plane comes last in `temp`.
    for col in 0..row_increment {
        let src = &interleaved[col * bytes_per_sample..(col + 1) * bytes_per_sample];

        match bytes_per_sample {
            2 => {
                temp[row_increment + col] = src[0]; // dst0? see C++: dst1 = temp
                temp[col] = src[1];
            }
            3 => {
                temp[col] = src[0];
                temp[row_increment + col] = src[1];
                temp[row_increment * 2 + col] = src[2];
            }
            _ => {
                // dst3 = temp, dst2 = temp + r, dst1 = temp + 2r, dst0 = temp + 3r
                temp[row_increment * 3 + col] = src[0];
                temp[row_increment * 2 + col] = src[1];
                temp[row_increment + col] = src[2];
                temp[col] = src[3];
            }
        }
    }

    encode_delta_bytes(
        &mut temp,
        (cols * bytes_per_sample) as int32,
        channels as int32,
    );

    temp
}

fn encode_deflate(data: &[uint8]) -> DngResult<Vec<uint8>> {
    dng_core::zlib::compress(data, -1)
}

/// Test/round-trip helper: u16 sample view of an image (public wrapper over
/// the module-private sampler).
pub fn image_samples_u16_public(image: &dyn DngImage) -> DngResult<Vec<uint16>> {
    image_samples_u16(image, image.bounds())
}

// ---------------------------------------------------------------------------
// dng_image_writer
// ---------------------------------------------------------------------------

/// Port of `dng_image_writer` (core WriteDNG pipeline).
#[derive(Default)]
pub struct DngImageWriter {
    /// The compression chosen for the raw image (recorded during WriteDNG;
    /// the C++ exposes it through dng_basic_tag_set::Compression).
    pub compression: uint32,
    /// When `true` and `allow_big_tiff` is `true`, always emit a 64-bit
    /// BigTIFF header and `ttLong8` offsets (mirrors C++ `qForceWriteBigTIFF`).
    pub force_big_tiff: bool,
}

impl DngImageWriter {
    /// `dng_image_writer ()`.
    pub fn new() -> Self {
        DngImageWriter {
            compression: ccUncompressed,
            force_big_tiff: false,
        }
    }

    /// Force BigTIFF emission when `allow_big_tiff` is enabled.
    pub fn set_force_big_tiff(&mut self, force: bool) {
        self.force_big_tiff = force;
    }

    /// `WriteDNG (host, stream, negative, previewList, maxBackwardVersion,
    /// uncompressed, allowBigTIFF, gainMapImage, gainMapLossyCompressed)`.
    ///
    /// Convenience wrapper using default metadata and no extra preview/gain-map
    /// sub-IFDs; see `write_dng_with_extras` for `PreviewList` and `GainMap`.
    pub fn write_dng(
        &mut self,
        host: &mut DngHost,
        stream: &mut DngStream,
        negative: &mut DngNegative,
        max_backward_version: uint32,
        uncompressed: bool,
        allow_big_tiff: bool,
    ) -> DngResult<()> {
        let metadata = negative.metadata().clone();

        self.write_dng_with_metadata(
            host,
            stream,
            negative,
            &metadata,
            max_backward_version,
            uncompressed,
            allow_big_tiff,
        )
    }

    /// `WriteDNGUncompressed (host, stream, negative, ...)` convenience.
    pub fn write_dng_uncompressed(
        &mut self,
        host: &mut DngHost,
        stream: &mut DngStream,
        negative: &mut DngNegative,
        allow_big_tiff: bool,
    ) -> DngResult<()> {
        self.write_dng(
            host,
            stream,
            negative,
            dngVersion_1_4_0_0,
            true,
            allow_big_tiff,
        )
    }

    /// `SetEncodeSettingsForIFD` (dng_image_writer.cpp:7388).
    pub fn set_encode_settings_for_ifd(
        image: &dyn DngImage,
        uncompressed: bool,
        max_backward_version: uint32,
        info: &mut dng_core::dng_ifd::DngIfd,
    ) -> DngResult<()> {
        let is_float = image.pixel_type() == ttFloat;

        // Set sample format for floating-point data.

        if is_float {
            for item in info
                .sample_format
                .iter_mut()
                .take(info.samples_per_pixel as usize)
            {
                *item = sfFloatingPoint;
            }
        }

        // Pick compression method.

        if uncompressed {
            info.compression = ccUncompressed;
        } else if is_float {
            info.compression = ccDeflate;
        } else if image.pixel_type() == dng_core::dng_tag_types::ttLong {
            if max_backward_version >= dngVersion_1_4_0_0 {
                info.compression = ccDeflate;
            } else {
                info.compression = ccUncompressed;
            }
        } else {
            // Lossless JPEG.

            info.compression = ccJPEG;
        }

        // Uncompressed.

        if info.compression == ccUncompressed {
            info.predictor = cpNullPredictor;

            info.set_single_strip();
        }
        // Deflate.
        else if info.compression == ccDeflate {
            info.predictor = if is_float {
                cpFloatingPoint
            } else {
                cpHorizontalDifference
            };

            info.find_tile_size(512 * 1024, 1, 1)?;
        }
        // Everything else, including lossy and lossless JPEG.
        else {
            info.find_tile_size(128 * 1024, 1, 1)?;
        }

        Ok(())
    }

    /// `WriteDNGWithMetadata` — the core DNG save pipeline.
    #[allow(clippy::too_many_arguments)]
    pub fn write_dng_with_metadata(
        &mut self,
        host: &mut DngHost,
        stream: &mut DngStream,
        negative: &mut DngNegative,
        metadata: &crate::dng_negative::DngMetadata,
        max_backward_version: uint32,
        uncompressed: bool,
        allow_big_tiff: bool,
    ) -> DngResult<()> {
        self.write_dng_with_extras(
            host,
            stream,
            negative,
            metadata,
            None,
            max_backward_version,
            uncompressed,
            allow_big_tiff,
            None,
        )
    }

    /// `WriteDNGWithMetadata` with optional `DngPreviewList` and `gain_map_image` SubIFDs.
    #[allow(clippy::too_many_arguments)]
    pub fn write_dng_with_extras(
        &mut self,
        _host: &mut DngHost,
        stream: &mut DngStream,
        negative: &mut DngNegative,
        metadata: &crate::dng_negative::DngMetadata,
        preview_list: Option<&crate::dng_preview::DngPreviewList>,
        max_backward_version: uint32,
        uncompressed: bool,
        allow_big_tiff: bool,
        gain_map_image: Option<&dyn DngImage>,
    ) -> DngResult<()> {
        // Was the original file lossy compressed with JPEG or some other
        // method?

        let raw_lossy_compressed_code: Option<uint32> = negative
            .raw_lossy_compressed_image()
            .map(|image| image.compression_code);

        // Is this a floating point image that we are saving?

        let raw_image = negative
            .raw_image()
            .or_else(|| negative.stage3_image())
            .cloned()
            .ok_or_else(bad_format)?;

        let is_floating_point = raw_image.read().unwrap().pixel_type() == ttFloat;

        // Should we save a compressed 32-bit integer file?

        let is_compressed_32bit_integer = raw_image.read().unwrap().pixel_type()
            == dng_core::dng_tag_types::ttLong
            && max_backward_version >= dngVersion_1_4_0_0
            && !uncompressed;

        // Figure out the compression to use. Most of the time this is
        // lossless JPEG.

        let mut compression: uint32 = if uncompressed { ccUncompressed } else { ccJPEG };

        if !uncompressed {
            if let Some(lossy_code) = raw_lossy_compressed_code {
                compression = lossy_code;
            } else if is_floating_point {
                compression = ccDeflate;
            } else if raw_image.read().unwrap().pixel_type() == dng_core::dng_tag_types::ttLong {
                compression = if is_compressed_32bit_integer {
                    ccDeflate
                } else {
                    ccUncompressed
                };
            } else {
                compression = ccJPEG;
            }
        }

        self.compression = compression;

        // Does this image have a transparency mask?

        let has_transparency_mask = negative.transparency_mask().is_some();

        // Figure out what main version to use.

        let mut dng_version: uint32 = dngVersion_1_4_0_0;
        let mut dng_backward_version: uint32 = dngVersion_1_1_0_0;

        // Check DNG 1.7 feature usage.

        let has_1_7_features = compression == ccJXL
            || (has_transparency_mask
                && negative
                    .raw_lossy_compressed_transparency_mask()
                    .map(|mask| mask.compression_code == ccJXL)
                    .unwrap_or(false));

        // Image sequence info / stats (DNG 1.7 tags).

        let has_image_sequence_info = metadata.image_sequence_info().is_valid();

        let has_image_stats = metadata.image_stats().tag_count() > 0
            && metadata
                .image_stats()
                .is_valid_for_plane_count(negative.color_channels());

        let has_semantic_masks = negative.semantic_masks.iter().any(|m| m.mask.is_some());
        let has_gain_map_ifd = gain_map_image.is_some();
        let has_jxl_preview = preview_list
            .map(|list| (0..list.count()).any(|i| list.preview(i).ifd.compression == ccJXL))
            .unwrap_or(false);

        if has_1_7_features
            || has_image_stats
            || has_image_sequence_info
            || has_semantic_masks
            || has_gain_map_ifd
            || has_jxl_preview
            || negative.colorimetric_reference() == 2
        // crOutputReferredHDR
        {
            dng_version = max_uint32(dng_version, dngVersion_1_7_0_0);
        }

        // Check DNG 1.6 feature usage.

        let has_opcode_1_6 = negative.opcode_list1().min_version(false) >= dngVersion_1_6_0_0
            || negative.opcode_list2().min_version(false) >= dngVersion_1_6_0_0
            || negative.opcode_list3().min_version(false) >= dngVersion_1_6_0_0;

        let mut has_rgb_tables = false;
        {
            let mut p0 = crate::dng_camera_profile::DngCameraProfile::new();
            if negative.get_profile_by_id(&DngCameraProfileId::default(), &mut p0, true, None) {
                has_rgb_tables = p0.masked_rgb_tables().map(|t| !t.is_nop()).unwrap_or(false);
            }
        }

        if has_opcode_1_6 || negative.has_profile_gain_table_map() || has_rgb_tables {
            dng_version = max_uint32(dng_version, dngVersion_1_6_0_0);
        }

        // Check DNG 1.5 feature usage.

        let has_depth_map = negative
            .raw_depth_map()
            .or_else(|| negative.depth_map())
            .is_some();
        let has_enhanced_image = negative.stage3_image().is_some_and(|s3| {
            negative.enhance_params.not_empty()
                && negative
                    .raw_image()
                    .is_none_or(|raw| !std::sync::Arc::ptr_eq(raw, s3))
        });

        if has_depth_map || has_enhanced_image {
            dng_version = max_uint32(dng_version, dngVersion_1_5_0_0);
        }

        dng_backward_version = max_uint32(
            dng_backward_version,
            negative.opcode_list1().min_version(false),
        );
        dng_backward_version = max_uint32(
            dng_backward_version,
            negative.opcode_list2().min_version(false),
        );
        dng_backward_version = max_uint32(
            dng_backward_version,
            negative.opcode_list3().min_version(false),
        );

        if is_floating_point || has_transparency_mask || is_compressed_32bit_integer {
            dng_backward_version = max_uint32(dng_backward_version, dngVersion_1_4_0_0);
        }

        if let Some(lossy_code) = raw_lossy_compressed_code {
            dng_backward_version = max_uint32(
                dng_backward_version,
                min_backward_version_for_compression(lossy_code),
            );
        }

        // The dngVersion must be at least the dngBackwardVersion.

        dng_version = max_uint32(dng_version, dng_backward_version);

        // ------------------------------------------------------------------
        // Build the raw IFD info.
        // ------------------------------------------------------------------

        let mut raw_ifd_info = dng_core::dng_ifd::DngIfd::new();

        {
            let src = raw_image.read().unwrap();

            raw_ifd_info.image_width = src.width();
            raw_ifd_info.image_length = src.height();
            raw_ifd_info.samples_per_pixel = src.planes();
            raw_ifd_info.bits_per_sample[0] = match src.pixel_type() {
                x if x == dng_core::dng_tag_types::ttByte => 8,
                x if x == ttFloat => 32,
                x if x == dng_core::dng_tag_types::ttLong => 32,
                _ => 16,
            };
            raw_ifd_info.sample_format[0] = if is_floating_point {
                sfFloatingPoint
            } else {
                sfUnsignedInteger
            };
            let is_cfa = negative
                .get_mosaic_info()
                .map(|m| m.is_color_filter_array())
                .unwrap_or(false)
                && raw_ifd_info.samples_per_pixel == 1;
            raw_ifd_info.photometric_interpretation = if is_cfa { piCFA } else { piLinearRaw };

            Self::set_encode_settings_for_ifd(
                &*src,
                uncompressed,
                max_backward_version,
                &mut raw_ifd_info,
            )?;

            if !uncompressed && raw_lossy_compressed_code == Some(ccJXL) {
                raw_ifd_info.compression = ccJXL;
                raw_ifd_info.predictor = cpNullPredictor;
                raw_ifd_info.set_single_strip();
            } else if !uncompressed
                && raw_lossy_compressed_code == Some(ccLossyJPEG)
                && src.pixel_type() == dng_core::dng_tag_types::ttByte
            {
                raw_ifd_info.compression = ccLossyJPEG;
                raw_ifd_info.predictor = cpNullPredictor;
                raw_ifd_info.set_single_strip();
            }
            self.compression = raw_ifd_info.compression;
        }

        // ------------------------------------------------------------------
        // IFD tag sets.  Layout: TIFF header | IFD0 | rawIFD | EXIF | data.
        // ------------------------------------------------------------------

        let mut main_ifd = dng_core::dng_tiff_directory::DngTiffDirectory::new();
        let mut raw_ifd = dng_core::dng_tiff_directory::DngTiffDirectory::new();
        let mut exif_ifd = dng_core::dng_tiff_directory::DngTiffDirectory::new();

        // --------------------------------------------------------------
        // IFD0 tags.
        // --------------------------------------------------------------

        // DNG version tags.

        let dng_version_data: Vec<uint8> = vec![
            (dng_version >> 24) as uint8,
            (dng_version >> 16) as uint8,
            (dng_version >> 8) as uint8,
            dng_version as uint8,
        ];

        main_ifd.add(Box::new(owned_tag(tcDNGVersion, ttByte, dng_version_data)));

        let backward_data: Vec<uint8> = vec![
            (dng_backward_version >> 24) as uint8,
            (dng_backward_version >> 16) as uint8,
            (dng_backward_version >> 8) as uint8,
            dng_backward_version as uint8,
        ];

        main_ifd.add(Box::new(owned_tag(
            tcDNGBackwardVersion,
            ttByte,
            backward_data,
        )));

        // UniqueName (model name + unique ID hex).

        let unique_name = self.make_unique_name(negative);

        main_ifd.add(Box::new(string_tag(tcUniqueCameraModel, unique_name)));

        // Orientation (IFD0).

        main_ifd.add(Box::new(TagUint16::new(
            tcOrientation as uint16,
            negative.compute_orientation(metadata).get_tiff() as uint16,
        )));

        // Software tag (IFD0).

        let software = DngString::from_bytes(b"RustDNG 1.7.1");

        main_ifd.add(Box::new(string_tag(tcSoftware, software)));

        // Image description (IFD0).

        {
            let exif = &metadata.exif;

            if exif.image_description.not_empty() {
                main_ifd.add(Box::new(string_tag(
                    tcImageDescription,
                    exif.image_description.clone(),
                )));
            }
        }

        // XMP (IFD0).

        if metadata.xmp.has_meta() {
            let xmp_block = metadata.xmp.serialize(true, 0, 0, false, false)?;

            if xmp_block.logical_size() > 0 {
                main_ifd.add(Box::new(owned_tag(
                    dng_core::dng_tags::tcXMP,
                    ttByte,
                    xmp_block.buffer().to_vec(),
                )));
            }
        }

        // IPTC (IFD0) — byte data stored under ttLong, padded to 4.

        if metadata.iptc_length() > 0 {
            let mut bytes = metadata.iptc_data().unwrap_or(&[]).to_vec();

            let padded = (bytes.len() + 3) & !3usize;

            bytes.resize(padded, 0);

            main_ifd.add(Box::new(owned_tag(tcIPTC_NAA, ttLong, bytes)));
        }

        // Image sequence info / stats (DNG 1.7).

        if has_image_sequence_info {
            let tag = metadata.image_sequence_info().make_tag()?;

            main_ifd.add(Box::new(tag));
        }

        if has_image_stats {
            let tag = metadata.image_stats().make_tag()?;

            main_ifd.add(Box::new(tag));
        }

        // Big tables (dictionary + group index); table payloads are appended
        // to the stream by the tag-set builder (at the current end position —
        // they land after the IFD blocks computed below).

        let big_table_payloads = self.write_big_table_tags(&mut main_ifd, metadata)?;

        // ProfileGainTableMap / ProfileGainTableMap2 (DNG 1.6 / 1.7).

        if negative.has_profile_gain_table_map() {
            let pgtm = negative.profile_gain_table_map()?;
            let gtm_mem = dng_core::dng_memory_stream::DngMemoryStream::new();
            let mut gtm_stream = gtm_mem.stream();
            gtm_stream.set_big_endian(false);

            let is_v1_defaults = pgtm.data_type() == 3
                && pgtm.gamma() == 1.0
                && pgtm.gain_min() == 1.0
                && pgtm.gain_max() == 1.0;

            if is_v1_defaults {
                pgtm.put_stream(&mut gtm_stream, false)?;
                gtm_stream.flush()?;
                gtm_stream.set_read_position(0)?;
                let gtm_len = gtm_stream.length() as uint32;
                let bytes = gtm_stream.get(gtm_len)?;
                raw_ifd.add(Box::new(owned_tag(
                    tcProfileGainTableMap,
                    ttUndefined,
                    bytes,
                )));
            } else {
                pgtm.put_stream(&mut gtm_stream, true)?;
                gtm_stream.flush()?;
                gtm_stream.set_read_position(0)?;
                let gtm_len = gtm_stream.length() as uint32;
                let bytes = gtm_stream.get(gtm_len)?;
                main_ifd.add(Box::new(owned_tag(
                    tcProfileGainTableMap2,
                    ttUndefined,
                    bytes,
                )));
            }
        }

        // Opcode lists (1/2 belong to the raw IFD; 3 to IFD0).

        {
            if let Some(block) = negative.opcode_list1().spool()? {
                raw_ifd.add(Box::new(owned_tag(
                    tcOpcodeList1,
                    ttUndefined,
                    block.buffer().to_vec(),
                )));
            }

            if let Some(block) = negative.opcode_list2().spool()? {
                raw_ifd.add(Box::new(owned_tag(
                    tcOpcodeList2,
                    ttUndefined,
                    block.buffer().to_vec(),
                )));
            }

            if let Some(block) = negative.opcode_list3().spool()? {
                main_ifd.add(Box::new(owned_tag(
                    tcOpcodeList3,
                    ttUndefined,
                    block.buffer().to_vec(),
                )));
            }
        }

        // Colorimetric reference.

        main_ifd.add(Box::new(TagUint16::new(
            tcColorimetricReference as uint16,
            negative.colorimetric_reference() as uint16,
        )));

        // AsShotNeutral / AsShotWhiteXY.

        if negative.has_camera_neutral() {
            let neutral = negative.camera_neutral();

            let mut values: Vec<(uint32, uint32)> = Vec::new();

            for index in 0..negative.color_channels() as usize {
                let x = neutral.get(index);

                let r = urational_from_real64(x);

                values.push((r.n, r.d));
            }

            if !values.is_empty() {
                main_ifd.add(Box::new(urationals_tag(tcAsShotNeutral, values)));
            }
        } else if negative.has_camera_white_xy() {
            let white = negative.camera_white_xy();

            let x = urational_from_real64(white.x);
            let y = urational_from_real64(white.y);

            main_ifd.add(Box::new(urationals_tag(
                tcAsShotWhiteXY,
                vec![(x.n, x.d), (y.n, y.d)],
            )));
        }

        // RawDataUniqueID.

        let unique_id = negative.base_raw_data_unique_id();

        if unique_id.is_valid() {
            main_ifd.add(Box::new(owned_tag(
                tcRawDataUniqueID,
                ttByte,
                unique_id.data.to_vec(),
            )));
        }

        // Color calibration & profile tags.

        if negative.color_channels() > 1 {
            let mut ab_values: Vec<(uint32, uint32)> = Vec::new();
            for ch in 0..negative.color_channels() {
                let r = urational_from_real64(negative.analog_balance(ch));
                ab_values.push((r.n, r.d));
            }
            if !ab_values.is_empty() {
                main_ifd.add(Box::new(urationals_tag(tcAnalogBalance, ab_values)));
            }

            if negative.camera_calibration1().not_empty() {
                main_ifd.add(Box::new(srational_matrix_tag(
                    tcCameraCalibration1,
                    negative.camera_calibration1(),
                )));
            }
            if negative.camera_calibration2().not_empty() {
                main_ifd.add(Box::new(srational_matrix_tag(
                    tcCameraCalibration2,
                    negative.camera_calibration2(),
                )));
            }
        }

        {
            let be = srational_from_real64(negative.baseline_exposure());
            main_ifd.add(Box::new(TagSRationalPtr::new(
                tcBaselineExposure as uint16,
                vec![(be.n, be.d)],
            )));
            let ss = urational_from_real64(negative.shadow_scale());
            main_ifd.add(Box::new(urationals_tag(tcShadowScale, vec![(ss.n, ss.d)])));
        }

        {
            let mut profile = crate::dng_camera_profile::DngCameraProfile::new();

            if negative.get_profile_by_id(&DngCameraProfileId::default(), &mut profile, true, None)
            {
                if !profile.name().is_empty() {
                    main_ifd.add(Box::new(string_tag(tcProfileName, profile.name().clone())));
                }
                if profile.calibration_illuminant1() != 0 {
                    main_ifd.add(Box::new(TagUint16::new(
                        tcCalibrationIlluminant1 as uint16,
                        profile.calibration_illuminant1() as uint16,
                    )));
                }
                if profile.color_matrix1().not_empty() {
                    main_ifd.add(Box::new(srational_matrix_tag(
                        tcColorMatrix1,
                        profile.color_matrix1(),
                    )));
                }
                if profile.calibration_illuminant2() != 0 {
                    main_ifd.add(Box::new(TagUint16::new(
                        tcCalibrationIlluminant2 as uint16,
                        profile.calibration_illuminant2() as uint16,
                    )));
                }
                if profile.color_matrix2().not_empty() {
                    main_ifd.add(Box::new(srational_matrix_tag(
                        tcColorMatrix2,
                        profile.color_matrix2(),
                    )));
                }
                if profile.forward_matrix1().not_empty() {
                    main_ifd.add(Box::new(srational_matrix_tag(
                        tcForwardMatrix1,
                        profile.forward_matrix1(),
                    )));
                }
                if profile.forward_matrix2().not_empty() {
                    main_ifd.add(Box::new(srational_matrix_tag(
                        tcForwardMatrix2,
                        profile.forward_matrix2(),
                    )));
                }
                if let Some(tables) = profile.masked_rgb_tables() {
                    if !tables.is_nop() {
                        let mem = dng_core::dng_memory_stream::DngMemoryStream::new();
                        let mut tmp_stream = mem.stream();
                        tmp_stream.set_big_endian(stream.big_endian());
                        tables.put_stream(&mut tmp_stream)?;
                        tmp_stream.flush()?;
                        tmp_stream.set_read_position(0)?;
                        let len = tmp_stream.length() as uint32;
                        let bytes = tmp_stream.get(len)?;
                        main_ifd.add(Box::new(owned_tag(tcRGBTables, ttUndefined, bytes)));
                    }
                }
            }
        }

        // --------------------------------------------------------------
        // Raw IFD tags.
        // --------------------------------------------------------------

        raw_ifd.add(Box::new(TagUint32::new(tcNewSubFileType as uint16, 0)));

        raw_ifd.add(Box::new(TagUint32::new(
            tcImageWidth as uint16,
            raw_ifd_info.image_width,
        )));

        raw_ifd.add(Box::new(TagUint32::new(
            tcImageLength as uint16,
            raw_ifd_info.image_length,
        )));

        let bits: Vec<uint16> = (0..raw_ifd_info.samples_per_pixel)
            .map(|_| raw_ifd_info.bits_per_sample[0] as uint16)
            .collect();

        raw_ifd.add(Box::new(u16s_tag(tcBitsPerSample, bits)));

        raw_ifd.add(Box::new(TagUint16::new(
            tcCompression as uint16,
            raw_ifd_info.compression as uint16,
        )));

        raw_ifd.add(Box::new(TagUint16::new(
            tcPhotometricInterpretation as uint16,
            raw_ifd_info.photometric_interpretation as uint16,
        )));

        raw_ifd.add(Box::new(TagUint16::new(
            tcSamplesPerPixel as uint16,
            raw_ifd_info.samples_per_pixel as uint16,
        )));

        raw_ifd.add(Box::new(TagUint16::new(
            tcPlanarConfiguration as uint16,
            pcInterleaved as uint16,
        )));

        let formats: Vec<uint16> = (0..raw_ifd_info.samples_per_pixel)
            .map(|_| raw_ifd_info.sample_format[0] as uint16)
            .collect();

        raw_ifd.add(Box::new(u16s_tag(tcSampleFormat, formats)));

        raw_ifd.add(Box::new(TagUint16::new(
            tcPredictor as uint16,
            raw_ifd_info.predictor as uint16,
        )));

        // Mosaic tags.

        if let Some(mosaic) = negative.get_mosaic_info() {
            if mosaic.is_color_filter_array() && raw_ifd_info.photometric_interpretation == piCFA {
                let repeat_rows = mosaic.cfa_pattern_size.v.max(1) as uint32;
                let repeat_cols = mosaic.cfa_pattern_size.h.max(1) as uint32;

                raw_ifd.add(Box::new(u16s_tag(
                    tcCFARepeatPatternDim,
                    vec![repeat_rows as uint16, repeat_cols as uint16],
                )));

                let mut pattern: Vec<uint8> = Vec::new();
                for row in 0..repeat_rows as usize {
                    for col in 0..repeat_cols as usize {
                        pattern.push(mosaic.cfa_pattern[row][col]);
                    }
                }
                raw_ifd.add(Box::new(owned_tag(tcCFAPattern, ttByte, pattern)));

                let plane_colors: Vec<uint8> =
                    mosaic.cfa_plane_color[..mosaic.color_planes as usize].to_vec();
                if !plane_colors.is_empty() {
                    raw_ifd.add(Box::new(owned_tag(tcCFAPlaneColor, ttByte, plane_colors)));
                }

                raw_ifd.add(Box::new(TagUint16::new(
                    tcCFALayout as uint16,
                    mosaic.cfa_layout as uint16,
                )));

                if mosaic.bayer_green_split != 0 {
                    raw_ifd.add(Box::new(TagUint32::new(
                        tcBayerGreenSplit as uint16,
                        mosaic.bayer_green_split,
                    )));
                }
            }
        }

        // Linearization tags: active area, masked areas, black/white level.

        if let Some(info) = negative.get_linearization_info() {
            let area = info.active_area;

            raw_ifd.add(Box::new(u32s_tag(
                tcActiveArea,
                vec![
                    area.t as uint32,
                    area.l as uint32,
                    area.b as uint32,
                    area.r as uint32,
                ],
            )));

            if !info.masked_areas.is_empty() {
                let mut values: Vec<uint32> = Vec::new();

                for area in &info.masked_areas {
                    values.push(area.t as uint32);
                    values.push(area.l as uint32);
                    values.push(area.b as uint32);
                    values.push(area.r as uint32);
                }

                raw_ifd.add(Box::new(u32s_tag(tcMaskedAreas, values)));
            }

            if !info.black_level.is_empty() && !info.black_level[0].is_empty() {
                let black = info.black_level[0][0][0];

                let r = urational_from_real64(black);

                raw_ifd.add(Box::new(urationals_tag(tcBlackLevel, vec![(r.n, r.d)])));
            }

            if !info.white_level.is_empty() {
                let white = info.white_level[0];

                let r = urational_from_real64(white);

                raw_ifd.add(Box::new(urationals_tag(tcWhiteLevel, vec![(r.n, r.d)])));
            }
        }

        // Default crop origin / size.

        raw_ifd.add(Box::new(urationals_tag(
            tcDefaultCropOrigin,
            vec![
                (
                    negative.default_crop_origin_h().n,
                    negative.default_crop_origin_h().d,
                ),
                (
                    negative.default_crop_origin_v().n,
                    negative.default_crop_origin_v().d,
                ),
            ],
        )));

        raw_ifd.add(Box::new(urationals_tag(
            tcDefaultCropSize,
            vec![
                (
                    negative.default_crop_size_h().n,
                    negative.default_crop_size_h().d,
                ),
                (
                    negative.default_crop_size_v().n,
                    negative.default_crop_size_v().d,
                ),
            ],
        )));

        // Noise profile.

        {
            let profile = negative.noise_profile();

            if profile.is_valid() {
                let mut floats: Vec<real32> = Vec::new();

                for plane in 0..profile.num_functions() {
                    let f = profile.noise_function(plane);

                    floats.push(f.scale() as real32);
                    floats.push(f.offset() as real32);
                }

                let mut bytes: Vec<uint8> = Vec::new();

                for x in &floats {
                    bytes.extend_from_slice(&x.to_le_bytes());
                }

                raw_ifd.add(Box::new(owned_tag(tcNoiseProfile, ttUndefined, bytes)));
            }
        }

        // EXIF IFD (basic tags; the full EXIF emission is covered by the
        // update-metadata path for in-place edits).

        if metadata.exif.make.not_empty() {
            exif_ifd.add(Box::new(string_tag(
                dng_core::dng_tags::tcMake,
                metadata.exif.make.clone(),
            )));
        }

        if metadata.exif.model.not_empty() {
            exif_ifd.add(Box::new(string_tag(
                dng_core::dng_tags::tcModel,
                metadata.exif.model.clone(),
            )));
        }

        if metadata.exif.exif_version != 0 {
            let version: Vec<uint8> = vec![
                (metadata.exif.exif_version >> 24) as uint8,
                (metadata.exif.exif_version >> 16) as uint8,
                (metadata.exif.exif_version >> 8) as uint8,
                metadata.exif.exif_version as uint8,
            ];

            exif_ifd.add(Box::new(owned_tag(
                dng_core::dng_tags::tcExifVersion,
                ttUndefined,
                version,
            )));
        }

        let has_exif = !exif_ifd.is_empty();

        // --------------------------------------------------------------
        // Layout and emit.
        // --------------------------------------------------------------

        // The SubIFDs / ExifIFD offset tags change the IFD0 size, so their
        // values are computed from provisional sizes first; the final sizes
        // are recomputed after the tags are added (two-pass layout — the C++
        // achieves this by computing sizes with placeholder offsets, see
        // dng_image_writer.cpp).

        // --------------------------------------------------------------
        // Extra SubIFDs: Semantic masks, DepthMap, EnhancedImage, GainMap, PreviewList.
        // --------------------------------------------------------------

        struct ExtraSubIfd {
            uses_tiles: bool,
            dir: dng_core::dng_tiff_directory::DngTiffDirectory,
            tiles: Vec<Vec<uint8>>,
        }

        fn build_basic_sub_ifd_dir(
            info: &dng_core::dng_ifd::DngIfd,
        ) -> dng_core::dng_tiff_directory::DngTiffDirectory {
            let mut dir = dng_core::dng_tiff_directory::DngTiffDirectory::new();
            dir.add(Box::new(TagUint32::new(
                tcNewSubFileType as uint16,
                info.new_sub_file_type,
            )));
            dir.add(Box::new(TagUint32::new(
                tcImageWidth as uint16,
                info.image_width,
            )));
            dir.add(Box::new(TagUint32::new(
                tcImageLength as uint16,
                info.image_length,
            )));
            let bits: Vec<uint16> = (0..info.samples_per_pixel)
                .map(|_| info.bits_per_sample[0] as uint16)
                .collect();
            dir.add(Box::new(u16s_tag(tcBitsPerSample, bits)));
            dir.add(Box::new(TagUint16::new(
                tcCompression as uint16,
                info.compression as uint16,
            )));
            dir.add(Box::new(TagUint16::new(
                tcPhotometricInterpretation as uint16,
                info.photometric_interpretation as uint16,
            )));
            dir.add(Box::new(TagUint16::new(
                tcSamplesPerPixel as uint16,
                info.samples_per_pixel as uint16,
            )));
            dir.add(Box::new(TagUint16::new(
                tcPlanarConfiguration as uint16,
                pcInterleaved as uint16,
            )));
            let formats: Vec<uint16> = (0..info.samples_per_pixel)
                .map(|_| info.sample_format[0] as uint16)
                .collect();
            dir.add(Box::new(u16s_tag(tcSampleFormat, formats)));
            dir.add(Box::new(TagUint16::new(
                tcPredictor as uint16,
                info.predictor as uint16,
            )));
            if info.uses_tiles {
                dir.add(Box::new(TagUint32::new(
                    tcTileWidth as uint16,
                    info.tile_width,
                )));
                dir.add(Box::new(TagUint32::new(
                    tcTileLength as uint16,
                    info.tile_length,
                )));
                dir.add(Box::new(u64s_tag(tcTileOffsets, vec![0])));
                dir.add(Box::new(u64s_tag(tcTileByteCounts, vec![0])));
            } else {
                dir.add(Box::new(u64s_tag(tcStripOffsets, vec![0])));
                dir.add(Box::new(u64s_tag(tcStripByteCounts, vec![0])));
            }
            dir
        }

        fn populate_sub_ifd_pixel_info(
            info: &mut dng_core::dng_ifd::DngIfd,
            img: &dyn DngImage,
            sub_file_type: uint32,
            photometric: uint32,
        ) {
            info.new_sub_file_type = sub_file_type;
            info.image_width = img.width();
            info.image_length = img.height();
            info.samples_per_pixel = img.planes();
            info.bits_per_sample[0] = match img.pixel_type() {
                x if x == ttByte => 8,
                x if x == ttFloat => 32,
                x if x == dng_core::dng_tag_types::ttLong => 32,
                _ => 16,
            };
            info.sample_format[0] = if img.pixel_type() == ttFloat {
                sfFloatingPoint
            } else {
                sfUnsignedInteger
            };
            info.photometric_interpretation = photometric;
        }

        let mut extra_sub_ifds: Vec<ExtraSubIfd> = Vec::new();

        for sem_mask in &negative.semantic_masks {
            let Some(mask_img_ref) = &sem_mask.mask else {
                continue;
            };

            let mask_img = mask_img_ref.read().unwrap();

            let mut sem_info = dng_core::dng_ifd::DngIfd::new();
            populate_sub_ifd_pixel_info(
                &mut sem_info,
                &*mask_img,
                sfSemanticMask,
                piPhotometricMask,
            );

            let mask_wants_jxl = !uncompressed
                && (sem_mask
                    .lossy_compressed
                    .as_ref()
                    .map(|lc| lc.compression_code == ccJXL)
                    .unwrap_or(false)
                    || raw_lossy_compressed_code == Some(ccJXL));

            if mask_wants_jxl {
                sem_info.compression = ccJXL;
                sem_info.predictor = cpNullPredictor;
                sem_info.set_single_strip();
            } else {
                Self::set_encode_settings_for_ifd(
                    &*mask_img,
                    uncompressed,
                    max_backward_version,
                    &mut sem_info,
                )?;
            }

            let mut sem_dir = build_basic_sub_ifd_dir(&sem_info);

            if sem_mask.name.not_empty() {
                sem_dir.add(Box::new(string_tag(tcSemanticName, sem_mask.name.clone())));
            }
            if sem_mask.instance_id.not_empty() {
                sem_dir.add(Box::new(string_tag(
                    tcSemanticInstanceID,
                    sem_mask.instance_id.clone(),
                )));
            }
            if sem_mask.is_mask_sub_area_valid() {
                sem_dir.add(Box::new(u32s_tag(
                    tcMaskSubArea,
                    sem_mask.mask_sub_area.to_vec(),
                )));
            }
            if let Some(xmp_bytes) = &sem_mask.xmp {
                if !xmp_bytes.is_empty() {
                    sem_dir.add(Box::new(owned_tag(tcXMP, ttByte, xmp_bytes.to_vec())));
                }
            }

            let pre_compressed_jxl = if sem_info.compression == ccJXL {
                sem_mask
                    .lossy_compressed
                    .as_ref()
                    .filter(|lc| lc.compression_code == ccJXL && lc.tiles.data.len() == 1)
                    .and_then(|lc| lc.tiles.data[0].as_ref())
                    .map(|b| b.buffer().to_vec())
            } else {
                None
            };

            let sem_encoded = if let Some(bytes) = pre_compressed_jxl {
                bytes
            } else {
                let sink = dng_core::dng_memory_stream::DngMemoryStream::new();
                let mut encode_stream = sink.stream();
                self.encode_raw_image(&*mask_img, &sem_info, &mut encode_stream)?;
                encode_stream.flush()?;
                encode_stream.set_read_position(0)?;
                let len = encode_stream.length() as uint32;
                encode_stream.get(len)?
            };

            extra_sub_ifds.push(ExtraSubIfd {
                uses_tiles: sem_info.uses_tiles,
                dir: sem_dir,
                tiles: vec![sem_encoded],
            });
        }

        // DepthMap SubIFD (dng_image_writer.cpp:8974).
        if let Some(depth_ref) = negative.raw_depth_map().or_else(|| negative.depth_map()) {
            let depth_img = depth_ref.read().unwrap();
            let mut depth_info = dng_core::dng_ifd::DngIfd::new();
            populate_sub_ifd_pixel_info(&mut depth_info, &*depth_img, sfDepthMap, piDepth);
            depth_info.samples_per_pixel = 1;

            let depth_wants_jxl = !uncompressed
                && (negative
                    .raw_lossy_compressed_depth_map()
                    .map(|lc| lc.compression_code == ccJXL)
                    .unwrap_or(false)
                    || raw_lossy_compressed_code == Some(ccJXL));

            if depth_wants_jxl {
                depth_info.compression = ccJXL;
                depth_info.predictor = cpNullPredictor;
                depth_info.set_single_strip();
            } else {
                Self::set_encode_settings_for_ifd(
                    &*depth_img,
                    uncompressed,
                    max_backward_version,
                    &mut depth_info,
                )?;
            }

            let depth_dir = build_basic_sub_ifd_dir(&depth_info);

            // Depth metadata tags on main_ifd (dng_image_writer.cpp:9008-9012).
            main_ifd.add(Box::new(TagUint16::new(
                tcDepthFormat as uint16,
                negative.depth_format() as uint16,
            )));
            main_ifd.add(Box::new(urationals_tag(
                tcDepthNear,
                vec![(negative.depth_near().n, negative.depth_near().d)],
            )));
            main_ifd.add(Box::new(urationals_tag(
                tcDepthFar,
                vec![(negative.depth_far().n, negative.depth_far().d)],
            )));
            main_ifd.add(Box::new(TagUint16::new(
                tcDepthUnits as uint16,
                negative.depth_units() as uint16,
            )));
            main_ifd.add(Box::new(TagUint16::new(
                tcDepthMeasureType as uint16,
                negative.depth_measure_type() as uint16,
            )));

            let pre_compressed_jxl = if depth_info.compression == ccJXL {
                negative
                    .raw_lossy_compressed_depth_map()
                    .filter(|lc| lc.compression_code == ccJXL && lc.tiles.data.len() == 1)
                    .and_then(|lc| lc.tiles.data[0].as_ref())
                    .map(|b| b.buffer().to_vec())
            } else {
                None
            };

            let depth_encoded = if let Some(bytes) = pre_compressed_jxl {
                bytes
            } else {
                let sink = dng_core::dng_memory_stream::DngMemoryStream::new();
                let mut encode_stream = sink.stream();
                self.encode_raw_image(&*depth_img, &depth_info, &mut encode_stream)?;
                encode_stream.flush()?;
                encode_stream.set_read_position(0)?;
                let len = encode_stream.length() as uint32;
                encode_stream.get(len)?
            };

            extra_sub_ifds.push(ExtraSubIfd {
                uses_tiles: depth_info.uses_tiles,
                dir: depth_dir,
                tiles: vec![depth_encoded],
            });
        }

        // EnhancedImage SubIFD (dng_image_writer.cpp:9071).
        if has_enhanced_image {
            if let Some(stage3_ref) = negative.stage3_image() {
                let enhanced_img = stage3_ref.read().unwrap();
                let mut enhanced_info = dng_core::dng_ifd::DngIfd::new();
                populate_sub_ifd_pixel_info(
                    &mut enhanced_info,
                    &*enhanced_img,
                    sfEnhancedImage,
                    piLinearRaw,
                );

                let enhanced_wants_jxl = !uncompressed
                    && (negative
                        .enhanced_lossy_compressed_image
                        .as_ref()
                        .map(|lc| lc.compression_code == ccJXL)
                        .unwrap_or(false)
                        || raw_lossy_compressed_code == Some(ccJXL));

                if enhanced_wants_jxl {
                    enhanced_info.compression = ccJXL;
                    enhanced_info.predictor = cpNullPredictor;
                    enhanced_info.set_single_strip();
                } else {
                    Self::set_encode_settings_for_ifd(
                        &*enhanced_img,
                        uncompressed,
                        max_backward_version,
                        &mut enhanced_info,
                    )?;
                }

                let mut enhanced_dir = build_basic_sub_ifd_dir(&enhanced_info);
                enhanced_dir.add(Box::new(string_tag(
                    tcEnhanceParams,
                    negative.enhance_params.clone(),
                )));

                if negative.raw_baseline_sharpness != *negative.baseline_sharpness_r() {
                    let s = negative.baseline_sharpness_r();
                    enhanced_dir.add(Box::new(urationals_tag(
                        tcBaselineSharpness,
                        vec![(s.n, s.d)],
                    )));
                }
                if negative.raw_noise_reduction_applied != *negative.noise_reduction_applied() {
                    let nr = negative.noise_reduction_applied();
                    enhanced_dir.add(Box::new(urationals_tag(
                        tcNoiseReductionApplied,
                        vec![(nr.n, nr.d)],
                    )));
                }
                if negative.raw_noise_profile != *negative.noise_profile() {
                    let np = negative.noise_profile();
                    if np.num_functions() > 0 {
                        let mut bytes = Vec::with_capacity(np.num_functions() as usize * 8);
                        for plane in 0..np.num_functions() {
                            let f = np.noise_function(plane);
                            bytes.extend_from_slice(&(f.scale() as real32).to_le_bytes());
                            bytes.extend_from_slice(&(f.offset() as real32).to_le_bytes());
                        }
                        enhanced_dir.add(Box::new(owned_tag(tcNoiseProfile, ttUndefined, bytes)));
                    }
                }
                if negative.stage3_black_level != 0 {
                    let bl =
                        vec![negative.stage3_black_level; enhanced_info.samples_per_pixel as usize];
                    enhanced_dir.add(Box::new(u16s_tag(tcBlackLevel, bl)));
                }
                if negative.raw_default_scale_h != *negative.default_scale_h()
                    || negative.raw_default_scale_v != *negative.default_scale_v()
                {
                    let h = negative.default_scale_h();
                    let v = negative.default_scale_v();
                    enhanced_dir.add(Box::new(urationals_tag(
                        tcDefaultScale,
                        vec![(h.n, h.d), (v.n, v.d)],
                    )));
                }
                if negative.raw_best_quality_scale != *negative.best_quality_scale() {
                    let bqs = negative.best_quality_scale();
                    enhanced_dir.add(Box::new(urationals_tag(
                        tcBestQualityScale,
                        vec![(bqs.n, bqs.d)],
                    )));
                }
                if negative.raw_default_crop_size_h != *negative.default_crop_size_h()
                    || negative.raw_default_crop_size_v != *negative.default_crop_size_v()
                    || negative.raw_default_crop_origin_h != *negative.default_crop_origin_h()
                    || negative.raw_default_crop_origin_v != *negative.default_crop_origin_v()
                {
                    let sh = negative.default_crop_size_h();
                    let sv = negative.default_crop_size_v();
                    enhanced_dir.add(Box::new(urationals_tag(
                        tcDefaultCropSize,
                        vec![(sh.n, sh.d), (sv.n, sv.d)],
                    )));
                    let oh = negative.default_crop_origin_h();
                    let ov = negative.default_crop_origin_v();
                    enhanced_dir.add(Box::new(urationals_tag(
                        tcDefaultCropOrigin,
                        vec![(oh.n, oh.d), (ov.n, ov.d)],
                    )));
                }

                let pre_compressed_jxl = if enhanced_info.compression == ccJXL {
                    negative
                        .enhanced_lossy_compressed_image
                        .as_ref()
                        .filter(|lc| lc.compression_code == ccJXL && lc.tiles.data.len() == 1)
                        .and_then(|lc| lc.tiles.data[0].as_ref())
                        .map(|b| b.buffer().to_vec())
                } else {
                    None
                };

                let enhanced_encoded = if let Some(bytes) = pre_compressed_jxl {
                    bytes
                } else {
                    let sink = dng_core::dng_memory_stream::DngMemoryStream::new();
                    let mut encode_stream = sink.stream();
                    self.encode_raw_image(&*enhanced_img, &enhanced_info, &mut encode_stream)?;
                    encode_stream.flush()?;
                    encode_stream.set_read_position(0)?;
                    let len = encode_stream.length() as uint32;
                    encode_stream.get(len)?
                };

                extra_sub_ifds.push(ExtraSubIfd {
                    uses_tiles: enhanced_info.uses_tiles,
                    dir: enhanced_dir,
                    tiles: vec![enhanced_encoded],
                });
            }
        }

        // GainMap SubIFD (MakeGainMapIFD, dng_image_writer.cpp:6733).
        if let Some(gm_img) = gain_map_image {
            let planes = gm_img.planes();
            if planes != 1 && planes != 3 {
                return Err(program_error());
            }

            let mut gm_info = dng_core::dng_ifd::DngIfd::new();
            gm_info.new_sub_file_type = sfGainMap;
            gm_info.image_width = gm_img.width();
            gm_info.image_length = gm_img.height();
            gm_info.samples_per_pixel = planes;
            gm_info.bits_per_sample[0] = match gm_img.pixel_type() {
                x if x == ttByte => 8,
                x if x == ttFloat => 32,
                x if x == dng_core::dng_tag_types::ttLong => 32,
                _ => 16,
            };
            gm_info.sample_format[0] = if gm_img.pixel_type() == ttFloat {
                sfFloatingPoint
            } else {
                sfUnsignedInteger
            };
            gm_info.photometric_interpretation = piGainMap;
            gm_info.set_single_strip();

            if uncompressed {
                gm_info.compression = ccUncompressed;
                gm_info.predictor = cpNullPredictor;
            } else if gm_img.pixel_type() == ttFloat {
                gm_info.compression = ccDeflate;
                gm_info.predictor = cpFloatingPoint;
            } else {
                gm_info.compression = ccJPEG;
                gm_info.predictor = cpNullPredictor;
            }

            let mut gm_dir = dng_core::dng_tiff_directory::DngTiffDirectory::new();
            gm_dir.add(Box::new(TagUint32::new(
                tcNewSubFileType as uint16,
                sfGainMap,
            )));
            gm_dir.add(Box::new(TagUint32::new(
                tcImageWidth as uint16,
                gm_info.image_width,
            )));
            gm_dir.add(Box::new(TagUint32::new(
                tcImageLength as uint16,
                gm_info.image_length,
            )));
            let gm_bits: Vec<uint16> = (0..gm_info.samples_per_pixel)
                .map(|_| gm_info.bits_per_sample[0] as uint16)
                .collect();
            gm_dir.add(Box::new(u16s_tag(tcBitsPerSample, gm_bits)));
            gm_dir.add(Box::new(TagUint16::new(
                tcCompression as uint16,
                gm_info.compression as uint16,
            )));
            gm_dir.add(Box::new(TagUint16::new(
                tcPhotometricInterpretation as uint16,
                gm_info.photometric_interpretation as uint16,
            )));
            gm_dir.add(Box::new(TagUint16::new(
                tcSamplesPerPixel as uint16,
                gm_info.samples_per_pixel as uint16,
            )));
            gm_dir.add(Box::new(TagUint16::new(
                tcPlanarConfiguration as uint16,
                pcInterleaved as uint16,
            )));
            let gm_formats: Vec<uint16> = (0..gm_info.samples_per_pixel)
                .map(|_| gm_info.sample_format[0] as uint16)
                .collect();
            gm_dir.add(Box::new(u16s_tag(tcSampleFormat, gm_formats)));
            gm_dir.add(Box::new(TagUint16::new(
                tcPredictor as uint16,
                gm_info.predictor as uint16,
            )));
            gm_dir.add(Box::new(u64s_tag(tcStripOffsets, vec![0])));
            gm_dir.add(Box::new(u64s_tag(tcStripByteCounts, vec![0])));

            let sink = dng_core::dng_memory_stream::DngMemoryStream::new();
            let mut encode_stream = sink.stream();
            self.encode_raw_image(gm_img, &gm_info, &mut encode_stream)?;
            encode_stream.flush()?;
            encode_stream.set_read_position(0)?;
            let len = encode_stream.length() as uint32;
            let gm_encoded = encode_stream.get(len)?;

            extra_sub_ifds.push(ExtraSubIfd {
                uses_tiles: false,
                dir: gm_dir,
                tiles: vec![gm_encoded],
            });
        }

        // PreviewList SubIFDs (dng_preview_list).
        if let Some(list) = preview_list {
            for i in 0..list.count() {
                let preview = list.preview(i);
                let Some(compressed) = &preview.compressed_image else {
                    continue;
                };
                let tiles: Vec<Vec<uint8>> = compressed
                    .data
                    .iter()
                    .filter_map(|b| b.as_ref().map(|blk| blk.buffer().to_vec()))
                    .collect();
                if tiles.is_empty() {
                    continue;
                }

                let p_ifd = &preview.ifd;
                let mut p_dir = dng_core::dng_tiff_directory::DngTiffDirectory::new();
                p_dir.add(Box::new(TagUint32::new(
                    tcNewSubFileType as uint16,
                    p_ifd.new_sub_file_type,
                )));
                p_dir.add(Box::new(TagUint32::new(
                    tcImageWidth as uint16,
                    p_ifd.image_width,
                )));
                p_dir.add(Box::new(TagUint32::new(
                    tcImageLength as uint16,
                    p_ifd.image_length,
                )));
                let p_bits: Vec<uint16> = (0..p_ifd.samples_per_pixel)
                    .map(|j| p_ifd.bits_per_sample[j as usize] as uint16)
                    .collect();
                p_dir.add(Box::new(u16s_tag(tcBitsPerSample, p_bits)));
                p_dir.add(Box::new(TagUint16::new(
                    tcCompression as uint16,
                    p_ifd.compression as uint16,
                )));
                p_dir.add(Box::new(TagUint16::new(
                    tcPhotometricInterpretation as uint16,
                    p_ifd.photometric_interpretation as uint16,
                )));
                p_dir.add(Box::new(TagUint16::new(
                    tcSamplesPerPixel as uint16,
                    p_ifd.samples_per_pixel as uint16,
                )));
                p_dir.add(Box::new(TagUint16::new(
                    tcPlanarConfiguration as uint16,
                    pcInterleaved as uint16,
                )));
                let p_formats: Vec<uint16> = (0..p_ifd.samples_per_pixel)
                    .map(|j| p_ifd.sample_format[j as usize] as uint16)
                    .collect();
                p_dir.add(Box::new(u16s_tag(tcSampleFormat, p_formats)));
                if p_ifd.predictor != cpNullPredictor {
                    p_dir.add(Box::new(TagUint16::new(
                        tcPredictor as uint16,
                        p_ifd.predictor as uint16,
                    )));
                }

                let tile_count = tiles.len();
                if p_ifd.uses_tiles {
                    p_dir.add(Box::new(TagUint32::new(
                        tcTileWidth as uint16,
                        p_ifd.tile_width,
                    )));
                    p_dir.add(Box::new(TagUint32::new(
                        tcTileLength as uint16,
                        p_ifd.tile_length,
                    )));
                    p_dir.add(Box::new(u64s_tag(tcTileOffsets, vec![0; tile_count])));
                    p_dir.add(Box::new(u64s_tag(tcTileByteCounts, vec![0; tile_count])));
                } else {
                    p_dir.add(Box::new(u64s_tag(tcStripOffsets, vec![0; tile_count])));
                    p_dir.add(Box::new(u64s_tag(tcStripByteCounts, vec![0; tile_count])));
                }

                extra_sub_ifds.push(ExtraSubIfd {
                    uses_tiles: p_ifd.uses_tiles,
                    dir: p_dir,
                    tiles,
                });
            }
        }

        // --------------------------------------------------------------
        // Layout computation.
        // --------------------------------------------------------------
        // Tag placement adds tags to main_ifd and raw_ifd whose sizes depend
        // on the tag counts, so we compute sizes in two passes: first add
        // placeholder offset tags (exact count!), then recompute offsets.

        let sub_ifd_count = 1 + extra_sub_ifds.len();

        main_ifd.add(Box::new(TagUint32::new(
            tcNewSubFileType as uint16,
            sfPreviewImage,
        )));

        main_ifd.add(Box::new(u64s_tag(tcSubIFDs, vec![0u64; sub_ifd_count])));

        if has_exif {
            main_ifd.add(Box::new(u64s_tag(tcExifIFD, vec![0u64])));
        }

        // Strip or tile offset tags (values patched after encoding).

        if raw_ifd_info.uses_tiles {
            raw_ifd.add(Box::new(TagUint32::new(
                tcTileWidth as uint16,
                raw_ifd_info.tile_width,
            )));

            raw_ifd.add(Box::new(TagUint32::new(
                tcTileLength as uint16,
                raw_ifd_info.tile_length,
            )));

            raw_ifd.add(Box::new(u64s_tag(tcTileOffsets, vec![0])));

            raw_ifd.add(Box::new(u64s_tag(tcTileByteCounts, vec![0])));
        } else {
            raw_ifd.add(Box::new(u64s_tag(tcStripOffsets, vec![0])));

            raw_ifd.add(Box::new(u64s_tag(tcStripByteCounts, vec![0])));
        }

        // Pre-encode the raw image data so all tag values are final before
        // emission (single-pass output).

        let encoded: Vec<uint8> = {
            let sink = dng_core::dng_memory_stream::DngMemoryStream::new();

            let mut encode_stream = sink.stream();

            self.encode_raw_image(
                &*raw_image.read().unwrap(),
                &raw_ifd_info,
                &mut encode_stream,
            )?;

            encode_stream.flush()?;

            encode_stream.set_read_position(0)?;

            let length = encode_stream.length() as uint32;

            encode_stream.get(length)?
        };

        let encode_count = encoded.len() as uint64;

        // Compute IFD & payload layout; upgrade to BigTIFF if > 4 GiB or forced.

        let mut is_big_tiff = false;
        let mut ifd0_offset: uint64;
        let mut data_offset: uint64;
        let mut extra_data_offsets: Vec<Vec<uint64>>;

        loop {
            if is_big_tiff {
                main_ifd.set_big_tiff(true);
                raw_ifd.set_big_tiff(true);
                exif_ifd.set_big_tiff(true);
                for extra in &mut extra_sub_ifds {
                    extra.dir.set_big_tiff(true);
                }
            }

            ifd0_offset = if is_big_tiff { 16 } else { 8 };
            let ifd0_size = main_ifd.size()? as uint64;
            let raw_ifd_size = raw_ifd.size()? as uint64;
            let exif_ifd_size = exif_ifd.size()? as uint64;

            let raw_ifd_offset = ifd0_offset + ifd0_size;
            let mut cursor_ifd = raw_ifd_offset + raw_ifd_size;
            let mut sub_ifd_offsets = Vec::with_capacity(sub_ifd_count);
            sub_ifd_offsets.push(raw_ifd_offset);

            for extra in &extra_sub_ifds {
                sub_ifd_offsets.push(cursor_ifd);
                cursor_ifd += extra.dir.size()? as uint64;
            }

            let exif_ifd_offset = cursor_ifd;
            data_offset = exif_ifd_offset + if has_exif { exif_ifd_size } else { 0 };
            if data_offset % 2 != 0 {
                data_offset += 1;
            }

            main_ifd.set_tag_u64_values(tcSubIFDs as uint16, &sub_ifd_offsets);

            if has_exif {
                main_ifd.set_tag_u64_values(tcExifIFD as uint16, &[exif_ifd_offset]);
            }

            raw_ifd.set_tag_u64_values(
                if raw_ifd_info.uses_tiles {
                    tcTileOffsets as uint16
                } else {
                    tcStripOffsets as uint16
                },
                &[data_offset],
            );

            raw_ifd.set_tag_u64_values(
                if raw_ifd_info.uses_tiles {
                    tcTileByteCounts as uint16
                } else {
                    tcStripByteCounts as uint16
                },
                &[encode_count],
            );

            extra_data_offsets = Vec::with_capacity(extra_sub_ifds.len());
            let mut cursor = data_offset + encode_count;
            let mut bt_offsets: Vec<uint64> = Vec::new();

            for (_fingerprint, payload) in &big_table_payloads {
                if cursor % 2 != 0 {
                    cursor += 1;
                }
                bt_offsets.push(cursor);
                cursor += payload.len() as uint64;
            }

            main_ifd
                .set_tag_u64_values(dng_core::dng_tags::tcBigTableOffsets as uint16, &bt_offsets);

            for extra in &mut extra_sub_ifds {
                let mut t_offsets = Vec::with_capacity(extra.tiles.len());
                let mut t_counts = Vec::with_capacity(extra.tiles.len());
                for tile in &extra.tiles {
                    if cursor % 2 != 0 {
                        cursor += 1;
                    }
                    let tile_off = cursor;
                    let tile_len = tile.len() as uint64;
                    t_offsets.push(tile_off);
                    t_counts.push(tile_len);
                    cursor += tile_len;
                }
                extra.dir.set_tag_u64_values(
                    if extra.uses_tiles {
                        tcTileOffsets as uint16
                    } else {
                        tcStripOffsets as uint16
                    },
                    &t_offsets,
                );
                extra.dir.set_tag_u64_values(
                    if extra.uses_tiles {
                        tcTileByteCounts as uint16
                    } else {
                        tcStripByteCounts as uint16
                    },
                    &t_counts,
                );
                extra_data_offsets.push(t_offsets);
            }

            let needs_big_tiff = cursor > 0xFFFF_FFFF;
            if needs_big_tiff && !allow_big_tiff {
                return Err(dng_core::dng_exceptions::image_too_big_tiff());
            }
            if !is_big_tiff && allow_big_tiff && (needs_big_tiff || self.force_big_tiff) {
                is_big_tiff = true;
                continue;
            }
            break;
        }

        // Emit header + IFDs.

        stream.set_write_position(0)?;

        // TIFF / BigTIFF header (little-endian).

        stream.put_uint16(0x4949)?; // "II"
        if is_big_tiff {
            stream.put_uint16(43)?; // magicBigTIFF
            stream.put_uint16(8)?; // byte size of offsets
            stream.put_uint16(0)?;
            stream.put_uint64(ifd0_offset)?;
        } else {
            stream.put_uint16(42)?; // magicTIFF
            stream.put_uint32(ifd0_offset as uint32)?;
        }

        main_ifd.put(
            stream,
            dng_core::dng_tiff_directory::offsetsRelativeToStream,
            0,
        )?;

        raw_ifd.put(
            stream,
            dng_core::dng_tiff_directory::offsetsRelativeToStream,
            0,
        )?;

        for extra in &extra_sub_ifds {
            extra.dir.put(
                stream,
                dng_core::dng_tiff_directory::offsetsRelativeToStream,
                0,
            )?;
        }

        if has_exif {
            exif_ifd.put(
                stream,
                dng_core::dng_tiff_directory::offsetsRelativeToStream,
                0,
            )?;
        }

        // Write the pre-encoded image data at its final location.

        stream.set_write_position(data_offset)?;

        stream.pad_align2()?;

        stream.put(&encoded)?;

        // Big-table payloads: even-aligned after the image (their offsets
        // were computed before emission).

        if !big_table_payloads.is_empty() {
            for (_fingerprint, payload) in &big_table_payloads {
                stream.pad_align2()?;

                stream.put(payload)?;
            }
        }

        // Extra SubIFD payloads: even-aligned after big-table payloads.

        for (extra, offsets) in extra_sub_ifds.iter().zip(extra_data_offsets.iter()) {
            for (tile, &expected_offset) in extra.tiles.iter().zip(offsets.iter()) {
                stream.pad_align2()?;
                debug_assert_eq!(stream.position(), expected_offset);
                stream.put(tile)?;
            }
        }

        stream.flush()?;

        Ok(())
    }

    /// Encode the raw image per the IFD's compression; appends the encoded
    /// bytes at the current write position and returns the byte count.
    fn encode_raw_image(
        &mut self,
        image: &dyn DngImage,
        info: &dng_core::dng_ifd::DngIfd,
        stream: &mut DngStream,
    ) -> DngResult<uint32> {
        let start = stream.position();

        let bounds = image.bounds();

        match info.compression {
            x if x == ccUncompressed => {
                // Write the raw samples in file byte order (little-endian).

                let pixel_type = image.pixel_type();

                if pixel_type == dng_core::dng_tag_types::ttByte {
                    let mut buffer = DngPixelBuffer::with_planar_config(
                        bounds,
                        0,
                        image.planes(),
                        ttByte,
                        pcInterleaved,
                        PixelData::U8(vec![
                            0u8;
                            bounds.w() as usize
                                * bounds.h() as usize
                                * image.planes() as usize
                        ]),
                    )?;
                    image.get(&mut buffer, dng_core::dng_image::EdgeNone, 0, 0)?;
                    stream.put(buffer.as_u8_slice().unwrap())?;
                } else if pixel_type == ttFloat {
                    let floats = image_samples_f32(image, bounds)?;

                    for f in &floats {
                        stream.put_uint32(f.to_bits())?;
                    }
                } else if pixel_type == dng_core::dng_tag_types::ttLong {
                    let mut buffer = DngPixelBuffer::with_planar_config(
                        bounds,
                        0,
                        image.planes(),
                        dng_core::dng_tag_types::ttLong,
                        pcInterleaved,
                        PixelData::U32(vec![
                            0u32;
                            bounds.w() as usize
                                * bounds.h() as usize
                                * image.planes() as usize
                        ]),
                    )?;
                    image.get(&mut buffer, dng_core::dng_image::EdgeNone, 0, 0)?;
                    for v in buffer.as_u32_slice().unwrap() {
                        stream.put_uint32(*v)?;
                    }
                } else {
                    let samples = image_samples_u16(image, bounds)?;

                    for s in &samples {
                        stream.put_uint16(*s)?;
                    }
                }
            }

            x if x == ccDeflate => {
                // Deflate with the horizontal / float predictor applied. The
                // whole (predictor-encoded) tile goes through a single zlib
                // stream, like the C++ WriteTile.

                let mut raw: Vec<uint8> = Vec::new();

                if image.pixel_type() == ttFloat {
                    // cpFloatingPoint predictor: the C++ EncodeFPDelta splits
                    // each row into little-endian byte planes and then
                    // byte-deltas each lane backward (EncodeDeltaBytes).

                    let floats = image_samples_f32(image, bounds)?;

                    let cols = bounds.w() as usize * image.planes() as usize;
                    let bytes_per_sample = 4usize;

                    for row in 0..bounds.h() as usize {
                        let base = row * cols;

                        let mut row_bytes = Vec::with_capacity(cols * bytes_per_sample);

                        for col in 0..cols {
                            row_bytes.extend_from_slice(&floats[base + col].to_le_bytes());
                        }

                        raw.extend_from_slice(&encode_fp_delta(
                            &row_bytes,
                            bounds.w() as usize,
                            image.planes() as usize,
                            bytes_per_sample,
                        ));
                    }
                } else if image.pixel_type() == dng_core::dng_tag_types::ttByte {
                    let planes = image.planes() as usize;
                    let cols = bounds.w() as usize * planes;
                    let mut buffer = DngPixelBuffer::with_planar_config(
                        bounds,
                        0,
                        image.planes(),
                        ttByte,
                        pcInterleaved,
                        PixelData::U8(vec![0u8; bounds.h() as usize * cols]),
                    )?;
                    image.get(&mut buffer, dng_core::dng_image::EdgeNone, 0, 0)?;
                    let samples = buffer.as_u8_slice().unwrap();
                    for row in 0..bounds.h() as usize {
                        let mut row_bytes = samples[row * cols..(row + 1) * cols].to_vec();
                        encode_delta_bytes(&mut row_bytes, bounds.w() as int32, planes as int32);
                        raw.extend_from_slice(&row_bytes);
                    }
                } else {
                    // cpHorizontalDifference (16-bit): delta vs the previous
                    // sample in the row (LE).

                    let samples = image_samples_u16(image, bounds)?;
                    let cols = bounds.w() as usize * image.planes() as usize;

                    for row in 0..bounds.h() as usize {
                        let base = row * cols;

                        let mut prev: uint16 = 0;

                        for col in 0..cols {
                            let delta = samples[base + col].wrapping_sub(prev);
                            raw.extend_from_slice(&delta.to_le_bytes());
                            prev = samples[base + col];
                        }
                    }
                }

                let compressed = encode_deflate(&raw)?;
                stream.put(&compressed)?;
            }

            x if x == ccJPEG => {
                // Lossless JPEG (the SDK's ccJPEG for raw data).

                let bit_depth = if image.pixel_type() == dng_core::dng_tag_types::ttByte {
                    8
                } else {
                    16
                };

                encode_lossless_jpeg_tile(image, bounds, 0, image.planes(), bit_depth, stream)?;
            }

            x if x == ccLossyJPEG => {
                if image.pixel_type() != dng_core::dng_tag_types::ttByte {
                    return Err(dng_core::DngError::Unsupported(
                        "Lossy JPEG encoding requires 8-bit ttByte pixel data".into(),
                    ));
                }

                let planes = image.planes();
                let total = bounds.w() as usize * bounds.h() as usize * planes as usize;
                let mut buffer = DngPixelBuffer::with_planar_config(
                    bounds,
                    0,
                    planes,
                    ttByte,
                    pcInterleaved,
                    PixelData::U8(vec![0u8; total]),
                )?;
                image.get(&mut buffer, dng_core::dng_image::EdgeNone, 0, 0)?;

                let photometric = if planes == 1 {
                    dng_jpeg::Photometric::Gray
                } else if planes == 3 {
                    dng_jpeg::Photometric::RGB
                } else {
                    return Err(bad_format());
                };

                let jpeg_img = dng_jpeg::JpegImage::new(
                    image.width(),
                    image.height(),
                    planes,
                    8,
                    buffer.as_u8_slice().unwrap().to_vec(),
                    photometric,
                )
                .map_err(|e| dng_core::DngError::Unsupported(format!("JPEG setup failed: {e}")))?;

                let encoded = dng_jpeg::encode_jpeg(
                    &jpeg_img,
                    &dng_jpeg::JpegEncodeOptions {
                        quality: 90,
                        subsampling: if planes == 1 {
                            dng_jpeg::JpegSubsampling::Gray
                        } else {
                            dng_jpeg::JpegSubsampling::S420
                        },
                        ..Default::default()
                    },
                )
                .map_err(|e| dng_core::DngError::Unsupported(format!("JPEG encode failed: {e}")))?;

                stream.put(&encoded)?;
            }

            x if x == ccJXL => {
                // Encode via the dng-jxl crate at the image's native bit depth.
                let planes = image.planes();
                let pixel_type = image.pixel_type();

                let (bits, is_float, data) = if pixel_type == dng_core::dng_tag_types::ttByte {
                    let total = bounds.w() as usize * bounds.h() as usize * planes as usize;
                    let mut buffer = DngPixelBuffer::with_planar_config(
                        bounds,
                        0,
                        planes,
                        ttByte,
                        pcInterleaved,
                        PixelData::U8(vec![0u8; total]),
                    )?;
                    image.get(&mut buffer, dng_core::dng_image::EdgeNone, 0, 0)?;
                    (8u32, false, buffer.as_u8_slice().unwrap().to_vec())
                } else if pixel_type == ttFloat {
                    let floats = image_samples_f32(image, bounds)?;
                    let mut data = Vec::with_capacity(floats.len() * 4);
                    for f in &floats {
                        data.extend_from_slice(&f.to_le_bytes());
                    }
                    (32u32, true, data)
                } else {
                    let samples = image_samples_u16(image, bounds)?;
                    let mut data = Vec::with_capacity(samples.len() * 2);
                    for s in &samples {
                        data.extend_from_slice(&s.to_le_bytes());
                    }
                    (16u32, false, data)
                };

                let jxl_image = dng_jxl::JxlImage {
                    width: image.width(),
                    height: image.height(),
                    channels: planes,
                    bits,
                    data,
                };

                let opts = dng_jxl::JxlEncodeOptions {
                    quality: 100.0,
                    effort: 7,
                    bits_per_sample: bits,
                    is_float,
                    channels: planes,
                    exif: None,
                    xmp: None,
                    icc: None,
                };

                let encoded = dng_jxl::encode_jxl(&jxl_image, &opts).map_err(|e| {
                    dng_core::DngError::Unsupported(format!("JXL encode failed: {e}"))
                })?;

                stream.put(&encoded)?;
            }

            _ => return Err(bad_format()),
        }

        stream.flush()?;

        let end = stream.position();

        Ok((end - start) as uint32)
    }

    /// `UniqueName ()` — model name + unique ID hex.
    fn make_unique_name(&self, negative: &DngNegative) -> DngString {
        let mut result = String::new();

        if negative.model_name().not_empty() {
            result.push_str(&String::from_utf8_lossy(negative.model_name().get()));
        } else {
            result.push_str("RustDNG");
        }

        let id = negative.base_raw_data_unique_id();

        if id.is_valid() {
            result.push('-');
            result.push_str(&id.to_utf8_hex_string());
        }

        DngString::from_bytes(result.as_bytes())
    }

    /// Big-table embedding: append dictionary tables and write the index /
    /// group-index tags into `ifd` (mirrors the writer's bigTableTagSet).
    /// Big-table embedding: returns the table payloads; the caller writes
    /// them in the data section and sets the offset tags with final values
    /// (the C++ writes payloads after the layout via mutable tags).
    fn write_big_table_tags(
        &mut self,
        ifd: &mut dng_core::dng_tiff_directory::DngTiffDirectory,
        metadata: &crate::dng_negative::DngMetadata,
    ) -> DngResult<Vec<(dng_core::DngFingerprint, Vec<uint8>)>> {
        let dictionary = metadata.big_table_dictionary();

        if dictionary.is_empty() {
            return Ok(Vec::new());
        }

        let mut payloads: Vec<(dng_core::DngFingerprint, Vec<uint8>)> = Vec::new();

        let mut digests: Vec<uint8> = Vec::new();
        let mut counts: Vec<uint32> = Vec::new();

        for (fingerprint, block) in dictionary.map() {
            digests.extend_from_slice(&fingerprint.data);
            counts.push(block.len() as uint32);
            payloads.push((*fingerprint, block.clone()));
        }

        ifd.add(Box::new(owned_tag(
            dng_core::dng_tags::tcBigTableDigests,
            ttByte,
            digests,
        )));

        // Offsets are placeholders; the caller sets them after the layout.
        ifd.add(Box::new(u64s_tag(
            dng_core::dng_tags::tcBigTableOffsets,
            vec![0; payloads.len()],
        )));

        ifd.add(Box::new(TagBigUints::new(
            dng_core::dng_tags::tcBigTableByteCounts as uint16,
            false,
            counts.iter().map(|c| *c as uint64).collect(),
        )));

        // Group index tags (empty dictionary side; keep parity with the C++
        // big_table_tag_set which always emits the group-index tag).

        ifd.add(Box::new(u64s_tag(
            dng_core::dng_tags::tcBigTableGroupIndex,
            Vec::new(),
        )));

        Ok(payloads)
    }
}

/// `MinBackwardVersionForCompression` (dng_image_writer.cpp).
pub fn min_backward_version_for_compression(compression: uint32) -> uint32 {
    match compression {
        x if x == ccLossyJPEG => dngVersion_1_4_0_0,
        x if x == ccJXL => dngVersion_1_7_0_0,
        _ => dngVersion_1_4_0_0,
    }
}

// Keep the types referenced for C++ parity (the writer's full surface).
#[allow(unused)]
fn _type_witness(_x: Option<(int32, real64, real32, DngURational)>) {}

// ---------------------------------------------------------------------------
// Tests
// ---------------------------------------------------------------------------

#[cfg(test)]
mod tests {
    use super::*;
    use dng_core::dng_image::ImageRef;
    use dng_core::dng_memory_stream::DngMemoryStream;
    use dng_core::dng_pixel_buffer::{DngPixelBuffer, PixelData};
    use dng_core::dng_point::DngPoint;
    use dng_core::dng_rect::DngRect;
    use dng_core::dng_simple_image::DngSimpleImage;
    use dng_core::dng_tag_types::ttShort;

    /// Minimal synthetic negative → WriteDNG → re-read the TIFF header and
    /// IFD structure, and verify the DNGVersion tag.
    #[test]
    fn test_write_dng_uncompressed_round_trip() {
        let mut host = DngHost::new();

        let mut negative = DngNegative::new(&mut host).unwrap();

        // Synthetic 8x6 single-channel u16 stage3 image.

        let width = 8;
        let height = 6;

        let bounds = DngRect::from_size_point(DngPoint::new(height as int32, width as int32));

        let image: ImageRef = DngSimpleImage::new(bounds, 1, ttShort)
            .unwrap()
            .into_image_ref()
            .unwrap();

        for row in 0..height as int32 {
            for col in 0..width as int32 {
                let value = (((row as uint32) * width + col as uint32) * 997 % 65535) as uint16;

                let buffer = DngPixelBuffer::with_planar_config(
                    DngRect::from_corners(row, col, row + 1, col + 1),
                    0,
                    1,
                    ttShort,
                    pcInterleaved,
                    PixelData::U16(vec![value]),
                )
                .unwrap();

                image.read().unwrap().do_put(&buffer).unwrap();
            }
        }

        negative.set_stage3_image(Some(image));

        negative.set_default_crop_size_u32(width, height);

        // Write the DNG.

        let memory = dng_core::dng_memory_stream::DngMemoryStream::new();

        let mut stream = memory.stream();

        stream.set_big_endian(false);

        let mut writer = DngImageWriter::new();

        writer
            .write_dng_uncompressed(&mut host, &mut stream, &mut negative, false)
            .unwrap();

        // Re-read the header.

        stream.flush().unwrap();

        stream.set_read_position(0).unwrap();

        assert_eq!(stream.get_uint16().unwrap(), 0x4949); // "II"
        assert_eq!(stream.get_uint16().unwrap(), 42); // magicTIFF

        let ifd0_offset = stream.get_uint32().unwrap() as uint64;

        // Walk IFD0: the first tag must be DNGVersion with 1.4 bytes.

        stream.set_read_position(ifd0_offset).unwrap();

        let entry_count = stream.get_uint16().unwrap() as uint64;

        assert!(entry_count > 0, "IFD0 must have entries");

        // Entries must be in ascending tag-code order (TIFF spec), and the
        // DNGVersion tag must be present with 1.4 bytes. The C++ writer
        // inserts tags in sorted position, so the first entry is the
        // smallest code present (e.g. Orientation=274), not DNGVersion.

        let mut codes: Vec<uint32> = Vec::new();
        let mut dng_version_bytes: Option<Vec<u8>> = None;

        for _ in 0..entry_count {
            let code = stream.get_uint16().unwrap();
            let _type_ = stream.get_uint16().unwrap();
            let count = stream.get_uint32().unwrap();
            let value_field = stream.get(4).unwrap();

            if let Some(last) = codes.last() {
                assert!(
                    uint32::from(code) > *last,
                    "IFD0 entries not ascending: {code} after {last}"
                );
            }
            codes.push(code as uint32);

            if code as uint32 == tcDNGVersion && count == 4 {
                // Inline value (4 bytes fits the value field).
                dng_version_bytes = Some(value_field);
            }
        }

        assert!(
            codes.contains(&tcDNGVersion),
            "DNGVersion tag missing from IFD0"
        );

        let version = dng_version_bytes.expect("DNGVersion must be inline");

        assert_eq!(version[0], 0x01);
        assert_eq!(version[1], 0x04);
    }

    /// Fill a single-channel u16 image with a deterministic pattern.
    fn fill_u16_image(image: &ImageRef, width: u32, height: u32) {
        for row in 0..height as int32 {
            for col in 0..width as int32 {
                let value = (((row as uint32) * width + col as uint32) * 997 % 65535) as uint16;

                let buffer = DngPixelBuffer::with_planar_config(
                    DngRect::from_corners(row, col, row + 1, col + 1),
                    0,
                    1,
                    ttShort,
                    pcInterleaved,
                    PixelData::U16(vec![value]),
                )
                .unwrap();

                image.read().unwrap().do_put(&buffer).unwrap();
            }
        }
    }

    fn expected_u16(row: int32, col: int32, width: u32) -> uint16 {
        (((row as uint32) * width + col as uint32) * 997 % 65535) as uint16
    }

    /// Full write -> re-parse -> read_stage1_image -> pixel-compare cycle.
    fn round_trip_compressed(pixel_type: uint32, forced_lossy_code: Option<uint32>) {
        let mut host = DngHost::new();

        let width = 8;
        let height = 6;

        let bounds = DngRect::from_size_point(DngPoint::new(height as int32, width as int32));

        let image: ImageRef = DngSimpleImage::new(bounds, 1, pixel_type)
            .unwrap()
            .into_image_ref()
            .unwrap();

        match pixel_type {
            t if t == ttShort => fill_u16_image(&image, width, height),
            t if t == ttFloat => {
                for row in 0..height as int32 {
                    for col in 0..width as int32 {
                        let v = ((row * width as int32 + col) as f32) * 0.25 - 1.0;
                        let buffer = DngPixelBuffer::with_planar_config(
                            DngRect::from_corners(row, col, row + 1, col + 1),
                            0,
                            1,
                            ttFloat,
                            pcInterleaved,
                            PixelData::F32(vec![v]),
                        )
                        .unwrap();
                        image.read().unwrap().do_put(&buffer).unwrap();
                    }
                }
            }
            _ => panic!("unsupported pixel type"),
        }

        let mut negative = DngNegative::new(&mut host).unwrap();

        negative.set_stage3_image(Some(image));
        negative.set_default_crop_size_u32(width, height);

        if let Some(code) = forced_lossy_code {
            let lossy = crate::dng_jpeg_image::DngLossyCompressedImage {
                compression_code: code,
                image_size: DngPoint::new(width as int32, height as int32),
                tile_size: DngPoint::new(width as int32, height as int32),
                uses_strips: true,
                bits_per_sample: 16,
                row_interleave_factor: 1,
                column_interleave_factor: 1,
                jxl_distance: 0.0,
                jxl_effort: 7,
                ..Default::default()
            };
            negative.set_raw_lossy_compressed_image(Some(Box::new(lossy)));
        }

        // Write the DNG (compressed).

        let mut stream = DngMemoryStream::new().stream();
        stream.set_big_endian(false);

        let mut writer = DngImageWriter::new();

        writer
            .write_dng(
                &mut host,
                &mut stream,
                &mut negative,
                dngVersion_1_4_0_0,
                false,
                false,
            )
            .unwrap();

        stream.flush().unwrap();

        // Re-read the bytes.

        stream.set_read_position(0).unwrap();

        let length = stream.length() as uint32;
        let bytes = stream.get(length).unwrap();

        let mut stream = dng_core::DngStream::from_static(&bytes, 0);
        stream.set_big_endian(false);

        // Full parse pipeline.

        let mut info = crate::dng_info::DngInfo::new();

        info.parse(&mut host, &mut stream).unwrap();
        info.post_parse(&mut host).unwrap();

        assert!(info.is_valid_dng(), "re-parsed DNG must be valid");

        let mut re_negative = DngNegative::new(&mut host).unwrap();

        re_negative
            .parse(&mut host, &mut stream, &mut info)
            .unwrap();
        re_negative
            .post_parse(&mut host, &mut stream, &mut info)
            .unwrap();

        re_negative
            .read_stage1_image(&mut host, &mut stream, &mut info)
            .unwrap();

        // Compare pixels bit-exact.

        let stage1 = re_negative.stage1_image().expect("stage1 image").clone();
        let img = stage1.read().unwrap();

        assert_eq!(img.width(), width);
        assert_eq!(img.height(), height);

        let mut buf = DngPixelBuffer::with_planar_config(
            img.bounds(),
            0,
            1,
            pixel_type,
            pcInterleaved,
            DngPixelBuffer::allocate_data(img.bounds(), 1, pixel_type).unwrap(),
        )
        .unwrap();

        img.do_get(&mut buf).unwrap();

        for row in 0..height as int32 {
            for col in 0..width as int32 {
                match pixel_type {
                    t if t == ttShort => {
                        let v = buf.const_pixel_u16(row, col, 0).unwrap();
                        assert_eq!(v, expected_u16(row, col, width), "u16 at {row},{col}");
                    }
                    t if t == ttFloat => {
                        let v = buf.const_pixel_f32(row, col, 0).unwrap();
                        let expected = ((row * width as int32 + col) as f32) * 0.25 - 1.0;
                        assert!(
                            (v - expected).abs() < 1e-6,
                            "f32 at {row},{col}: {v} vs {expected}"
                        );
                    }
                    _ => panic!("unsupported"),
                }
            }
        }
    }

    #[test]
    fn test_write_dng_lossless_jpeg_round_trip() {
        // u16 integer + uncompressed=false selects ccJPEG, which the writer
        // encodes with the SDK's lossless JPEG encoder (like the C++).
        round_trip_compressed(ttShort, None);
    }

    #[test]
    fn test_write_dng_deflate_float_round_trip() {
        // f32 + uncompressed=false selects ccDeflate with the float
        // byte-wise delta predictor.
        round_trip_compressed(ttFloat, None);
    }

    #[test]
    fn test_write_dng_jxl_round_trip() {
        // A captured lossy code of ccJXL forces the JXL write path.
        round_trip_compressed(ttFloat, Some(ccJXL));
    }

    /// `min_backward_version_for_compression` semantics.
    #[test]
    fn test_min_backward_version_for_compression() {
        assert_eq!(
            min_backward_version_for_compression(ccLossyJPEG),
            dngVersion_1_4_0_0
        );
        assert_eq!(
            min_backward_version_for_compression(ccJXL),
            dngVersion_1_7_0_0
        );
        assert_eq!(
            min_backward_version_for_compression(ccUncompressed),
            dngVersion_1_4_0_0
        );
    }

    /// SetEncodeSettingsForIFD compression selection.
    #[test]
    fn test_set_encode_settings_for_ifd() {
        let bounds = DngRect::from_size_point(DngPoint::new(4, 4));

        let image: ImageRef = DngSimpleImage::new(bounds, 1, ttShort)
            .unwrap()
            .into_image_ref()
            .unwrap();

        let mut info = dng_core::dng_ifd::DngIfd::new();

        info.image_width = 4;
        info.image_length = 4;
        info.samples_per_pixel = 1;
        info.bits_per_sample[0] = 16;

        let img = image.read().unwrap();

        DngImageWriter::set_encode_settings_for_ifd(&*img, false, dngVersion_1_4_0_0, &mut info)
            .unwrap();

        assert_eq!(info.compression, ccJPEG);

        DngImageWriter::set_encode_settings_for_ifd(&*img, true, dngVersion_1_4_0_0, &mut info)
            .unwrap();

        assert_eq!(info.compression, ccUncompressed);
        assert_eq!(info.predictor, cpNullPredictor);
    }
}

/// `WriteTIFF` subset (dng_image_writer.cpp:6653/6816) — uncompressed TIFF
/// with ICC profile support for the stage-dump use case (`dng_validate`
/// `-1/-2/-3` dumps).  The C++ version additionally supports JPEG/JXL/deflate
/// compression, thumbnails, resolution blocks, gain-map sub-IFDs, full
/// EXIF/IPTC/Adobe tag sets and BigTIFF fallback; those paths are not part
/// of this subset (see PORTING_NOTES).
pub struct TiffWriteOptions<'a> {
    /// `photometricInterpretation` (e.g. piRGB / piBlackIsZero).
    pub photometric: uint32,
    /// Compression (ccUncompressed or ccDeflate; PORT-NOTE: the C++ also
    /// supports JPEG/JXL here through WriteTile).
    pub compression: uint32,
    /// ICC profile bytes (embedded via tcICCProfile, 34675).
    pub icc_profile: Option<&'a [uint8]>,
    /// Software string (tcSoftware, 305).
    pub software: Option<&'a str>,
    /// Metadata (EXIF tag set + XMP + IPTC).
    pub metadata: Option<&'a crate::dng_negative::DngMetadata>,
}

/// Resolution block for `WriteTIFF` (`tcXResolution`, `tcYResolution`, `tcResolutionUnit`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct TiffResolution {
    pub x_resolution: dng_core::DngURational,
    pub y_resolution: dng_core::DngURational,
    pub resolution_unit: uint16,
}

/// Extended options for `DngImageWriter::write_tiff_with_extras`.
#[derive(Default)]
pub struct TiffExtraOptions<'a> {
    /// Optional resolution block (`tcXResolution`, `tcYResolution`, `tcResolutionUnit`).
    pub resolution: Option<TiffResolution>,
    /// Optional JPEG thumbnail embedded inside Adobe 8BIM data (`tcAdobeData`).
    pub thumbnail: Option<&'a crate::dng_preview::DngPreview>,
    /// Optional raw Adobe `8BIM` image resources bytes appended to `tcAdobeData`.
    pub image_resources: Option<&'a [uint8]>,
    /// Optional GainMap image written as an `sfGainMap` / `piGainMap` SubIFD (`tcSubIFDs`).
    pub gain_map_image: Option<&'a dyn DngImage>,
    /// Allow 64-bit BigTIFF output when the file exceeds 4 GiB or `force_big_tiff` is set.
    pub allow_big_tiff: bool,
}

/// Port of `SpoolAdobeData` / `BuildAdobeData` (dng_image_writer.cpp:84).
fn build_adobe_data(
    metadata: Option<&crate::dng_negative::DngMetadata>,
    thumbnail: Option<&crate::dng_preview::DngPreview>,
    image_resources: Option<&[uint8]>,
) -> DngResult<Vec<uint8>> {
    let sink = dng_core::dng_memory_stream::DngMemoryStream::new();
    let mut stream = sink.stream();
    stream.set_big_endian(true);

    if let Some(meta) = metadata {
        const NS_XAP_RIGHTS: &str = "http://ns.adobe.com/xap/1.0/rights/";

        let mut marked = false;
        if meta.xmp.get_boolean(NS_XAP_RIGHTS, "Marked", &mut marked) {
            stream.put(b"8BIM")?;
            stream.put_uint16(1034)?;
            stream.put_uint16(0)?;
            stream.put_uint32(1)?;
            stream.put_uint8(u8::from(marked))?;
            stream.put_uint8(0)?;
        }

        let mut web_statement = DngString::new();
        if meta
            .xmp
            .get_string(NS_XAP_RIGHTS, "WebStatement", &mut web_statement)
        {
            let bytes = web_statement.get();
            if !bytes.is_empty() {
                stream.put(b"8BIM")?;
                stream.put_uint16(1035)?;
                stream.put_uint16(0)?;
                stream.put_uint32(bytes.len() as uint32)?;
                stream.put(bytes)?;
                if bytes.len() % 2 != 0 {
                    stream.put_uint8(0)?;
                }
            }
        }
    }

    if let Some(thumb) = thumbnail {
        thumb.spool_adobe_thumbnail(&mut stream)?;
    }

    if let Some(meta) = metadata {
        if meta.iptc_length() > 0 {
            let digest = meta.iptc_digest(true);
            if digest.is_valid() {
                stream.put(b"8BIM")?;
                stream.put_uint16(1061)?;
                stream.put_uint16(0)?;
                stream.put_uint32(16)?;
                stream.put(&digest.data)?;
            }
        }
    }

    if let Some(res) = image_resources {
        if !res.is_empty() {
            stream.put(res)?;
            if res.len() % 2 != 0 {
                stream.put_uint8(0)?;
            }
        }
    }

    stream.flush()?;
    stream.set_read_position(0)?;
    let len = stream.length() as uint32;
    stream.get(len)
}

impl DngImageWriter {
    pub fn write_tiff_basic(
        &mut self,
        stream: &mut DngStream,
        image: &dyn DngImage,
        options: &TiffWriteOptions<'_>,
    ) -> DngResult<()> {
        let mut main_ifd = dng_core::dng_tiff_directory::DngTiffDirectory::new();

        let width = image.width();
        let height = image.height();
        let planes = image.planes();
        let pixel_type = image.pixel_type();

        let bits_per_sample = match pixel_type {
            t if t == ttByte => 8u32,
            t if t == ttShort => 16,
            t if t == ttFloat => 32,
            _ => return Err(dng_core::dng_exceptions::bad_format()),
        };

        let mut encoded: Vec<uint8> = Vec::new();

        match pixel_type {
            t if t == ttFloat => {
                let floats = image_samples_f32(image, image.bounds())?;

                for f in &floats {
                    encoded.extend_from_slice(&f.to_le_bytes());
                }
            }
            t if t == ttShort => {
                let samples = image_samples_u16(image, image.bounds())?;

                for sample in &samples {
                    encoded.extend_from_slice(&sample.to_le_bytes());
                }
            }
            _ => {
                let samples = image_samples_u16(image, image.bounds())?;

                for sample in &samples {
                    encoded.push(*sample as uint8);
                }
            }
        }

        let encode_count = encoded.len() as uint64;

        let mut ifd = dng_core::dng_ifd::DngIfd::new();

        ifd.image_width = width;
        ifd.image_length = height;
        ifd.samples_per_pixel = planes;
        ifd.compression = ccUncompressed;
        ifd.photometric_interpretation = options.photometric;

        for plane in 0..planes as usize {
            ifd.bits_per_sample[plane] = bits_per_sample;
        }

        ifd.set_single_strip();

        let _ = &mut ifd;

        // Basic IFD tags.

        main_ifd.add(Box::new(TagUint32::new(tcNewSubFileType as uint16, 0)));
        main_ifd.add(Box::new(TagUint32::new(tcImageWidth as uint16, width)));
        main_ifd.add(Box::new(TagUint32::new(tcImageLength as uint16, height)));

        if planes == 1 {
            main_ifd.add(Box::new(TagUint16::new(
                tcBitsPerSample as uint16,
                bits_per_sample as uint16,
            )));
        } else {
            main_ifd.add(Box::new(TagUint16Ptr::new(
                tcBitsPerSample as uint16,
                vec![bits_per_sample as uint16; planes as usize],
            )));
        }

        main_ifd.add(Box::new(TagUint16::new(
            tcCompression as uint16,
            ccUncompressed as uint16,
        )));
        main_ifd.add(Box::new(TagUint16::new(
            tcPhotometricInterpretation as uint16,
            options.photometric as uint16,
        )));

        if planes > 1 {
            main_ifd.add(Box::new(TagUint16::new(
                tcSamplesPerPixel as uint16,
                planes as uint16,
            )));
            main_ifd.add(Box::new(TagUint16::new(
                tcPlanarConfiguration as uint16,
                1, // pcInterleaved
            )));
        }

        if let Some(software) = options.software {
            main_ifd.add(Box::new(TagString::new(
                tcSoftware as uint16,
                DngString::from_bytes(software.as_bytes()),
            )));
        }

        main_ifd.add(Box::new(u64s_tag(tcStripOffsets, vec![0]))); // patched below
        main_ifd.add(Box::new(u64s_tag(tcStripByteCounts, vec![encode_count])));

        if let Some(profile) = options.icc_profile {
            main_ifd.add(Box::new(TagOwnedDataPtr::new(
                dng_core::dng_tags::tcICCProfile as uint16,
                dng_core::dng_tag_types::ttByte as uint16,
                profile.len() as uint32,
                std::sync::Arc::new(profile.to_vec()),
            )));
        }

        // Layout: header(8) | IFD (+value area) | image data.

        let ifd0_offset: uint64 = 8;

        let ifd0_size = main_ifd.size()? as uint64;

        let data_offset = ifd0_offset + ifd0_size;

        main_ifd.set_tag_u64_values(tcStripOffsets as uint16, &[data_offset]);

        // Emit.

        stream.set_write_position(0)?;

        stream.put_uint16(0x4949)?; // "II"
        stream.put_uint16(42)?;
        stream.put_uint32(ifd0_offset as uint32)?;

        main_ifd.put(
            stream,
            dng_core::dng_tiff_directory::offsetsRelativeToStream,
            0,
        )?;

        stream.set_write_position(data_offset)?;

        stream.put(&encoded)?;

        stream.flush()?;

        Ok(())
    }
}

// ---------------------------------------------------------------------------
// EXIF tag set (dng_image_writer.cpp:1003, 857 lines).
// ---------------------------------------------------------------------------

/// EXIF date string: "YYYY:MM:DD HH:MM:SS" (empty when invalid).
fn format_exif_date_time(dt: &dng_core::dng_date_time::DngDateTime) -> String {
    if !dt.is_valid() {
        return String::new();
    }

    format!(
        "{:04}:{:02}:{:02} {:02}:{:02}:{:02}",
        dt.year, dt.month, dt.day, dt.hour, dt.minute, dt.second
    )
}

/// Output of `build_exif_tag_set`: the EXIF IFD and GPS IFD directories
/// (the C++ exif_tag_set object; the caller adds tcExifIFD / tcGPSInfo
/// pointer tags and offsets, mirroring AddLinks + Locate).
pub struct ExifTagSetOutput {
    pub exif_ifd: dng_core::dng_tiff_directory::DngTiffDirectory,
    pub gps_ifd: dng_core::dng_tiff_directory::DngTiffDirectory,
}

/// Port of `exif_tag_set` (dng_image_writer.cpp:1003) — builds the EXIF IFD
/// and GPS IFD from a `DngExif`, adding TIFF-EP-only tags to the main
/// directory when `inside_dng`.
#[allow(clippy::too_many_lines)]
pub fn build_exif_tag_set(
    directory: &mut dng_core::dng_tiff_directory::DngTiffDirectory,
    exif: &crate::dng_exif::DngExif,
    maker_note_safe: bool,
    maker_note_data: &[uint8],
    inside_dng: bool,
) -> DngResult<ExifTagSetOutput> {
    let mut exif_ifd = dng_core::dng_tiff_directory::DngTiffDirectory::new();
    let mut gps_ifd = dng_core::dng_tiff_directory::DngTiffDirectory::new();

    use dng_core::dng_tag_types as tt;
    use dng_core::dng_tags as tags;

    macro_rules! owned_undef {
        ($code:expr, $data:expr) => {
            exif_ifd.add(Box::new(
                dng_core::dng_tiff_directory::TagOwnedDataPtr::new(
                    $code as uint16,
                    tt::ttUndefined as uint16,
                    $data.len() as uint32,
                    std::sync::Arc::new($data),
                ),
            ))
        };
    }

    // ExifVersion.

    if exif.exif_version != 0 {
        let data: Vec<uint8> = vec![
            (exif.exif_version >> 24) as uint8,
            (exif.exif_version >> 16) as uint8,
            (exif.exif_version >> 8) as uint8,
            exif.exif_version as uint8,
        ];

        owned_undef!(tags::tcExifVersion, data);
    }

    // Rational exposure tags.

    if exif.exposure_time.is_valid() {
        exif_ifd.add(Box::new(dng_core::dng_tiff_directory::TagURational::new(
            tags::tcExposureTime as uint16,
            exif.exposure_time.n,
            exif.exposure_time.d,
        )));
    }

    if exif.shutter_speed_value.is_valid() {
        exif_ifd.add(Box::new(
            dng_core::dng_tiff_directory::TagSRationalPtr::new(
                tags::tcShutterSpeedValue as uint16,
                vec![(exif.shutter_speed_value.n, exif.shutter_speed_value.d)],
            ),
        ));
    }

    if exif.fnumber.is_valid() {
        exif_ifd.add(Box::new(dng_core::dng_tiff_directory::TagURational::new(
            tags::tcFNumber as uint16,
            exif.fnumber.n,
            exif.fnumber.d,
        )));
    }

    if exif.aperture_value.is_valid() {
        exif_ifd.add(Box::new(
            dng_core::dng_tiff_directory::TagSRationalPtr::new(
                tags::tcApertureValue as uint16,
                vec![(
                    exif.aperture_value.n as int32,
                    exif.aperture_value.d as int32,
                )],
            ),
        ));
    }

    if exif.brightness_value.is_valid() {
        exif_ifd.add(Box::new(
            dng_core::dng_tiff_directory::TagSRationalPtr::new(
                tags::tcBrightnessValue as uint16,
                vec![(exif.brightness_value.n, exif.brightness_value.d)],
            ),
        ));
    }

    if exif.exposure_bias_value.is_valid() {
        exif_ifd.add(Box::new(
            dng_core::dng_tiff_directory::TagSRationalPtr::new(
                tags::tcExposureBiasValue as uint16,
                vec![(exif.exposure_bias_value.n, exif.exposure_bias_value.d)],
            ),
        ));
    }

    if exif.max_aperture_value.is_valid() {
        exif_ifd.add(Box::new(
            dng_core::dng_tiff_directory::TagSRationalPtr::new(
                tags::tcMaxApertureValue as uint16,
                vec![(
                    exif.max_aperture_value.n as int32,
                    exif.max_aperture_value.d as int32,
                )],
            ),
        ));
    }

    if exif.subject_distance.is_valid() {
        exif_ifd.add(Box::new(dng_core::dng_tiff_directory::TagURational::new(
            tags::tcSubjectDistance as uint16,
            exif.subject_distance.n,
            exif.subject_distance.d,
        )));
    }

    if exif.focal_length.is_valid() {
        exif_ifd.add(Box::new(dng_core::dng_tiff_directory::TagURational::new(
            tags::tcFocalLength as uint16,
            exif.focal_length.n,
            exif.focal_length.d,
        )));
    }

    if exif.iso_speed_ratings[0] != 0 {
        exif_ifd.add(Box::new(dng_core::dng_tiff_directory::TagUint16::new(
            tags::tcISOSpeedRatings as uint16,
            dng_core::dng_utils::min_uint32(65535, exif.iso_speed_ratings[0]) as uint16,
        )));
    }

    if exif.flash <= 0x0FFFF {
        exif_ifd.add(Box::new(dng_core::dng_tiff_directory::TagUint16::new(
            tags::tcFlash as uint16,
            exif.flash as uint16,
        )));
    }

    if exif.exposure_program <= 0x0FFFF {
        exif_ifd.add(Box::new(dng_core::dng_tiff_directory::TagUint16::new(
            tags::tcExposureProgram as uint16,
            exif.exposure_program as uint16,
        )));
    }

    if exif.metering_mode <= 0x0FFFF {
        exif_ifd.add(Box::new(dng_core::dng_tiff_directory::TagUint16::new(
            tags::tcMeteringMode as uint16,
            exif.metering_mode as uint16,
        )));
    }

    if exif.light_source <= 0x0FFFF {
        exif_ifd.add(Box::new(dng_core::dng_tiff_directory::TagUint16::new(
            tags::tcLightSource as uint16,
            exif.light_source as uint16,
        )));
    }

    if exif.sensing_method <= 0x0FFFF {
        exif_ifd.add(Box::new(dng_core::dng_tiff_directory::TagUint16::new(
            tags::tcSensingMethodExif as uint16,
            exif.sensing_method as uint16,
        )));
    }

    if exif.focal_length_in_35mm_film != 0 {
        exif_ifd.add(Box::new(dng_core::dng_tiff_directory::TagUint16::new(
            tags::tcFocalLengthIn35mmFilm as uint16,
            exif.focal_length_in_35mm_film as uint16,
        )));
    }

    if exif.file_source <= 0x0FF {
        owned_undef!(tags::tcFileSource, vec![exif.file_source as uint8]);
    }

    if exif.scene_type <= 0x0FF {
        owned_undef!(tags::tcSceneType, vec![exif.scene_type as uint8]);
    }

    if exif.cfa_repeat_pattern_rows != 0 && exif.cfa_repeat_pattern_cols != 0 {
        // tag_cfa_pattern: ttUndefined, 4 + rows*cols bytes
        // ([rows SHORT][cols SHORT][pattern bytes]).

        let rows = exif.cfa_repeat_pattern_rows as usize;
        let cols = exif.cfa_repeat_pattern_cols as usize;

        let mut data: Vec<uint8> = Vec::with_capacity(4 + rows * cols);

        data.extend_from_slice(&(exif.cfa_repeat_pattern_rows as uint16).to_le_bytes());
        data.extend_from_slice(&(exif.cfa_repeat_pattern_cols as uint16).to_le_bytes());

        for r in 0..rows {
            for c in 0..cols {
                data.push(exif.cfa_pattern[r][c]);
            }
        }

        owned_undef!(tags::tcCFAPatternExif, data);
    }

    if exif.custom_rendered <= 0x0FFFF {
        exif_ifd.add(Box::new(dng_core::dng_tiff_directory::TagUint16::new(
            tags::tcCustomRendered as uint16,
            exif.custom_rendered as uint16,
        )));
    }

    if exif.exposure_mode <= 0x0FFFF {
        exif_ifd.add(Box::new(dng_core::dng_tiff_directory::TagUint16::new(
            tags::tcExposureMode as uint16,
            exif.exposure_mode as uint16,
        )));
    }

    if exif.white_balance <= 0x0FFFF {
        exif_ifd.add(Box::new(dng_core::dng_tiff_directory::TagUint16::new(
            tags::tcWhiteBalance as uint16,
            exif.white_balance as uint16,
        )));
    }

    if exif.scene_capture_type <= 0x0FFFF {
        exif_ifd.add(Box::new(dng_core::dng_tiff_directory::TagUint16::new(
            tags::tcSceneCaptureType as uint16,
            exif.scene_capture_type as uint16,
        )));
    }

    if exif.gain_control <= 0x0FFFF {
        exif_ifd.add(Box::new(dng_core::dng_tiff_directory::TagUint16::new(
            tags::tcGainControl as uint16,
            exif.gain_control as uint16,
        )));
    }

    if exif.contrast <= 0x0FFFF {
        exif_ifd.add(Box::new(dng_core::dng_tiff_directory::TagUint16::new(
            tags::tcContrast as uint16,
            exif.contrast as uint16,
        )));
    }

    if exif.saturation <= 0x0FFFF {
        exif_ifd.add(Box::new(dng_core::dng_tiff_directory::TagUint16::new(
            tags::tcSaturation as uint16,
            exif.saturation as uint16,
        )));
    }

    if exif.sharpness <= 0x0FFFF {
        exif_ifd.add(Box::new(dng_core::dng_tiff_directory::TagUint16::new(
            tags::tcSharpness as uint16,
            exif.sharpness as uint16,
        )));
    }

    if exif.subject_distance_range <= 0x0FFFF {
        exif_ifd.add(Box::new(dng_core::dng_tiff_directory::TagUint16::new(
            tags::tcSubjectDistanceRange as uint16,
            exif.subject_distance_range as uint16,
        )));
    }

    if exif.digital_zoom_ratio.is_valid() {
        exif_ifd.add(Box::new(dng_core::dng_tiff_directory::TagURational::new(
            tags::tcDigitalZoomRatio as uint16,
            exif.digital_zoom_ratio.n,
            exif.digital_zoom_ratio.d,
        )));
    }

    if exif.exposure_index.is_valid() {
        exif_ifd.add(Box::new(dng_core::dng_tiff_directory::TagURational::new(
            tags::tcExposureIndexExif as uint16,
            exif.exposure_index.n,
            exif.exposure_index.d,
        )));
    }

    // TIFF-EP only tags (insideDNG).

    if inside_dng {
        if exif.image_number != 0xFFFFFFFF {
            directory.add(Box::new(dng_core::dng_tiff_directory::TagUint32::new(
                tags::tcImageNumber as uint16,
                exif.image_number,
            )));
        }

        if exif.self_timer_mode <= 0x0FFFF {
            directory.add(Box::new(dng_core::dng_tiff_directory::TagUint16::new(
                tags::tcSelfTimerMode as uint16,
                exif.self_timer_mode as uint16,
            )));
        }

        if exif.battery_level_a.not_empty() {
            directory.add(Box::new(dng_core::dng_tiff_directory::TagString::new(
                tags::tcBatteryLevel as uint16,
                exif.battery_level_a.clone(),
            )));
        } else if exif.battery_level_r.is_valid() {
            directory.add(Box::new(dng_core::dng_tiff_directory::TagURational::new(
                tags::tcBatteryLevel as uint16,
                exif.battery_level_r.n,
                exif.battery_level_r.d,
            )));
        }
    }

    if exif.color_space == 1 || exif.color_space == 0xFFFF {
        exif_ifd.add(Box::new(dng_core::dng_tiff_directory::TagUint16::new(
            tags::tcColorSpace as uint16,
            exif.color_space as uint16,
        )));
    }

    if exif.focal_plane_x_resolution.is_valid() {
        exif_ifd.add(Box::new(dng_core::dng_tiff_directory::TagURational::new(
            tags::tcFocalPlaneXResolutionExif as uint16,
            exif.focal_plane_x_resolution.n,
            exif.focal_plane_x_resolution.d,
        )));
    }

    if exif.focal_plane_y_resolution.is_valid() {
        exif_ifd.add(Box::new(dng_core::dng_tiff_directory::TagURational::new(
            tags::tcFocalPlaneYResolutionExif as uint16,
            exif.focal_plane_y_resolution.n,
            exif.focal_plane_y_resolution.d,
        )));
    }

    if exif.focal_plane_resolution_unit <= 0x0FFFF {
        exif_ifd.add(Box::new(dng_core::dng_tiff_directory::TagUint16::new(
            tags::tcFocalPlaneResolutionUnitExif as uint16,
            exif.focal_plane_resolution_unit as uint16,
        )));
    }

    if exif.subject_area_count != 0 {
        let data: Vec<uint8> = exif.subject_area[..4]
            .iter()
            .flat_map(|v| (*v as uint16).to_le_bytes())
            .collect();

        owned_undef!(tags::tcSubjectArea, data);
    }

    if exif.lens_info[0].is_valid() && exif.lens_info[1].is_valid() {
        let data: Vec<(int32, int32)> = exif
            .lens_info
            .iter()
            .map(|r| (r.n as int32, r.d as int32))
            .collect();

        if inside_dng {
            directory.add(Box::new(
                dng_core::dng_tiff_directory::TagSRationalPtr::new(
                    tags::tcLensInfo as uint16,
                    data,
                ),
            ));
        }
    }

    // Date-time tags (main directory for DateTime; EXIF for the rest).

    if exif.date_time.is_valid() {
        let text = format_exif_date_time(&exif.date_time.date_time());

        directory.add(Box::new(dng_core::dng_tiff_directory::TagString::new(
            tags::tcDateTime as uint16,
            DngString::from_bytes(text.as_bytes()),
        )));

        if exif.date_time.subseconds().not_empty() {
            exif_ifd.add(Box::new(dng_core::dng_tiff_directory::TagString::new(
                tags::tcSubsecTime as uint16,
                exif.date_time.subseconds().clone(),
            )));
        }
    }

    if exif.date_time_original.is_valid() {
        let text = format_exif_date_time(&exif.date_time_original.date_time());

        exif_ifd.add(Box::new(dng_core::dng_tiff_directory::TagString::new(
            tags::tcDateTimeOriginal as uint16,
            DngString::from_bytes(text.as_bytes()),
        )));

        if exif.date_time_original.subseconds().not_empty() {
            exif_ifd.add(Box::new(dng_core::dng_tiff_directory::TagString::new(
                tags::tcSubsecTimeOriginal as uint16,
                exif.date_time_original.subseconds().clone(),
            )));
        }
    }

    if exif.date_time_digitized.is_valid() {
        let text = format_exif_date_time(&exif.date_time_digitized.date_time());

        exif_ifd.add(Box::new(dng_core::dng_tiff_directory::TagString::new(
            tags::tcDateTimeDigitized as uint16,
            DngString::from_bytes(text.as_bytes()),
        )));

        if exif.date_time_digitized.subseconds().not_empty() {
            exif_ifd.add(Box::new(dng_core::dng_tiff_directory::TagString::new(
                tags::tcSubsecTimeDigitized as uint16,
                exif.date_time_digitized.subseconds().clone(),
            )));
        }
    }

    if exif.make.not_empty() {
        directory.add(Box::new(dng_core::dng_tiff_directory::TagString::new(
            tags::tcMake as uint16,
            exif.make.clone(),
        )));
    }

    if exif.model.not_empty() {
        directory.add(Box::new(dng_core::dng_tiff_directory::TagString::new(
            tags::tcModel as uint16,
            exif.model.clone(),
        )));
    }

    if exif.artist.not_empty() {
        directory.add(Box::new(dng_core::dng_tiff_directory::TagString::new(
            tags::tcArtist as uint16,
            exif.artist.clone(),
        )));
    }

    if exif.software.not_empty() {
        directory.add(Box::new(dng_core::dng_tiff_directory::TagString::new(
            tags::tcSoftware as uint16,
            exif.software.clone(),
        )));
    }

    if exif.copyright.not_empty() {
        directory.add(Box::new(dng_core::dng_tiff_directory::TagString::new(
            tags::tcCopyright as uint16,
            exif.copyright.clone(),
        )));
    }

    if exif.image_description.not_empty() {
        directory.add(Box::new(dng_core::dng_tiff_directory::TagString::new(
            tags::tcImageDescription as uint16,
            exif.image_description.clone(),
        )));
    }

    if exif.camera_serial_number.not_empty() && inside_dng {
        directory.add(Box::new(dng_core::dng_tiff_directory::TagString::new(
            tags::tcCameraSerialNumber as uint16,
            exif.camera_serial_number.clone(),
        )));
    }

    if maker_note_safe && !maker_note_data.is_empty() {
        directory.add(Box::new(dng_core::dng_tiff_directory::TagUint16::new(
            tags::tcMakerNoteSafety as uint16,
            1,
        )));

        owned_undef!(tags::tcMakerNote, maker_note_data.to_vec());
    }

    if exif.user_comment.not_empty() {
        exif_ifd.add(Box::new(dng_core::dng_tiff_directory::TagEncodedText::new(
            tags::tcUserComment as uint16,
            &exif.user_comment,
        )));
    }

    if exif.image_unique_id.is_valid() {
        let mut hex = String::with_capacity(32);

        for byte in exif.image_unique_id.data.iter() {
            hex.push_str(&format!("{:02X}", byte));
        }

        exif_ifd.add(Box::new(dng_core::dng_tiff_directory::TagString::new(
            tags::tcImageUniqueID as uint16,
            DngString::from_bytes(hex.as_bytes()),
        )));
    }

    // Version 0230 tags.

    if exif.at_least_version_0230() {
        if exif.sensitivity_type != 0 {
            exif_ifd.add(Box::new(dng_core::dng_tiff_directory::TagUint16::new(
                tags::tcSensitivityType as uint16,
                exif.sensitivity_type as uint16,
            )));
        }

        if exif.sensitivity_type != 0 && exif.iso_speed_ratings[0] != 0 {
            if exif.standard_output_sensitivity != 0 {
                exif_ifd.add(Box::new(dng_core::dng_tiff_directory::TagUint32::new(
                    tags::tcStandardOutputSensitivity as uint16,
                    exif.standard_output_sensitivity,
                )));
            }

            if exif.recommended_exposure_index != 0 {
                exif_ifd.add(Box::new(dng_core::dng_tiff_directory::TagUint32::new(
                    tags::tcRecommendedExposureIndex as uint16,
                    exif.recommended_exposure_index,
                )));
            }

            if exif.iso_speed != 0 {
                exif_ifd.add(Box::new(dng_core::dng_tiff_directory::TagUint32::new(
                    tags::tcISOSpeed as uint16,
                    exif.iso_speed,
                )));

                if exif.iso_speed_latitude_yyy != 0 && exif.iso_speed_latitude_zzz != 0 {
                    exif_ifd.add(Box::new(dng_core::dng_tiff_directory::TagUint32::new(
                        tags::tcISOSpeedLatitudeyyy as uint16,
                        exif.iso_speed_latitude_yyy,
                    )));
                    exif_ifd.add(Box::new(dng_core::dng_tiff_directory::TagUint32::new(
                        tags::tcISOSpeedLatitudezzz as uint16,
                        exif.iso_speed_latitude_zzz,
                    )));
                }
            }
        }

        if exif.owner_name.not_empty() {
            exif_ifd.add(Box::new(dng_core::dng_tiff_directory::TagString::new(
                tags::tcCameraOwnerNameExif as uint16,
                exif.owner_name.clone(),
            )));
        }

        if exif.camera_serial_number.not_empty() {
            exif_ifd.add(Box::new(dng_core::dng_tiff_directory::TagString::new(
                tags::tcCameraSerialNumberExif as uint16,
                exif.camera_serial_number.clone(),
            )));
        }

        if exif.lens_info[0].is_valid() && exif.lens_info[1].is_valid() {
            let data: Vec<(int32, int32)> = exif
                .lens_info
                .iter()
                .map(|r| (r.n as int32, r.d as int32))
                .collect();

            exif_ifd.add(Box::new(
                dng_core::dng_tiff_directory::TagSRationalPtr::new(
                    tags::tcLensSpecificationExif as uint16,
                    data,
                ),
            ));
        }

        if exif.lens_make.not_empty() {
            exif_ifd.add(Box::new(dng_core::dng_tiff_directory::TagString::new(
                tags::tcLensMakeExif as uint16,
                exif.lens_make.clone(),
            )));
        }

        if exif.lens_name.not_empty() {
            exif_ifd.add(Box::new(dng_core::dng_tiff_directory::TagString::new(
                tags::tcLensModelExif as uint16,
                exif.lens_name.clone(),
            )));
        }

        if exif.lens_serial_number.not_empty() {
            exif_ifd.add(Box::new(dng_core::dng_tiff_directory::TagString::new(
                tags::tcLensSerialNumberExif as uint16,
                exif.lens_serial_number.clone(),
            )));
        }
    }

    // Version 0231 tags (environment / offset times).

    if exif.at_least_version_0231() {
        if exif.date_time.is_valid() && exif.date_time.time_zone().is_valid() {
            exif_ifd.add(Box::new(dng_core::dng_tiff_directory::TagString::new(
                tags::tcOffsetTime as uint16,
                exif.date_time.offset_time(),
            )));
        }

        if exif.date_time_original.is_valid() && exif.date_time_original.time_zone().is_valid() {
            exif_ifd.add(Box::new(dng_core::dng_tiff_directory::TagString::new(
                tags::tcOffsetTimeOriginal as uint16,
                exif.date_time_original.offset_time(),
            )));
        }

        if exif.date_time_digitized.is_valid() && exif.date_time_digitized.time_zone().is_valid() {
            exif_ifd.add(Box::new(dng_core::dng_tiff_directory::TagString::new(
                tags::tcOffsetTimeDigitized as uint16,
                exif.date_time_digitized.offset_time(),
            )));
        }

        if exif.temperature.is_valid() {
            exif_ifd.add(Box::new(
                dng_core::dng_tiff_directory::TagSRationalPtr::new(
                    tags::tcTemperature as uint16,
                    vec![(exif.temperature.n, exif.temperature.d)],
                ),
            ));
        }

        if exif.humidity.is_valid() {
            exif_ifd.add(Box::new(dng_core::dng_tiff_directory::TagURational::new(
                tags::tcHumidity as uint16,
                exif.humidity.n,
                exif.humidity.d,
            )));
        }

        if exif.pressure.is_valid() {
            exif_ifd.add(Box::new(dng_core::dng_tiff_directory::TagURational::new(
                tags::tcPressure as uint16,
                exif.pressure.n,
                exif.pressure.d,
            )));
        }

        if exif.water_depth.is_valid() {
            exif_ifd.add(Box::new(
                dng_core::dng_tiff_directory::TagSRationalPtr::new(
                    tags::tcWaterDepth as uint16,
                    vec![(exif.water_depth.n, exif.water_depth.d)],
                ),
            ));
        }

        if exif.acceleration.is_valid() {
            exif_ifd.add(Box::new(dng_core::dng_tiff_directory::TagURational::new(
                tags::tcAcceleration as uint16,
                exif.acceleration.n,
                exif.acceleration.d,
            )));
        }

        if exif.camera_elevation_angle.is_valid() {
            exif_ifd.add(Box::new(
                dng_core::dng_tiff_directory::TagSRationalPtr::new(
                    tags::tcCameraElevationAngle as uint16,
                    vec![(exif.camera_elevation_angle.n, exif.camera_elevation_angle.d)],
                ),
            ));
        }
    }

    // GPS IFD.

    if exif.gps_version_id != 0 {
        let data: Vec<uint8> = vec![
            (exif.gps_version_id >> 24) as uint8,
            (exif.gps_version_id >> 16) as uint8,
            (exif.gps_version_id >> 8) as uint8,
            exif.gps_version_id as uint8,
        ];

        owned_undef!(tags::tcGPSVersionID, data);
    }

    if exif.gps_latitude_ref.not_empty() && exif.gps_latitude[0].is_valid() {
        gps_ifd.add(Box::new(dng_core::dng_tiff_directory::TagString::new(
            tags::tcGPSLatitudeRef as uint16,
            exif.gps_latitude_ref.clone(),
        )));

        let data: Vec<(uint32, uint32)> = exif.gps_latitude.iter().map(|r| (r.n, r.d)).collect();

        gps_ifd.add(Box::new(
            dng_core::dng_tiff_directory::TagURationalPtr::new(tags::tcGPSLatitude as uint16, data),
        ));
    }

    if exif.gps_longitude_ref.not_empty() && exif.gps_longitude[0].is_valid() {
        gps_ifd.add(Box::new(dng_core::dng_tiff_directory::TagString::new(
            tags::tcGPSLongitudeRef as uint16,
            exif.gps_longitude_ref.clone(),
        )));

        let data: Vec<(uint32, uint32)> = exif.gps_longitude.iter().map(|r| (r.n, r.d)).collect();

        gps_ifd.add(Box::new(
            dng_core::dng_tiff_directory::TagURationalPtr::new(
                tags::tcGPSLongitude as uint16,
                data,
            ),
        ));
    }

    if exif.gps_altitude_ref <= 0x0FF {
        gps_ifd.add(Box::new(
            dng_core::dng_tiff_directory::TagOwnedDataPtr::new(
                tags::tcGPSAltitudeRef as uint16,
                tt::ttByte as uint16,
                1,
                std::sync::Arc::new(vec![exif.gps_altitude_ref as uint8]),
            ),
        ));
    }

    if exif.gps_altitude.is_valid() {
        gps_ifd.add(Box::new(dng_core::dng_tiff_directory::TagURational::new(
            tags::tcGPSAltitude as uint16,
            exif.gps_altitude.n,
            exif.gps_altitude.d,
        )));
    }

    if exif.gps_time_stamp[0].is_valid() {
        let data: Vec<(uint32, uint32)> = exif.gps_time_stamp.iter().map(|r| (r.n, r.d)).collect();

        gps_ifd.add(Box::new(
            dng_core::dng_tiff_directory::TagURationalPtr::new(
                tags::tcGPSTimeStamp as uint16,
                data,
            ),
        ));
    }

    if exif.gps_satellites.not_empty() {
        gps_ifd.add(Box::new(dng_core::dng_tiff_directory::TagString::new(
            tags::tcGPSSatellites as uint16,
            exif.gps_satellites.clone(),
        )));
    }

    if exif.gps_status.not_empty() {
        gps_ifd.add(Box::new(dng_core::dng_tiff_directory::TagString::new(
            tags::tcGPSStatus as uint16,
            exif.gps_status.clone(),
        )));
    }

    if exif.gps_measure_mode.not_empty() {
        gps_ifd.add(Box::new(dng_core::dng_tiff_directory::TagString::new(
            tags::tcGPSMeasureMode as uint16,
            exif.gps_measure_mode.clone(),
        )));
    }

    if exif.gps_dop.is_valid() {
        gps_ifd.add(Box::new(dng_core::dng_tiff_directory::TagURational::new(
            tags::tcGPSDOP as uint16,
            exif.gps_dop.n,
            exif.gps_dop.d,
        )));
    }

    if exif.gps_speed_ref.not_empty() {
        gps_ifd.add(Box::new(dng_core::dng_tiff_directory::TagString::new(
            tags::tcGPSSpeedRef as uint16,
            exif.gps_speed_ref.clone(),
        )));
    }

    if exif.gps_speed.is_valid() {
        gps_ifd.add(Box::new(dng_core::dng_tiff_directory::TagURational::new(
            tags::tcGPSSpeed as uint16,
            exif.gps_speed.n,
            exif.gps_speed.d,
        )));
    }

    if exif.gps_track_ref.not_empty() {
        gps_ifd.add(Box::new(dng_core::dng_tiff_directory::TagString::new(
            tags::tcGPSTrackRef as uint16,
            exif.gps_track_ref.clone(),
        )));
    }

    if exif.gps_track.is_valid() {
        gps_ifd.add(Box::new(dng_core::dng_tiff_directory::TagURational::new(
            tags::tcGPSTrack as uint16,
            exif.gps_track.n,
            exif.gps_track.d,
        )));
    }

    if exif.gps_img_direction_ref.not_empty() {
        gps_ifd.add(Box::new(dng_core::dng_tiff_directory::TagString::new(
            tags::tcGPSImgDirectionRef as uint16,
            exif.gps_img_direction_ref.clone(),
        )));
    }

    if exif.gps_img_direction.is_valid() {
        gps_ifd.add(Box::new(dng_core::dng_tiff_directory::TagURational::new(
            tags::tcGPSImgDirection as uint16,
            exif.gps_img_direction.n,
            exif.gps_img_direction.d,
        )));
    }

    if exif.gps_map_datum.not_empty() {
        gps_ifd.add(Box::new(dng_core::dng_tiff_directory::TagString::new(
            tags::tcGPSMapDatum as uint16,
            exif.gps_map_datum.clone(),
        )));
    }

    if exif.gps_dest_latitude_ref.not_empty() && exif.gps_dest_latitude[0].is_valid() {
        gps_ifd.add(Box::new(dng_core::dng_tiff_directory::TagString::new(
            tags::tcGPSDestLatitudeRef as uint16,
            exif.gps_dest_latitude_ref.clone(),
        )));

        let data: Vec<(uint32, uint32)> =
            exif.gps_dest_latitude.iter().map(|r| (r.n, r.d)).collect();

        gps_ifd.add(Box::new(
            dng_core::dng_tiff_directory::TagURationalPtr::new(
                tags::tcGPSDestLatitude as uint16,
                data,
            ),
        ));
    }

    if exif.gps_dest_longitude_ref.not_empty() && exif.gps_dest_longitude[0].is_valid() {
        gps_ifd.add(Box::new(dng_core::dng_tiff_directory::TagString::new(
            tags::tcGPSDestLongitudeRef as uint16,
            exif.gps_dest_longitude_ref.clone(),
        )));

        let data: Vec<(uint32, uint32)> =
            exif.gps_dest_longitude.iter().map(|r| (r.n, r.d)).collect();

        gps_ifd.add(Box::new(
            dng_core::dng_tiff_directory::TagURationalPtr::new(
                tags::tcGPSDestLongitude as uint16,
                data,
            ),
        ));
    }

    if exif.gps_dest_bearing_ref.not_empty() {
        gps_ifd.add(Box::new(dng_core::dng_tiff_directory::TagString::new(
            tags::tcGPSDestBearingRef as uint16,
            exif.gps_dest_bearing_ref.clone(),
        )));
    }

    if exif.gps_dest_bearing.is_valid() {
        gps_ifd.add(Box::new(dng_core::dng_tiff_directory::TagURational::new(
            tags::tcGPSDestBearing as uint16,
            exif.gps_dest_bearing.n,
            exif.gps_dest_bearing.d,
        )));
    }

    if exif.gps_dest_distance_ref.not_empty() {
        gps_ifd.add(Box::new(dng_core::dng_tiff_directory::TagString::new(
            tags::tcGPSDestDistanceRef as uint16,
            exif.gps_dest_distance_ref.clone(),
        )));
    }

    if exif.gps_dest_distance.is_valid() {
        gps_ifd.add(Box::new(dng_core::dng_tiff_directory::TagURational::new(
            tags::tcGPSDestDistance as uint16,
            exif.gps_dest_distance.n,
            exif.gps_dest_distance.d,
        )));
    }

    if exif.gps_processing_method.not_empty() {
        gps_ifd.add(Box::new(dng_core::dng_tiff_directory::TagEncodedText::new(
            tags::tcGPSProcessingMethod as uint16,
            &exif.gps_processing_method,
        )));
    }

    if exif.gps_area_information.not_empty() {
        gps_ifd.add(Box::new(dng_core::dng_tiff_directory::TagEncodedText::new(
            tags::tcGPSAreaInformation as uint16,
            &exif.gps_area_information,
        )));
    }

    if exif.gps_date_stamp.not_empty() {
        gps_ifd.add(Box::new(dng_core::dng_tiff_directory::TagString::new(
            tags::tcGPSDateStamp as uint16,
            exif.gps_date_stamp.clone(),
        )));
    }

    if exif.gps_differential <= 0x0FFFF {
        gps_ifd.add(Box::new(dng_core::dng_tiff_directory::TagUint16::new(
            tags::tcGPSDifferential as uint16,
            exif.gps_differential as uint16,
        )));
    }

    if exif.at_least_version_0230() && exif.gps_h_positioning_error.is_valid() {
        gps_ifd.add(Box::new(dng_core::dng_tiff_directory::TagURational::new(
            tags::tcGPSHPositioningError as uint16,
            exif.gps_h_positioning_error.n,
            exif.gps_h_positioning_error.d,
        )));
    }

    // AddLinks: tcExifIFD / tcGPSInfo pointer placeholders in the main
    // directory (offsets patched by the caller after layout).

    if !exif_ifd.is_empty() {
        directory.add(Box::new(dng_core::dng_tiff_directory::TagBigUints::new(
            tags::tcExifIFD as uint16,
            false,
            vec![0],
        )));
    }

    if !gps_ifd.is_empty() {
        directory.add(Box::new(dng_core::dng_tiff_directory::TagBigUints::new(
            tags::tcGPSInfo as uint16,
            false,
            vec![0],
        )));
    }

    Ok(ExifTagSetOutput { exif_ifd, gps_ifd })
}

impl DngImageWriter {
    /// Full `WriteTIFF` port (dng_image_writer.cpp:6653/6816) — supports
    /// uncompressed, deflate with predictors, lossy JPEG, and JXL, plus the
    /// EXIF tag set, XMP/IPTC blocks and ICC profiles. See
    /// `write_tiff_with_extras` for resolution, Adobe 8BIM/thumbnail, GainMap
    /// sub-IFD, and BigTIFF options.
    pub fn write_tiff(
        &mut self,
        stream: &mut DngStream,
        image: &dyn DngImage,
        options: &TiffWriteOptions<'_>,
    ) -> DngResult<()> {
        self.write_tiff_with_extras(stream, image, options, &TiffExtraOptions::default())
    }

    /// Full `WriteTIFF` port with optional resolution block, Adobe 8BIM
    /// thumbnail/resources (`tcAdobeData`), GainMap SubIFD (`tcSubIFDs`), and
    /// BigTIFF fallback (`allow_big_tiff`).
    pub fn write_tiff_with_extras(
        &mut self,
        stream: &mut DngStream,
        image: &dyn DngImage,
        options: &TiffWriteOptions<'_>,
        extras: &TiffExtraOptions<'_>,
    ) -> DngResult<()> {
        let mut main_ifd = dng_core::dng_tiff_directory::DngTiffDirectory::new();

        let width = image.width();
        let height = image.height();
        let planes = image.planes();
        let pixel_type = image.pixel_type();

        let bits_per_sample = match pixel_type {
            t if t == ttByte => 8u32,
            t if t == ttShort => 16,
            t if t == ttFloat => 32,
            _ => return Err(dng_core::dng_exceptions::bad_format()),
        };

        let compression = match options.compression {
            c if c == ccUncompressed || c == ccDeflate || c == ccLossyJPEG || c == ccJXL => c,
            other => {
                return Err(dng_core::DngError::Unsupported(format!(
                    "TIFF compression {other} not supported (PORT-NOTE)"
                )))
            }
        };

        // Pre-encode the image data (compression + predictor).

        let encoded: Vec<uint8> = {
            let mut ifd = dng_core::dng_ifd::DngIfd::new();

            ifd.image_width = width;
            ifd.image_length = height;
            ifd.samples_per_pixel = planes;
            ifd.compression = compression;

            if compression == ccDeflate {
                ifd.predictor = if pixel_type == ttFloat {
                    cpFloatingPoint
                } else {
                    cpHorizontalDifference
                };
            }

            let sink = dng_core::dng_memory_stream::DngMemoryStream::new();

            let mut encode_stream = sink.stream();

            self.encode_raw_image(image, &ifd, &mut encode_stream)?;

            encode_stream.flush()?;

            encode_stream.set_read_position(0)?;

            let length = encode_stream.length() as uint32;

            encode_stream.get(length)?
        };

        let encode_count = encoded.len() as uint64;

        // Main IFD tags.

        main_ifd.add(Box::new(TagUint32::new(tcNewSubFileType as uint16, 0)));
        main_ifd.add(Box::new(TagUint32::new(tcImageWidth as uint16, width)));
        main_ifd.add(Box::new(TagUint32::new(tcImageLength as uint16, height)));

        if planes == 1 {
            main_ifd.add(Box::new(TagUint16::new(
                tcBitsPerSample as uint16,
                bits_per_sample as uint16,
            )));
        } else {
            main_ifd.add(Box::new(TagUint16Ptr::new(
                tcBitsPerSample as uint16,
                vec![bits_per_sample as uint16; planes as usize],
            )));
        }

        main_ifd.add(Box::new(TagUint16::new(
            tcCompression as uint16,
            compression as uint16,
        )));
        main_ifd.add(Box::new(TagUint16::new(
            tcPhotometricInterpretation as uint16,
            options.photometric as uint16,
        )));

        if compression == ccDeflate && pixel_type == ttFloat {
            main_ifd.add(Box::new(TagUint16::new(
                tcPredictor as uint16,
                cpFloatingPoint as uint16,
            )));
        } else if compression == ccDeflate {
            main_ifd.add(Box::new(TagUint16::new(
                tcPredictor as uint16,
                cpHorizontalDifference as uint16,
            )));
        }

        if pixel_type == ttFloat {
            main_ifd.add(Box::new(TagUint16Ptr::new(
                tcSampleFormat as uint16,
                vec![sfFloatingPoint as uint16; planes as usize],
            )));
        }

        if planes > 1 {
            main_ifd.add(Box::new(TagUint16::new(
                tcSamplesPerPixel as uint16,
                planes as uint16,
            )));
            main_ifd.add(Box::new(TagUint16::new(
                tcPlanarConfiguration as uint16,
                1, // pcInterleaved
            )));
        }

        if let Some(software) = options.software {
            main_ifd.add(Box::new(TagString::new(
                tcSoftware as uint16,
                DngString::from_bytes(software.as_bytes()),
            )));
        }

        main_ifd.add(Box::new(u64s_tag(tcStripOffsets, vec![0]))); // patched below
        main_ifd.add(Box::new(u64s_tag(tcStripByteCounts, vec![encode_count])));

        if let Some(profile) = options.icc_profile {
            main_ifd.add(Box::new(TagOwnedDataPtr::new(
                dng_core::dng_tags::tcICCProfile as uint16,
                dng_core::dng_tag_types::ttByte as uint16,
                profile.len() as uint32,
                std::sync::Arc::new(profile.to_vec()),
            )));
        }

        // Metadata: EXIF tag set (+ TIFF-EP tags into the main IFD), XMP and
        // IPTC blocks.

        let mut exif_output: Option<ExifTagSetOutput> = None;

        if let Some(metadata) = options.metadata {
            let maker_note_data = if metadata.is_maker_note_safe() {
                metadata.maker_note_data().unwrap_or(&[])
            } else {
                &[]
            };

            let output = build_exif_tag_set(
                &mut main_ifd,
                &metadata.exif,
                metadata.is_maker_note_safe(),
                maker_note_data,
                false, // insideDNG: TIFF output keeps TIFF-EP tags out
            )?;

            exif_output = Some(output);

            // XMP packet (IFD0).

            if metadata.xmp.has_meta() {
                let xmp_block = metadata.xmp.serialize(true, 0, 0, false, false)?;

                if xmp_block.logical_size() > 0 {
                    main_ifd.add(Box::new(owned_tag(
                        dng_core::dng_tags::tcXMP,
                        ttByte,
                        xmp_block.buffer().to_vec(),
                    )));
                }
            }

            // IPTC block (IFD0, ttLong, 4-byte padded).

            if metadata.iptc_length() > 0 {
                let mut bytes = metadata.iptc_data().unwrap_or(&[]).to_vec();

                let padded = (bytes.len() + 3) & !3usize;

                bytes.resize(padded, 0);

                main_ifd.add(Box::new(owned_tag(tcIPTC_NAA, ttLong, bytes)));
            }
        }

        // Resolution block (tcXResolution, tcYResolution, tcResolutionUnit).
        if let Some(res) = extras.resolution {
            main_ifd.add(Box::new(urationals_tag(
                dng_core::dng_tags::tcXResolution,
                vec![(res.x_resolution.n, res.x_resolution.d)],
            )));
            main_ifd.add(Box::new(urationals_tag(
                dng_core::dng_tags::tcYResolution,
                vec![(res.y_resolution.n, res.y_resolution.d)],
            )));
            main_ifd.add(Box::new(TagUint16::new(
                dng_core::dng_tags::tcResolutionUnit as uint16,
                res.resolution_unit,
            )));
        }

        // Adobe 8BIM data (tcAdobeData: Marked, WebStatement, thumbnail, IPTC digest, image resources).
        let adobe_data =
            build_adobe_data(options.metadata, extras.thumbnail, extras.image_resources)?;
        if !adobe_data.is_empty() {
            main_ifd.add(Box::new(owned_tag(
                dng_core::dng_tags::tcAdobeData,
                ttByte,
                adobe_data,
            )));
        }

        // Optional GainMap SubIFD.
        let mut gain_map_dir_and_data: Option<(
            dng_core::dng_tiff_directory::DngTiffDirectory,
            Vec<uint8>,
        )> = None;
        if let Some(gm_img) = extras.gain_map_image {
            let gm_planes = gm_img.planes();
            if gm_planes != 1 && gm_planes != 3 {
                return Err(program_error());
            }
            let mut gm_info = dng_core::dng_ifd::DngIfd::new();
            gm_info.new_sub_file_type = sfGainMap;
            gm_info.image_width = gm_img.width();
            gm_info.image_length = gm_img.height();
            gm_info.samples_per_pixel = gm_planes;
            gm_info.bits_per_sample[0] = match gm_img.pixel_type() {
                t if t == ttByte => 8,
                t if t == ttFloat => 32,
                _ => 16,
            };
            gm_info.sample_format[0] = if gm_img.pixel_type() == ttFloat {
                sfFloatingPoint
            } else {
                sfUnsignedInteger
            };
            gm_info.photometric_interpretation = piGainMap;
            gm_info.set_single_strip();
            if gm_img.pixel_type() == ttFloat {
                gm_info.compression = ccDeflate;
                gm_info.predictor = cpFloatingPoint;
            } else if compression == ccLossyJPEG || compression == ccJXL {
                gm_info.compression = compression;
                gm_info.predictor = cpNullPredictor;
            } else {
                gm_info.compression = ccUncompressed;
                gm_info.predictor = cpNullPredictor;
            }

            let mut gm_dir = dng_core::dng_tiff_directory::DngTiffDirectory::new();
            gm_dir.add(Box::new(TagUint32::new(
                tcNewSubFileType as uint16,
                sfGainMap,
            )));
            gm_dir.add(Box::new(TagUint32::new(
                tcImageWidth as uint16,
                gm_info.image_width,
            )));
            gm_dir.add(Box::new(TagUint32::new(
                tcImageLength as uint16,
                gm_info.image_length,
            )));
            gm_dir.add(Box::new(u16s_tag(
                tcBitsPerSample,
                vec![gm_info.bits_per_sample[0] as uint16; gm_planes as usize],
            )));
            gm_dir.add(Box::new(TagUint16::new(
                tcCompression as uint16,
                gm_info.compression as uint16,
            )));
            gm_dir.add(Box::new(TagUint16::new(
                tcPhotometricInterpretation as uint16,
                piGainMap as uint16,
            )));
            gm_dir.add(Box::new(TagUint16::new(
                tcSamplesPerPixel as uint16,
                gm_planes as uint16,
            )));
            gm_dir.add(Box::new(TagUint16::new(
                tcPlanarConfiguration as uint16,
                pcInterleaved as uint16,
            )));
            gm_dir.add(Box::new(u16s_tag(
                tcSampleFormat,
                vec![gm_info.sample_format[0] as uint16; gm_planes as usize],
            )));
            gm_dir.add(Box::new(TagUint16::new(
                tcPredictor as uint16,
                gm_info.predictor as uint16,
            )));
            gm_dir.add(Box::new(u64s_tag(tcStripOffsets, vec![0])));

            let gm_encoded: Vec<uint8> = {
                let sink = dng_core::dng_memory_stream::DngMemoryStream::new();
                let mut enc_stream = sink.stream();
                self.encode_raw_image(gm_img, &gm_info, &mut enc_stream)?;
                enc_stream.flush()?;
                enc_stream.set_read_position(0)?;
                let len = enc_stream.length() as uint32;
                enc_stream.get(len)?
            };
            gm_dir.add(Box::new(u64s_tag(
                tcStripByteCounts,
                vec![gm_encoded.len() as uint64],
            )));

            main_ifd.add(Box::new(u64s_tag(tcSubIFDs, vec![0])));
            gain_map_dir_and_data = Some((gm_dir, gm_encoded));
        }

        // Layout: header(8 or 16) | IFD0 | [GainMap IFD] | [EXIF IFD | GPS IFD] | data | [GainMap data].
        let mut is_big_tiff = false;
        let mut ifd0_offset: uint64;
        let mut data_offset: uint64;
        let mut gm_data_offset: uint64 = 0;

        loop {
            if is_big_tiff {
                main_ifd.set_big_tiff(true);
                if let Some((ref mut gm_dir, _)) = gain_map_dir_and_data {
                    gm_dir.set_big_tiff(true);
                }
                if let Some(ref mut output) = exif_output {
                    output.exif_ifd.set_big_tiff(true);
                    output.gps_ifd.set_big_tiff(true);
                }
            }

            ifd0_offset = if is_big_tiff { 16 } else { 8 };
            let ifd0_size = main_ifd.size()? as uint64;
            let mut cursor = ifd0_offset + ifd0_size;

            if let Some((ref mut gm_dir, ref gm_encoded)) = gain_map_dir_and_data {
                let gm_ifd_offset = cursor;
                main_ifd.set_tag_u64_values(tcSubIFDs as uint16, &[gm_ifd_offset]);
                cursor += gm_dir.size()? as uint64;
                let _ = gm_encoded;
            }

            let (exif_offset, gps_offset) = match &exif_output {
                Some(output) => {
                    let exif_size = output.exif_ifd.size()? as uint64;
                    let gps_size = output.gps_ifd.size()? as uint64;
                    let exif_off = cursor;
                    let gps_off = exif_off + exif_size;
                    cursor = gps_off + gps_size;
                    (exif_off, gps_off)
                }
                None => (0, 0),
            };

            data_offset = cursor;
            cursor += encoded.len() as uint64;

            if let Some((ref mut gm_dir, ref gm_encoded)) = gain_map_dir_and_data {
                if cursor % 2 != 0 {
                    cursor += 1;
                }
                gm_data_offset = cursor;
                gm_dir.set_tag_u64_values(tcStripOffsets as uint16, &[gm_data_offset]);
                cursor += gm_encoded.len() as uint64;
            }

            main_ifd.set_tag_u64_values(dng_core::dng_tags::tcExifIFD as uint16, &[exif_offset]);
            main_ifd.set_tag_u64_values(dng_core::dng_tags::tcGPSInfo as uint16, &[gps_offset]);
            main_ifd.set_tag_u64_values(tcStripOffsets as uint16, &[data_offset]);

            let needs_big_tiff = cursor > 0xFFFF_FFFF;
            if needs_big_tiff && !extras.allow_big_tiff {
                return Err(dng_core::dng_exceptions::image_too_big_tiff());
            }
            if !is_big_tiff && extras.allow_big_tiff && (needs_big_tiff || self.force_big_tiff) {
                is_big_tiff = true;
                continue;
            }
            break;
        }

        // Emit.

        stream.set_write_position(0)?;

        stream.put_uint16(0x4949)?; // "II"
        if is_big_tiff {
            stream.put_uint16(43)?; // magicBigTIFF
            stream.put_uint16(8)?;
            stream.put_uint16(0)?;
            stream.put_uint64(ifd0_offset)?;
        } else {
            stream.put_uint16(42)?;
            stream.put_uint32(ifd0_offset as uint32)?;
        }

        main_ifd.put(
            stream,
            dng_core::dng_tiff_directory::offsetsRelativeToStream,
            0,
        )?;

        if let Some((ref gm_dir, _)) = gain_map_dir_and_data {
            gm_dir.put(
                stream,
                dng_core::dng_tiff_directory::offsetsRelativeToStream,
                0,
            )?;
        }

        if let Some(output) = &exif_output {
            output.exif_ifd.put(
                stream,
                dng_core::dng_tiff_directory::offsetsRelativeToStream,
                0,
            )?;

            output.gps_ifd.put(
                stream,
                dng_core::dng_tiff_directory::offsetsRelativeToStream,
                0,
            )?;
        }

        stream.set_write_position(data_offset)?;

        stream.put(&encoded)?;

        if let Some((_, ref gm_encoded)) = gain_map_dir_and_data {
            stream.set_write_position(gm_data_offset)?;
            stream.put(gm_encoded)?;
        }

        stream.flush()?;

        Ok(())
    }

    /// Encode `image` as a JXL codestream wrapped in an ISO-BMFF container
    /// (`JXL `, `ftyp`, optional `Exif` / `xml ` / `additional_boxes`, `jxlc`,
    /// and optional `btbl` boxes from `DngBigTableDictionary`), mirroring
    /// `EncodeJXL_Container` + `dng_bmff_io::Write` in C++ SDK 1.7.1.
    #[allow(clippy::too_many_arguments)]
    pub fn write_jxl_bmff_container(
        &mut self,
        stream: &mut DngStream<'static>,
        image: &dyn DngImage,
        metadata: Option<&crate::dng_negative::DngMetadata>,
        include_exif: bool,
        include_xmp: bool,
        include_iptc: bool,
        additional_boxes: &[crate::dng_bmff::DngBmffBox],
    ) -> DngResult<()> {
        use crate::dng_bmff::{DngBmffBox, DngBmffIo};

        // Encode raw JXL codestream via `encode_raw_image`.
        let mut ifd = dng_core::dng_ifd::DngIfd::new();
        ifd.image_width = image.width();
        ifd.image_length = image.height();
        ifd.samples_per_pixel = image.planes();
        ifd.bits_per_sample[0] = match image.pixel_type() {
            t if t == ttByte => 8,
            t if t == ttFloat => 32,
            _ => 16,
        };
        ifd.compression = ccJXL;
        ifd.predictor = cpNullPredictor;
        ifd.set_single_strip();

        let codestream: Vec<uint8> = {
            let sink = dng_core::dng_memory_stream::DngMemoryStream::new();
            let mut enc_stream = sink.stream();
            self.encode_raw_image(image, &ifd, &mut enc_stream)?;
            enc_stream.flush()?;
            enc_stream.set_read_position(0)?;
            let len = enc_stream.length() as uint32;
            enc_stream.get(len)?
        };

        let mut bmff = DngBmffIo::new();
        // JXL container signature box + ftyp box.
        bmff.add(Some(DngBmffBox::from_bytes(
            *b"JXL ",
            &[0x0D, 0x0A, 0x87, 0x0A],
        )?));
        bmff.add(Some(DngBmffBox::from_bytes(
            *b"ftyp",
            b"jxl \x00\x00\x00\x00jxl ",
        )?));

        if let Some(meta) = metadata {
            if include_exif {
                let mut exif_main = dng_core::dng_tiff_directory::DngTiffDirectory::new();
                let out = build_exif_tag_set(
                    &mut exif_main,
                    &meta.exif,
                    meta.is_maker_note_safe,
                    meta.maker_note.as_ref().map(|b| b.buffer()).unwrap_or(&[]),
                    false,
                )?;
                if !out.exif_ifd.is_empty() || !out.gps_ifd.is_empty() {
                    let ifd0_offset = 8u64;
                    let ifd0_size = exif_main.size()? as uint64;
                    let exif_offset = ifd0_offset + ifd0_size;
                    let exif_size = if out.exif_ifd.is_empty() {
                        0
                    } else {
                        out.exif_ifd.size()? as uint64
                    };
                    let gps_offset = exif_offset + exif_size;
                    exif_main.set_tag_u64_values(
                        dng_core::dng_tags::tcExifIFD as uint16,
                        &[exif_offset],
                    );
                    exif_main
                        .set_tag_u64_values(dng_core::dng_tags::tcGPSInfo as uint16, &[gps_offset]);

                    let exif_sink = dng_core::dng_memory_stream::DngMemoryStream::new();
                    let mut es = exif_sink.stream();
                    es.set_big_endian(false);
                    // 4-byte TIFF header offset prefix per ISO/IEC 18181-2 / C++ kNumLeadingZeroBytesForEXIF.
                    es.put(&[0u8; 4])?;
                    es.put_uint16(0x4949)?;
                    es.put_uint16(42)?;
                    es.put_uint32(ifd0_offset as uint32)?;
                    exif_main.put(
                        &mut es,
                        dng_core::dng_tiff_directory::offsetsRelativeToStream,
                        0,
                    )?;
                    if !out.exif_ifd.is_empty() {
                        out.exif_ifd.put(
                            &mut es,
                            dng_core::dng_tiff_directory::offsetsRelativeToStream,
                            0,
                        )?;
                    }
                    if !out.gps_ifd.is_empty() {
                        out.gps_ifd.put(
                            &mut es,
                            dng_core::dng_tiff_directory::offsetsRelativeToStream,
                            0,
                        )?;
                    }
                    es.flush()?;
                    es.set_read_position(0)?;
                    let elen = es.length() as uint32;
                    let ebytes = es.get(elen)?;
                    bmff.add(Some(DngBmffBox::from_bytes(*b"Exif", &ebytes)?));
                }
            }

            if include_xmp {
                let xmp_block = meta.xmp.serialize(true, 0, 0, false, false)?;
                if xmp_block.logical_size() > 0 {
                    bmff.add(Some(DngBmffBox::from_bytes(*b"xml ", xmp_block.buffer())?));
                }
            }

            if include_iptc {
                if let Some(iptc) = &meta.iptc_block {
                    if !iptc.buffer().is_empty() {
                        bmff.add(Some(DngBmffBox::from_bytes(*b"xml ", iptc.buffer())?));
                    }
                }
            }
        }

        for extra in additional_boxes {
            bmff.add(Some(extra.try_clone()?));
        }

        bmff.add(Some(DngBmffBox::from_bytes(*b"jxlc", &codestream)?));

        if let Some(meta) = metadata {
            if !meta.big_table_dictionary.is_empty() {
                bmff.update_big_tables(&meta.big_table_dictionary, true)?;
            }
        }

        bmff.write(stream)
    }
}

#[cfg(test)]
mod write_tiff_tests {
    use super::*;

    use dng_core::dng_simple_image::DngSimpleImage;
    use dng_core::dng_types::dng_char4;
    use dng_core::{DngURational, ImageRef};

    #[test]
    fn write_tiff_with_exif_round_trip() {
        let mut host = DngHost::new();

        let mut negative = DngNegative::new(&mut host).unwrap();

        let width = 12u32;
        let height = 9u32;

        let bounds = DngRect::from_corners(0, 0, height as int32, width as int32);

        let image: ImageRef = DngSimpleImage::new(bounds, 3, ttShort)
            .unwrap()
            .into_image_ref()
            .unwrap();

        {
            let mut buffer = DngPixelBuffer::with_planar_config(
                bounds,
                0,
                3,
                ttShort,
                pcInterleaved,
                DngPixelBuffer::allocate_data(bounds, 3, ttShort).unwrap(),
            )
            .unwrap();

            let samples = buffer.as_u16_slice_mut().unwrap();

            for (index, sample) in samples.iter_mut().enumerate() {
                *sample = ((index * 211) % 65535) as u16;
            }

            image.write().unwrap().do_put(&buffer).unwrap();
        }

        // Metadata: EXIF exposure + maker.

        negative.metadata.exif.exposure_time = DngURational::new(1, 250);
        negative.metadata.exif.fnumber = DngURational::new(28, 10);
        negative.metadata.exif.iso_speed_ratings = [200, 0, 0];
        negative.metadata.exif.make = DngString::from_bytes(b"RustDNG");
        negative.metadata.exif.model = DngString::from_bytes(b"TestModel");
        negative.metadata.exif.exif_version = dng_char4(b'0', b'2', b'3', b'0');

        let tiff_bytes: Vec<uint8>;

        {
            let memory = dng_core::dng_memory_stream::DngMemoryStream::new();

            let mut stream = memory.stream();

            stream.set_big_endian(false);

            let mut writer = DngImageWriter::new();

            writer
                .write_tiff(
                    &mut stream,
                    &*image.read().unwrap(),
                    &TiffWriteOptions {
                        photometric: dng_core::dng_tag_values::piRGB,
                        compression: dng_core::dng_tag_values::ccUncompressed,
                        icc_profile: None,
                        software: Some("RustDNG test"),
                        metadata: Some(&negative.metadata),
                    },
                )
                .unwrap();

            stream.flush().unwrap();

            stream.set_read_position(0).unwrap();

            let length = stream.length() as uint32;

            tiff_bytes = stream.get(length).unwrap();
        }

        let mut stream = dng_core::DngStream::from_static(&tiff_bytes, 0);

        stream.set_big_endian(false);

        // Walk the main IFD manually to find the EXIF IFD pointer.

        stream.set_read_position(8).unwrap();

        let main_entries = stream.get_uint16().unwrap();

        let mut exif_ifd_offset: uint64 = 0;

        for _ in 0..main_entries {
            let code = stream.get_uint16().unwrap();

            let _type_ = stream.get_uint16().unwrap();
            let _count = stream.get_uint32().unwrap();

            let value = stream.get_uint32().unwrap() as uint64;

            if code as uint32 == dng_core::dng_tags::tcExifIFD {
                exif_ifd_offset = value;
            }
        }

        assert!(exif_ifd_offset != 0, "EXIF IFD pointer missing");

        // Read the EXIF sub-IFD tags.

        stream.set_read_position(exif_ifd_offset).unwrap();

        let entry_count = stream.get_uint16().unwrap();

        // DngExif defaults mark unknown enums as 0xFFFFFFFF which the C++
        // skips via the `<= 0x0FFFF` checks — 4 tags here is the expected
        // set (ExifVersion, ExposureTime, FNumber, ISOSpeedRatings).

        assert!(entry_count >= 4, "EXIF IFD too sparse: {entry_count}");

        let mut codes: Vec<uint32> = Vec::new();

        for _ in 0..entry_count {
            let code = stream.get_uint16().unwrap();

            codes.push(code as uint32);

            let _type_ = stream.get_uint16().unwrap();
            let count = stream.get_uint32().unwrap();

            // Skip value field (inline or offset).

            let _ = stream.get(4).unwrap();

            let _ = count;
        }

        assert!(codes.contains(&(dng_core::dng_tags::tcExposureTime as uint32)));
        assert!(codes.contains(&(dng_core::dng_tags::tcFNumber as uint32)));
        assert!(codes.contains(&(dng_core::dng_tags::tcISOSpeedRatings as uint32)));
        assert!(codes.contains(&(dng_core::dng_tags::tcExifVersion as uint32)));
    }
}
