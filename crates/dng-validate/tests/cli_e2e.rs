use std::process::Command;

use dng_core::dng_file_stream::DngFileStream;
use dng_core::dng_pixel_buffer::{DngPixelBuffer, PixelData};
use dng_core::dng_simple_image::DngSimpleImage;
use dng_core::dng_tag_types::ttShort;
use dng_core::dng_tag_values::pcInterleaved;
use dng_core::{DngHost, DngMatrix, DngPoint, DngRect, DngVector, ImageRef};
use dng_sdk::dng_camera_profile::DngCameraProfile;
use dng_sdk::dng_image_writer::DngImageWriter;
use dng_sdk::dng_negative::DngNegative;

#[test]
fn cli_validates_renders_and_writes_outputs() {
    let tmp_dir = std::env::temp_dir().join(format!("rustdng_cli_e2e_{}", std::process::id()));
    std::fs::create_dir_all(&tmp_dir).unwrap();

    let in_dng = tmp_dir.join("input.dng");
    let out_dng = tmp_dir.join("out.dng");
    let out_tif = tmp_dir.join("out.tif");
    let out_ppm = tmp_dir.join("out.ppm");

    // Build a valid Bayer DNG on disk.
    let mut host = DngHost::new();
    let width = 8u32;
    let height = 8u32;
    let bounds = DngRect::from_size_point(DngPoint::new(height as i32, width as i32));
    let stage1: ImageRef = DngSimpleImage::from_buffer(
        DngPixelBuffer::with_planar_config(
            bounds,
            0,
            1,
            ttShort,
            pcInterleaved,
            PixelData::U16(vec![5000u16; (width * height) as usize]),
        )
        .unwrap(),
    )
    .unwrap()
    .into_image_ref()
    .unwrap();

    let mut negative = DngNegative::new(&mut host).unwrap();
    negative.set_rgb();
    negative.set_bayer_mosaic(1);
    negative.set_black_level(0.0, 0);
    negative.set_white_level(16383, 0);
    negative.set_stage1_image(Some(stage1));
    negative.set_default_crop_size_u32(width, height);
    let neutral = DngVector::from_values(&[1.0, 1.0, 1.0]).unwrap();
    negative.set_camera_neutral(&neutral);
    let mut profile = DngCameraProfile::new();
    let mut cm = DngMatrix::new();
    cm.set_identity(3).unwrap();
    profile.set_color_matrix1(&cm);
    negative.add_profile(profile);

    {
        let mut stream = DngFileStream::open_write(&in_dng).unwrap();
        let mut writer = DngImageWriter::new();
        writer
            .write_dng_uncompressed(&mut host, &mut stream, &mut negative, false)
            .unwrap();
        stream.flush().unwrap();
    }

    let bin = env!("CARGO_BIN_EXE_dng-validate");
    let output = Command::new(bin)
        .args([
            "-v",
            "--threads",
            "2",
            "--render",
            "-dng",
            out_dng.to_str().unwrap(),
            "-tif",
            out_tif.to_str().unwrap(),
            "--ppm",
            out_ppm.to_str().unwrap(),
            in_dng.to_str().unwrap(),
        ])
        .output()
        .unwrap();

    let stdout = String::from_utf8_lossy(&output.stdout);
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(
        output.status.success(),
        "dng-validate failed ({}):\nstdout:\n{stdout}\nstderr:\n{stderr}",
        output.status
    );
    assert!(stdout.contains("Valid DNG"));
    assert!(stdout.contains("Validation complete"));
    assert!(std::fs::metadata(&out_dng).unwrap().len() > 0);
    assert!(std::fs::metadata(&out_tif).unwrap().len() > 0);
    assert!(std::fs::metadata(&out_ppm).unwrap().len() > 0);

    let _ = std::fs::remove_dir_all(&tmp_dir);
}

#[test]
#[cfg_attr(
    debug_assertions,
    ignore = "slow in debug (~8m on 14 large official DNGs); run with `cargo test --release -p dng-validate --test cli_e2e`"
)]
fn cli_validates_official_sample_dngs_when_present() {
    let sample_dir = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("../../vendor/extracted/dng_sdk_1_7_1/sample_files");
    if !sample_dir.is_dir() {
        return;
    }

    let mut dngs: Vec<std::path::PathBuf> = std::fs::read_dir(&sample_dir)
        .unwrap()
        .filter_map(|e| e.ok().map(|ent| ent.path()))
        .filter(|p| p.extension().and_then(|s| s.to_str()) == Some("dng"))
        .collect();
    dngs.sort();
    assert!(
        !dngs.is_empty(),
        "expected sample .dng files in {}",
        sample_dir.display()
    );

    let bin = env!("CARGO_BIN_EXE_dng-validate");
    for dng in &dngs {
        let output = Command::new(bin)
            .arg(dng.to_str().unwrap())
            .output()
            .unwrap();
        let stdout = String::from_utf8_lossy(&output.stdout);
        let stderr = String::from_utf8_lossy(&output.stderr);
        assert!(
            output.status.success(),
            "dng-validate failed on {} ({}):\nstdout:\n{stdout}\nstderr:\n{stderr}",
            dng.display(),
            output.status
        );
        assert!(
            stdout.contains("Validation complete"),
            "missing Validation complete for {}:\n{stdout}",
            dng.display()
        );
    }
}
