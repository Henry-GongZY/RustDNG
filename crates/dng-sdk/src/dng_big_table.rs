// This file is part of RustDNG, a Rust translation (with modifications) of
// the Adobe DNG SDK 1.7.1 — derived from `dng_big_table.cpp/.h`.
//
// Copyright 2015-2023 Adobe Systems Incorporated. All Rights Reserved.
// Rust translation and modifications: Copyright 2026 RustDNG contributors.
//
// NOTICE: Adobe permits you to use, modify, and distribute this file in
// accordance with the terms of the Adobe DNG SDK License Agreement
// accompanying this distribution (see LICENSE-ADOBE-DNG-SDK.txt).
//
//! Port of `dng_big_table.cpp` / `dng_big_table.h` — the "big table"
//! infrastructure: the abstract `dng_big_table` base (fingerprinting,
//! zlib-compressed binary codec, Z85-like ASCII codec for XMP),
//! `dng_big_table_dictionary`, `dng_big_table_index`,
//! `dng_big_table_group_index`, `dng_big_table_storage`, and the XMP
//! read/write glue.
//!
//! The specialized table subclasses (`dng_look_table`, `dng_rgb_table`,
//! `dng_image_table`, `dng_packed_image_table`, `dng_masked_rgb_tables`)
//! build on this base; see PORTING_NOTES.md for their scheduling.
//!
//! `DngImageSequenceInfo` / `DngImageStats` (PGTM) live in
//! `dng_core::dng_utils` and are re-exported here for the `dng_ifd` glue.

use dng_core::dng_exceptions::{bad_format, program_error};
use dng_core::dng_fingerprint::{DngFingerprint, DngMd5Printer};
use dng_core::dng_memory::DngMemoryBlock;
use dng_core::dng_memory_stream::DngMemoryStream;
use dng_core::dng_stream::DngStream;
use dng_core::dng_types::{uint32, uint64, uint8};
use dng_core::DngResult;
use dng_core::zlib;

// ---------------------------------------------------------------------------
// Big table type enum (BigTableTypeEnum)
// ---------------------------------------------------------------------------

/// `btt_LookTable`.
pub const btt_LookTable: uint32 = 0;
/// `btt_RGBTable`.
pub const btt_RGBTable: uint32 = 1;
/// `btt_ImageTable`.
pub const btt_ImageTable: uint32 = 2;
/// `btt_CompressedSettingsTable`.
pub const btt_CompressedSettingsTable: uint32 = 3;
/// `btt_UncompressedSettingsTable`.
pub const btt_UncompressedSettingsTable: uint32 = 4;
/// `btt_PackedImageTable`.
pub const btt_PackedImageTable: uint32 = 5;

// ---------------------------------------------------------------------------
// ASCII <-> binary codec (Z85-like, adjusted for XMP cleanliness)
// ---------------------------------------------------------------------------

/// `kEncodeTable` from `dng_big_table::EncodeAsString`.
pub const K_ENCODE_TABLE: &[u8; 85] = b"0123456789abcdefghijklmnopqrstuvwxyzABCDEFGHIJKLMNOPQRSTUVWX\
YZ.-:+=^!/*?`'|()[]{}@%$#";

/// `kDecodeTable` from `dng_big_table::ASCIItoBinary` (96 entries, ASCII
/// 32..127; 0xFF = invalid).
pub const K_DECODE_TABLE: [uint8; 96] = [
    0xFF, 0x44, 0xFF, 0x54, 0x53, 0x52, 0xFF, 0x49, 0x4B, 0x4C, 0x46, 0x41,
    0xFF, 0x3F, 0x3E, 0x45,
    0x00, 0x01, 0x02, 0x03, 0x04, 0x05, 0x06, 0x07, 0x08, 0x09,
    0x40, 0xFF, 0xFF, 0x42, 0xFF, 0x47, 0x51,
    0x24, 0x25, 0x26, 0x27, 0x28, 0x29, 0x2A, 0x2B, 0x2C, 0x2D, 0x2E, 0x2F,
    0x30, 0x31, 0x32, 0x33, 0x34, 0x35, 0x36, 0x37, 0x38, 0x39, 0x3A, 0x3B, 0x3C, 0x3D,
    0x4D, 0xFF, 0x4E, 0x43, 0xFF, 0x48,
    0x0A, 0x0B, 0x0C, 0x0D, 0x0E, 0x0F, 0x10, 0x11, 0x12, 0x13, 0x14, 0x15, 0x16, 0x17,
    0x18, 0x19, 0x1A, 0x1B, 0x1C, 0x1D, 0x1E, 0x1F, 0x20, 0x21, 0x22, 0x23,
    0x4F, 0x4A, 0x50, 0xFF, 0xFF,
];

/// Port of `dng_big_table::ASCIItoBinary` — decodes the Z85-like text
/// encoding to binary. Invalid characters (outside ASCII 32..127 or not in
/// the encode table) are skipped, matching the C++.
pub fn ascii_to_binary(s: &[u8]) -> Vec<uint8> {
    let mut out = Vec::with_capacity((s.len() + 4) / 5 * 4);

    let mut phase: uint32 = 0;
    let mut value: uint32 = 0;

    for &e in s {
        if e < 32 || e > 127 {
            continue;
        }

        let d = K_DECODE_TABLE[(e - 32) as usize];

        if d > 85 {
            continue;
        }

        phase += 1;

        if phase == 1 {
            value = d as uint32;
        } else if phase == 2 {
            value += d as uint32 * 85;
        } else if phase == 3 {
            value += d as uint32 * (85 * 85);
        } else if phase == 4 {
            value += d as uint32 * (85 * 85 * 85);
        } else {
            value += d as uint32 * (85 * 85 * 85 * 85);

            out.push((value & 0xFF) as uint8);
            out.push(((value >> 8) & 0xFF) as uint8);
            out.push(((value >> 16) & 0xFF) as uint8);
            out.push(((value >> 24) & 0xFF) as uint8);

            phase = 0;
        }
    }

    // Trailing partial group: the C++ writes byte2, then byte1, then byte0.

    if phase > 3 {
        out.push(((value >> 16) & 0xFF) as uint8);
    }

    if phase > 2 {
        out.push(((value >> 8) & 0xFF) as uint8);
    }

    if phase > 1 {
        out.push((value & 0xFF) as uint8);
    }

    out
}

/// Port of the `EncodeAsString` binary-to-text loop (inverse of
/// [`ascii_to_binary`]). `data.len()` must be a multiple of 4; callers
/// zero-pad like the C++ block buffer.
pub fn binary_to_ascii(data: &[uint8]) -> Vec<uint8> {
    debug_assert!(
        data.len() % 4 == 0,
        "binary_to_ascii requires 4-byte multiples"
    );

    let mut out = Vec::with_capacity(data.len() / 4 * 5 + 1);

    for chunk in data.chunks_exact(4) {
        let x0 = chunk[0] as uint32
            | ((chunk[1] as uint32) << 8)
            | ((chunk[2] as uint32) << 16)
            | ((chunk[3] as uint32) << 24);

        let x1 = x0 / 85;
        out.push(K_ENCODE_TABLE[(x0 - x1 * 85) as usize]);

        let x2 = x1 / 85;
        out.push(K_ENCODE_TABLE[(x1 - x2 * 85) as usize]);

        let x3 = x2 / 85;
        out.push(K_ENCODE_TABLE[(x2 - x3 * 85) as usize]);

        let x4 = x3 / 85;
        out.push(K_ENCODE_TABLE[(x3 - x4 * 85) as usize]);
        out.push(K_ENCODE_TABLE[x4 as usize]);
    }

    out
}

// ---------------------------------------------------------------------------
// dng_big_table base
// ---------------------------------------------------------------------------

/// Port of `dng_big_table` (abstract base).
///
/// C++ stores a cache pointer and uses a global refcounted cache; the Rust
/// port drops the cache (PORT-NOTE — the negative's dictionary serves the
/// same dedup role; cache extraction is a performance feature).
pub trait DngBigTable: std::fmt::Debug {
    /// Set the stored fingerprint (used by the XMP read path after a
    /// successful decode; C++ mutates fFingerprint in RecomputeFingerprint).
    fn fingerprint_set(&mut self, _fingerprint: DngFingerprint) {}

    /// `IsMissing ()`.
    fn is_missing(&self) -> bool {
        false
    }

    /// `SetMissing ()`.
    fn set_missing(&mut self) {}

    /// `IsEmbedNever ()` — `GetFlags () & 1`.
    fn is_embed_never(&self) -> bool {
        self.get_flags() & 1 != 0
    }

    /// `SetEmbedNever ()`.
    fn set_embed_never(&mut self) {
        let flags = self.get_flags() | 1;
        self.set_flags(flags);
    }

    /// `IsValid ()`.
    fn is_valid(&self) -> bool;

