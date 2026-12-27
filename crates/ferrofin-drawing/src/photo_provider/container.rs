//! The EXIF block of a WebP and an AVIF, the two containers of
//! [`EXIF_INCLUDE_EXTENSIONS`](super::EXIF_INCLUDE_EXTENSIONS) TagLib# has no
//! reader for (gl-1614).
//!
//! Each reader gives `None` for a file that is not its container or is broken,
//! which leaves the photo alone. The files are untrusted: every length is held
//! to what is left of the file or the box around it before a byte of it is
//! read, everything else is seeked past, and nothing over [`TEXT_LIMIT`] is
//! loaded, a longer block or box counting as broken.

use std::io::{BufReader, Read, Seek, SeekFrom};

use super::comment::TEXT_LIMIT;

/// A WebP or an AVIF that reads.
pub(super) struct Container {
    /// Its EXIF block, `None` when it holds none.
    pub(super) exif: Option<Vec<u8>>,
}

/// Reads the WebP `reader` is at the start of, a file of `len` bytes. Its block
/// is the data of its first `EXIF` chunk, without the `Exif\0\0` some writers
/// put before it.
pub(super) fn webp<R: Read + Seek>(reader: &mut BufReader<R>, len: u64) -> Option<Container> {
    // "RIFF", the length of all that follows it, "WEBP", then the chunks.
    let mut head = [0; 12];
    reader.read_exact(&mut head).ok()?;
    let end = 8 + u64::from(u32::from_le_bytes([head[4], head[5], head[6], head[7]]));
    if !head.starts_with(b"RIFF") || !head.ends_with(b"WEBP") || end < 12 {
        return None;
    }
    let mut at: u64 = 12;
    while at < end {
        let mut chunk = [0; 8];
        reader.read_exact(&mut chunk).ok()?;
        let size = u32::from_le_bytes([chunk[4], chunk[5], chunk[6], chunk[7]]);
        at += 8 + u64::from(size);
        if at > end.min(len) {
            return None;
        }
        if chunk.starts_with(b"EXIF") {
            let mut block = read_bytes(reader, size.into())?;
            if block.starts_with(b"Exif\0\0") {
                block.drain(..6);
            }
            return Some(Container { exif: Some(block) });
        }
        // A chunk is padded to an even size.
        let padding = size % 2;
        reader
            .seek_relative(i64::from(size) + i64::from(padding))
            .ok()?;
        at += u64::from(padding);
    }
    Some(Container { exif: None })
}

/// Reads the AVIF (or HEIF) `reader` is at the start of, a file of `len` bytes
/// (ISO/IEC 14496-12 and 23008-12). Its block is the TIFF in its `Exif` item.
pub(super) fn avif<R: Read + Seek>(reader: &mut BufReader<R>, len: u64) -> Option<Container> {
    let mut at: u64 = 0;
    let mut heif = false;
    while at < len {
        let (kind, header, body) = box_header(reader, len - at)?;
        let start = at + header;
        at = start + body;
        match &kind {
            // The major brand and its version, then the compatible brands.
            b"ftyp" => {
                let brands = read_bytes(reader, body)?;
                let mut brands = brands.as_chunks::<4>().0.iter().skip(2);
                heif = brands.any(|brand| matches!(brand, b"mif1" | b"msf1"));
            }
            b"meta" if heif => return meta(reader, start, at, len),
            b"meta" => return None,
            _ => reader.seek_relative(i64::try_from(body).ok()?).ok()?,
        }
    }
    heif.then_some(Container { exif: None })
}

