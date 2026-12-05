//! End-to-end integration tests exercising the full pure-Rust DNG pipeline:
//! Negative construction -> WriteDNG -> DngInfo/DngNegative parse ->
//! Stage1 read -> Stage2 linearize -> Stage3 demosaic -> DngRender.

use dng_core::dng_memory_stream::DngMemoryStream;
use dng_core::dng_pixel_buffer::{DngPixelBuffer, PixelData};
use dng_core::dng_simple_image::DngSimpleImage;
use dng_core::dng_tag_types::{ttByte, ttFloat, ttShort};
use dng_core::dng_tag_values::{
    ccDeflate, ccJXL, ccLossyJPEG, ccUncompressed, dngVersion_1_4_0_0, dngVersion_1_7_0_0,
    pcInterleaved,
};
use dng_core::{
    DngHost, DngMatrix, DngPoint, DngPointReal64, DngRect, DngResult, DngStream, DngString,
    DngVector, ImageRef,
};
use dng_sdk::dng_camera_profile::DngCameraProfile;
use dng_sdk::dng_gain_map::DngGainTableMap;
use dng_sdk::dng_image_writer::DngImageWriter;
use dng_sdk::dng_info::DngInfo;
use dng_sdk::dng_jpeg_image::DngLossyCompressedImage;
use dng_sdk::dng_negative::{DngNegative, DngSemanticMask};
use dng_sdk::dng_render::DngRender;

fn make_u16_image(
    width: u32,
    height: u32,
    planes: u32,
    fill: impl Fn(u32, u32, u32) -> u16,
) -> DngResult<ImageRef> {
    let bounds = DngRect::from_size_point(DngPoint::new(height as i32, width as i32));
    let mut data = Vec::with_capacity((width * height * planes) as usize);
    for row in 0..height {
        for col in 0..width {
            for plane in 0..planes {
                data.push(fill(row, col, plane));
            }
        }
    }
    let buf = DngPixelBuffer::with_planar_config(
        bounds,
        0,
        planes,
        ttShort,
        pcInterleaved,
        PixelData::U16(data),
    )?;
    DngSimpleImage::from_buffer(buf)?.into_image_ref()
}

fn write_dng_to_bytes(
    host: &mut DngHost,
    negative: &mut DngNegative,
    uncompressed: bool,
) -> DngResult<Vec<u8>> {
    let mut stream = DngMemoryStream::new().stream();
    stream.set_big_endian(false);
    let mut writer = DngImageWriter::new();
    writer.write_dng(
        host,
        &mut stream,
        negative,
        dngVersion_1_4_0_0,
        uncompressed,
        false,
    )?;
    stream.flush()?;
    stream.set_read_position(0)?;
    let len = stream.length() as u32;
    stream.get(len)
}

#[test]
fn e2e_bayer_cfa_write_reparse_demosaic_render() -> DngResult<()> {
    let mut host = DngHost::new();
    let width = 16u32;
    let height = 12u32;

    // Construct a synthetic Bayer mosaic negative (phase 1: RGGB).
    let stage1 = make_u16_image(width, height, 1, |row, col, _| {
        match (row % 2, col % 2) {
            (0, 0) => 4000, // R
            (0, 1) => 8000, // G
            (1, 0) => 8000, // G
            (1, 1) => 6000, // B
            _ => 0,
        }
    })?;

    let mut negative = DngNegative::new(&mut host)?;
    negative.set_rgb();
    negative.set_bayer_mosaic(1);
    negative.set_black_level(0.0, 0);
    negative.set_white_level(16383, 0);
    negative.set_stage1_image(Some(stage1));
    negative.set_default_crop_size_u32(width, height);

    let neutral = DngVector::from_values(&[1.0, 1.0, 1.0])?;
    negative.set_camera_neutral(&neutral);

    let mut profile = DngCameraProfile::new();
    let mut cm = DngMatrix::new();
    cm.set_identity(3)?;
    profile.set_color_matrix1(&cm);
    profile.set_name("Test Bayer Profile");
    negative.add_profile(profile);

    let dng_bytes = write_dng_to_bytes(&mut host, &mut negative, true)?;

    // Re-parse from scratch via DngInfo -> DngNegative -> Stage1 -> Stage2 -> Stage3 -> Render.
    let mut read_stream = DngStream::from_static(&dng_bytes, 0);
    read_stream.set_big_endian(false);

    let mut info = DngInfo::new();
    info.parse(&mut host, &mut read_stream)?;
    info.post_parse(&mut host)?;
    assert!(info.is_valid_dng(), "written Bayer DNG must validate");

    // Regression check for tcCFARepeatPatternDim (33421) round-trip.
    let raw_ifd = &info.ifd[info.main_index as usize];
    assert_eq!(raw_ifd.cfa_repeat_pattern_rows, 2);
    assert_eq!(raw_ifd.cfa_repeat_pattern_cols, 2);

    let mut re_neg = DngNegative::new(&mut host)?;
    re_neg.parse(&mut host, &mut read_stream, &mut info)?;
    re_neg.post_parse(&mut host, &mut read_stream, &mut info)?;
    re_neg.read_stage1_image(&mut host, &mut read_stream, &mut info)?;
    re_neg.build_stage2_image(&mut host)?;
    re_neg.build_stage3_image(&mut host, -1)?;

    let s3 = re_neg.stage3_image().expect("stage3 after demosaic");
    assert_eq!(s3.read().unwrap().planes(), 3);

    let mut render = DngRender::new(&re_neg)?;
    render.set_final_pixel_type(ttByte);
    let rendered = render.render(&re_neg)?;
    let out = rendered.read().unwrap();
    assert_eq!(out.width(), width);
    assert_eq!(out.height(), height);
    assert_eq!(out.planes(), 3);
    assert_eq!(out.pixel_type(), ttByte);

    Ok(())
}

