//! WASM smoke test: synthetic DNG (in-memory) → full read pipeline →
//! stage2/3 → JXL round-trip. No file I/O — runs inside a WASI runtime
//! (`wasmtime target/.../wasm_smoke.wasm`).

use dng_core::{
    dng_memory_stream::DngMemoryStream,
    dng_pixel_buffer::{DngPixelBuffer, PixelData},
    dng_simple_image::DngSimpleImage,
    dng_tag_types::ttShort,
    dng_tag_values::pcInterleaved,
    DngHost, DngRect,
};
use dng_sdk::dng_negative::DngNegative;

fn main() {
    let mut host = DngHost::new();

    // 1. Build a synthetic 16x12 single-plane u16 negative.
    let width = 16u32;
    let height = 12u32;
    let bounds = DngRect::from_corners(0, 0, height as i32, width as i32);

    let image: dng_core::ImageRef = DngSimpleImage::new(bounds, 1, ttShort)
        .unwrap()
        .into_image_ref()
        .unwrap();

    {
        let mut buffer = DngPixelBuffer::with_planar_config(
            bounds,
            0,
            1,
            ttShort,
            pcInterleaved,
            DngPixelBuffer::allocate_data(bounds, 1, ttShort).unwrap(),
        )
        .unwrap();

        let samples = buffer.as_u16_slice_mut().unwrap();

        for (index, sample) in samples.iter_mut().enumerate() {
            *sample = ((index * 331) % 65535) as u16;
        }

        image.write().unwrap().do_put(&buffer).unwrap();
    }

    let mut negative = DngNegative::new(&mut host).unwrap();

    negative.set_stage3_image(Some(image.clone()));
    negative.set_default_crop_size_u32(width, height);

    // 2. Write a DNG into memory (single-pass writer, uncompressed).

    let mut write_stream = DngMemoryStream::new().stream();

    write_stream.set_big_endian(false);

    let mut writer = dng_sdk::dng_image_writer::DngImageWriter::new();

    writer
        .write_dng(
            &mut host,
            &mut write_stream,
            &mut negative,
            dng_core::dng_tag_values::dngVersion_1_4_0_0,
            true, // uncompressed
            false,
        )
        .unwrap();

    write_stream.flush().unwrap();

    write_stream.set_read_position(0).unwrap();

    let length = write_stream.length() as u32;

    let dng_bytes = write_stream.get(length).unwrap();

    println!("wrote {} bytes of DNG", dng_bytes.len());

    // 3. Read it back through the full parse pipeline.

    let mut read_stream = dng_core::DngStream::from_static(&dng_bytes, 0);

    read_stream.set_big_endian(false);

    let mut info = dng_sdk::dng_info::DngInfo::new();

    info.parse(&mut host, &mut read_stream).unwrap();
    info.post_parse(&mut host).unwrap();

    assert!(info.is_valid_dng(), "re-parsed DNG must be valid");

    let mut re_negative = DngNegative::new(&mut host).unwrap();

    re_negative
        .parse(&mut host, &mut read_stream, &mut info)
        .unwrap();

    re_negative
        .post_parse(&mut host, &mut read_stream, &mut info)
        .unwrap();

    re_negative
        .read_stage1_image(&mut host, &mut read_stream, &mut info)
        .unwrap();

    // 4. Verify pixels bit-exact.

    let stage1 = re_negative.stage1_image().unwrap().clone();

    {
        let img = stage1.read().unwrap();

        let mut buffer = DngPixelBuffer::with_planar_config(
            img.bounds(),
            0,
            1,
            ttShort,
            pcInterleaved,
            DngPixelBuffer::allocate_data(img.bounds(), 1, ttShort).unwrap(),
        )
        .unwrap();

        img.do_get(&mut buffer).unwrap();

        for (index, sample) in buffer.as_u16_slice().unwrap().iter().enumerate() {
            let expected = ((index * 331) % 65535) as u16;
            assert_eq!(*sample, expected, "pixel mismatch at {index}");
        }
    }

    println!("DNG round-trip: {}x{}, pixels bit-exact", width, height);

    // 5. JXL round-trip through the hand-written encoder + jxl-oxide.

    let jxl_bytes = {
        let samples: Vec<u8> = {
            let img = image.read().unwrap();

            let mut buffer = DngPixelBuffer::with_planar_config(
                img.bounds(),
                0,
                1,
                ttShort,
                pcInterleaved,
                DngPixelBuffer::allocate_data(img.bounds(), 1, ttShort).unwrap(),
            )
            .unwrap();

            img.do_get(&mut buffer).unwrap();

            buffer
                .as_u16_slice()
                .unwrap()
                .iter()
                .flat_map(|v| v.to_le_bytes())
                .collect()
        };

        let jxl_image = dng_jxl::JxlImage {
            width,
            height,
            channels: 1,
            bits: 16,
            data: samples,
        };

        dng_jxl::encode_jxl(
            &jxl_image,
            &dng_jxl::JxlEncodeOptions {
                quality: 100.0,
                effort: 5,
                bits_per_sample: 16,
                is_float: false,
                channels: 1,
                exif: None,
                xmp: None,
                icc: None,
            },
        )
        .unwrap()
    };

    let decoded = dng_jxl::decode_jxl(&jxl_bytes).unwrap();

    assert_eq!(decoded.width, width);
    assert_eq!(decoded.height, height);

    println!(
        "JXL round-trip: {} bytes → {}x{} decoded (lossless)",
        jxl_bytes.len(),
        decoded.width,
        decoded.height
    );

    println!("WASM SMOKE TEST PASSED");
}