/// [`avif`] for the `meta` box whose body `reader` is at the start of, from
/// `at` to `end` in a file of `len` bytes.
fn meta<R: Read + Seek>(
    reader: &mut BufReader<R>,
    mut at: u64,
    end: u64,
    len: u64,
) -> Option<Container> {
    // The version, 0, and the flags.
    at += 4;
    if at > end || read_bytes(reader, 4)?[0] != 0 {
        return None;
    }
    let (mut item, mut iloc, mut idat) = (None, None, None);
    while at < end {
        let (kind, header, body) = box_header(reader, end - at)?;
        let start = at + header;
        at = start + body;
        match &kind {
            b"iinf" => exif_item(&read_bytes(reader, body)?, &mut item)?,
            b"iloc" => iloc = Some(read_bytes(reader, body)?),
            _ => {
                if kind == *b"idat" {
                    idat = Some((start, at));
                }
                reader.seek_relative(i64::try_from(body).ok()?).ok()?;
            }
        }
    }
    let Some(item) = item else {
        return Some(Container { exif: None });
    };
    let mut block = item_data(reader, &iloc?, item, idat, len)?;
    // The item starts with where the TIFF is in what follows.
    let tiff_at = usize::try_from(number(&mut block.as_slice(), 4)?).ok()?;
    let tiff_at = tiff_at.checked_add(4).filter(|at| *at <= block.len())?;
    block.drain(..tiff_at);
    Some(Container { exif: Some(block) })
}

/// Sets `item` to the id of the last `Exif` item the `iinf` box lists.
fn exif_item(mut iinf: &[u8], item: &mut Option<u64>) -> Option<()> {
    let count_size = if number(&mut iinf, 4)? >> 24 == 0 {
        2
    } else {
        4
    };
    for _ in 0..number(&mut iinf, count_size)? {
        let left = iinf.len() as u64;
        let (kind, _, body) = box_header(&mut iinf, left)?;
        let (mut entry, rest) = iinf.split_at_checked(usize::try_from(body).ok()?)?;
        iinf = rest;
        if kind == *b"infe" {
            // Versions 0 and 1, which name no item type, are not HEIF's.
            let id_size = match number(&mut entry, 4)? >> 24 {
                2 => 2,
                3 => 4,
                _ => return None,
            };
            let id = number(&mut entry, id_size)?;
            let _protection = number(&mut entry, 2)?;
            if entry.starts_with(b"Exif") {
                *item = Some(id);
            }
        }
    }
    Some(())
}

/// The bytes of `item`, whose extents the `iloc` box places in the file, of
/// `len` bytes, or in the `idat` box from `idat.0` to `idat.1`.
fn item_data<R: Read + Seek>(
    reader: &mut BufReader<R>,
    mut iloc: &[u8],
    item: u64,
    idat: Option<(u64, u64)>,
    len: u64,
) -> Option<Vec<u8>> {
    let version = number(&mut iloc, 4)? >> 24;
    let id_size = match version {
        0 | 1 => 2,
        2 => 4,
        _ => return None,
    };
    let (sizes, rest) = iloc.split_at_checked(2)?;
    iloc = rest;
    let offset_size = usize::from(sizes[0] >> 4);
    let length_size = usize::from(sizes[0] & 0xf);
    let base_size = usize::from(sizes[1] >> 4);
    let index_size = match version {
        0 => 0,
        _ => usize::from(sizes[1] & 0xf),
    };
    let sizes = [offset_size, length_size, base_size, index_size];
    if sizes.iter().any(|size| !matches!(size, 0 | 4 | 8)) {
        return None;
    }
    for _ in 0..number(&mut iloc, id_size)? {
        let id = number(&mut iloc, id_size)?;
        let method = match version {
            0 => 0,
            _ => number(&mut iloc, 2)? & 0xf,
        };
        let other_file = number(&mut iloc, 2)? != 0;
        let base = number(&mut iloc, base_size)?;
        let count = usize::try_from(number(&mut iloc, 2)?).ok()?;
        let size = count * (index_size + offset_size + length_size);
        let (mut extents, rest) = iloc.split_at_checked(size)?;
        iloc = rest;
        if id != item {
            continue;
        }
        let (start, end) = match method {
            0 if !other_file => (0, len),
            1 => idat?,
            _ => return None,
        };
        let mut data = Vec::new();
        for _ in 0..count {
            let _index = number(&mut extents, index_size)?;
            let offset = number(&mut extents, offset_size)?;
            let length = number(&mut extents, length_size)?;
            let at = start.checked_add(base)?.checked_add(offset)?;
            let left = end.checked_sub(at)?;
            // No length is all there is.
            let length = if length == 0 { left } else { length };
            // Nor is an item longer than what holds it.
            let room = (end - start).min(TEXT_LIMIT as u64) - data.len() as u64;
            if length > left.min(room) {
                return None;
            }
            reader.seek(SeekFrom::Start(at)).ok()?;
            data.append(&mut read_bytes(reader, length)?);
        }
        return Some(data);
    }
    None
}

