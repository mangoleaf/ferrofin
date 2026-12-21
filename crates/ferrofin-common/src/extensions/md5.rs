//! Minimal MD5 (RFC 1321) implementation.
//!
//! Self-contained so `BaseExtensions.get_md5` can be ported without adding an
//! external hash crate. MD5 is cryptographically broken and is used here only
//! for the legacy Jellyfin id-derivation behavior, never for security.

/// Per-round left-rotation amounts (RFC 1321).
#[rustfmt::skip]
const S: [u32; 64] = [
    7, 12, 17, 22, 7, 12, 17, 22, 7, 12, 17, 22, 7, 12, 17, 22,
    5, 9, 14, 20, 5, 9, 14, 20, 5, 9, 14, 20, 5, 9, 14, 20,
    4, 11, 16, 23, 4, 11, 16, 23, 4, 11, 16, 23, 4, 11, 16, 23,
    6, 10, 15, 21, 6, 10, 15, 21, 6, 10, 15, 21, 6, 10, 15, 21,
];

/// Per-round sine-derived constants `floor(2^32 * abs(sin(i + 1)))` (RFC 1321).
#[rustfmt::skip]
const K: [u32; 64] = [
    0xd76a_a478, 0xe8c7_b756, 0x2420_70db, 0xc1bd_ceee,
    0xf57c_0faf, 0x4787_c62a, 0xa830_4613, 0xfd46_9501,
    0x6980_98d8, 0x8b44_f7af, 0xffff_5bb1, 0x895c_d7be,
    0x6b90_1122, 0xfd98_7193, 0xa679_438e, 0x49b4_0821,
    0xf61e_2562, 0xc040_b340, 0x265e_5a51, 0xe9b6_c7aa,
    0xd62f_105d, 0x0244_1453, 0xd8a1_e681, 0xe7d3_fbc8,
    0x21e1_cde6, 0xc337_07d6, 0xf4d5_0d87, 0x455a_14ed,
    0xa9e3_e905, 0xfcef_a3f8, 0x676f_02d9, 0x8d2a_4c8a,
    0xfffa_3942, 0x8771_f681, 0x6d9d_6122, 0xfde5_380c,
    0xa4be_ea44, 0x4bde_cfa9, 0xf6bb_4b60, 0xbebf_bc70,
    0x289b_7ec6, 0xeaa1_27fa, 0xd4ef_3085, 0x0488_1d05,
    0xd9d4_d039, 0xe6db_99e5, 0x1fa2_7cf8, 0xc4ac_5665,
    0xf429_2244, 0x432a_ff97, 0xab94_23a7, 0xfc93_a039,
    0x655b_59c3, 0x8f0c_cc92, 0xffef_f47d, 0x8584_5dd1,
    0x6fa8_7e4f, 0xfe2c_e6e0, 0xa301_4314, 0x4e08_11a1,
    0xf753_7e82, 0xbd3a_f235, 0x2ad7_d2bb, 0xeb86_d391,
];

/// Computes the MD5 digest of `input`, returning the 16 raw bytes.
///
/// Hashes the input in place: only its last, padded block or two are copied.
#[must_use]
pub fn compute(input: &[u8]) -> [u8; 16] {
    let mut state: [u32; 4] = [0x6745_2301, 0xefcd_ab89, 0x98ba_dcfe, 0x1032_5476];

    // Every whole block straight from the input, then the padded tail: 0x80,
    // zeros, then the 64-bit little-endian bit length, in one block or two.
    let (blocks, rest) = input.as_chunks::<64>();
    for block in blocks {
        process(&mut state, block);
    }
    let bit_len = (input.len() as u64).wrapping_mul(8);
    let mut tail = [0u8; 128];
    tail[..rest.len()].copy_from_slice(rest);
    tail[rest.len()] = 0x80;
    let tail_len = if rest.len() < 56 { 64 } else { 128 };
    tail[tail_len - 8..tail_len].copy_from_slice(&bit_len.to_le_bytes());
    for block in tail[..tail_len].as_chunks::<64>().0 {
        process(&mut state, block);
    }

    let mut out = [0u8; 16];
    for (bytes, word) in out.as_chunks_mut::<4>().0.iter_mut().zip(state) {
        *bytes = word.to_le_bytes();
    }
    out
}

/// One 64-byte block of RFC 1321's main loop, folded into `state`.
///
/// The single-letter locals (`a`..`d`, `f`, `g`, `m`) are the register names
/// from the RFC 1321 reference implementation, kept for a clean diff.
#[allow(clippy::many_single_char_names)]
fn process(state: &mut [u32; 4], chunk: &[u8; 64]) {
    let mut m = [0u32; 16];
    for (i, word) in m.iter_mut().enumerate() {
        let base = i * 4;
        *word = u32::from_le_bytes([
            chunk[base],
            chunk[base + 1],
            chunk[base + 2],
            chunk[base + 3],
        ]);
    }

    let [a0, b0, c0, d0] = *state;
    let (mut a, mut b, mut c, mut d) = (a0, b0, c0, d0);

    for i in 0..64 {
        let (f, g) = match i {
            0..=15 => ((b & c) | (!b & d), i),
            16..=31 => ((d & b) | (!d & c), (5 * i + 1) % 16),
            32..=47 => (b ^ c ^ d, (3 * i + 5) % 16),
            _ => (c ^ (b | !d), (7 * i) % 16),
        };

        let f = f.wrapping_add(a).wrapping_add(K[i]).wrapping_add(m[g]);
        a = d;
        d = c;
        c = b;
        b = b.wrapping_add(f.rotate_left(S[i]));
    }

    *state = [
        a0.wrapping_add(a),
        b0.wrapping_add(b),
        c0.wrapping_add(c),
        d0.wrapping_add(d),
    ];
}

#[cfg(test)]
mod tests {
    use super::compute;

    /// RFC 1321 test vectors — the digest of the empty string and "abc".
    #[test]
    fn known_vectors() {
        assert_eq!(hex(&compute(b"")), "d41d8cd98f00b204e9800998ecf8427e");
        assert_eq!(hex(&compute(b"abc")), "900150983cd24fb0d6963f7d28e17f72");
    }

    /// Every way the padding can fall: the tail filling one block or two, and
    /// inputs of whole blocks. The digests are Python's `hashlib.md5` of that
    /// many `a`s.
    #[test]
    fn padding_at_every_block_boundary() {
        for (len, digest) in [
            (55, "ef1772b6dff9a122358552954ad0df65"),
            (56, "3b0c8ac703f828b04c6c197006d17218"),
            (57, "652b906d60af96844ebd21b674f35e93"),
            (63, "b06521f39153d618550606be297466d5"),
            (64, "014842d480b571495a4a0363793f7367"),
            (65, "c743a45e0d2e6a95cb859adae0248435"),
            (119, "8a7bd0732ed6a28ce75f6dabc90e1613"),
            (120, "5f61c0ccad4cac44c75ff505e1f1e537"),
            (121, "f6acfca2d47c87f2b14ca038234d3614"),
            (128, "e510683b3f5ffe4093d021808bc6ff70"),
            (200, "887f30b43b2867f4a9accceee7d16e6c"),
        ] {
            assert_eq!(hex(&compute(&vec![b'a'; len])), digest, "{len} bytes");
        }
    }

    fn hex(bytes: &[u8]) -> String {
        use std::fmt::Write;
        bytes.iter().fold(String::new(), |mut acc, b| {
            write!(acc, "{b:02x}").expect("writing to a String never fails");
            acc
        })
    }
}
