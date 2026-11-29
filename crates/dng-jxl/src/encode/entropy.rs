//! Entropy coding: prefix-code (Brotli-style) histogram writer and
//! hybrid-uint token encoding, matching `jxl-coding`'s decoder.

use super::bitwriter::{add_log2_ceil, BitWriter};
use crate::JxlError;

/// Integer config mirroring `jxl_coding::IntegerConfig`:
/// `split = 1 << split_exponent`, msb/lsb bits carried in the token.
#[derive(Debug, Clone, Copy)]
pub struct IntegerConfig {
    pub split_exponent: u32,
    pub msb_in_token: u32,
    pub lsb_in_token: u32,
}

impl IntegerConfig {
    /// Simple config: no msb/lsb in token. Values below `1 << split_exponent`
    /// are tokens directly; larger values use `n = split_exponent +
    /// (token - split)` extra bits, value = `(1 << n) | rest`.
    pub const fn simple(split_exponent: u32) -> Self {
        IntegerConfig {
            split_exponent,
            msb_in_token: 0,
            lsb_in_token: 0,
        }
    }

    /// Alphabet size needed to encode values up to `max_value` (inclusive).
    pub fn alphabet_size(&self, max_value: u32) -> u32 {
        let split = 1u32 << self.split_exponent;
        if max_value < split {
            return split.max(1);
        }
        let max_n = 31 - max_value.leading_zeros(); // floor_log2
        split + (max_n - self.split_exponent) + 1
    }
}

/// Encode `value` with the given config: returns the token plus extra bits.
pub struct TokenEncoding {
    pub token: u32,
    /// Extra bits to write (LSB first) after the token symbol.
    pub rest: u64,
    pub rest_bits: usize,
}

pub fn encode_uint(config: &IntegerConfig, value: u32) -> TokenEncoding {
    let split = 1u32 << config.split_exponent;
    if value < split {
        return TokenEncoding {
            token: value,
            rest: 0,
            rest_bits: 0,
        };
    }
    let n = 31 - value.leading_zeros(); // floor_log2(value)
    let rest = (value ^ (1 << n)) as u64; // value - (1 << n)
    let token = split + n - config.split_exponent;
    TokenEncoding {
        token,
        rest,
        rest_bits: n as usize,
    }
}

/// Write the prefix-code histogram for one cluster with a uniform code over
/// `alphabet_size` symbols (alphabet_size must be a power of two <= 64 for
/// this simplified writer; code length = log2(alphabet_size) <= 6, which is
/// always representable in the Brotli code-length alphabet).
///
/// Format (see `jxl_coding::prefix::Histogram::parse`):
/// - hskip = 0 (2 bits)
/// - code-length-code lengths for the 18 code-length symbols, written in
///   CODE_LENGTH_ORDER with the fixed 0/4/3/8 scheme; exactly one symbol
///   (the uniform code length `len`) gets base 3 ("length 2"), all others 0.
///   A single nonzero code-length symbol yields a single-symbol code-length
///   histogram, so the following `alphabet_size` code lengths are read with
///   zero bits each and all equal `len`.
pub fn write_uniform_prefix_histogram(w: &mut BitWriter, alphabet_size: u32) {
    debug_assert!(alphabet_size.is_power_of_two());
    debug_assert!((2..=64).contains(&alphabet_size));
    let len = alphabet_size.trailing_zeros(); // log2
    debug_assert!((1..=6).contains(&len));

    // hskip = 0.
    w.write_bits(0, 2);

    // CODE_LENGTH_ORDER = [1,2,3,4,0,5,17,6,16,7,8,9,10,11,12,13,14,15].
    const CODE_LENGTH_ORDER: [u32; 18] = [
        1, 2, 3, 4, 0, 5, 17, 6, 16, 7, 8, 9, 10, 11, 12, 13, 14, 15,
    ];
    for &sym in CODE_LENGTH_ORDER.iter() {
        if sym == len {
            // base = 3 -> code length 2 for this symbol.
            w.write_bits(2, 2); // read_u32(0,4,3,8): selector 2 -> 3
        } else {
            // base = 0 -> code length 0.
            w.write_bits(0, 2);
        }
    }
    // The code-length histogram is now a single-symbol code (the decoder
    // takes the nonzero_count == 1 path), so each of the alphabet_size
    // code lengths reads as `len` with zero bits consumed. No further bits
    // are written here.
    //
    // With every symbol at code length `len` the Kraft sum is exactly full:
    // alphabet_size * 2^-len = 1, so the decoder's length-reading loop also
    // stops after alphabet_size symbols. Nothing more to write.
}

