
## Agent B2 (batch 2) porting notes — 2026-11-15

### dng_bad_pixels.rs (finished)
* `FixSingleColumn` ported 1:1 (green split estimator, 7 directions, min/grad
  limit `(minGrad * 3) >> 1`, pin to local G range). `FixSingleRow` reuses the
  column body through a logical-coordinate swap instead of the C++ shallow
  buffer copy with transposed steps (same writes, no clone) — dng_bad_pixels.cpp:1523.
* `DngPixelBuffer` typed storage: the byte-pointer arithmetic of the C++
  (`p0[3 * cs]`) maps to `const_pixel_u16`/`dirty_pixel_u16` with absolute
  coordinates; out-of-range access returns `DngError` where C++ relied on the
  padded SrcArea (defensive `.unwrap_or` only at the neighbor read of the
  constant-fix opcode, where C++ would read within the padded area).

### dng_read_image.rs
* Serial execution everywhere (ARCHITECTURE.md §9): `useMultipleThreads` is
  always false; `DoReadTiles` keeps the C++ signature for API parity.
* The FP-predictor path allocates the C++ "extra leading row" explicitly and
  undoes the byte-plane deltas row by row (dng_read_image.cpp:2407), then
  expands 2-byte halves / 3-byte FP24 samples to f32 storage before `Put`.
* `ReorderSubTileBlocks` permutes typed samples (the C++ permutes raw bytes
  through a temp buffer); the sample-granular plan is layout-identical for
  the interleaved buffers this path is used with (dng_read_image.cpp:808).
* `ifd.fLosslessJPEGBug16` has no dng-core counterpart; moved to
  `DngReadImage.lossless_jpeg_bug16` (caller sets it before `Read`).
* Lossy JPEG decode via `dng-jpeg` (zune-jpeg) replaces libjpeg; JXL via
  `dng-jxl` (jxl-oxide) replaces libjxl. The dng-jxl decoder drops alpha to
  keep the SDK's 1/3-plane contract (dng_read_image.cpp:1866 plane check).
* The stream buffer-size hint (dng_read_image.cpp:3601
  `dng_stream_contiguous_read_hint`) is applied/restored manually because the
  RAII guard borrows the stream for its lifetime, conflicting with passing
  the stream to `ReadTile`.

### dng_update_meta.rs
* `dng_file_updater` is split into `UpdaterState` (bigTIFF/DNG flags,
  truncate-on-failure, zero ranges) + the stream reference, so the
  tag/IFD-updater methods take `(state, stream)` — the C++ passes a single
  `dng_file_updater &` but Rust borrow rules require the split (the
  destructor-truncate semantics moved to `abandon()`).
* `UpdateTag` carries payloads as an enum `TagData { Bytes, U16, U32, U64 }`
  replacing the C++ `const void *` + byteSwapWidth reinterpret casts.
* IPTC in-place updates: the IPTC tag stores byte data under ttLong; the
  port pads to a 4-byte multiple before writing (C++ passes
  `IPTCLength () >> 2` longs of the raw bytes).
* `DngImageSequenceInfo` / `DngImageStats` are re-exported from dng-core
  (Agent A's port of dng_utils.h); this module keeps only the updater
  machinery + `CleanUpMetadataForUpdate` + `DNGUpdateMetadata`.

### dng_image_writer.rs
* Full `WriteDNG` / `WriteDNGWithMetadata` / `write_dng_with_extras`
  pipeline including `PreviewList`, `GainMap` SubIFD, `SemanticMask`
  SubIFDs, `DepthMap` SubIFD, `EnhancedImage` SubIFD, `BigTIFF`
  (`allow_big_tiff`), `write_jxl_bmff_container`, and `WriteTIFF` /
  `write_tiff_with_extras` (uncompressed, deflate with predictors, lossy
  JPEG, JXL, resolution block, Adobe 8BIM / thumbnail `tcAdobeData`,
  GainMap SubIFD, and BigTIFF).
* Strip/tile offsets use ttLong8 via `TagBigUints` and are updated on the
  in-memory directory via `set_tag_u64_values` prior to writing.
* The deflate path applies the predictors exactly like the C++ (horizontal
  difference for ints, byte-plane FP delta big-endian for floats) before
  zlib; the lossless-JPEG path goes through the SDK's own encoder
  (`dng_lossless_jpeg::encode_lossless_jpeg`); ccJXL uses the dng-jxl
  modular encoder at quality 100 (lossy JXL VarDCT falls back to quantized
  modular JXL).

### dng_render.rs
* The ACR3 default tone-curve tables are extracted verbatim from the C++
  (1025-entry forward + inverse tables, `acr3_tables` submodule).
* The baseline bottleneck math (gDNGSuite reference implementations in
  dng_reference.cpp) is inlined: ABC/ABCD→RGB, HueSatMap (2.5D + 3D with
  encode/decode tables), RGB→Gray/RGB, 1D table, RGBTone (+ overrange
  variants), ProfileGainTableMap trilinear, and MaskedRGBTables (DNG 1.7).
* `DngRenderTask` receives `profile_gain_table_map` and `masked_rgb_tables`
  directly from `NegativeRenderSnapshot` and `profile_tone_curve` directly
  through `DngRenderParams` (no global mutex or `'static` leak).

### dng_lens_correction.rs
* Full port of `dng_lens_correction.h/.cpp` (SDK 1.7.1) — `DngWarpParams`,
  `DngWarpParamsRectilinear`, `DngWarpParamsFisheye`, `DngOpcodeWarpRectilinear`,
  `DngOpcodeWarpRectilinear2`, `DngOpcodeWarpFisheye`, and
  `DngOpcodeFixVignetteRadial` are implemented and verified.