/// The type of the box `reader` is at the start of, with `left` bytes to the
/// end of what holds it, and the lengths of its header and its body.
fn box_header(reader: &mut impl Read, left: u64) -> Option<([u8; 4], u64, u64)> {
    let mut head = [0; 8];
    reader.read_exact(&mut head).ok()?;
    let [a, b, c, d, kind @ ..] = head;
    let (header, size) = match u32::from_be_bytes([a, b, c, d]) {
        // The rest of what holds it.
        0 => (8, left),
        1 => {
            let mut large = [0; 8];
            reader.read_exact(&mut large).ok()?;
            (16, u64::from_be_bytes(large))
        }
        size => (8, size.into()),
    };
    if size > left {
        return None;
    }
    Some((kind, header, size.checked_sub(header)?))
}

/// The next `size` bytes of `reader`, `None` over [`TEXT_LIMIT`].
fn read_bytes(reader: &mut impl Read, size: u64) -> Option<Vec<u8>> {
    if size > TEXT_LIMIT as u64 {
        return None;
    }
    let mut bytes = vec![0; usize::try_from(size).ok()?];
    reader.read_exact(&mut bytes).ok()?;
    Some(bytes)
}

/// The big-endian number in the next `size` bytes of `data`, 0 in none.
fn number(data: &mut &[u8], size: usize) -> Option<u64> {
    let (bytes, rest) = data.split_at_checked(size)?;
    *data = rest;
    Some(
        bytes
            .iter()
            .fold(0, |number, byte| (number << 8) | u64::from(*byte)),
    )
}

#[cfg(test)]
pub(super) mod tests {
    use super::super::tests::{camera_exif, streamed_tags};
    use super::super::{ExifTags, tags_from};
    use super::*;
    use std::io::Cursor;

    /// A WebP of `chunks`, each padded to an even size as RIFF asks.
    fn webp_of(chunks: &[(&[u8; 4], &[u8])]) -> Vec<u8> {
        let mut body = b"WEBP".to_vec();
        for (kind, data) in chunks {
            body.extend_from_slice(*kind);
            body.extend_from_slice(&u32::try_from(data.len()).unwrap().to_le_bytes());
            body.extend_from_slice(data);
            body.resize(body.len().next_multiple_of(2), 0);
        }
        // The RIFF size counts the "WEBP" form type and the chunks.
        let size = u32::try_from(body.len()).unwrap().to_le_bytes();
        [b"RIFF".as_slice(), &size, &body].concat()
    }

    /// A WebP holding `exif` in its `EXIF` chunk.
    pub(in crate::photo_provider) fn webp_with_exif(exif: &[u8]) -> Vec<u8> {
        webp_of(&[(b"EXIF", exif)])
    }

    /// A box of `kind` holding `parts`.
    fn boxed(kind: [u8; 4], parts: &[&[u8]]) -> Vec<u8> {
        let body = parts.concat();
        let size = u32::try_from(8 + body.len()).unwrap().to_be_bytes();
        [&size, &kind, body.as_slice()].concat()
    }

    /// The `iinf` box of `items`: the version of its `infe` box, its id as
    /// that version writes one, and its type.
    fn iinf(items: &[(u8, &[u8], &[u8; 4])]) -> Vec<u8> {
        let entries = items.iter().map(|&(version, id, kind)| {
            boxed(*b"infe", &[&[version, 0, 0, 0], id, &[0, 0], kind, &[0]])
        });
        let count = u16::try_from(items.len()).unwrap().to_be_bytes();
        boxed(
            *b"iinf",
            &[&[0; 4], &count, &entries.collect::<Vec<_>>().concat()],
        )
    }