/// Write a full "decoder config" (no LZ77, prefix code, given clusters =>
/// single cluster) for `num_dist` distributions sharing one uniform
/// histogram of `alphabet_size` symbols with the given integer config.
pub fn write_entropy_config(
    w: &mut BitWriter,
    num_dist: u32,
    alphabet_size: u32,
    config: &IntegerConfig,
) {
    // Lz77::parse: disabled.
    w.write_bits(0, 1);

    // read_clusters(num_dist):
    if num_dist == 1 {
        // No bits at all.
    } else {
        // simple dist branch: 1 bool, nbits = 0 (2 bits), num_dist × 0 bits.
        w.write_bits(1, 1); // simple
        w.write_bits(0, 2); // nbits = 0 -> every cluster reads 0 bits (value 0)
        // num_dist clusters, each 0 bits (all cluster 0). No writes.
    }

    // use_prefix_code = true.
    w.write_bits(1, 1);
    // (log_alphabet_size for prefix codes is fixed at 15 — no bits.)

    // IntegerConfig per cluster (num_clusters == 1).
    let split_exponent = config.split_exponent;
    debug_assert!(split_exponent <= 15);
    w.write_bits(split_exponent as u64, add_log2_ceil(15) as usize); // 4 bits
    if split_exponent != 15 {
        let msb_bits = add_log2_ceil(split_exponent) as usize;
        w.write_bits(config.msb_in_token as u64, msb_bits);
        let lsb_bits = add_log2_ceil(split_exponent - config.msb_in_token) as usize;
        w.write_bits(config.lsb_in_token as u64, lsb_bits);
    }

    // counts[0]: the alphabet size of the histogram.
    if alphabet_size == 1 {
        w.write_bits(0, 1); // count = 1 -> single-symbol histogram
    } else {
        w.write_bits(1, 1);
        // count = 1 + (1 << n) + r, r < (1 << n).
        let reduced = alphabet_size - 1;
        let n = 31 - reduced.leading_zeros(); // floor_log2(reduced)
        debug_assert!(n <= 15);
        let r = reduced - (1 << n);
        w.write_bits(n as u64, 4);
        w.write_bits(r as u64, n as usize);
    }

    // Histogram::parse(count): uniform-code writer above.
    write_uniform_prefix_histogram(w, alphabet_size);
}

/// Write a token (uniform prefix code) and its extra bits.
///
/// Brotli prefix codes are bit-reversed: the decoder's lookup table stores
/// the symbol for code value `reverse_bits(s)` at index `reverse_bits(s)`,
/// so writing symbol `s` means emitting `reverse_bits(s, len)` as `len`
/// LSB-first bits.
pub fn write_token(w: &mut BitWriter, alphabet_size: u32, enc: &TokenEncoding) {
    if enc.token >= alphabet_size {
        panic!("token {} >= alphabet {}", enc.token, alphabet_size);
    }
    let len = alphabet_size.trailing_zeros() as usize;
    let code = reverse_bits(enc.token, len as u32);
    w.write_bits(code as u64, len);
    if enc.rest_bits > 0 {
        w.write_bits(enc.rest, enc.rest_bits);
    }
}

/// Reverse the low `n` bits of `v`.
pub fn reverse_bits(v: u32, n: u32) -> u32 {
    let mut out = 0u32;
    for i in 0..n {
        out |= ((v >> i) & 1) << (n - 1 - i);
    }
    out
}