    /// `Fingerprint ()`.
    fn fingerprint(&self) -> DngFingerprint;

    /// `GetStream (stream)` — read the table payload from an uncompressed
    /// little-endian stream. Returns false on a format error (C++ catches
    /// and returns false).
    fn get_stream(&mut self, stream: &mut DngStream<'static>) -> DngResult<bool>;

    /// `PutStream (stream, forFingerprint)` — write the table payload.
    fn put_stream(&self, stream: &mut DngStream<'static>, for_fingerprint: bool) -> DngResult<()>;

    /// `GetFlags ()`.
    fn get_flags(&self) -> uint32;

    /// `SetFlags (flags)`.
    fn set_flags(&mut self, flags: uint32);

    /// `UseCompression ()` — default true.
    fn use_compression(&self) -> bool {
        true
    }

    /// `ComputeFingerprint ()` — MD5 of the little-endian payload stream.
    fn compute_fingerprint(&self) -> DngResult<DngFingerprint> {
        let mut stream = DngStream::new(Box::new(DngMemoryStream::new()));
        stream.set_little_endian(true);

        self.put_stream(&mut stream, true)?;

        let data = stream.as_memory_block()?.buffer().to_vec();

        let mut printer = DngMd5Printer::new();
        printer.process(&data);

        Ok(printer.result().clone())
    }

    /// `DecodeFromBinary (host, compressedData, compressedSize, cache)`.
    ///
    /// Decompresses (4-byte LE uncompressed size prefix + zlib stream), then
    /// reads the table via `get_stream`. Returns false on any format error.
    fn decode_from_binary(&mut self, compressed_data: &[uint8]) -> DngResult<bool> {
        if self.use_compression() {
            if compressed_data.len() < 5 {
                return Ok(false);
            }

            // Uncompressed size is stored in first four bytes, little
            // endian order.

            let uncompressed_size = (compressed_data[0] as uint32)
                | ((compressed_data[1] as uint32) << 8)
                | ((compressed_data[2] as uint32) << 16)
                | ((compressed_data[3] as uint32) << 24);

            match zlib::uncompress(&compressed_data[4..], uncompressed_size) {
                Ok(uncompressed) => {
                    let mut stream = DngStream::from_static(&uncompressed, 0);
                    stream.set_little_endian(true);

                    Ok(self.get_stream(&mut stream).unwrap_or(false))
                }
                Err(_) => Ok(false),
            }
        } else {
            let mut stream = DngStream::from_static(compressed_data, 0);
            stream.set_little_endian(true);

            Ok(self.get_stream(&mut stream).unwrap_or(false))
        }
        // PORT-NOTE: RecomputeFingerprint is caller-side here (the concrete
        // table recomputes after a successful decode).
    }

    /// `DecodeFromString (host, block1)` — ASCII-decode then binary-decode.
    fn decode_from_string(&mut self, block1: &[u8]) -> DngResult<bool> {
        let binary = ascii_to_binary(block1);
        self.decode_from_binary(&binary)
    }

    /// `EncodeAsBinary (allocator, compressedSize)` — 4-byte LE size prefix
    /// + zlib stream (Z_DEFAULT_COMPRESSION).
    fn encode_as_binary(&self) -> DngResult<DngMemoryBlock> {
        let mut stream = DngStream::new(Box::new(DngMemoryStream::new()));
        stream.set_little_endian(true);

        self.put_stream(&mut stream, false)?;

        let block1 = stream.as_memory_block()?.buffer().to_vec();

        if !self.use_compression() {
            let mut block = DngMemoryBlock::new(block1.len() as uint32)?;
            block.buffer_mut().copy_from_slice(&block1);
            return Ok(block);
        }

        let uncompressed_size = block1.len() as uint32;

        let compressed = zlib::compress(&block1, -1)?;

        let mut block = DngMemoryBlock::new((compressed.len() + 4) as uint32)?;

        block.buffer_mut()[0] = (uncompressed_size & 0xFF) as uint8;
        block.buffer_mut()[1] = ((uncompressed_size >> 8) & 0xFF) as uint8;
        block.buffer_mut()[2] = ((uncompressed_size >> 16) & 0xFF) as uint8;
        block.buffer_mut()[3] = ((uncompressed_size >> 24) & 0xFF) as uint8;

        block.buffer_mut()[4..].copy_from_slice(&compressed);

        Ok(block)
    }

    /// `EncodeAsString (allocator)` — binary-encode then Z85-like encode.
    /// The C++ zero-pads the final 4-byte group via the block's zero-filled
    /// physical buffer; we pad explicitly.
    fn encode_as_string(&self) -> DngResult<Vec<uint8>> {
        let block2 = self.encode_as_binary()?;

        let data = block2.buffer();
        let padded_len = (data.len() + 3) / 4 * 4;

        let mut padded = Vec::with_capacity(padded_len);
        padded.extend_from_slice(data);
        padded.resize(padded_len, 0);

        Ok(binary_to_ascii(&padded))
    }
}

// ---------------------------------------------------------------------------
// Containers
// ---------------------------------------------------------------------------

/// Port of `dng_big_table_dictionary` — fingerprint → table-data map.
/// C++ uses `dng_ref_counted_block`; the Rust port uses `Vec<u8>`.
#[derive(Debug, Default, Clone)]
pub struct DngBigTableDictionary {
    map: std::collections::BTreeMap<DngFingerprint, Vec<uint8>>,
}

impl DngBigTableDictionary {
    pub fn new() -> Self {
        Self::default()
    }

    /// `Map ()`.
    pub fn map(&self) -> &std::collections::BTreeMap<DngFingerprint, Vec<uint8>> {
        &self.map
    }

    /// `IsEmpty ()`.
    pub fn is_empty(&self) -> bool {
        self.map.is_empty()
    }

    /// `HasTable (fingerprint)`.
    pub fn has_table(&self, fingerprint: &DngFingerprint) -> bool {
        self.map.contains_key(fingerprint)
    }

    /// `GetTable (fingerprint, block)`.
    pub fn get_table(&self, fingerprint: &DngFingerprint) -> Option<&[uint8]> {
        self.map.get(fingerprint).map(|v| v.as_slice())
    }

    /// `AddTable (fingerprint, block)`.
    pub fn add_table(&mut self, fingerprint: DngFingerprint, block: &[uint8]) {
        self.map.insert(fingerprint, block.to_vec());
    }

    /// `CopyToDictionary (dictionary)` (dng_big_table_accessor).
    pub fn copy_to_dictionary(&self, dictionary: &mut DngBigTableDictionary) {
        for (k, v) in &self.map {
            dictionary.add_table(*k, v);
        }
    }
}

/// `dng_big_table_index::IndexEntry`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct BigTableIndexEntry {
    /// `fTableSize`.
    pub table_size: uint32,
    /// `fTableOffset`.
    pub table_offset: uint64,
}

/// Port of `dng_big_table_index` — fingerprint → (size, offset) map.
#[derive(Debug, Default, Clone)]
pub struct DngBigTableIndex {
    map: std::collections::BTreeMap<DngFingerprint, BigTableIndexEntry>,
}

impl DngBigTableIndex {
    pub fn new() -> Self {
        Self::default()
    }

    /// `IsEmpty ()`.
    pub fn is_empty(&self) -> bool {
        self.map.is_empty()
    }

    /// `Map ()`.
    pub fn map(&self) -> &std::collections::BTreeMap<DngFingerprint, BigTableIndexEntry> {
        &self.map
    }

    /// `HasEntry (fingerprint)`.
    pub fn has_entry(&self, fingerprint: &DngFingerprint) -> bool {
        self.map.contains_key(fingerprint)
    }

    /// `GetEntry (fingerprint, tableSize, tableOffset)`.
    pub fn get_entry(&self, fingerprint: &DngFingerprint) -> Option<BigTableIndexEntry> {
        self.map.get(fingerprint).copied()
    }

    /// `AddEntry (fingerprint, tableSize, tableOffset)` — first entry wins.
    pub fn add_entry(
        &mut self,
        fingerprint: DngFingerprint,
        table_size: uint32,
        table_offset: uint64,
    ) {
        self.map
            .entry(fingerprint)
            .or_insert(BigTableIndexEntry {
                table_size,
                table_offset,
            });
    }
}

/// Port of `dng_big_table_group_index` — group digest → instance digest.
#[derive(Debug, Default, Clone)]
pub struct DngBigTableGroupIndex {
    map: std::collections::BTreeMap<DngFingerprint, DngFingerprint>,
}

impl DngBigTableGroupIndex {
    pub fn new() -> Self {
        Self::default()
    }

    /// `IsEmpty ()`.
    pub fn is_empty(&self) -> bool {
        self.map.is_empty()
    }