    /// The file type box of an AVIF.
    fn ftyp() -> Vec<u8> {
        boxed(*b"ftyp", &[b"avif\0\0\0\0avifmif1miaf"])
    }

    /// An AVIF whose `meta` box holds `boxes(at)` and whose `mdat` box after it
    /// holds `data`, which is at `at` in the file.
    fn avif_of(boxes: impl Fn(u32) -> Vec<u8>, data: &[u8]) -> Vec<u8> {
        let meta = |at| boxed(*b"meta", &[&[0; 4], &boxes(at)]);
        let at = ftyp().len() + meta(0).len() + 8;
        let meta = meta(u32::try_from(at).unwrap());
        [ftyp(), meta, boxed(*b"mdat", &[data])].concat()
    }

    /// The data of an `Exif` item holding `tiff`, as most writers lay it out.
    fn exif_item_of(tiff: &[u8]) -> Vec<u8> {
        [b"\0\0\0\x06Exif\0\0".as_slice(), tiff].concat()
    }

    /// The `iinf` box of an image, item 1, and its EXIF, item 2.
    fn image_and_exif() -> Vec<u8> {
        iinf(&[(2, &[0, 1], b"av01"), (2, &[0, 2], b"Exif")])
    }

    /// A version 0 `iloc` box with item 1 of no extent and item 2 of `extents`.
    fn iloc(extents: &[(u32, u32)]) -> Vec<u8> {
        let count = u16::try_from(extents.len()).unwrap().to_be_bytes();
        let extents = extents
            .iter()
            .flat_map(|(offset, length)| [offset.to_be_bytes(), length.to_be_bytes()]);
        boxed(
            *b"iloc",
            &[
                b"\0\0\0\0\x44\0\0\x02\0\x01\0\0\0\0\0\x02\0\0",
                &count,
                &extents.collect::<Vec<_>>().concat(),
            ],
        )
    }

    /// An AVIF whose `Exif` item holds `tiff`.
    pub(in crate::photo_provider) fn avif_with_exif(tiff: &[u8]) -> Vec<u8> {
        let data = exif_item_of(tiff);
        let size = u32::try_from(data.len()).unwrap();
        avif_of(|at| [image_and_exif(), iloc(&[(at, size)])].concat(), &data)
    }

    /// An AVIF whose EXIF `item_data` finds through `iloc`, a whole `iloc` body,
    /// in an `idat` box of `idat`.
    fn avif_with_iloc(iloc: &[u8], idat: &[u8]) -> Vec<u8> {
        let boxes = [
            boxed(*b"iloc", &[iloc]),
            image_and_exif(),
            boxed(*b"idat", &[idat]),
        ];
        avif_of(|_| boxes.concat(), &[])
    }

    /// The tags kamadak-exif's own container reader finds, which read these
    /// files before this module did.
    fn crate_tags(file: &[u8]) -> Option<ExifTags> {
        match exif::Reader::new().read_from_container(&mut Cursor::new(file)) {
            Ok(exif) => Some(tags_from(&exif)),
            Err(exif::Error::NotFound(_)) => Some(ExifTags::default()),
            Err(_) => None,
        }
    }

    /// [`camera_exif`] as an `Exif` item's data, in an `idat` box after two
    /// bytes of something else.
    fn idat() -> Vec<u8> {
        [b"..".as_slice(), &exif_item_of(&camera_exif())].concat()
    }

    /// `idat`'s item 2 as a version 1 `iloc` lists it: method 1, with a base of
    /// 1 and an index, then `extents`.
    fn iloc_v1(extents: &[(u64, u32)]) -> Vec<u8> {
        let mut iloc = b"\x01\0\0\0\x84\x44\0\x01\0\x02\0\x01\0\0\0\0\0\x01".to_vec();
        iloc.extend_from_slice(&u16::try_from(extents.len()).unwrap().to_be_bytes());
        for (offset, length) in extents {
            iloc.extend_from_slice(&[0, 0, 0, 1]);
            iloc.extend_from_slice(&offset.to_be_bytes());
            iloc.extend_from_slice(&length.to_be_bytes());
        }
        iloc
    }