/// Canonical Huffman prefix code (length-limited), used by the VarDCT AC
/// token stream. The histogram is written in the "complex" form of
/// `jxl-coding-0.6.0/src/prefix.rs` `Histogram::parse` (or the "simple"
/// 1/2-symbol forms when they are cheaper), and tokens are written as
/// bit-reversed canonical codes plus hybrid-uint extra bits.
#[derive(Debug, Clone)]
pub struct HuffmanCode {
    /// Code length per symbol (0 = symbol unused, or the single-symbol
    /// histogram case where all tokens cost 0 bits).
    pub lengths: Vec<u8>,
    /// Canonical code per symbol (before bit reversal).
    pub codes: Vec<u32>,
}

impl HuffmanCode {
    /// Number of symbols with a nonzero code length.
    pub fn used_symbols(&self) -> usize {
        self.lengths.iter().filter(|&&l| l > 0).count()
    }
}

/// Build a canonical length-limited Huffman code from symbol frequencies.
///
/// Uses package-merge (optimal length-limited Huffman); the resulting code
/// is complete (Kraft sum exactly 1), which the decoder's histogram reader
/// relies on to stop early. Requires fewer than 64 used symbols (mask
/// representation) and `max_len <= 15`.
pub fn build_huffman_code(freqs: &[u64], max_len: u8) -> HuffmanCode {
    debug_assert!(max_len <= 15);
    let used: Vec<usize> = (0..freqs.len()).filter(|&i| freqs[i] > 0).collect();
    let n_sym = freqs.len();
    let mut lengths = vec![0u8; n_sym];

    match used.len() {
        0 => {
            // No tokens at all: degenerate single-symbol code for symbol 0.
            return HuffmanCode {
                lengths,
                codes: vec![0u32; n_sym],
            };
        }
        1 => {
            // Single-symbol histogram: tokens cost 0 bits.
            return HuffmanCode {
                lengths,
                codes: vec![0u32; n_sym],
            };
        }
        _ => {}
    }

    debug_assert!(used.len() < 64, "package-merge mask supports < 64 symbols");
    let lens = package_merge_lengths(&used, freqs, max_len as usize);
    // Complete-code sanity: sum of 2^-len must be exactly 1.
    let mut kraft = 0u32;
    for &l in &lens {
        if l > 0 {
            kraft += 1u32 << (max_len - l);
        }
    }
    debug_assert_eq!(kraft, 1u32 << max_len, "package-merge produced incomplete code");
    lengths.copy_from_slice(&lens);
    let codes = canonical_codes(&lengths);
    HuffmanCode { lengths, codes }
}

/// Package-merge (Larmore-Hirschberg) for optimal length-limited codes.
fn package_merge_lengths(used: &[usize], freqs: &[u64], max_len: usize) -> Vec<u8> {
    let n = freqs.len();
    // Each element: (weight, leaf-set bitmask).
    let mut items: Vec<(u64, u64)> = used.iter().map(|&i| (freqs[i], 1u64 << i)).collect();
    items.sort_by_key(|x| x.0);

    let mut lists: Vec<Vec<(u64, u64)>> = Vec::with_capacity(max_len);
    lists.push(items.clone());
    for _ in 1..max_len {
        let prev = lists.last().expect("level list");
        // Pairwise packages of the previous level (pad to even with +inf).
        let mut packages: Vec<(u64, u64)> = Vec::with_capacity(prev.len() / 2 + 1);
        let mut idx = 0;
        while idx + 1 < prev.len() {
            packages.push((
                prev[idx].0.saturating_add(prev[idx + 1].0),
                prev[idx].1 | prev[idx + 1].1,
            ));
            idx += 2;
        }
        if prev.len() % 2 == 1 {
            packages.push((u64::MAX, 0));
        }
        packages.sort_by_key(|x| x.0);
        // Merge sorted `items` with sorted `packages` by weight.
        let mut merged = Vec::with_capacity(items.len() + packages.len());
        let (mut ii, mut pi) = (0usize, 0usize);
        while ii < items.len() && pi < packages.len() {
            if items[ii].0 <= packages[pi].0 {
                merged.push(items[ii]);
                ii += 1;
            } else {
                merged.push(packages[pi]);
                pi += 1;
            }
        }
        merged.extend_from_slice(&items[ii..]);
        merged.extend_from_slice(&packages[pi..]);
        lists.push(merged);
    }

    let take = 2 * (used.len() - 1);
    let mut lens = vec![0u8; n];
    for &(_weight, mask) in lists[max_len - 1].iter().take(take) {
        let mut m = mask;
        while m != 0 {
            let s = m.trailing_zeros() as usize;
            lens[s] += 1;
            m &= m - 1;
        }
    }
    lens
}

