//! String helpers ported from `MediaBrowser.Common.Extensions.BaseExtensions`.
//!
//! `strip_html` removes HTML tags; `get_md5` hashes a string's UTF-16LE bytes
//! with MD5 and wraps the digest in a `Uuid` using the .NET `Guid(byte[16])`
//! byte layout (first three fields little-endian). Both are untested/behavioral
//! in Jellyfin.

use std::sync::OnceLock;

use regex::Regex;
use uuid::Uuid;

/// The HTML-stripping regex, copied byte-for-byte from `BaseExtensions`.
///
/// Source: `[GeneratedRegex(@"<(.|\n)*?>")]`.
const STRIP_HTML_PATTERN: &str = r"<(.|\n)*?>";

/// Returns the compiled, cached [`STRIP_HTML_PATTERN`] regex.
fn strip_html_regex() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| Regex::new(STRIP_HTML_PATTERN).expect("STRIP_HTML_PATTERN is a valid regex"))
}

/// Strips HTML tags from `html_string` and trims the result.
///
/// Port of `BaseExtensions.StripHtml`.
#[must_use]
pub fn strip_html(html_string: &str) -> String {
    strip_html_regex()
        .replace_all(html_string, "")
        .trim()
        .to_owned()
}

/// The MD5 digest of raw bytes, as .NET's `MD5.HashData(bytes)` returns it.
/// Change detection only, never security (MD5 is broken).
#[must_use]
pub fn md5_digest(bytes: &[u8]) -> [u8; 16] {
    use md5::Digest as _;
    md5::Md5::digest(bytes).into()
}

/// Lowercase hex MD5 of raw bytes — the checksum format Jellyfin plugin
/// repository manifests use. Integrity only, NOT authenticity: transport
/// security (HTTPS) is the trust root for downloads.
#[must_use]
pub fn md5_hex(bytes: &[u8]) -> String {
    let digest = md5_digest(bytes);
    let mut out = String::with_capacity(32);
    for b in digest {
        use std::fmt::Write as _;
        let _ = write!(out, "{b:02x}");
    }
    out
}

/// Lowercase hex SHA1 of raw bytes: `Convert.ToHexStringLower(SHA1.HashData(bytes))`,
/// the password form Schedules Direct requires (`LiveTvController.AddListingProvider`'s
/// `pw`, `SchedulesDirect.GetTokenInternal`).
#[must_use]
pub fn sha1_hex(bytes: &[u8]) -> String {
    use sha1::Digest as _;
    let digest = sha1::Sha1::digest(bytes);
    let mut out = String::with_capacity(40);
    for b in digest {
        use std::fmt::Write as _;
        let _ = write!(out, "{b:02x}");
    }
    out
}

/// Computes the MD5 of `str`'s UTF-16LE bytes as a [`Uuid`].
///
/// Port of `BaseExtensions.GetMD5`: MD5 over `Encoding.Unicode.GetBytes(str)`
/// (little-endian UTF-16) wrapped in a .NET `Guid`. The 16 digest bytes are
/// laid out the way `new Guid(byte[])` reads them — the first three fields are
/// little-endian, the last eight bytes are in order.
#[must_use]
pub fn get_md5(str: &str) -> Uuid {
    // At most two bytes per UTF-8 byte: a unit for each of 1 to 3 bytes, two
    // for 4.
    let mut utf16le = Vec::with_capacity(str.len() * 2);
    for unit in str.encode_utf16() {
        utf16le.extend_from_slice(&unit.to_le_bytes());
    }
    let digest = md5_digest(&utf16le);

    // .NET Guid(byte[16]): fields Data1 (u32) and Data2/Data3 (u16) are stored
    // little-endian, so reversing those groups recovers the big-endian order
    // `Uuid::from_bytes` expects.
    let bytes = [
        digest[3], digest[2], digest[1], digest[0], // Data1 (LE -> BE)
        digest[5], digest[4], // Data2 (LE -> BE)
        digest[7], digest[6], // Data3 (LE -> BE)
        digest[8], digest[9], digest[10], digest[11], digest[12], digest[13], digest[14],
        digest[15],
    ];
    Uuid::from_bytes(bytes)
}

#[cfg(test)]
mod get_md5_tests {
    /// The .NET `Guid` of the MD5 of each string's UTF-16LE bytes, from
    /// Python (`uuid.UUID(bytes_le=hashlib.md5(s.encode("utf-16-le")).digest())`):
    /// ASCII, Latin, CJK, a character outside the BMP (a surrogate pair), and
    /// 27, 28 and 32 characters (54, 56 and 64 bytes, either side of where the
    /// padding needs a second block).
    #[test]
    fn hashes_the_utf16le_bytes_into_a_dotnet_guid() {
        for (input, guid) in [
            ("", "d98c1dd4-008f-04b2-e980-0998ecf8427e"),
            ("abc", "cf7314ce-c680-fdb3-a8e3-dfc006adc315"),
            (
                "/media/movies/Amélie (2001)/poster.jpg638703456000000000",
                "ac08880a-d4a6-3558-9e6f-8fb354d5002d",
            ),
            ("日本語のタイトル", "7f0599d2-79a4-3ce4-f86c-bf27d3c7e299"),
            ("emoji 🎬 test", "9d070228-6c35-f260-50ba-15ac4a5e26ff"),
            (&"x".repeat(27), "724a3432-d014-02b2-7ab9-ab2979fba284"),
            (&"x".repeat(28), "bff3cae3-b418-23b4-f6da-451e7ea19c47"),
            (&"x".repeat(32), "d0711866-51dd-8bcf-2009-37eb65241f18"),
        ] {
            assert_eq!(super::get_md5(input).to_string(), guid, "{input:?}");
        }
    }
}

#[cfg(test)]
mod md5_hex_tests {
    #[test]
    fn matches_rfc1321_vectors() {
        assert_eq!(super::md5_hex(b""), "d41d8cd98f00b204e9800998ecf8427e");
        assert_eq!(super::md5_hex(b"abc"), "900150983cd24fb0d6963f7d28e17f72");
        assert_eq!(
            super::md5_hex(b"message digest"),
            "f96b697d7cb7938d525a2f31aaf161d0"
        );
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
            assert_eq!(super::md5_hex(&vec![b'a'; len]), digest, "{len} bytes");
        }
    }

    #[test]
    fn md5_digest_is_the_raw_rfc1321_digest() {
        assert_eq!(
            super::md5_digest(b"abc"),
            [
                0x90, 0x01, 0x50, 0x98, 0x3c, 0xd2, 0x4f, 0xb0, 0xd6, 0x96, 0x3f, 0x7d, 0x28, 0xe1,
                0x7f, 0x72
            ]
        );
    }

    #[test]
    fn sha1_hex_matches_fips_180_vectors_in_lowercase() {
        assert_eq!(
            super::sha1_hex(b""),
            "da39a3ee5e6b4b0d3255bfef95601890afd80709"
        );
        assert_eq!(
            super::sha1_hex(b"abc"),
            "a9993e364706816aba3e25717850c26c9cd0d89d"
        );
    }
}
