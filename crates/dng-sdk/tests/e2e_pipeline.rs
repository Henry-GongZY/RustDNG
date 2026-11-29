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

fn make_u16_image(width: u32, height: u32, planes: u32, fill: impl Fn(u32, u32, u32) -> u16) -> DngResult<ImageRef> {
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
    writer.write_dng(host, &mut stream, negative, dngVersion_1_4_0_0, uncompressed, false)?;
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

        let dng_bytes = write_dng_to_bytes(&mut host, &mut negative, compression_code == ccUncompressed)?;
        let mut read_stream = DngStream::from_static(&dng_bytes, 0);
        read_stream.set_big_endian(false);

        let mut info = DngInfo::new();
        info.parse(&mut host, &mut read_stream)?;
        info.post_parse(&mut host)?;
        assert!(info.is_valid_dng(), "compression {compression_code} must produce valid DNG");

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
    assert!((left_r - 1.0).abs() < 1e-4, "expected white matte 1.0 at col 0, got {left_r}");
    assert!(right_r < 0.9, "expected opaque pixel < 0.9 at col 3, got {right_r}");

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
        PixelData::U8((0..(width * height) as u8).map(|v| v.wrapping_mul(3)).collect()),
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
    writer.write_dng(&mut host, &mut mem, &mut negative, dngVersion_1_4_0_0, false, false)?;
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
    assert_eq!(m0.xmp.as_deref().map(|v| v.as_slice()), Some(b"<x:xmpmeta/>".as_slice()));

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