/// Canonical code assignment: codes ordered by (length, symbol value).
fn canonical_codes(lengths: &[u8]) -> Vec<u32> {
    let max_len = lengths.iter().copied().max().unwrap_or(0) as usize;
    let mut codes = vec![0u32; lengths.len()];
    let mut next = 0u32;
    for l in 1..=max_len {
        for (sym, &len) in lengths.iter().enumerate() {
            if len as usize == l {
                codes[sym] = next;
                next += 1;
            }
        }
        next <<= 1;
    }
    codes
}

/// Write the histogram for `code` over `alphabet_size` symbols, matching
/// `jxl-coding prefix.rs Histogram::parse`:
/// - 1 used symbol (or none): "simple" form (`hskip == 1`, nsym == 1) —
///   tokens then cost 0 bits each;
/// - 2 used symbols: "simple" form with nsym == 2 (both length 1);
/// - otherwise the "complex" form: code-length-code (18 entries in
///   CODE_LENGTH_ORDER, `read_u32(0, 4, 3, 8)` encoding, lengths <= 5)
///   followed by explicit per-symbol code lengths, stopping once the Kraft
///   sum is exactly full (the decoder breaks at that point, so trailing
///   zero lengths are never written).
pub fn write_huffman_histogram(
    w: &mut BitWriter,
    alphabet_size: u32,
    code: &HuffmanCode,
) -> Result<(), JxlError> {
    debug_assert!(alphabet_size >= 1);
    let used = code.used_symbols();
    let alphabet_bits = alphabet_size.next_power_of_two().trailing_zeros() as usize;
    if used <= 2 {
        // Simple form (prefix.rs:145-203). The single-symbol form costs 0
        // bits per token; the two-symbol form forces lengths 1/1.
        w.write_bits(1, 2); // hskip = 1 -> parse_simple
        w.write_bits((used.max(1) - 1) as u64, 2); // nsym - 1
        if used == 0 {
            w.write_bits(0, alphabet_bits); // symbol 0
        } else {
            for sym in 0..alphabet_size {
                if code.lengths[sym as usize] > 0 {
                    w.write_bits(sym as u64, alphabet_bits);
                }
            }
        }
        if used == 2 {
            // Both symbols get length 1; canonical codes follow symbol
            // order (decoder: with_code_lengths over [1, 1]).
            debug_assert!(code.lengths.iter().filter(|&&l| l > 0).all(|&l| l == 1));
            // Recompute codes for the forced 1/1 assignment (package-merge
            // would also give 1/1 for exactly two symbols, so this is a
            // no-op check).
        }
        return Ok(());
    }

    // Complex form.
    w.write_bits(0, 2); // hskip = 0 (prefix.rs:205-324)

    // Explicit code-length stream (no RLE): symbols 0..=last_used, with
    // zeros for gaps. The decoder stops at the symbol completing the Kraft
    // sum, which is exactly the last used symbol of a complete code.
    let last_used = code
        .lengths
        .iter()
        .rposition(|&l| l > 0)
        .expect("used symbols > 0");

    // Code-length-code (CL) Huffman over the explicit stream's symbols.
    let mut cl_freqs = [0u64; 18];
    for &len in &code.lengths[..=last_used] {
        cl_freqs[len as usize] += 1;
    }
    let cl_code = build_huffman_code(&cl_freqs, 5);
    debug_assert!(cl_code.used_symbols() >= 1);
    debug_assert!(cl_code.lengths.iter().all(|&l| l == 0 || l <= 5));

    // Write the 18 CL entries in CODE_LENGTH_ORDER with the
    // read_u32(0, 4, 3, 8) scheme (prefix.rs:213-245): 0 -> sel 0,
    // 4 -> sel 1, 3 -> sel 2, and 8 -> sel 3 with two flag bits decoding
    // to 1 (true, false) / 2 (false) / 5 (true, true).
    const CODE_LENGTH_ORDER: [usize; 18] =
        [1, 2, 3, 4, 0, 5, 17, 6, 16, 7, 8, 9, 10, 11, 12, 13, 14, 15];
    // The decoder stops reading CL entries once their Kraft sum (in 1/32
    // units) is exactly full (prefix.rs:211-245), so the writer must stop
    // after the completing entry as well — later entries would be consumed
    // as code-length stream bits.
    let mut cl_bitacc = 0usize;
    for &sym in CODE_LENGTH_ORDER.iter() {
        if cl_bitacc == 32 {
            break;
        }
        let len = cl_code.lengths[sym];
        if len > 0 {
            cl_bitacc += 32 >> len;
            debug_assert!(cl_bitacc <= 32);
        }
        match len {
            0 => w.write_bits(0, 2),
            4 => w.write_bits(1, 2),
            3 => w.write_bits(2, 2),
            1 => {
                w.write_bits(3, 2);
                w.write_bits(1, 1); // bool true
                w.write_bits(0, 1); // bool false -> length 1
            }
            2 => {
                w.write_bits(3, 2);
                w.write_bits(0, 1); // bool false -> length 2
            }
            5 => {
                w.write_bits(3, 2);
                w.write_bits(1, 1);
                w.write_bits(1, 1); // -> length 5
            }
            v => unreachable!("invalid cl length {v}"),
        }
    }

    // Emit the code lengths. When the CL code is a single symbol (uniform
    // lengths), each read consumes 0 bits and nothing more is written
    // (prefix.rs:247-253).
    let cl_single = cl_code.used_symbols() == 1;
    if !cl_single {
        for &len in &code.lengths[..=last_used] {
            let l = cl_code.lengths[len as usize];
            if l > 0 {
                let code_val = cl_code.codes[len as usize];
                w.write_bits(reverse_bits(code_val, l as u32) as u64, l as usize);
            }
        }
    }
    Ok(())
}