    /// `Map ()`.
    pub fn map(&self) -> &std::collections::BTreeMap<DngFingerprint, DngFingerprint> {
        &self.map
    }

    /// `HasEntry (groupDigest)`.
    pub fn has_entry(&self, group_digest: &DngFingerprint) -> bool {
        self.map.contains_key(group_digest)
    }

    /// `GetEntry (groupDigest, instanceDigest)`.
    pub fn get_entry(&self, group_digest: &DngFingerprint) -> Option<DngFingerprint> {
        self.map.get(group_digest).copied()
    }

    /// `AddEntry (groupDigest, instanceDigest)` — first entry wins.
    pub fn add_entry(&mut self, group_digest: DngFingerprint, instance_digest: DngFingerprint) {
        self.map.entry(group_digest).or_insert(instance_digest);
    }
}

/// Port of `dng_big_table_storage` — virtual sink/source for table data.
/// Default implementation does nothing (all lookups fail), matching the
/// C++ base.
#[derive(Debug, Default)]
pub struct DngBigTableStorage;

impl DngBigTableStorage {
    pub fn new() -> Self {
        Self
    }

    /// `ReadTable (table, fingerprint, allocator)`.
    pub fn read_table(
        &self,
        _table: &mut dyn DngBigTable,
        _fingerprint: &DngFingerprint,
    ) -> DngResult<bool> {
        Ok(false)
    }

    /// `WriteTable (table, fingerprint, allocator)`.
    pub fn write_table(
        &self,
        _table: &dyn DngBigTable,
        _fingerprint: &DngFingerprint,
    ) -> DngResult<bool> {
        Ok(false)
    }

    /// `MissingTable (fingerprint)`.
    pub fn missing_table(&self, _fingerprint: &DngFingerprint) {}