    /// An AVIF of 32-bit ids and counts, its data before its `meta` box in an
    /// `mdat` box with a 64-bit size, its EXIF in two extents.
    fn avif_with_long_ids() -> Vec<u8> {
        let data = exif_item_of(&camera_exif());
        let mdat = [
            b"\0\0\0\x01mdat".as_slice(),
            &(16 + data.len() as u64).to_be_bytes(),
            &data,
        ]
        .concat();
        let at = u32::try_from(ftyp().len() + 16).unwrap();
        let rest = u32::try_from(data.len()).unwrap() - 20;
        let mut iloc = b"\x02\0\0\0\x44\0\0\0\0\x01\0\x01\0\0\0\0\0\0\0\x02".to_vec();
        for number in [at, 20, at + 20, rest] {
            iloc.extend_from_slice(&number.to_be_bytes());
        }
        let item = boxed(*b"infe", &[b"\x03\0\0\0\0\x01\0\0\0\0Exif\0"]);
        let items = boxed(*b"iinf", &[b"\x01\0\0\0\0\0\0\x01", &item]);
        let meta = boxed(*b"meta", &[&[0; 4], &items, &boxed(*b"iloc", &[&iloc])]);
        [ftyp(), mdat, meta].concat()
    }

    /// An AVIF listing two `Exif` items, the first one empty.
    fn avif_with_two_exif_items() -> Vec<u8> {
        let data = exif_item_of(&camera_exif());
        let size = u32::try_from(data.len()).unwrap();
        let items = iinf(&[(2, &[0, 1], b"Exif"), (2, &[0, 2], b"Exif")]);
        avif_of(|at| [items.clone(), iloc(&[(at, size)])].concat(), &data)
    }

    /// An AVIF whose EXIF runs to the end of the file, as an extent without a
    /// length does.
    fn avif_with_exif_to_the_end() -> Vec<u8> {
        let data = exif_item_of(&camera_exif());
        avif_of(|at| [image_and_exif(), iloc(&[(at, 0)])].concat(), &data)
    }

    /// [`avif_with_iloc`] with the size of its last box and its `meta` box left
    /// out, as a box that runs to the end may have it.
    fn avif_with_open_boxes() -> Vec<u8> {
        let mut file = avif_with_iloc(&iloc_v1(&[(1, 0)]), &idat());
        file.truncate(file.len() - 8); // the empty mdat
        let meta = ftyp().len();
        file[meta..meta + 4].fill(0);
        let last = file.len() - idat().len() - 8;
        file[last..last + 4].fill(0);
        file
    }

    /// The files a camera or an editor may write.
    fn whole_files() -> Vec<Vec<u8>> {
        let exif = camera_exif();
        let odd = [exif.as_slice(), &[0]].concat();
        let idat = idat();
        let rest = u32::try_from(idat.len() - 32).unwrap();
        vec![
            webp_with_exif(&exif),
            webp_of(&[
                (b"VP8X", &[8; 10]),
                (b"ICCP", b"odd"),
                (b"VP8 ", &[1; 30]),
                (b"EXIF", &exif),
                (b"XMP ", b"<x/>"),
            ]),
            webp_of(&[(b"EXIF", &exif), (b"EXIF", b"another")]),
            webp_of(&[(b"EXIF", &odd), (b"XMP ", b"<x/>")]),
            avif_with_exif(&exif),
            avif_with_iloc(&iloc_v1(&[(1, 30), (31, rest)]), &idat),
            avif_with_long_ids(),
            avif_with_two_exif_items(),
            avif_with_exif_to_the_end(),
            avif_with_open_boxes(),
        ]
    }