/// Full entropy config (no LZ77, `num_dist` distributions sharing one
/// cluster) with a canonical Huffman histogram.
pub fn write_entropy_config_huffman(
    w: &mut BitWriter,
    num_dist: u32,
    alphabet_size: u32,
    config: &IntegerConfig,
    code: &HuffmanCode,
) -> Result<(), JxlError> {
    // Lz77::parse: disabled.
    w.write_bits(0, 1);

    // read_clusters(num_dist): simple dist, nbits = 0 (all cluster 0).
    if num_dist != 1 {
        w.write_bits(1, 1);
        w.write_bits(0, 2);
    }

    // use_prefix_code = true.
    w.write_bits(1, 1);

    // IntegerConfig per cluster.
    let split_exponent = config.split_exponent;
    debug_assert!(split_exponent <= 15);
    w.write_bits(split_exponent as u64, add_log2_ceil(15) as usize);
    if split_exponent != 15 {
        let msb_bits = add_log2_ceil(split_exponent) as usize;
        w.write_bits(config.msb_in_token as u64, msb_bits);
        let lsb_bits = add_log2_ceil(split_exponent - config.msb_in_token) as usize;
        w.write_bits(config.lsb_in_token as u64, lsb_bits);
    }

    // counts[0]: alphabet size (lib.rs:376-404 DecoderInner::parse).
    if alphabet_size == 1 {
        w.write_bits(0, 1);
    } else {
        w.write_bits(1, 1);
        let reduced = alphabet_size - 1;
        let n = 31 - reduced.leading_zeros();
        debug_assert!(n <= 15);
        let r = reduced - (1 << n);
        w.write_bits(n as u64, 4);
        w.write_bits(r as u64, n as usize);
    }

    write_huffman_histogram(w, alphabet_size, code)
}