#[test]
fn e2e_compression_modes_roundtrip() -> DngResult<()> {
    let mut host = DngHost::new();
    let width = 12u32;
    let height = 8u32;
    let src_image = make_u16_image(width, height, 1, |row, col, _| {
        ((row * width + col) * 401 % 65535) as u16
    })?;

    for compression_code in [ccUncompressed, ccDeflate, ccLossyJPEG, ccJXL] {
        let mut negative = DngNegative::new(&mut host)?;
        negative.set_stage3_image(Some(src_image.clone()));
        negative.set_default_crop_size_u32(width, height);

        if compression_code != ccUncompressed && compression_code != ccDeflate {
            let lossy = DngLossyCompressedImage {
                compression_code,
                image_size: DngPoint::new(width as i32, height as i32),
                tile_size: DngPoint::new(width as i32, height as i32),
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

        let dng_bytes =
            write_dng_to_bytes(&mut host, &mut negative, compression_code == ccUncompressed)?;
        let mut read_stream = DngStream::from_static(&dng_bytes, 0);
        read_stream.set_big_endian(false);

        let mut info = DngInfo::new();
        info.parse(&mut host, &mut read_stream)?;
        info.post_parse(&mut host)?;
        assert!(
            info.is_valid_dng(),
            "compression {compression_code} must produce valid DNG"
        );

        let mut re_neg = DngNegative::new(&mut host)?;
        re_neg.parse(&mut host, &mut read_stream, &mut info)?;
        re_neg.post_parse(&mut host, &mut read_stream, &mut info)?;
        re_neg.read_stage1_image(&mut host, &mut read_stream, &mut info)?;

        let s1 = re_neg.stage1_image().expect("stage1 image").read().unwrap();
        let mut buf = DngPixelBuffer::with_planar_config(
            s1.bounds(),
            0,
            1,
            ttShort,
            pcInterleaved,
            DngPixelBuffer::allocate_data(s1.bounds(), 1, ttShort)?,
        )?;
        s1.do_get(&mut buf)?;
        let got = buf.as_u16_slice().unwrap();
        for row in 0..height {
            for col in 0..width {
                let expected = ((row * width + col) * 401 % 65535) as u16;
                assert_eq!(
                    got[(row * width + col) as usize],
                    expected,
                    "pixel mismatch for compression {compression_code} at ({row}, {col})"
                );
            }
        }
    }

    Ok(())
}

#[test]
fn e2e_render_transparency_mask_and_gain_table_map() -> DngResult<()> {
    let mut host = DngHost::new();
    let width = 4u32;
    let height = 2u32;
    let bounds = DngRect::from_size_point(DngPoint::new(height as i32, width as i32));

    let mut negative = DngNegative::new(&mut host)?;
    negative.set_color_channels(3);
    let neutral = DngVector::from_values(&[1.0, 1.0, 1.0])?;
    negative.set_camera_neutral(&neutral);

    let mut profile = DngCameraProfile::new();
    let mut cm = DngMatrix::new();
    cm.set_identity(3)?;
    profile.set_color_matrix1(&cm);
    negative.add_profile(profile);

    // Uniform 0.25 RGB stage3.
    let stage3 = DngSimpleImage::from_buffer(DngPixelBuffer::with_planar_config(
        bounds,
        0,
        3,
        ttFloat,
        pcInterleaved,
        PixelData::F32(vec![0.25f32; (width * height * 3) as usize]),
    )?)?
    .into_image_ref()?;
    negative.set_stage3_image(Some(stage3));
    negative.set_default_crop_size_u32(width, height);

    // Transparency mask: left half 0.0 (transparent -> white matte 1.0), right half 1.0 (opaque).
    let mut mask_vals = vec![0u16; (width * height) as usize];
    for row in 0..height {
        for col in 0..width {
            mask_vals[(row * width + col) as usize] = if col < 2 { 0 } else { 65535 };
        }
    }
    let mask = DngSimpleImage::from_buffer(DngPixelBuffer::with_planar_config(
        bounds,
        0,
        1,
        ttShort,
        pcInterleaved,
        PixelData::U16(mask_vals),
    )?)?
    .into_image_ref()?;
    negative.set_transparency_mask(Some(mask), 16);

    // Flat 1.0 ProfileGainTableMap (Send + Sync check via Arc).
    let mut pgtm = DngGainTableMap::new(
        DngPoint::new(2, 2),
        DngPointReal64::new(1.0, 1.0),
        DngPointReal64::new(0.0, 0.0),
        2,
        &[1.0, 0.0, 0.0, 0.0, 0.0],
        3,
        1.0,
        0.5,
        2.0,
    )?;
    for v in pgtm.buffer_mut() {
        *v = 1.0;
    }
    negative.set_profile_gain_table_map(Some(std::sync::Arc::new(pgtm)));

    let mut render = DngRender::new(&negative)?;
    render.set_final_pixel_type(ttFloat);
    let rendered = render.render(&negative)?;

    let out = rendered.read().unwrap();
    let mut buf = DngPixelBuffer::with_planar_config(
        bounds,
        0,
        3,
        ttFloat,
        pcInterleaved,
        PixelData::U32(vec![0u32; (width * height * 3) as usize]),
    )?;
    out.do_get(&mut buf)?;

    // Left column (mask=0) must be matted to ~1.0; right column (mask=1) must be < 0.9.
    let left_r = buf.data.get_f32(0);
    let right_r = buf.data.get_f32(3 * 3);
    assert!(
        (left_r - 1.0).abs() < 1e-4,
        "expected white matte 1.0 at col 0, got {left_r}"
    );
    assert!(
        right_r < 0.9,
        "expected opaque pixel < 0.9 at col 3, got {right_r}"
    );

    Ok(())
}

#[test]
fn e2e_profile_gain_table_map_v2_and_tiff_jxl_roundtrip() -> DngResult<()> {
    let mut host = DngHost::new();
    let width = 8u32;
    let height = 8u32;
    let stage3 = make_u16_image(width, height, 3, |r, c, p| {
        ((r * 2500 + c * 1500 + p * 700) % 60000) as u16
    })?;

    let mut negative = DngNegative::new(&mut host)?;
    negative.set_color_channels(3);
    negative.set_stage3_image(Some(stage3.clone()));
    negative.set_default_crop_size_u32(width, height);
    let neutral = DngVector::from_values(&[1.0, 1.0, 1.0])?;
    negative.set_camera_neutral(&neutral);

    let mut profile = DngCameraProfile::new();
    let mut cm = DngMatrix::new();
    cm.set_identity(3)?;
    profile.set_color_matrix1(&cm);
    negative.add_profile(profile);

    // Non-default v2 ProfileGainTableMap (gamma=2.0, gain_min=0.5, gain_max=2.0).
    let mut pgtm = DngGainTableMap::new(
        DngPoint::new(2, 2),
        DngPointReal64::new(1.0, 1.0),
        DngPointReal64::new(0.0, 0.0),
        2,
        &[1.0, 0.0, 0.0, 0.0, 0.0],
        3,
        2.0,
        0.5,
        2.0,
    )?;
    for v in pgtm.buffer_mut() {
        *v = 1.25;
    }
    negative.set_profile_gain_table_map(Some(std::sync::Arc::new(pgtm)));

    let dng_bytes = write_dng_to_bytes(&mut host, &mut negative, true)?;
    let mut read_stream = DngStream::from_static(&dng_bytes, 0);
    read_stream.set_big_endian(false);

    let mut info = DngInfo::new();
    info.parse(&mut host, &mut read_stream)?;
    info.post_parse(&mut host)?;
    assert_eq!(info.ifd[0].profile_gain_table_map_tag_version, 2);

    let mut re_neg = DngNegative::new(&mut host)?;
    re_neg.parse(&mut host, &mut read_stream, &mut info)?;
    re_neg.post_parse(&mut host, &mut read_stream, &mut info)?;
    assert!(re_neg.has_profile_gain_table_map());
    let parsed_pgtm = re_neg.profile_gain_table_map()?;
    assert!((parsed_pgtm.gamma() - 2.0).abs() < 1e-6);
    assert!((parsed_pgtm.gain_min() - 0.5).abs() < 1e-6);
    assert!((parsed_pgtm.gain_max() - 2.0).abs() < 1e-6);

    // Also verify write_tiff with ccJXL compression.
    let mut tiff_mem = DngMemoryStream::new().stream();
    tiff_mem.set_big_endian(false);
    let mut writer = DngImageWriter::new();
    writer.write_tiff(
        &mut tiff_mem,
        &*stage3.read().unwrap(),
        &dng_sdk::dng_image_writer::TiffWriteOptions {
            photometric: dng_core::dng_tag_values::piRGB,
            compression: ccJXL,
            icc_profile: None,
            software: Some("RustDNG"),
            metadata: None,
        },
    )?;
    tiff_mem.flush()?;
    assert!(tiff_mem.length() > 64);

    Ok(())
}

#[test]
fn e2e_semantic_mask_write_and_read_roundtrip() -> DngResult<()> {
    let mut host = DngHost::new();
    let width = 8u32;
    let height = 6u32;
    let stage3 = make_u16_image(width, height, 1, |r, c, _| (r * 100 + c * 10) as u16)?;

    // Build two semantic masks: one Deflate-compressed u8 with sub-area + XMP,
    // and one JXL-compressed u8 mask via compress_semantic_masks_jxl.
    let mask1_bounds = DngRect::from_size_point(DngPoint::new(4, 4));
    let mask1_img = DngSimpleImage::from_buffer(DngPixelBuffer::with_planar_config(
        mask1_bounds,
        0,
        1,
        ttByte,
        pcInterleaved,
        PixelData::U8((0..16u8).map(|v| v * 15).collect()),
    )?)?
    .into_image_ref()?;

    let mask2_bounds = DngRect::from_size_point(DngPoint::new(height as i32, width as i32));
    let mask2_img = DngSimpleImage::from_buffer(DngPixelBuffer::with_planar_config(
        mask2_bounds,
        0,
        1,
        ttByte,
        pcInterleaved,
        PixelData::U8(
            (0..(width * height) as u8)
                .map(|v| v.wrapping_mul(3))
                .collect(),
        ),
    )?)?
    .into_image_ref()?;

    let mut negative = DngNegative::new(&mut host)?;
    negative.set_stage3_image(Some(stage3));
    negative.set_default_crop_size_u32(width, height);

    let sem1 = DngSemanticMask {
        name: DngString::from_bytes(b"sky"),
        instance_id: DngString::from_bytes(b"inst-sky-001"),
        xmp: Some(std::sync::Arc::new(b"<x:xmpmeta/>".to_vec())),
        mask: Some(mask1_img),
        mask_sub_area: [1, 2, width, height],
        lossy_compressed: None,
    };
    let sem2 = DngSemanticMask {
        name: DngString::from_bytes(b"person"),
        instance_id: DngString::from_bytes(b"inst-person-002"),
        xmp: None,
        mask: Some(mask2_img),
        mask_sub_area: [0, 0, 0, 0],
        lossy_compressed: None,
    };
    negative.append_semantic_mask(sem1)?;
    negative.append_semantic_mask(sem2)?;

    let mut writer = DngImageWriter::new();
    negative.compress_semantic_masks_jxl(&mut host, &mut writer, false)?;
    assert!(negative.semantic_mask(0)?.lossy_compressed.is_some());
    assert!(negative.semantic_mask(1)?.lossy_compressed.is_some());

    let mut mem = DngMemoryStream::new().stream();
    mem.set_big_endian(false);
    writer.write_dng(
        &mut host,
        &mut mem,
        &mut negative,
        dngVersion_1_4_0_0,
        false,
        false,
    )?;
    mem.flush()?;

    mem.set_read_position(0)?;
    let len = mem.length() as u32;
    let bytes = mem.get(len)?;
    let mut read_stream = DngStream::from_static(&bytes, 0);
    read_stream.set_big_endian(false);

    let mut info = DngInfo::new();
    info.parse(&mut host, &mut read_stream)?;
    info.post_parse(&mut host)?;
    assert!(info.is_valid_dng());
    assert!(info.shared.dng_version >= dngVersion_1_7_0_0);
    assert_eq!(info.semantic_mask_indices.len(), 2);

    let mut re_neg = DngNegative::new(&mut host)?;
    re_neg.parse(&mut host, &mut read_stream, &mut info)?;
    re_neg.post_parse(&mut host, &mut read_stream, &mut info)?;
    re_neg.read_semantic_masks(&mut host, &mut read_stream, &mut info)?;

    assert_eq!(re_neg.num_semantic_masks(), 2);
    let m0 = re_neg.semantic_mask(0)?;
    assert_eq!(m0.name.get(), b"sky");
    assert_eq!(m0.instance_id.get(), b"inst-sky-001");
    assert_eq!(m0.mask_sub_area, [1, 2, width, height]);
    assert_eq!(
        m0.xmp.as_deref().map(|v| v.as_slice()),
        Some(b"<x:xmpmeta/>".as_slice())
    );

    let m0_img = m0.mask.as_ref().unwrap().read().unwrap();
    let mut m0_buf = DngPixelBuffer::with_planar_config(
        mask1_bounds,
        0,
        1,
        ttByte,
        pcInterleaved,
        PixelData::U8(vec![0u8; 16]),
    )?;
    m0_img.do_get(&mut m0_buf)?;
    let expected_m0: Vec<u8> = (0..16u8).map(|v| v * 15).collect();
    assert_eq!(m0_buf.as_u8_slice().unwrap(), expected_m0.as_slice());

    let m1 = re_neg.semantic_mask(1)?;
    assert_eq!(m1.name.get(), b"person");
    assert_eq!(m1.instance_id.get(), b"inst-person-002");
    assert_eq!(m1.mask_sub_area, [0, 0, 0, 0]);
    let m1_img = m1.mask.as_ref().unwrap().read().unwrap();
    let mut m1_buf = DngPixelBuffer::with_planar_config(
        mask2_bounds,
        0,
        1,
        ttByte,
        pcInterleaved,
        PixelData::U8(vec![0u8; (width * height) as usize]),
    )?;
    m1_img.do_get(&mut m1_buf)?;
    let expected_m1: Vec<u8> = (0..(width * height) as u8)
        .map(|v| v.wrapping_mul(3))
        .collect();
    assert_eq!(m1_buf.as_u8_slice().unwrap(), expected_m1.as_slice());

    Ok(())
}

#[test]
fn e2e_masked_rgb_tables_write_parse_and_render() -> DngResult<()> {
    use dng_sdk::dng_big_table::{
        CompositeMethod, DngMaskedRgbTable, DngMaskedRgbTables, DngRgbTable, RgbTableGamma,
        RgbTableGamut, RgbTablePrimaries,
    };

    let mut host = DngHost::new();
    let width = 4u32;
    let height = 2u32;
    let bounds = DngRect::from_size_point(DngPoint::new(height as i32, width as i32));

    // Build two 2x2x2 3D RGB tables in Linear ProPhoto space:
    // - "subject" mask table: zeroes green and blue, keeps red full (turns subject pure red).
    // - "" (background) table: zeroes red and green, keeps blue full (turns background pure blue).
    let mut subject_samples = vec![0u16; 2 * 2 * 2 * 4];
    let mut bg_samples = vec![0u16; 2 * 2 * 2 * 4];
    for r in 0..2usize {
        for g in 0..2usize {
            for b in 0..2usize {
                let idx = ((r * 2 + g) * 2 + b) * 4;
                subject_samples[idx] = if r == 1 { 65535 } else { 0 };
                bg_samples[idx + 2] = if b == 1 { 65535 } else { 0 };
            }
        }
    }

    let mut tbl_subject = DngRgbTable::new();
    tbl_subject.primaries = RgbTablePrimaries::ProPhoto;
    tbl_subject.gamma = RgbTableGamma::Linear;
    tbl_subject.gamut = RgbTableGamut::Clip;
    tbl_subject.set(3, 2, subject_samples)?;

    let mut tbl_bg = DngRgbTable::new();
    tbl_bg.primaries = RgbTablePrimaries::ProPhoto;
    tbl_bg.gamma = RgbTableGamma::Linear;
    tbl_bg.gamut = RgbTableGamut::Clip;
    tbl_bg.set(3, 2, bg_samples)?;

    let masked_subject = std::sync::Arc::new(DngMaskedRgbTable::new(
        DngString::from_bytes(b"subject"),
        1, // u16
        tbl_subject,
    )?);
    let masked_bg = std::sync::Arc::new(DngMaskedRgbTable::new(
        DngString::new(),
        1, // u16
        tbl_bg,
    )?);

    let tables = std::sync::Arc::new(DngMaskedRgbTables::new(
        vec![masked_subject, masked_bg],
        CompositeMethod::WeightedSum,
    )?);

    let mut negative = DngNegative::new(&mut host)?;
    negative.set_color_channels(3);
    let neutral = DngVector::from_values(&[1.0, 1.0, 1.0])?;
    negative.set_camera_neutral(&neutral);

    let mut profile = DngCameraProfile::new();
    let mut cm = DngMatrix::new();
    cm.set_identity(3)?;
    profile.set_color_matrix1(&cm);
    profile.set_masked_rgb_tables(Some(tables));
    negative.add_profile(profile);

    // Uniform grey stage3 image (0.5, 0.5, 0.5).
    let stage3 = DngSimpleImage::from_buffer(DngPixelBuffer::with_planar_config(
        bounds,
        0,
        3,
        ttFloat,
        pcInterleaved,
        PixelData::F32(vec![0.5f32; (width * height * 3) as usize]),
    )?)?
    .into_image_ref()?;
    negative.set_stage3_image(Some(stage3));
    negative.set_default_crop_size_u32(width, height);

    // Semantic mask "subject": left half (col < 2) = 255 (1.0), right half = 0 (0.0).
    let mut mask_vals = vec![0u8; (width * height) as usize];
    for row in 0..height {
        for col in 0..width {
            mask_vals[(row * width + col) as usize] = if col < 2 { 255 } else { 0 };
        }
    }
    let mask_img = DngSimpleImage::from_buffer(DngPixelBuffer::with_planar_config(
        bounds,
        0,
        1,
        ttByte,
        pcInterleaved,
        PixelData::U8(mask_vals),
    )?)?
    .into_image_ref()?;
    negative.append_semantic_mask(DngSemanticMask {
        name: DngString::from_bytes(b"subject"),
        instance_id: DngString::from_bytes(b"id-1"),
        xmp: None,
        mask: Some(mask_img),
        mask_sub_area: [0, 0, 0, 0],
        lossy_compressed: None,
    })?;

    // Write DNG (contains tcRGBTables + semantic mask SubIFD), then re-parse!
    let mut mem = DngMemoryStream::new().stream();
    mem.set_big_endian(false);
    let mut writer = DngImageWriter::new();
    writer.write_dng(
        &mut host,
        &mut mem,
        &mut negative,
        dngVersion_1_4_0_0,
        false,
        false,
    )?;
    mem.flush()?;

    mem.set_read_position(0)?;
    let len = mem.length() as u32;
    let bytes = mem.get(len)?;
    let mut read_stream = DngStream::from_static(&bytes, 0);
    read_stream.set_big_endian(false);

    let mut info = DngInfo::new();
    info.parse(&mut host, &mut read_stream)?;
    info.post_parse(&mut host)?;
    assert!(info.is_valid_dng());
    assert_ne!(info.shared.camera_profile.masked_rgb_tables_offset, 0);

    let mut re_neg = DngNegative::new(&mut host)?;
    re_neg.parse(&mut host, &mut read_stream, &mut info)?;
    re_neg.post_parse(&mut host, &mut read_stream, &mut info)?;
    re_neg.read_stage1_image(&mut host, &mut read_stream, &mut info)?;
    re_neg.read_semantic_masks(&mut host, &mut read_stream, &mut info)?;
    // Set stage3 directly from stage1 for render (LinearRaw single-plane/3-plane).
    let s1 = re_neg.stage1_image().unwrap().clone();
    re_neg.set_stage3_image(Some(s1));

    let mut re_prof = DngCameraProfile::new();
    assert!(re_neg.get_profile_by_id(
        &dng_sdk::dng_camera_profile::DngCameraProfileId::default(),
        &mut re_prof,
        true,
        None,
    ));
    assert!(re_prof.has_masked_rgb_tables());

    let mut render = DngRender::new(&re_neg)?;
    let rendered = render.render(&re_neg)?;
    let img = rendered.read().unwrap();
    let mut out_buf = DngPixelBuffer::with_planar_config(
        img.bounds(),
        0,
        3,
        ttByte,
        pcInterleaved,
        DngPixelBuffer::allocate_data(img.bounds(), 3, ttByte)?,
    )?;
    img.do_get(&mut out_buf)?;

    // Left half (col=0, subject mask=1.0) -> red-dominant (R > B).
    let lr = out_buf.const_pixel_u8(0, 0, 0)?;
    let lb = out_buf.const_pixel_u8(0, 0, 2)?;
    assert!(
        lr > lb,
        "expected subject (left) red > blue, got r={lr}, b={lb}"
    );

    // Right half (col=3, background mask=1.0) -> blue-dominant (B > R).
    let rr = out_buf.const_pixel_u8(0, 3, 0)?;
    let rb = out_buf.const_pixel_u8(0, 3, 2)?;
    assert!(
        rb > rr,
        "expected background (right) blue > red, got r={rr}, b={rb}"
    );

    Ok(())
}

#[test]
fn e2e_preview_list_and_gain_map_subifd_roundtrip() -> DngResult<()> {
    use dng_core::dng_tag_values::{piGainMap, sfGainMap, sfPreviewImage};
    use dng_sdk::dng_jpeg_image::DngCompressedImageTiles;
    use dng_sdk::dng_preview::{DngPreview, DngPreviewList, PreviewImageInfo};

    let mut host = DngHost::new();
    let width = 8u32;
    let height = 6u32;
    let stage3 = make_u16_image(width, height, 1, |r, c, _| (r * 50 + c * 5) as u16)?;

    let mut negative = DngNegative::new(&mut host)?;
    negative.set_stage3_image(Some(stage3));
    negative.set_default_crop_size_u32(width, height);

    // Gain map image (float32 4x3 single-plane).
    let gm_bounds = DngRect::from_size_point(DngPoint::new(3, 4));
    let gm_img = DngSimpleImage::from_buffer(DngPixelBuffer::with_planar_config(
        gm_bounds,
        0,
        1,
        ttFloat,
        pcInterleaved,
        PixelData::F32(vec![1.5f32; 12]),
    )?)?
    .into_image_ref()?;

    // Preview list with a JXL preview.
    let mut jxl_preview = DngPreview::new_jxl_preview();
    jxl_preview.info.is_primary = true;
    jxl_preview.set_ifd_info(PreviewImageInfo {
        width: 4,
        height: 4,
        planes: 3,
        pixel_type: ttByte,
    })?;
    jxl_preview.ifd.compression = ccJXL;
    jxl_preview.ifd.predictor = dng_core::dng_tag_values::cpNullPredictor;
    jxl_preview.ifd.set_single_strip();
    let jxl_bytes = dng_jxl::encode_jxl(
        &dng_jxl::JxlImage {
            width: 4,
            height: 4,
            channels: 3,
            bits: 8,
            data: vec![128u8; 4 * 4 * 3],
        },
        &dng_jxl::JxlEncodeOptions::default(),
    )
    .unwrap();
    let mut blk = dng_core::DngMemoryBlock::new(jxl_bytes.len() as u32)?;
    blk.buffer_mut().copy_from_slice(&jxl_bytes);
    jxl_preview.compressed_image = Some(DngCompressedImageTiles {
        data: vec![Some(blk)],
    });

    let mut previews = DngPreviewList::new();
    previews.append(Some(jxl_preview));

    let mut mem = DngMemoryStream::new().stream();
    mem.set_big_endian(false);
    let mut writer = DngImageWriter::new();
    let meta = negative.metadata().clone();
    let gm_guard = gm_img.read().unwrap();
    writer.write_dng_with_extras(
        &mut host,
        &mut mem,
        &mut negative,
        &meta,
        Some(&previews),
        dngVersion_1_4_0_0,
        false,
        false,
        Some(&*gm_guard),
    )?;
    mem.flush()?;

    mem.set_read_position(0)?;
    let len = mem.length() as u32;
    let bytes = mem.get(len)?;
    let mut read_stream = DngStream::from_static(&bytes, 0);
    read_stream.set_big_endian(false);

    let mut info = DngInfo::new();
    info.parse(&mut host, &mut read_stream)?;
    info.post_parse(&mut host)?;
    assert!(info.is_valid_dng());
    assert!(info.shared.dng_version >= dngVersion_1_7_0_0);

    let has_gain_map = info.ifd.iter().any(|ifd| {
        ifd.new_sub_file_type == sfGainMap && ifd.photometric_interpretation == piGainMap
    });
    assert!(has_gain_map, "expected sfGainMap SubIFD");

    let has_jxl_preview = info
        .ifd
        .iter()
        .any(|ifd| ifd.new_sub_file_type == sfPreviewImage && ifd.compression == ccJXL);
    assert!(has_jxl_preview, "expected sfPreviewImage ccJXL SubIFD");

    Ok(())
}

#[test]
fn e2e_big_tiff_write_and_read_roundtrip() -> DngResult<()> {
    let mut host = DngHost::new();
    let (w, h) = (16u32, 16u32);
    let stage1 = make_u16_image(w, h, 1, |r, c, _| (r * 100 + c * 10 + 1000) as u16)?;

    let mut negative = DngNegative::new(&mut host)?;
    negative.set_rgb();
    negative.set_bayer_mosaic(1);
    negative.set_stage1_image(Some(stage1));
    negative.set_white_level(65535, 0);
    negative.set_default_crop_size_u32(w, h);
    let mut profile = DngCameraProfile::new();
    profile.set_name("TestProfile");
    profile.set_color_matrix1(&DngMatrix::from_rows(
        3,
        3,
        &[1.0, 0.0, 0.0, 0.0, 1.0, 0.0, 0.0, 0.0, 1.0],
    )?);
    negative.add_profile(profile);

    let mut mem = DngMemoryStream::new().stream();
    mem.set_big_endian(false);
    let mut writer = DngImageWriter::new();
    writer.set_force_big_tiff(true);
    writer.write_dng(
        &mut host,
        &mut mem,
        &mut negative,
        dngVersion_1_4_0_0,
        false,
        true,
    )?;
    mem.flush()?;

    mem.set_read_position(0)?;
    let len = mem.length() as u32;
    let bytes = mem.get(len)?;
    assert!(bytes.len() > 16);
    assert_eq!(&bytes[0..4], &[0x49, 0x49, 43, 0]); // "II" + magicBigTIFF (43)

    let mut read_stream = DngStream::from_static(&bytes, 0);
    read_stream.set_big_endian(false);

    let mut info = DngInfo::new();
    info.parse(&mut host, &mut read_stream)?;
    info.post_parse(&mut host)?;
    assert_eq!(info.magic, dng_core::dng_tag_values::magicBigTIFF);
    assert!(info.is_valid_dng());

    let mut neg2 = DngNegative::new(&mut host)?;
    neg2.parse(&mut host, &mut read_stream, &mut info)?;
    neg2.post_parse(&mut host, &mut read_stream, &mut info)?;
    neg2.read_stage1_image(&mut host, &mut read_stream, &mut info)?;
    neg2.build_stage2_image(&mut host)?;
    neg2.build_stage3_image(&mut host, 0)?;

    let mut render = DngRender::new(&neg2)?;
    let rendered = render.render(&neg2)?;
    let guard = rendered.read().unwrap();
    assert_eq!(guard.bounds().w(), w);
    assert_eq!(guard.bounds().h(), h);
    Ok(())
}

#[test]
fn e2e_depth_map_and_enhanced_image_subifd_roundtrip() -> DngResult<()> {
    use dng_core::dng_tag_values::dngVersion_1_5_0_0;
    use dng_core::DngURational;

    let mut host = DngHost::new();
    let (w, h) = (16u32, 16u32);
    let stage1 = make_u16_image(w, h, 1, |r, c, _| (r * 80 + c * 8 + 500) as u16)?;

    let mut negative = DngNegative::new(&mut host)?;
    negative.set_rgb();
    negative.set_bayer_mosaic(1);
    negative.set_stage1_image(Some(stage1));
    negative.set_white_level(65535, 0);
    negative.set_default_crop_size_u32(w, h);
    let mut profile = DngCameraProfile::new();
    profile.set_name("TestProfile");
    profile.set_color_matrix1(&DngMatrix::from_rows(
        3,
        3,
        &[1.0, 0.0, 0.0, 0.0, 1.0, 0.0, 0.0, 0.0, 1.0],
    )?);
    negative.add_profile(profile);

    // Attach a synthetic 16-bit depth map.
    let depth_img = make_u16_image(w, h, 1, |r, c, _| ((r * 100 + c * 10) & 0xFFFF) as u16)?;
    negative.set_depth_map(Some(depth_img));
    negative.set_depth_format(1);
    negative.set_depth_near(DngURational::new(1, 2));
    negative.set_depth_far(DngURational::new(10, 1));
    negative.set_depth_units(1);
    negative.set_depth_measure_type(1);

    // Attach a distinct enhanced stage-3 image + EnhanceParams.
    let enh_img = make_u16_image(w, h, 3, |r, c, p| match p {
        0 => 1000 + c as u16,
        1 => 2000 + r as u16,
        _ => 3000,
    })?;
    negative.set_stage3_image(Some(enh_img));
    negative.enhance_params = DngString::from_bytes(b"enhance=1");

    let mut mem = DngMemoryStream::new().stream();
    mem.set_big_endian(false);
    let mut writer = DngImageWriter::new();
    writer.write_dng(
        &mut host,
        &mut mem,
        &mut negative,
        dngVersion_1_5_0_0,
        false,
        false,
    )?;
    mem.flush()?;

    mem.set_read_position(0)?;
    let len = mem.length() as u32;
    let bytes = mem.get(len)?;
    let mut read_stream = DngStream::from_static(&bytes, 0);
    read_stream.set_big_endian(false);

    let mut info = DngInfo::new();
    info.parse(&mut host, &mut read_stream)?;
    info.post_parse(&mut host)?;
    assert!(info.is_valid_dng());
    assert!(info.shared.dng_version >= dngVersion_1_5_0_0);
    assert!(info.depth_index >= 0, "expected sfDepthMap SubIFD");
    assert!(info.enhanced_index >= 0, "expected sfEnhancedImage SubIFD");

    let mut neg2 = DngNegative::new(&mut host)?;
    neg2.parse(&mut host, &mut read_stream, &mut info)?;
    neg2.post_parse(&mut host, &mut read_stream, &mut info)?;
    assert_eq!(neg2.depth_format(), 1);
    assert_eq!(*neg2.depth_near(), DngURational::new(1, 2));
    assert_eq!(*neg2.depth_far(), DngURational::new(10, 1));
    assert_eq!(neg2.depth_units(), 1);
    assert_eq!(neg2.depth_measure_type(), 1);
    assert_eq!(neg2.enhance_params.get(), b"enhance=1");

    neg2.read_depth_map(&mut host, &mut read_stream, &mut info)?;
    {
        let read_depth = neg2.raw_depth_map().expect("raw_depth_map must be read");
        let depth_guard = read_depth.read().unwrap();
        assert_eq!(depth_guard.bounds().w(), w);
        assert_eq!(depth_guard.bounds().h(), h);
        let mut dbuf = DngPixelBuffer::with_planar_config(
            DngRect::from_corners(0, 0, h as i32, w as i32),
            0,
            1,
            ttShort,
            pcInterleaved,
            PixelData::U16(vec![0u16; (w * h) as usize]),
        )?;
        depth_guard.get(&mut dbuf, dng_core::dng_image::EdgeOption::EdgeZero, 0, 0)?;
        assert_eq!(dbuf.const_pixel_u16(3, 5, 0)?, 350);
    }

    neg2.read_enhanced_image(&mut host, &mut read_stream, &mut info)?;
    let read_enh = neg2
        .stage3_image()
        .expect("enhanced stage3_image must be read");
    let enh_guard = read_enh.read().unwrap();
    assert_eq!(enh_guard.bounds().w(), w);
    assert_eq!(enh_guard.bounds().h(), h);
    assert_eq!(enh_guard.planes(), 3);
    let mut ebuf = DngPixelBuffer::with_planar_config(
        DngRect::from_corners(0, 0, h as i32, w as i32),
        0,
        3,
        ttShort,
        pcInterleaved,
        PixelData::U16(vec![0u16; (w * h * 3) as usize]),
    )?;
    enh_guard.get(&mut ebuf, dng_core::dng_image::EdgeOption::EdgeZero, 0, 0)?;
    assert_eq!(ebuf.const_pixel_u16(2, 4, 0)?, 1004);
    assert_eq!(ebuf.const_pixel_u16(2, 4, 1)?, 2002);
    assert_eq!(ebuf.const_pixel_u16(2, 4, 2)?, 3000);

    Ok(())
}

#[test]
fn e2e_jxl_bmff_container_write_and_read_roundtrip() -> DngResult<()> {
    use dng_sdk::dng_bmff::{DngBmffBox, DngBmffIo};
    use dng_sdk::dng_negative::DngMetadata;

    let (w, h) = (8u32, 6u32);
    let img = make_u16_image(w, h, 3, |r, c, p| match p {
        0 => (1000 + c * 200) as u16,
        1 => (2000 + r * 300) as u16,
        _ => 4000,
    })?;

    let mut meta = DngMetadata::new();
    meta.exif.make = DngString::from_bytes(b"RustDNG");
    meta.exif.model = DngString::from_bytes(b"BMFF-Cam");
    meta.exif.iso_speed_ratings[0] = 200;
    meta.xmp
        .set("http://ns.adobe.com/xap/1.0/", "CreatorTool", "RustDNG");

    let extra = DngBmffBox::from_bytes(*b"test", b"bmff-extra")?;

    let mut mem = DngMemoryStream::new().stream();
    let mut writer = DngImageWriter::new();
    {
        let img_guard = img.read().unwrap();
        writer.write_jxl_bmff_container(
            &mut mem,
            &*img_guard,
            Some(&meta),
            true,
            true,
            false,
            &[extra],
        )?;
    }
    mem.flush()?;

    mem.set_read_position(0)?;
    let len = mem.length() as u32;
    let bytes = mem.get(len)?;

    let mut read_stream = DngStream::from_static(&bytes, 0);
    let mut bmff = DngBmffIo::new();
    bmff.read(&mut read_stream)?;

    let names: Vec<String> = bmff.boxes.iter().flatten().map(|b| b.name_str()).collect();
    assert!(
        names.contains(&"JXL ".to_string()),
        "missing JXL  box: {names:?}"
    );
    assert!(
        names.contains(&"ftyp".to_string()),
        "missing ftyp box: {names:?}"
    );
    assert!(
        names.contains(&"Exif".to_string()),
        "missing Exif box: {names:?}"
    );
    assert!(
        names.contains(&"xml ".to_string()),
        "missing xml  box: {names:?}"
    );
    assert!(
        names.contains(&"test".to_string()),
        "missing test box: {names:?}"
    );
    assert!(
        names.contains(&"jxlc".to_string()),
        "missing jxlc box: {names:?}"
    );

    // Verify the container itself is a valid JXL ISO-BMFF file decodable by dng-jxl.
    let decoded = dng_jxl::decode_jxl(&bytes).expect("BMFF JXL container should decode");
    assert_eq!(decoded.width, w);
    assert_eq!(decoded.height, h);
    assert_eq!(decoded.channels, 3);

    Ok(())
}

#[test]
fn e2e_write_tiff_with_extras_roundtrip() -> DngResult<()> {
    use dng_core::dng_tag_values::{magicBigTIFF, piGainMap, piRGB, sfGainMap};
    use dng_core::DngURational;
    use dng_sdk::dng_image_writer::{TiffExtraOptions, TiffResolution, TiffWriteOptions};
    use dng_sdk::dng_negative::DngMetadata;

    let (w, h) = (8u32, 6u32);
    let img = make_u16_image(w, h, 3, |r, c, p| (1000 + r * 50 + c * 10 + p) as u16)?;
    let gm_img = make_u16_image(4, 3, 1, |r, c, _| (500 + r * 20 + c) as u16)?;

    let mut meta = DngMetadata::new();
    meta.xmp
        .set("http://ns.adobe.com/xap/1.0/rights/", "Marked", "True");
    meta.xmp.set(
        "http://ns.adobe.com/xap/1.0/rights/",
        "WebStatement",
        "https://example.com",
    );

    let mut mem = DngMemoryStream::new().stream();
    mem.set_big_endian(false);
    let mut writer = DngImageWriter::new();
    writer.set_force_big_tiff(true);

    let img_guard = img.read().unwrap();
    let gm_guard = gm_img.read().unwrap();
    writer.write_tiff_with_extras(
        &mut mem,
        &*img_guard,
        &TiffWriteOptions {
            photometric: piRGB,
            compression: ccDeflate,
            icc_profile: None,
            software: Some("RustDNG"),
            metadata: Some(&meta),
        },
        &TiffExtraOptions {
            resolution: Some(TiffResolution {
                x_resolution: DngURational::new(300, 1),
                y_resolution: DngURational::new(300, 1),
                resolution_unit: 2,
            }),
            thumbnail: None,
            image_resources: Some(b"8BIM\x04\x25\x00\x00\x00\x00\x00\x02\xaa\xbb"),
            gain_map_image: Some(&*gm_guard),
            allow_big_tiff: true,
        },
    )?;
    mem.flush()?;

    mem.set_read_position(0)?;
    let len = mem.length() as u32;
    let bytes = mem.get(len)?;
    assert_eq!(&bytes[0..4], &[0x49, 0x49, 43, 0]); // BigTIFF header

    let mut host = DngHost::new();
    let mut read_stream = DngStream::from_static(&bytes, 0);
    read_stream.set_big_endian(false);
    let mut info = DngInfo::new();
    info.parse(&mut host, &mut read_stream)?;
    info.post_parse(&mut host)?;

    assert_eq!(info.magic, magicBigTIFF);
    assert_eq!(info.ifd[0].image_width, w);
    assert_eq!(info.ifd[0].image_length, h);
    assert!(
        bytes.windows(4).any(|w| w == b"8BIM"),
        "expected Adobe 8BIM data in TIFF"
    );
    assert!(
        info.ifd
            .iter()
            .any(|ifd| ifd.new_sub_file_type == sfGainMap
                && ifd.photometric_interpretation == piGainMap),
        "expected GainMap SubIFD in TIFF"
    );

    Ok(())
}