    #[test]
    fn a_whole_file_gives_the_fields_it_always_gave() {
        for (n, file) in whole_files().iter().enumerate() {
            let tags = streamed_tags(file).0.expect("opened");
            assert_eq!(tags.exif.camera_make.as_deref(), Some("ACME"), "file {n}");
            assert_eq!(tags.comment.as_deref(), Some("caption"), "file {n}");
            assert_eq!(Some(tags), crate_tags(file), "file {n}");
        }
    }

    #[test]
    fn a_webps_exif_may_start_with_the_jpeg_segments_header() {
        let exif = camera_exif();
        let prefixed = webp_with_exif(&[b"Exif\0\0".as_slice(), &exif].concat());
        assert_eq!(streamed_tags(&prefixed), {
            let (tags, read) = streamed_tags(&webp_with_exif(&exif));
            (tags, read + 6)
        });
    }

    #[rstest::rstest]
    #[case::webp(webp_of(&[(b"VP8 ", &[1; 30])]))]
    #[case::webp_with_exif_past_its_end({
        let mut webp = webp_of(&[(b"VP8 ", &[1; 30])]);
        webp.extend_from_slice(b"EXIF\x02\0\0\0II");
        webp
    })]
    #[case::avif(avif_of(|_| iinf(&[(2, &[0, 1], b"av01")]), &[]))]
    #[case::avif_without_a_meta_box(ftyp())]
    fn a_file_without_exif_gives_no_fields(#[case] file: Vec<u8>) {
        assert_eq!(streamed_tags(&file).0, Some(ExifTags::default()));
        assert_eq!(crate_tags(&file), Some(ExifTags::default()));
    }

    #[rstest::rstest]
    #[case::not_a_webp(b"RIFF\x04\0\0\0WAVE".to_vec())]
    #[case::a_webp_smaller_than_its_header(b"RIFF\x03\0\0\0WEBP".to_vec())]
    #[case::a_chunk_past_the_riff_end(b"RIFF\x0e\0\0\0WEBPVP8 \x03\0\0\0abc".to_vec())]
    #[case::a_chunk_of_the_largest_size(b"RIFF\xff\xff\xff\xffWEBPEXIF\xff\xff\xff\xffII".to_vec())]
    #[case::an_empty_exif_chunk(webp_with_exif(&[]))]
    #[case::no_heif_brand([boxed(*b"ftyp", &[b"mp42\0\0\0\0isom"]), boxed(*b"meta", &[&[0; 4]])].concat())]
    #[case::a_meta_box_first(avif_with_exif(&camera_exif())[ftyp().len()..].to_vec())]
    #[case::a_meta_box_of_version_1([ftyp(), boxed(*b"meta", &[&[1, 0, 0, 0]])].concat())]
    #[case::a_meta_box_too_small([ftyp(), boxed(*b"meta", &[&[0; 3]])].concat())]
    #[case::a_box_smaller_than_its_header([ftyp(), b"\0\0\0\x07free".to_vec()].concat())]
    #[case::a_box_of_the_largest_size(
        [ftyp(), b"\0\0\0\x01meta\xff\xff\xff\xff\xff\xff\xff\xff".to_vec()].concat()
    )]
    #[case::an_item_of_version_1(avif_of(|_| iinf(&[(1, &[0, 2], b"Exif")]), &[]))]
    #[case::more_items_than_listed({
        let mut items = image_and_exif();
        items[13] = 3;
        avif_of(|_| items.clone(), &[])
    })]
    #[case::no_iloc(avif_of(|_| image_and_exif(), &[]))]
    #[case::an_iloc_without_the_item(avif_with_iloc(b"\0\0\0\0\x44\0\0\0", &idat()))]
    #[case::an_iloc_of_version_3(avif_with_iloc(b"\x03\0\0\0\x44\0\0\0", &idat()))]
    #[case::an_iloc_cut_short(avif_with_iloc(&iloc_v1(&[(1, 0)])[..30], &idat()))]
    #[case::no_extent(avif_with_iloc(&iloc_v1(&[]), &idat()))]
    #[case::an_extent_past_the_end(avif_with_iloc(&iloc_v1(&[(1, 4000)]), &idat()))]
    #[case::an_offset_past_the_end(avif_with_iloc(&iloc_v1(&[(4000, 0)]), &idat()))]
    #[case::the_largest_length(
        avif_with_iloc(&[b"\0\0\0\0\x08\0\0\x01\0\x02\0\0\0\x02".as_slice(), &10_u64.to_be_bytes(), &[0xff; 8]].concat(), &idat())
    )]
    #[case::the_largest_offset(avif_with_iloc(&iloc_v1(&[(u64::MAX, 1)]), &idat()))]
    #[case::an_item_in_another_file(
        avif_with_iloc(b"\0\0\0\0\x44\0\0\x01\0\x02\0\x01\0\x01\0\0\0\0\0\0\0\0", &idat())
    )]
    #[case::an_item_made_of_items({
        let mut iloc = iloc_v1(&[(1, 0)]);
        iloc[11] = 2;
        avif_with_iloc(&iloc, &idat())
    })]
    #[case::a_tiff_past_the_item(avif_with_iloc(&iloc_v1(&[(1, 0)]), b"..\0\0\0\x09II\x2a\0\0\0\0\0"))]
    #[case::a_tiff_at_the_largest_offset(avif_with_iloc(&iloc_v1(&[(1, 0)]), b"..\xff\xff\xff\xffII"))]
    fn a_broken_file_is_left_alone(#[case] file: Vec<u8>) {
        assert_eq!(streamed_tags(&file).0, None);
        assert_eq!(crate_tags(&file), None);
    }

    /// No cut makes a value up: the fields are the whole file's, or none.
    #[test]
    fn a_file_cut_short_gives_the_whole_ones_fields_or_none() {
        for (n, file) in whole_files().iter().enumerate() {
            let whole = streamed_tags(file).0.expect("opened");
            for end in 0..file.len() {
                let tags = streamed_tags(&file[..end]).0.unwrap_or_default();
                assert!(
                    tags == ExifTags::default() || tags == whole,
                    "file {n} cut at {end}: {tags:?}"
                );
            }
        }
    }

    /// Every length, count, offset and type of a file, changed one byte at a
    /// time: whatever it says, the read ends, having read little.
    #[test]
    fn a_changed_byte_never_reads_far() {
        for (n, file) in whole_files().into_iter().enumerate() {
            for at in 0..file.len() {
                for value in [0, 1, 0x7f, 0x80, 0xff] {
                    let mut changed = file.clone();
                    changed[at] = value;
                    let (_, read) = streamed_tags(&changed);
                    // A buffer fill for each of the two extents, and the file's.
                    assert!(
                        read <= 4 * file.len(),
                        "file {n}, byte {at} = {value}: {read}"
                    );
                }
            }
        }
    }

    /// Nothing over the limit, or over what holds it, is loaded, whether one
    /// chunk, one box or the extents of an item add up to it.
    #[rstest::rstest]
    #[case::a_chunk(webp_with_exif(&vec![0; TEXT_LIMIT + 1]), 0)]
    #[case::a_box(avif_with_iloc(&vec![0; TEXT_LIMIT + 1], &[]), 0)]
    #[case::extents(
        avif_of(
            |at| [image_and_exif(), iloc(&[(at, 9 << 20), (at, 9 << 20)])].concat(),
            &vec![0; 18 << 20],
        ),
        9 << 20
    )]
    #[case::extents_longer_than_the_file(
        avif_with_iloc(b"\0\0\0\0\0\0\0\x01\0\x02\0\0\xff\xff", &idat()),
        1024
    )]
    fn a_block_over_the_limit_is_not_loaded(#[case] file: Vec<u8>, #[case] loaded: usize) {
        let (tags, read) = streamed_tags(&file);
        assert_eq!(tags, None);
        assert!(read <= loaded + 3 * 8192, "read {read} of {}", file.len());
    }
}