/// Write one token with a Huffman code plus hybrid-uint extra bits.
///
/// A zero code length is only valid for single-symbol histograms (the
/// decoder's `single_symbol` path consumes 0 bits).
pub fn write_huffman_token(w: &mut BitWriter, code: &HuffmanCode, sym: u32, rest: u64, rest_bits: usize) {
    let len = code.lengths[sym as usize];
    debug_assert!(len > 0 || code.used_symbols() <= 1);
    if len > 0 {
        let code_val = code.codes[sym as usize];
        w.write_bits(reverse_bits(code_val, len as u32) as u64, len as usize);
    }
    if rest_bits > 0 {
        w.write_bits(rest, rest_bits);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn lcg(state: &mut u64) -> f32 {
        *state = state
            .wrapping_mul(6364136223846793005)
            .wrapping_add(1442695040888963407);
        ((*state >> 32) as u32) as f32 / u32::MAX as f32
    }

    /// Plan Phase 5 acceptance: 5000 skewed-distribution integers, written
    /// with the Huffman prefix code, recovered exactly through the real
    /// `jxl-coding` decoder.
    #[test]
    fn huffman_roundtrip_skewed_distribution_exact() {
        let mut state = 0x0F0E0D0C0B0A0908u64;
        let mut values = Vec::with_capacity(5000);
        for _ in 0..5000 {
            // Geometric-ish distribution: mostly small, occasional large.
            let mut v = 0u32;
            while v < 200 && lcg(&mut state) < 0.82 {
                v += 1;
            }
            values.push(v);
        }

        let config = IntegerConfig::simple(4);
        let max = *values.iter().max().unwrap();
        let alphabet = config.alphabet_size(max);
        let mut freqs = vec![0u64; alphabet as usize];
        for &v in &values {
            let t = encode_uint(&config, v);
            freqs[t.token as usize] += 1;
        }
        let code = build_huffman_code(&freqs, 15);
        assert!(code.used_symbols() >= 2);
        // Complete code.
        let mut kraft = 0u32;
        for &l in &code.lengths {
            if l > 0 {
                kraft += 1u32 << (15 - l);
            }
        }
        assert_eq!(kraft, 1u32 << 15);

        let mut w = BitWriter::new();
        write_entropy_config_huffman(&mut w, 1, alphabet, &config, &code).expect("config");
        for &v in &values {
            let t = encode_uint(&config, v);
            write_huffman_token(&mut w, &code, t.token, t.rest, t.rest_bits);
        }
        let bytes = w.finish();

        let mut bs = jxl_bitstream::Bitstream::new(&bytes);
        let mut dec = jxl_coding::Decoder::parse(&mut bs, 1).expect("decoder parse");
        dec.begin(&mut bs).expect("begin");
        for (i, &v) in values.iter().enumerate() {
            let got = dec.read_varint(&mut bs, 0).expect("read_uint");
            assert_eq!(got, v, "value #{i}");
        }
        dec.finalize().expect("finalize");
    }

    #[test]
    fn huffman_single_symbol_costs_nothing() {
        // All tokens identical -> single-symbol histogram -> 0 bits/token.
        let config = IntegerConfig::simple(5);
        let alphabet = 33u32;
        let freqs = {
            let mut f = vec![0u64; alphabet as usize];
            f[0] = 1000;
            f
        };
        let code = build_huffman_code(&freqs, 15);
        // Degenerate representation: all lengths 0 (single-symbol path).
        assert!(code.used_symbols() <= 1);
        let mut w = BitWriter::new();
        write_entropy_config_huffman(&mut w, 1, alphabet, &config, &code).expect("config");
        for _ in 0..1000 {
            write_huffman_token(&mut w, &code, 0, 0, 0);
        }
        let bits = w.bit_len();
        // Config overhead only (lz77 + clusters + prefix flag + int config +
        // counts + simple histogram) — well under 40 bits.
        assert!(bits < 40, "single-symbol histogram stream too large: {bits} bits");

        let bytes = w.finish();
        let mut bs = jxl_bitstream::Bitstream::new(&bytes);
        let mut dec = jxl_coding::Decoder::parse(&mut bs, 1).expect("decoder parse");
        dec.begin(&mut bs).expect("begin");
        for _ in 0..1000 {
            assert_eq!(dec.read_varint(&mut bs, 0).expect("read"), 0);
        }
        dec.finalize().expect("finalize");
    }
}

    #[test]
    fn huffman_fuzz_distributions() {
        // Fuzz the histogram writer over many skewed distributions: write
        // N random values, decode through jxl-coding, require exact recovery.
        let mut state = 0xA5A5_5A5A_A5A5_5A5Au64;
        let lcg = |state: &mut u64| -> f32 {
            *state = state
                .wrapping_mul(6364136223846793005)
                .wrapping_add(1442695040888963407);
            ((*state >> 32) as u32) as f32 / u32::MAX as f32
        };
        for trial in 0..200u32 {
            let alphabet = 33u32;
            let config = IntegerConfig::simple(5);
            // Random skewed frequencies over a random symbol subset.
            // Frequencies over hybrid-uint TOKENS (not raw values): tokens
            // >= split carry extra bits, exactly like the VarDCT AC stream.
            let split = 1u32 << config.split_exponent;
            let max_token = alphabet - 1;
            let mut token_used: Vec<u32> = Vec::new();
            for t in 0..=max_token {
                if (lcg(&mut state) < 0.7 || t >= split) && t < split + 12 {
                    token_used.push(t);
                }
            }
            if token_used.len() < 2 {
                continue;
            }
            let mut freqs = vec![0u64; alphabet as usize];
            let used_count = token_used.len();
            let mut total = 0u64;
            for &t in &token_used {
                let f = 1 + (lcg(&mut state) * lcg(&mut state) * 4000.0) as u64;
                freqs[t as usize] += f;
                total += f;
            }
            if freqs.iter().filter(|&&f| f > 0).count() < 2 {
                continue;
            }
            let code = build_huffman_code(&freqs, 15);
            if trial == 4 {
                eprintln!("trial 4 freqs: {:?}", freqs);
                eprintln!("trial 4 lengths: {:?}", code.lengths);
                eprintln!("trial 4 codes: {:?}", code.codes);
            }
            // Generate values from the distribution.
            let mut cdf: Vec<(u32, f64)> = Vec::new();
            let mut acc = 0.0f64;
            for (sym, &f) in freqs.iter().enumerate() {
                if f > 0 {
                    acc += f as f64 / total as f64;
                    cdf.push((sym as u32, acc));
                }
            }
            let n = 3000;
            let mut values = Vec::with_capacity(n);
            for _ in 0..n {
                let r = lcg(&mut state) as f64;
                let sym = cdf
                    .iter()
                    .find(|(_, c)| r <= *c)
                    .unwrap_or_else(|| cdf.last().unwrap())
                    .0;
                values.push(sym);
            }
            let mut w = BitWriter::new();
            write_entropy_config_huffman(&mut w, 1, alphabet, &config, &code).expect("config");
            for &sym in &values {
                let t = encode_uint(&config, sym);
                write_huffman_token(&mut w, &code, t.token, t.rest, t.rest_bits);
            }
            let bytes = w.finish();
            let mut bs = jxl_bitstream::Bitstream::new(&bytes);
            let mut dec = jxl_coding::Decoder::parse(&mut bs, 1).expect("parse");
            dec.begin(&mut bs).expect("begin");
            for (i, &sym) in values.iter().enumerate() {
                let got = dec.read_varint(&mut bs, 0).expect("read");
                assert_eq!(got, sym, "trial {trial} value #{i} (used {used_count})");
            }
            dec.finalize().expect("finalize");
        }
    }