    /// `GroupToInstance (groupDigest, instanceDigest)`.
    pub fn group_to_instance(
        &self,
        _group_digest: &DngFingerprint,
        _instance_digest: &mut DngFingerprint,
    ) -> bool {
        false
    }
}

// ---------------------------------------------------------------------------
// btbl box payload (used by dng_bmff; see dng_bmff_io::UpdateBigTables)
// ---------------------------------------------------------------------------

/// The `btbl` box tag name.
pub const BIG_TABLE_TAG_NAME: &[u8; 4] = b"btbl";

/// Build a `btbl` box payload: version (u32 BE) + fingerprint (16 bytes) +
/// table data. Version 1 layout per `dng_bmff_io::UpdateBigTables`.
pub fn make_btbl_payload(fingerprint: &DngFingerprint, table_data: &[uint8]) -> Vec<uint8> {
    let mut out = Vec::with_capacity(20 + table_data.len());

    out.extend_from_slice(&1u32.to_be_bytes()); // version 1
    out.extend_from_slice(&fingerprint.data);
    out.extend_from_slice(table_data);

    out
}

/// Parse a `btbl` box payload: returns `(version, fingerprint, table_data)`.
pub fn parse_btbl_payload(payload: &[uint8]) -> DngResult<(uint32, DngFingerprint, &[uint8])> {
    if payload.len() < 4 {
        return Err(bad_format());
    }

    let version = u32::from_be_bytes([payload[0], payload[1], payload[2], payload[3]]);

    if version == 1 {
        if payload.len() <= 20 {
            return Err(bad_format());
        }

        let mut fingerprint = DngFingerprint::new();
        fingerprint.data.copy_from_slice(&payload[4..20]);

        Ok((version, fingerprint, &payload[20..]))
    } else {
        // Future versions: data layout unknown.
        Err(bad_format())
    }
}

// ---------------------------------------------------------------------------
// XMP glue (ReadTableFromXMP / ReadFromXMP / WriteToXMP)
// ---------------------------------------------------------------------------

/// Port of `dng_big_table::ReadFromXMP` — reads the digest + ASCII table
/// from XMP string properties, decodes and verifies the fingerprint.
pub fn read_table_from_xmp(
    table: &mut dyn DngBigTable,
    xmp: &dng_xmp::XmpMeta,
    ns: &str,
    digest_path: &str,
    data_path: &str,
) -> DngResult<bool> {
    // Read the digest identifying the table.

    let digest_str = match xmp.get_property(ns, digest_path) {
        Some(s) if !s.is_empty() => s,
        _ => return Ok(false),
    };

    let fingerprint = DngFingerprint::from_hex(digest_str.as_bytes());

    if fingerprint.is_null() {
        return Ok(false);
    }

    // Read the ASCII-encoded table.

    let block1 = match xmp.get_property(ns, data_path) {
        Some(s) if !s.is_empty() => s,
        _ => return Ok(false),
    };

    if table.decode_from_string(block1.as_bytes())? {
        // Verify the decoded fingerprint matches the announced digest.

        let computed = table.compute_fingerprint()?;

        if computed == fingerprint {
            table.fingerprint_set(computed);
            return Ok(true);
        }
    }

    Ok(false)
}

/// Port of `dng_big_table::WriteToXMP` — writes the digest and ASCII table.
pub fn write_table_to_xmp(
    table: &dyn DngBigTable,
    xmp: &mut dng_xmp::XmpMeta,
    ns: &str,
    digest_path: &str,
    data_path: &str,
) -> DngResult<()> {
    let fingerprint = table.fingerprint();

    let ascii = table.encode_as_string()?;

    let ascii_str = String::from_utf8(ascii).map_err(|_| program_error())?;

    xmp.set_property(ns, digest_path, &fingerprint.to_utf8_hex_string());
    xmp.set_property(ns, data_path, &ascii_str);

    Ok(())
}

// ---------------------------------------------------------------------------
// Re-exports (PGTM / ImageSequenceInfo live in dng-core)
// ---------------------------------------------------------------------------

pub use dng_core::dng_utils::{DngImageSequenceInfo, DngImageStats};

// The int32 import guard (used by some table subclasses in batch 2).
#[allow(unused_imports)]
use dng_core::dng_types::int32;

// ---------------------------------------------------------------------------
// DNG 1.6 / 1.7 RGBTable & MaskedRGBTables (dng_big_table.cpp / dng_reference.cpp)
// ---------------------------------------------------------------------------

use dng_core::dng_1d_function::{Dng1dConcatenate, Dng1dFunction, Dng1dInverse};
use dng_core::dng_1d_table::Dng1dTable;
use dng_core::dng_color_space::{
    space_adobe_rgb, space_display_p3, space_pro_photo, space_rec2020, space_srgb,
    DngFunctionGammaEncode1_8, DngFunctionGammaEncode2_2, DngFunctionGammaEncodeRec709,
    DngFunctionGammaEncodeSRGB,
};
use dng_core::dng_image::ImageRef;
use dng_core::dng_matrix::DngMatrix;
use dng_core::dng_string::DngString;
use dng_core::dng_types::{real32, real64, uint16};
use dng_core::dng_utils::{min_int32, pin_real32, round_int32_f32};
use std::collections::HashMap;
use std::sync::Arc;

#[inline]
fn lerp_real32(a: real32, b: real32, t: real32) -> real32 {
    a + (b - a) * t
}

#[inline]
fn encode_overrange_rgb(x: real32) -> real32 {
    crate::dng_render::encode_overrange(x)
}

#[inline]
fn decode_overrange_rgb(x: real32) -> real32 {
    crate::dng_render::decode_overrange(x)
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum RgbTablePrimaries {
    #[default]
    SRgb = 0,
    Adobe = 1,
    ProPhoto = 2,
    P3 = 3,
    Rec2020 = 4,
}

impl RgbTablePrimaries {
    fn from_tag_value(v: uint32) -> DngResult<Self> {
        match v {
            0 => Ok(Self::SRgb),
            1 => Ok(Self::Adobe),
            2 => Ok(Self::P3),
            3 => Ok(Self::Rec2020),
            4 => Ok(Self::ProPhoto),
            _ => Err(bad_format()),
        }
    }

    fn to_tag_value(self) -> uint8 {
        match self {
            Self::SRgb => 0,
            Self::Adobe => 1,
            Self::P3 => 2,
            Self::Rec2020 => 3,
            Self::ProPhoto => 4,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum RgbTableGamma {
    Linear = 0,
    #[default]
    SRgb = 1,
    Gamma1_8 = 2,
    Gamma2_2 = 3,
    Rec2020 = 4,
}

impl RgbTableGamma {
    fn from_tag_value(v: uint32) -> DngResult<Self> {
        match v {
            0 => Ok(Self::Linear),
            1 => Ok(Self::SRgb),
            2 => Ok(Self::Gamma1_8),
            3 => Ok(Self::Gamma2_2),
            4 => Ok(Self::Rec2020),
            _ => Err(bad_format()),
        }
    }

    fn to_tag_value(self) -> uint8 {
        self as uint8
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum RgbTableGamut {
    #[default]
    Clip = 0,
    Extend = 1,
}

impl RgbTableGamut {
    fn from_tag_value(v: uint32) -> DngResult<Self> {
        match v {
            0 => Ok(Self::Clip),
            1 => Ok(Self::Extend),
            _ => Err(bad_format()),
        }
    }

    fn to_tag_value(self) -> uint8 {
        self as uint8
    }
}

/// Port of `dng_rgb_table`.
#[derive(Debug, Clone, PartialEq)]
pub struct DngRgbTable {
    pub dimensions: uint32,
    pub divisions: uint32,
    /// Interleaved RGB0 16-bit unsigned samples (`divisions^dimensions * 4`).
    pub samples: Vec<uint16>,
    pub primaries: RgbTablePrimaries,
    pub gamma: RgbTableGamma,
    pub gamut: RgbTableGamut,
    pub min_amount: real64,
    pub max_amount: real64,
    pub amount: real64,
    pub monochrome: bool,
    pub flags: uint32,
    pub fingerprint: DngFingerprint,
}

impl Default for DngRgbTable {
    fn default() -> Self {
        Self {
            dimensions: 0,
            divisions: 0,
            samples: Vec::new(),
            primaries: RgbTablePrimaries::SRgb,
            gamma: RgbTableGamma::SRgb,
            gamut: RgbTableGamut::Clip,
            min_amount: 1.0,
            max_amount: 1.0,
            amount: 1.0,
            monochrome: false,
            flags: 0,
            fingerprint: DngFingerprint::new(),
        }
    }
}

impl DngRgbTable {
    pub const K_MIN_DIVISIONS_1D: uint32 = 2;
    pub const K_MAX_DIVISIONS_1D: uint32 = 4096;
    pub const K_MIN_DIVISIONS_3D: uint32 = 2;
    pub const K_MAX_DIVISIONS_3D: uint32 = 32;
    pub const K_MAX_DIVISIONS_3D_IN_MEMORY: uint32 = 130;

    pub fn new() -> Self {
        Self::default()
    }

    pub fn is_valid(&self) -> bool {
        if self.dimensions == 0 {
            return false;
        }
        if self.amount > 0.0 {
            return true;
        }
        !(self.primaries == RgbTablePrimaries::ProPhoto && self.gamut == RgbTableGamut::Extend)
    }

    pub fn set(
        &mut self,
        dimensions: uint32,
        divisions: uint32,
        samples: Vec<uint16>,
    ) -> DngResult<()> {
        if dimensions == 1 {
            if !(Self::K_MIN_DIVISIONS_1D..=Self::K_MAX_DIVISIONS_1D).contains(&divisions) {
                return Err(program_error());
            }
            if samples.len() != (divisions as usize) * 4 {
                return Err(program_error());
            }
        } else if dimensions == 3 {
            if !(Self::K_MIN_DIVISIONS_3D..=Self::K_MAX_DIVISIONS_3D_IN_MEMORY).contains(&divisions)
            {
                return Err(program_error());
            }
            let expected = (divisions as usize) * (divisions as usize) * (divisions as usize) * 4;
            if samples.len() != expected {
                return Err(program_error());
            }
        } else {
            return Err(program_error());
        }

        self.dimensions = dimensions;
        self.divisions = divisions;
        self.monochrome = samples
            .chunks_exact(4)
            .all(|px| px[0] == px[1] && px[1] == px[2]);
        self.samples = samples;
        self.recompute_fingerprint();
        Ok(())
    }

    pub fn recompute_fingerprint(&mut self) {
        let mut printer = DngMd5Printer::new();
        printer.process(b"dng_rgb_table");
        printer.process(&btt_RGBTable.to_le_bytes());
        printer.process(&self.dimensions.to_le_bytes());
        printer.process(&self.divisions.to_le_bytes());
        for s in &self.samples {
            printer.process(&s.to_le_bytes());
        }
        printer.process(&[
            self.primaries as u8,
            self.gamma as u8,
            self.gamut as u8,
        ]);
        printer.process(&self.flags.to_le_bytes());
        self.fingerprint = *printer.result();
    }
}

/// Port of `dng_masked_rgb_table`.
#[derive(Debug, Clone)]
pub struct DngMaskedRgbTable {
    pub semantic_name: DngString,
    /// `0 = ttByte`, `1 = ttShort`, `2 = ttFloat`.
    pub pixel_type: uint32,
    pub table: DngRgbTable,
    pub stored_data: Option<Vec<uint8>>,
}

impl Default for DngMaskedRgbTable {
    fn default() -> Self {
        Self {
            semantic_name: DngString::new(),
            pixel_type: 0,
            table: DngRgbTable::new(),
            stored_data: None,
        }
    }
}

impl DngMaskedRgbTable {
    pub fn new(
        semantic_name: DngString,
        pixel_type: uint32,
        table: DngRgbTable,
    ) -> DngResult<Self> {
        let out = Self {
            semantic_name,
            pixel_type,
            table,
            stored_data: None,
        };
        out.validate()?;
        Ok(out)
    }

    pub fn validate(&self) -> DngResult<()> {
        if !(DngRgbTable::K_MIN_DIVISIONS_3D..=DngRgbTable::K_MAX_DIVISIONS_3D)
            .contains(&self.table.divisions)
        {
            return Err(bad_format());
        }
        if self.pixel_type > 2 {
            return Err(bad_format());
        }
        if self.table.dimensions != 3 || !self.table.is_valid() {
            return Err(bad_format());
        }
        Ok(())
    }

    /// `dng_masked_rgb_table::GetStream (host, stream)`.
    pub fn get_stream(stream: &mut DngStream<'_>) -> DngResult<Self> {
        let name_len = stream.get_uint16()? as usize;
        let name_bytes = if name_len > 0 {
            stream.get(name_len as uint32)?
        } else {
            Vec::new()
        };
        let semantic_name = DngString::from_bytes(&name_bytes);

        let divisions = stream.get_uint8()? as uint32;
        if !(DngRgbTable::K_MIN_DIVISIONS_3D..=DngRgbTable::K_MAX_DIVISIONS_3D)
            .contains(&divisions)
        {
            return Err(bad_format());
        }

        let pixel_type = stream.get_uint8()? as uint32;
        if pixel_type > 2 {
            return Err(bad_format());
        }

        let gamma = RgbTableGamma::from_tag_value(stream.get_uint8()? as uint32)?;
        let primaries = RgbTablePrimaries::from_tag_value(stream.get_uint8()? as uint32)?;
        let gamut = RgbTableGamut::from_tag_value(stream.get_uint8()? as uint32)?;

        let src_pixel_size: usize = match pixel_type {
            0 => 1,
            1 => 2,
            2 => 4,
            _ => return Err(program_error()),
        };

        let entries = (divisions as usize) * (divisions as usize) * (divisions as usize);
        let src_bytes = entries * 3 * src_pixel_size;
        let stored = stream.get(src_bytes as uint32)?;
        let mut samples = vec![0u16; entries * 4];

        match pixel_type {
            0 => {
                const SCALE_8_TO_16: u16 = 257;
                for i in 0..entries {
                    samples[i * 4] = stored[i * 3] as u16 * SCALE_8_TO_16;
                    samples[i * 4 + 1] = stored[i * 3 + 1] as u16 * SCALE_8_TO_16;
                    samples[i * 4 + 2] = stored[i * 3 + 2] as u16 * SCALE_8_TO_16;
                }
            }
            1 => {
                for i in 0..entries {
                    let b = &stored[i * 6..i * 6 + 6];
                    let (r, g, bl) = if stream.big_endian() {
                        (
                            u16::from_be_bytes([b[0], b[1]]),
                            u16::from_be_bytes([b[2], b[3]]),
                            u16::from_be_bytes([b[4], b[5]]),
                        )
                    } else {
                        (
                            u16::from_le_bytes([b[0], b[1]]),
                            u16::from_le_bytes([b[2], b[3]]),
                            u16::from_le_bytes([b[4], b[5]]),
                        )
                    };
                    samples[i * 4] = r;
                    samples[i * 4 + 1] = g;
                    samples[i * 4 + 2] = bl;
                }
            }
            2 => {
                for i in 0..entries {
                    let b = &stored[i * 12..i * 12 + 12];
                    let (r, g, bl) = if stream.big_endian() {
                        (
                            f32::from_be_bytes([b[0], b[1], b[2], b[3]]),
                            f32::from_be_bytes([b[4], b[5], b[6], b[7]]),
                            f32::from_be_bytes([b[8], b[9], b[10], b[11]]),
                        )
                    } else {
                        (
                            f32::from_le_bytes([b[0], b[1], b[2], b[3]]),
                            f32::from_le_bytes([b[4], b[5], b[6], b[7]]),
                            f32::from_le_bytes([b[8], b[9], b[10], b[11]]),
                        )
                    };
                    samples[i * 4] = round_int32_f32(65535.0 * r).clamp(0, 65535) as u16;
                    samples[i * 4 + 1] = round_int32_f32(65535.0 * g).clamp(0, 65535) as u16;
                    samples[i * 4 + 2] = round_int32_f32(65535.0 * bl).clamp(0, 65535) as u16;
                }
            }
            _ => unreachable!(),
        }

        let mut table = DngRgbTable::new();
        table.gamut = gamut;
        table.gamma = gamma;
        table.primaries = primaries;
        table.set(3, divisions, samples)?;

        Ok(Self {
            semantic_name,
            pixel_type,
            table,
            stored_data: Some(stored),
        })
    }

    /// `dng_masked_rgb_table::PutStream (stream)`.
    pub fn put_stream(&self, stream: &mut DngStream<'_>) -> DngResult<()> {
        let name_bytes = self.semantic_name.get();
        stream.put_uint16(name_bytes.len() as uint16)?;
        if !name_bytes.is_empty() {
            stream.put(name_bytes)?;
        }

        stream.put_uint8(self.table.divisions as uint8)?;
        stream.put_uint8(self.pixel_type as uint8)?;
        stream.put_uint8(self.table.gamma.to_tag_value())?;
        stream.put_uint8(self.table.primaries.to_tag_value())?;
        stream.put_uint8(self.table.gamut.to_tag_value())?;

        if let Some(stored) = &self.stored_data {
            stream.put(stored)?;
            return Ok(());
        }

        match self.pixel_type {
            1 => {
                for px in self.table.samples.chunks_exact(4) {
                    stream.put_uint16(px[0])?;
                    stream.put_uint16(px[1])?;
                    stream.put_uint16(px[2])?;
                }
            }
            0 => {
                for px in self.table.samples.chunks_exact(4) {
                    stream.put_uint8(((px[0] as int32 + 128) / 257) as uint8)?;
                    stream.put_uint8(((px[1] as int32 + 128) / 257) as uint8)?;
                    stream.put_uint8(((px[2] as int32 + 128) / 257) as uint8)?;
                }
            }
            2 => {
                const K_SCALE: real32 = 1.0f32 / 65535.0f32;
                for px in self.table.samples.chunks_exact(4) {
                    stream.put_real32(K_SCALE * px[0] as real32)?;
                    stream.put_real32(K_SCALE * px[1] as real32)?;
                    stream.put_real32(K_SCALE * px[2] as real32)?;
                }
            }
            _ => return Err(program_error()),
        }

        Ok(())
    }

    /// `dng_masked_rgb_table::AddDigest (printer)`.
    pub fn add_digest(&self, printer: &mut DngMd5Printer) {
        printer.process(b"dng_masked_rgb_table");
        let name_bytes = self.semantic_name.get();
        let name_len = name_bytes.len() as uint32;
        printer.process(&name_len.to_le_bytes());
        if name_len > 0 {
            printer.process(name_bytes);
        }
        printer.process(&self.pixel_type.to_le_bytes());
        printer.process(&self.table.fingerprint.data);
    }
}

/// `dng_masked_rgb_tables::composite_method`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum CompositeMethod {
    #[default]
    WeightedSum = 0,
    Sequential = 1,
}

/// Port of `dng_masked_rgb_tables`.
#[derive(Debug, Clone, Default)]
pub struct DngMaskedRgbTables {
    pub composite_method: CompositeMethod,
    pub tables: Vec<Arc<DngMaskedRgbTable>>,
}

impl DngMaskedRgbTables {
    pub const K_MAX_TABLES: usize = 20;

    pub fn new(
        tables: Vec<Arc<DngMaskedRgbTable>>,
        composite_method: CompositeMethod,
    ) -> DngResult<Self> {
        let out = Self {
            composite_method,
            tables,
        };
        out.validate()?;
        Ok(out)
    }

    pub fn is_nop(&self) -> bool {
        self.tables.is_empty()
    }

    pub fn use_sequential_method(&self) -> bool {
        self.composite_method == CompositeMethod::Sequential
    }

    pub fn use_weighted_sum_method(&self) -> bool {
        !self.use_sequential_method()
    }

    pub fn validate(&self) -> DngResult<()> {
        if self.tables.len() > Self::K_MAX_TABLES {
            return Err(bad_format());
        }
        let mut empty_names = 0usize;
        for t in &self.tables {
            t.validate()?;
            if t.semantic_name.is_empty() {
                empty_names += 1;
            }
        }
        if empty_names > 1 {
            return Err(bad_format());
        }
        Ok(())
    }

    pub fn add_digest(&self, printer: &mut DngMd5Printer) {
        printer.process(b"dng_masked_rgb_tables");
        let num_tables = self.tables.len() as uint32;
        printer.process(&num_tables.to_le_bytes());
        for t in &self.tables {
            t.add_digest(printer);
        }
        let method = self.composite_method as uint32;
        printer.process(&method.to_le_bytes());
    }

    pub fn put_stream(&self, stream: &mut DngStream<'_>) -> DngResult<()> {
        stream.put_uint32(self.tables.len() as uint32)?;
        stream.put_uint32(self.composite_method as uint32)?;
        for t in &self.tables {
            t.put_stream(stream)?;
        }
        Ok(())
    }

    pub fn get_stream(stream: &mut DngStream<'_>, is_draft: bool) -> DngResult<Option<Self>> {
        let num_tables = stream.get_uint32()? as usize;
        if num_tables == 0 {
            return Ok(None);
        }
        if num_tables > Self::K_MAX_TABLES {
            return Err(bad_format());
        }
        let method = if !is_draft {
            match stream.get_uint32()? {
                0 => CompositeMethod::WeightedSum,
                1 => CompositeMethod::Sequential,
                _ => return Err(bad_format()),
            }
        } else {
            CompositeMethod::WeightedSum
        };

        let mut tables = Vec::with_capacity(num_tables);
        for _ in 0..num_tables {
            tables.push(Arc::new(DngMaskedRgbTable::get_stream(stream)?));
        }

        Ok(Some(Self::new(tables, method)?))
    }
}

struct RgbToRgb1dFunction {
    table: DngRgbTable,
    plane: usize,
}

impl Dng1dFunction for RgbToRgb1dFunction {
    fn evaluate(&self, x: real64) -> real64 {
        let n = self.table.divisions as usize;
        if n < 2 {
            return x;
        }
        let scale = (n - 1) as real64;
        let scaled = x.clamp(0.0, 1.0) * scale;
        let idx = (scaled.floor() as usize).min(n - 2);
        let fract = scaled - idx as real64;
        let s0 = self.table.samples[idx * 4 + self.plane] as real64 / 65535.0;
        let s1 = self.table.samples[(idx + 1) * 4 + self.plane] as real64 / 65535.0;
        s0 + (s1 - s0) * fract
    }
}

/// Port of `dng_rgb_to_rgb_table_data`.
#[derive(Debug, Clone)]
pub struct DngRgbToRgbTableData {
    pub table: DngRgbTable,
    pub need_matrix: bool,
    pub encode_matrix: DngMatrix,
    pub decode_matrix: DngMatrix,
    pub encode_table: Option<Dng1dTable>,
    pub decode_table: Option<Dng1dTable>,
    pub table_1d: [Option<Dng1dTable>; 3],
}

impl DngRgbToRgbTableData {
    pub fn new(table: &DngRgbTable) -> DngResult<Self> {
        let space = match table.primaries {
            RgbTablePrimaries::SRgb => Some(space_srgb()),
            RgbTablePrimaries::Adobe => Some(space_adobe_rgb()),
            RgbTablePrimaries::ProPhoto => None,
            RgbTablePrimaries::P3 => Some(space_display_p3()),
            RgbTablePrimaries::Rec2020 => Some(space_rec2020()),
        };

        let (need_matrix, encode_matrix, decode_matrix) = if let Some(sp) = space {
            let pro = space_pro_photo();
            let enc = sp.matrix_from_pcs().multiply(pro.matrix_to_pcs())?;
            let dec = pro.matrix_from_pcs().multiply(sp.matrix_to_pcs())?;
            (true, enc, dec)
        } else {
            (false, DngMatrix::default(), DngMatrix::default())
        };

        struct StaticGammaRef(&'static dyn Dng1dFunction);
        impl Dng1dFunction for StaticGammaRef {
            fn evaluate(&self, x: real64) -> real64 {
                self.0.evaluate(x)
            }
        }

        let make_gamma_fn = |g: RgbTableGamma| -> Option<Box<dyn Dng1dFunction>> {
            match g {
                RgbTableGamma::Linear => None,
                RgbTableGamma::SRgb => Some(Box::new(DngFunctionGammaEncodeSRGB)),
                RgbTableGamma::Gamma1_8 => Some(Box::new(DngFunctionGammaEncode1_8)),
                RgbTableGamma::Gamma2_2 => Some(Box::new(DngFunctionGammaEncode2_2)),
                RgbTableGamma::Rec2020 => {
                    Some(Box::new(StaticGammaRef(DngFunctionGammaEncodeRec709::get())))
                }
            }
        };

        let mut encode_table = None;
        let mut decode_table = None;
        let mut table_1d: [Option<Dng1dTable>; 3] = [None, None, None];

        if table.dimensions == 1 {
            for plane in 0..3 {
                let mut t1d = Dng1dTable::new(4096)?;
                let map_plane = RgbToRgb1dFunction {
                    table: table.clone(),
                    plane,
                };
                if let Some(g_box) = make_gamma_fn(table.gamma) {
                    let g_for_inv = make_gamma_fn(table.gamma).unwrap();
                    let inv = Dng1dInverse::new(g_for_inv);
                    let first = Dng1dConcatenate::new(g_box, Box::new(map_plane));
                    let combined = Dng1dConcatenate::new(Box::new(first), Box::new(inv));
                    t1d.initialize(&combined, false)?;
                } else {
                    t1d.initialize(&map_plane, false)?;
                }
                table_1d[plane] = Some(t1d);
            }
        } else if let Some(g_box) = make_gamma_fn(table.gamma) {
            let mut enc = Dng1dTable::new(4096)?;
            enc.initialize(g_box.as_ref(), false)?;
            encode_table = Some(enc);

            let inv = Dng1dInverse::new(g_box);
            let mut dec = Dng1dTable::new(4096)?;
            dec.initialize(&inv, false)?;
            decode_table = Some(dec);
        }

        Ok(Self {
            table: table.clone(),
            need_matrix,
            encode_matrix,
            decode_matrix,
            encode_table,
            decode_table,
            table_1d,
        })
    }

    /// Port of `RefRGBtoRGBTable3D` on a contiguous row slice of length `cols`.
    pub fn process_row_32(
        &self,
        r_row: &mut [real32],
        g_row: &mut [real32],
        b_row: &mut [real32],
        mask_row: Option<&[real32]>,
        support_overrange: bool,
    ) -> DngResult<()> {
        let cols = r_row.len();

        if self.table.dimensions == 1 {
            let (Some(t0), Some(t1), Some(t2)) =
                (&self.table_1d[0], &self.table_1d[1], &self.table_1d[2])
            else {
                return Err(program_error());
            };
            let has_gamut = self.table.gamut != RgbTableGamut::Clip;
            let (has_matrix, em, dm) = if self.need_matrix {
                (true, &self.encode_matrix, &self.decode_matrix)
            } else {
                (false, &self.encode_matrix, &self.decode_matrix)
            };

            for col in 0..cols {
                let r_src = r_row[col];
                let g_src = g_row[col];
                let b_src = b_row[col];
                let m = mask_row.map(|mr| mr[col]).unwrap_or(1.0);

                let (mut r, mut g, mut b) = (r_src, g_src, b_src);
                let (mut gd_r, mut gd_g, mut gd_b) = (0.0f32, 0.0f32, 0.0f32);

                if has_matrix {
                    let mut rr = r * em.get(0, 0) as f32 + g * em.get(0, 1) as f32 + b * em.get(0, 2) as f32;
                    let mut gg = r * em.get(1, 0) as f32 + g * em.get(1, 1) as f32 + b * em.get(1, 2) as f32;
                    let mut bb = r * em.get(2, 0) as f32 + g * em.get(2, 1) as f32 + b * em.get(2, 2) as f32;
                    if support_overrange {
                        rr = encode_overrange_rgb(rr);
                        gg = encode_overrange_rgb(gg);
                        bb = encode_overrange_rgb(bb);
                    }
                    r = pin_real32(0.0, rr, 1.0);
                    g = pin_real32(0.0, gg, 1.0);
                    b = pin_real32(0.0, bb, 1.0);
                    if has_gamut {
                        gd_r = rr - r;
                        gd_g = gg - g;
                        gd_b = bb - b;
                    }
                } else {
                    r = pin_real32(0.0, r, 1.0);
                    g = pin_real32(0.0, g, 1.0);
                    b = pin_real32(0.0, b, 1.0);
                }

                r = t0.interpolate(r)?;
                g = t1.interpolate(g)?;
                b = t2.interpolate(b)?;

                if has_matrix {
                    if has_gamut {
                        r += gd_r;
                        g += gd_g;
                        b += gd_b;
                    }
                    if support_overrange {
                        r = decode_overrange_rgb(r);
                        g = decode_overrange_rgb(g);
                        b = decode_overrange_rgb(b);
                    }
                    let mut r_dst = r * dm.get(0, 0) as f32 + g * dm.get(0, 1) as f32 + b * dm.get(0, 2) as f32;
                    let mut g_dst = r * dm.get(1, 0) as f32 + g * dm.get(1, 1) as f32 + b * dm.get(1, 2) as f32;
                    let mut b_dst = r * dm.get(2, 0) as f32 + g * dm.get(2, 1) as f32 + b * dm.get(2, 2) as f32;
                    if !support_overrange {
                        r_dst = pin_real32(0.0, r_dst, 1.0);
                        g_dst = pin_real32(0.0, g_dst, 1.0);
                        b_dst = pin_real32(0.0, b_dst, 1.0);
                    }
                    r_row[col] = lerp_real32(r_src, r_dst, m);
                    g_row[col] = lerp_real32(g_src, g_dst, m);
                    b_row[col] = lerp_real32(b_src, b_dst, m);
                } else {
                    r_row[col] = lerp_real32(r_src, r, m);
                    g_row[col] = lerp_real32(g_src, g, m);
                    b_row[col] = lerp_real32(b_src, b, m);
                }
            }
            return Ok(());
        }

        // 3D tetrahedral lookup (RefRGBtoRGBTable3D).
        let (has_matrix, has_gamut, em, dm) = if self.need_matrix {
            let m = &self.encode_matrix;
            let d = &self.decode_matrix;
            (
                true,
                self.table.gamut != RgbTableGamut::Clip,
                [
                    [m.get(0, 0) as f32, m.get(0, 1) as f32, m.get(0, 2) as f32],
                    [m.get(1, 0) as f32, m.get(1, 1) as f32, m.get(1, 2) as f32],
                    [m.get(2, 0) as f32, m.get(2, 1) as f32, m.get(2, 2) as f32],
                ],
                [
                    [d.get(0, 0) as f32, d.get(0, 1) as f32, d.get(0, 2) as f32],
                    [d.get(1, 0) as f32, d.get(1, 1) as f32, d.get(1, 2) as f32],
                    [d.get(2, 0) as f32, d.get(2, 1) as f32, d.get(2, 2) as f32],
                ],
            )
        } else if support_overrange {
            (
                true,
                true,
                [[1.0, 0.0, 0.0], [0.0, 1.0, 0.0], [0.0, 0.0, 1.0]],
                [[1.0, 0.0, 0.0], [0.0, 1.0, 0.0], [0.0, 0.0, 1.0]],
            )
        } else {
            (
                false,
                self.table.gamut != RgbTableGamut::Clip,
                [[0.0; 3]; 3],
                [[0.0; 3]; 3],
            )
        };

        let divisions = self.table.divisions as int32;
        let scale = (divisions - 1) as real32;
        let max_index = divisions - 2;
        let offset001: usize = 4;
        let offset010: usize = offset001 * divisions as usize;
        let offset100: usize = offset010 * divisions as usize;
        let offset011 = offset010 + offset001;
        let offset101 = offset100 + offset001;
        let offset110 = offset100 + offset010;
        let offset111 = offset110 + offset001;

        let amount = self.table.amount as real32;
        let has_amount = (amount - 1.0f32).abs() > f32::EPSILON;
        let samples = &self.table.samples;

        let mut gamut_delta_r = 0.0f32;
        let mut gamut_delta_g = 0.0f32;
        let mut gamut_delta_b = 0.0f32;

        for col in 0..cols {
            let r_src = r_row[col];
            let g_src = g_row[col];
            let b_src = b_row[col];
            let m = mask_row.map(|mr| mr[col]).unwrap_or(1.0);

            let (mut r, mut g, mut b) = (r_src, g_src, b_src);

            if has_matrix {
                let mut rr = r * em[0][0] + g * em[0][1] + b * em[0][2];
                let mut gg = r * em[1][0] + g * em[1][1] + b * em[1][2];
                let mut bb = r * em[2][0] + g * em[2][1] + b * em[2][2];

                if support_overrange {
                    rr = encode_overrange_rgb(rr);
                    gg = encode_overrange_rgb(gg);
                    bb = encode_overrange_rgb(bb);
                }

                r = pin_real32(0.0, rr, 1.0);
                g = pin_real32(0.0, gg, 1.0);
                b = pin_real32(0.0, bb, 1.0);

                if has_gamut {
                    gamut_delta_r = rr - r;
                    gamut_delta_g = gg - g;
                    gamut_delta_b = bb - b;
                }
            } else {
                r = pin_real32(0.0, r, 1.0);
                g = pin_real32(0.0, g, 1.0);
                b = pin_real32(0.0, b, 1.0);
            }

            if let Some(enc_gamma) = &self.encode_table {
                r = enc_gamma.interpolate(r)?;
                g = enc_gamma.interpolate(g)?;
                b = enc_gamma.interpolate(b)?;
            }

            let r_scaled = r * scale;
            let g_scaled = g * scale;
            let b_scaled = b * scale;

            let r_index = min_int32(r_scaled as int32, max_index);
            let g_index = min_int32(g_scaled as int32, max_index);
            let b_index = min_int32(b_scaled as int32, max_index);

            let r_fract = r_scaled - r_index as real32;
            let g_fract = g_scaled - g_index as real32;
            let b_fract = b_scaled - b_index as real32;

            let (offset1, offset2, f1, f2, f3) = if g_fract >= r_fract {
                if b_fract >= g_fract {
                    (offset001, offset011, b_fract, g_fract, r_fract)
                } else if b_fract >= r_fract {
                    (offset010, offset011, g_fract, b_fract, r_fract)
                } else {
                    (offset010, offset110, g_fract, r_fract, b_fract)
                }
            } else if b_fract >= r_fract {
                (offset001, offset101, b_fract, r_fract, g_fract)
            } else if b_fract >= g_fract {
                (offset100, offset101, r_fract, b_fract, g_fract)
            } else {
                (offset100, offset110, r_fract, g_fract, b_fract)
            };

            let w0 = 1.0f32 - f1;
            let w1 = f1 - f2;
            let w2 = f2 - f3;

            let base = (r_index as usize) * offset100
                + (g_index as usize) * offset010
                + (b_index as usize) * offset001;

            const INV_65535: real32 = 1.0f32 / 65535.0f32;
            let r0 = (w0 * samples[base] as real32
                + w1 * samples[base + offset1] as real32
                + w2 * samples[base + offset2] as real32
                + f3 * samples[base + offset111] as real32)
                * INV_65535;
            let g0 = (w0 * samples[base + 1] as real32
                + w1 * samples[base + offset1 + 1] as real32
                + w2 * samples[base + offset2 + 1] as real32
                + f3 * samples[base + offset111 + 1] as real32)
                * INV_65535;
            let b0 = (w0 * samples[base + 2] as real32
                + w1 * samples[base + offset1 + 2] as real32
                + w2 * samples[base + offset2 + 2] as real32
                + f3 * samples[base + offset111 + 2] as real32)
                * INV_65535;

            if has_amount {
                r = pin_real32(0.0, r + amount * (r0 - r), 1.0);
                g = pin_real32(0.0, g + amount * (g0 - g), 1.0);
                b = pin_real32(0.0, b + amount * (b0 - b), 1.0);
            } else {
                r = r0;
                g = g0;
                b = b0;
            }

            if let Some(dec_gamma) = &self.decode_table {
                r = dec_gamma.interpolate(r)?;
                g = dec_gamma.interpolate(g)?;
                b = dec_gamma.interpolate(b)?;
            }

            if has_matrix {
                if has_gamut {
                    r += gamut_delta_r;
                    g += gamut_delta_g;
                    b += gamut_delta_b;
                }
                if support_overrange {
                    r = decode_overrange_rgb(r);
                    g = decode_overrange_rgb(g);
                    b = decode_overrange_rgb(b);
                }

                let mut r_dst = r * dm[0][0] + g * dm[0][1] + b * dm[0][2];
                let mut g_dst = r * dm[1][0] + g * dm[1][1] + b * dm[1][2];
                let mut b_dst = r * dm[2][0] + g * dm[2][1] + b * dm[2][2];

                if !support_overrange {
                    r_dst = pin_real32(0.0, r_dst, 1.0);
                    g_dst = pin_real32(0.0, g_dst, 1.0);
                    b_dst = pin_real32(0.0, b_dst, 1.0);
                }

                r_row[col] = lerp_real32(r_src, r_dst, m);
                g_row[col] = lerp_real32(g_src, g_dst, m);
                b_row[col] = lerp_real32(b_src, b_dst, m);
            } else {
                r_row[col] = lerp_real32(r_src, r, m);
                g_row[col] = lerp_real32(g_src, g, m);
                b_row[col] = lerp_real32(b_src, b, m);
            }
        }

        Ok(())
    }
}

/// Port of `dng_masked_rgb_table_render_data`.
#[derive(Clone, Default)]
pub struct DngMaskedRgbTableRenderData {
    pub use_sequential_method: bool,
    pub masked_tables: Vec<(Arc<DngMaskedRgbTable>, Option<ImageRef>)>,
    pub masked_table_data: Vec<Arc<DngRgbToRgbTableData>>,
    pub background_table: Option<Arc<DngMaskedRgbTable>>,
    pub background_table_data: Option<Arc<DngRgbToRgbTableData>>,
    pub background_table_index: usize,
}

impl DngMaskedRgbTableRenderData {
    pub fn initialize(
        negative: &crate::dng_negative::DngNegative,
        profile: &crate::dng_camera_profile::DngCameraProfile,
    ) -> Self {
        let mut out = Self::default();
        let Some(tables) = profile.masked_rgb_tables() else {
            return out;
        };
        if tables.is_nop() {
            return out;
        }

        out.use_sequential_method = tables.use_sequential_method();

        let mut sm_map: HashMap<Vec<u8>, ImageRef> = HashMap::new();
        for sem in &negative.semantic_masks {
            if let Some(mask) = &sem.mask {
                sm_map
                    .entry(sem.name.get().to_vec())
                    .or_insert_with(|| mask.clone());
            }
        }

        for table in &tables.tables {
            if table.semantic_name.is_empty() {
                out.background_table = Some(table.clone());
                if out.use_sequential_method {
                    out.masked_tables.push((table.clone(), None));
                }
            } else if let Some(mask) = sm_map.get(table.semantic_name.get()) {
                out.masked_tables.push((table.clone(), Some(mask.clone())));
            }
        }

        out.background_table_index = out.masked_tables.len();
        if out.use_sequential_method {
            for (i, (_, mask)) in out.masked_tables.iter().enumerate() {
                if mask.is_none() {
                    out.background_table_index = i;
                    break;
                }
            }
        }

        out
    }

    pub fn is_nop(&self) -> bool {
        self.masked_tables.is_empty() && self.background_table.is_none()
    }

    pub fn prepare_rgb_to_rgb_table_data(&mut self) -> DngResult<()> {
        self.masked_table_data.clear();
        self.masked_table_data.reserve(self.masked_tables.len());
        for (tbl, _) in &self.masked_tables {
            self.masked_table_data
                .push(Arc::new(DngRgbToRgbTableData::new(&tbl.table)?));
        }
        if let Some(bg) = &self.background_table {
            self.background_table_data = Some(Arc::new(DngRgbToRgbTableData::new(&bg.table)?));
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A minimal concrete table for testing the base codec: payload =
    /// 4-byte LE count + count u16 samples.
    #[derive(Debug, Default)]
    struct TestTable {
        samples: Vec<u16>,
        flags: uint32,
        fingerprint: DngFingerprint,
        compressed: bool,
    }

    impl TestTable {
        fn new(samples: &[u16]) -> Self {
            let mut t = TestTable {
                samples: samples.to_vec(),
                flags: 0,
                fingerprint: DngFingerprint::new(),
                compressed: true,
            };
            t.fingerprint = t.compute_fingerprint().unwrap();
            t
        }

        fn new_uncompressed(samples: &[u16]) -> Self {
            let mut t = Self::new(samples);
            t.compressed = false;
            t
        }
    }

    impl DngBigTable for TestTable {
        fn is_valid(&self) -> bool {
            true
        }

        fn fingerprint(&self) -> DngFingerprint {
            self.fingerprint
        }

        fn get_stream(&mut self, stream: &mut DngStream<'static>) -> DngResult<bool> {
            let count = stream.get_uint32()?;
            self.samples.clear();
            for _ in 0..count {
                self.samples.push(stream.get_uint16()?);
            }
            Ok(true)
        }

        fn put_stream(
            &self,
            stream: &mut DngStream<'static>,
            _for_fingerprint: bool,
        ) -> DngResult<()> {
            stream.put_uint32(self.samples.len() as uint32)?;
            for &s in &self.samples {
                stream.put_uint16(s)?;
            }
            Ok(())
        }

        fn get_flags(&self) -> uint32 {
            self.flags
        }

        fn set_flags(&mut self, flags: uint32) {
            self.flags = flags;
            self.fingerprint = self.compute_fingerprint().unwrap();
        }

        fn fingerprint_set(&mut self, fingerprint: DngFingerprint) {
            self.fingerprint = fingerprint;
        }

        fn use_compression(&self) -> bool {
            self.compressed
        }
    }

    #[test]
    fn ascii_binary_roundtrip() {
        for len in [4usize, 8, 12, 16, 20, 100, 256, 1024] {
            let data: Vec<uint8> = (0..len)
                .map(|i| ((i * 37 + 11) & 0xFF) as uint8)
                .collect();

            let ascii = binary_to_ascii(&data);
            let decoded = ascii_to_binary(&ascii);

            assert_eq!(decoded, data, "len {len}");
        }
    }

    #[test]
    fn ascii_decode_skips_invalid() {
        let mut ascii = binary_to_ascii(&[0xDE, 0xAD, 0xBE, 0xEF]);
        ascii.insert(0, b' '); // space is invalid → skipped
        ascii.push(b'\n'); // newline invalid → skipped

        let decoded = ascii_to_binary(&ascii);
        assert_eq!(decoded, vec![0xDE, 0xAD, 0xBE, 0xEF]);
    }

    #[test]
    fn binary_roundtrip_compressed() {
        let table = TestTable::new(&[1000, 2000, 3000, 4000, 65535]);

        let binary = table.encode_as_binary().unwrap();

        // First 4 bytes: LE uncompressed size = 4 + 5*2 = 14.
        let size = u32::from_le_bytes([
            binary.buffer()[0],
            binary.buffer()[1],
            binary.buffer()[2],
            binary.buffer()[3],
        ]);
        assert_eq!(size, 14);

        // Decompressed content matches the payload.
        let uncompressed = zlib::uncompress(&binary.buffer()[4..], size).unwrap();
        assert_eq!(uncompressed.len(), 14);

        let mut decoded = TestTable::new(&[]); // compressed decode target
        assert!(decoded.decode_from_binary(binary.buffer()).unwrap());
        assert_eq!(decoded.samples, table.samples);

        // Fingerprint recomputed after decode matches the source.
        decoded.fingerprint = decoded.compute_fingerprint().unwrap();
        assert_eq!(decoded.fingerprint, table.fingerprint);
    }

    #[test]
    fn binary_roundtrip_uncompressed() {
        let table = TestTable::new(&[7, 8, 9]);

        let raw_payload = {
            let mut stream = DngStream::new(Box::new(DngMemoryStream::new()));
            stream.set_little_endian(true);
            table.put_stream(&mut stream, false).unwrap();
            stream.as_memory_block().unwrap().buffer().to_vec()
        };

        let mut decoded = TestTable::new_uncompressed(&[]);
        assert!(decoded.decode_from_binary(&raw_payload).unwrap());
        assert_eq!(decoded.samples, vec![7, 8, 9]);
    }

    #[test]
    fn string_roundtrip() {
        let table = TestTable::new(&[1, 2, 3, 0xFFFF]);

        let ascii = table.encode_as_string().unwrap();

        // All characters must be printable and in the encode table (clean
        // for XMP).
        for &c in &ascii {
            assert!(c >= 32 && c <= 127);
        }

        let mut decoded = TestTable::new(&[]); // compressed decode target
        assert!(decoded.decode_from_string(&ascii).unwrap());
        assert_eq!(decoded.samples, table.samples);

        decoded.fingerprint = decoded.compute_fingerprint().unwrap();
        assert_eq!(decoded.fingerprint, table.fingerprint);
    }

    #[test]
    fn fingerprint_depends_on_payload() {
        let t1 = TestTable::new(&[1, 2, 3]);
        let t2 = TestTable::new(&[1, 2, 4]);
        let t1b = TestTable::new(&[1, 2, 3]);

        assert_ne!(t1.fingerprint(), t2.fingerprint());
        assert_eq!(t1.fingerprint(), t1b.fingerprint());
    }

    #[test]
    fn embed_never_flag() {
        let mut table = TestTable::new(&[5]);

        assert!(!table.is_embed_never());
        table.set_embed_never();
        assert!(table.is_embed_never());
        assert_eq!(table.get_flags() & 1, 1);
    }

    #[test]
    fn dictionary_operations() {
        let mut dict = DngBigTableDictionary::new();

        assert!(dict.is_empty());

        let fp1 = TestTable::new(&[1]).fingerprint;
        let fp2 = TestTable::new(&[2]).fingerprint;

        dict.add_table(fp1, &[0xAA, 0xBB]);
        dict.add_table(fp2, &[0xCC]);

        assert!(!dict.is_empty());
        assert!(dict.has_table(&fp1));
        assert!(!dict.has_table(&DngFingerprint::new()));
        assert_eq!(dict.get_table(&fp1), Some(&[0xAA, 0xBB][..]));
        assert_eq!(dict.get_table(&fp2), Some(&[0xCC][..]));
        assert_eq!(dict.map().len(), 2);

        // CopyToDictionary.
        let mut dict2 = DngBigTableDictionary::new();
        dict.copy_to_dictionary(&mut dict2);
        assert_eq!(dict2.map().len(), 2);
        assert_eq!(dict2.get_table(&fp1), Some(&[0xAA, 0xBB][..]));
    }

    #[test]
    fn index_and_group_index() {
        let mut index = DngBigTableIndex::new();
        assert!(index.is_empty());

        let fp = TestTable::new(&[9]).fingerprint;
        index.add_entry(fp, 123, 456);
        index.add_entry(fp, 999, 999); // first entry wins

        assert!(index.has_entry(&fp));
        assert_eq!(
            index.get_entry(&fp),
            Some(BigTableIndexEntry {
                table_size: 123,
                table_offset: 456
            })
        );
        assert!(!index.has_entry(&DngFingerprint::new()));

        let mut group = DngBigTableGroupIndex::new();
        assert!(group.is_empty());

        let group_digest = TestTable::new(&[11]).fingerprint;
        let instance_digest = TestTable::new(&[12]).fingerprint;

        group.add_entry(group_digest, instance_digest);
        group.add_entry(group_digest, DngFingerprint::new()); // first wins

        assert!(group.has_entry(&group_digest));
        assert_eq!(group.get_entry(&group_digest), Some(instance_digest));
    }

    #[test]
    fn btbl_payload_roundtrip() {
        let fp = TestTable::new(&[42]).fingerprint;
        let table_data = vec![1u8, 2, 3, 4, 5];

        let payload = make_btbl_payload(&fp, &table_data);

        let (version, parsed_fp, data) = parse_btbl_payload(&payload).unwrap();
        assert_eq!(version, 1);
        assert_eq!(parsed_fp, fp);
        assert_eq!(data, table_data);

        // Invalid version.
        let mut bad = payload.clone();
        bad[0] = 2;
        assert!(parse_btbl_payload(&bad).is_err());

        // Too short.
        assert!(parse_btbl_payload(&payload[..10]).is_err());
    }

    #[test]
    fn xmp_roundtrip() {
        dng_xmp::register_namespace("crbtbl", "http://ns.adobe.com/bigtable-test/1.0/");

        let ns = "http://ns.adobe.com/bigtable-test/1.0/";
        let table = TestTable::new(&[10, 20, 30]);

        let mut xmp = dng_xmp::XmpMeta::new();
        write_table_to_xmp(&table, &mut xmp, ns, "BigTableDigest", "BigTable").unwrap();

        // Digest property present.
        let digest_str = xmp.get_property(ns, "BigTableDigest").unwrap();
        assert_eq!(digest_str, table.fingerprint().to_utf8_hex_string());

        // Round-trip through serialize → parse.
        let bytes = xmp
            .serialize_to_buffer(&dng_xmp::XmpSerializeOptions::default())
            .unwrap();
        let reparsed = dng_xmp::XmpMeta::parse_from_buffer(&bytes).unwrap();

        let mut decoded = TestTable::new(&[]); // compressed decode target
        assert!(
            read_table_from_xmp(
                &mut decoded,
                &reparsed,
                ns,
                "BigTableDigest",
                "BigTable"
            )
            .unwrap()
        );

        assert_eq!(decoded.samples, table.samples);
        decoded.fingerprint = decoded.compute_fingerprint().unwrap();
        assert_eq!(decoded.fingerprint, table.fingerprint);
    }

    #[test]
    fn storage_defaults_fail() {
        let storage = DngBigTableStorage::new();
        let mut table = TestTable::new(&[1]);
        let fp = table.fingerprint;

        assert!(!storage.read_table(&mut table, &fp).unwrap());
        assert!(!storage.write_table(&table, &fp).unwrap());
        assert!(!storage.group_to_instance(&fp, &mut DngFingerprint::new()));
    }
}
