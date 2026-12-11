//! Taking the location out of a picture before it's uploaded.
//!
//! A phone writes where a photo was taken into the file, in up to four places
//! (the EXIF GPS tags, XMP, IPTC, and whatever the maker keeps in its own
//! notes), and everyone who can download the picture can read it. So this
//! doesn't hunt for coordinates: it keeps what a picture needs to look right
//! and drops every other piece of metadata, the date and camera with it. What
//! stays is the colour profile and, from EXIF, the orientation and colour
//! space. The compressed picture itself is copied as it is, never re-encoded.
//!
//! JPEG, PNG, WebP and HEIC/AVIF are covered. Anything else comes back
//! untouched: notably TIFF, GIF, camera raw files, and video.

use crate::error::{Error, Result};

/// `bytes` without the metadata that can say where a picture was taken.
///
/// Goes by what the file holds, not its name, so it's safe to hand it any
/// file. Every path that uploads a picture must pass through here. It only
/// fails on a HEIC/AVIF whose metadata can't be found to be removed: better
/// not sent than sent with a location in it.
pub fn strip_location(bytes: Vec<u8>) -> Result<Vec<u8>> {
    if bytes.starts_with(&[0xFF, 0xD8, 0xFF]) {
        Ok(jpeg(&bytes))
    } else if bytes.starts_with(PNG_SIGNATURE) {
        Ok(png(&bytes))
    } else if bytes.starts_with(b"RIFF") && bytes.get(8..12) == Some(b"WEBP") {
        Ok(webp(&bytes))
    } else if is_heif(&bytes) {
        heif(bytes).ok_or_else(|| Error::Other("couldn't remove the location from that picture".into()))
    } else {
        Ok(bytes)
    }
}

// ---------------------------------------------------------------------------
// EXIF
// ---------------------------------------------------------------------------

const EXIF_HEADER: &[u8] = b"Exif\0\0";
const ORIENTATION: u16 = 0x0112;
const EXIF_IFD: u16 = 0x8769;
const COLOR_SPACE: u16 = 0xA001;
const INTEROP_IFD: u16 = 0xA005;
const INTEROP_INDEX: u16 = 0x0001;

const ASCII: u16 = 2;
const SHORT: u16 = 3;
const LONG: u16 = 4;

/// The EXIF that changes how a picture is drawn.
#[derive(Debug, Default, PartialEq)]
struct Exif {
    orientation: Option<u16>,
    color_space: Option<u16>,
    /// `R98` or `R03`: how a camera marks Adobe RGB when it embeds no profile.
    interop: Option<[u8; 4]>,
}

impl Exif {
    /// Read from a TIFF block, with or without the `Exif\0\0` before it.
    /// Whatever can't be read is left out.
    fn read(block: &[u8]) -> Exif {
        let tiff = block.strip_prefix(EXIF_HEADER).unwrap_or(block);
        let big = match tiff.get(..4) {
            Some(b"MM\0*") => true,
            Some(b"II*\0") => false,
            _ => return Exif::default(),
        };
        let short = |b: [u8; 2]| if big { u16::from_be_bytes(b) } else { u16::from_le_bytes(b) };
        let long = |b: [u8; 4]| if big { u32::from_be_bytes(b) } else { u32::from_le_bytes(b) };
        let find = |ifd: u32, tag: u16, kind: u16| -> Option<[u8; 4]> {
            let ifd = tiff.get(ifd as usize..)?;
            let count = short(*ifd.first_chunk()?) as usize;
            let entry = ifd[2..].as_chunks::<12>().0.iter().take(count).find(|e| short([e[0], e[1]]) == tag && short([e[2], e[3]]) == kind)?;
            entry.last_chunk().copied()
        };
        let find_short = |ifd, tag| find(ifd, tag, SHORT).map(|v| short([v[0], v[1]]));

        let Some(first) = tiff.get(4..8).and_then(|b| b.first_chunk()).map(|b| long(*b)) else { return Exif::default() };
        let exif = find(first, EXIF_IFD, LONG).map(long);
        let interop = exif.and_then(|ifd| find(ifd, INTEROP_IFD, LONG)).map(long);
        Exif {
            orientation: find_short(first, ORIENTATION).filter(|o| (1..=8).contains(o)),
            color_space: exif.and_then(|ifd| find_short(ifd, COLOR_SPACE)),
            interop: interop.and_then(|ifd| find(ifd, INTEROP_INDEX, ASCII)).filter(|v| matches!(v, b"R98\0" | b"R03\0")),
        }
    }

    /// A TIFF block holding these and nothing else; `None` with nothing to say.
    fn write(&self) -> Option<Vec<u8>> {
        fn short(v: u16) -> [u8; 4] {
            let [a, b] = v.to_be_bytes();
            [a, b, 0, 0]
        }
        fn append(tiff: &mut Vec<u8>, entries: &[(u16, u16, u32, [u8; 4])]) {
            tiff.extend((entries.len() as u16).to_be_bytes());
            for (tag, kind, count, value) in entries {
                tiff.extend(tag.to_be_bytes());
                tiff.extend(kind.to_be_bytes());
                tiff.extend(count.to_be_bytes());
                tiff.extend(value);
            }
            tiff.extend([0; 4]); // no further IFD
        }
        if *self == Exif::default() {
            return None;
        }
        // Each IFD points at the one written right after it.
        let after = |start: usize, entries: usize| ((start + 2 + 12 * entries + 4) as u32).to_be_bytes();

        let mut tiff = b"MM\0*\0\0\0\x08".to_vec();
        let mut entries: Vec<_> = self.orientation.map(|o| (ORIENTATION, SHORT, 1, short(o))).into_iter().collect();
        let nested = self.color_space.is_some() || self.interop.is_some();
        if nested {
            entries.push((EXIF_IFD, LONG, 1, after(tiff.len(), entries.len() + 1)));
        }
        append(&mut tiff, &entries);
        if nested {
            let mut entries: Vec<_> = self.color_space.map(|c| (COLOR_SPACE, SHORT, 1, short(c))).into_iter().collect();
            if self.interop.is_some() {
                entries.push((INTEROP_IFD, LONG, 1, after(tiff.len(), entries.len() + 1)));
            }
            append(&mut tiff, &entries);
        }
        if let Some(index) = self.interop {
            append(&mut tiff, &[(INTEROP_INDEX, ASCII, 4, index)]);
        }
        Some(tiff)
    }
}

// ---------------------------------------------------------------------------
// JPEG
// ---------------------------------------------------------------------------

/// Copies the segments that make up the picture. Everything after its end
/// goes too: that's where phones put a motion photo's video and an HDR
/// picture's gain map, each with metadata of its own.
fn jpeg(bytes: &[u8]) -> Vec<u8> {
    let mut out = Vec::with_capacity(bytes.len());
    out.extend([0xFF, 0xD8]);
    let mut exif_done = false;
    let mut at = 2;
    while let Some(skipped) = bytes[at..].iter().position(|b| *b == 0xFF) {
        at += skipped;
        // Any number of 0xFF may pad the gap before a marker.
        let Some(fill) = bytes[at..].iter().position(|b| *b != 0xFF) else { break };
        let marker = bytes[at + fill];
        at += fill + 1;
        match marker {
            0xD9 => {
                out.extend([0xFF, 0xD9]);
                break;
            }
            // These stand alone, and mean nothing outside a scan.
            0x00 | 0x01 | 0xD0..=0xD8 => continue,
            _ => {}
        }
        let Some(length) = bytes.get(at..at + 2).map(|l| u16::from_be_bytes([l[0], l[1]]) as usize) else { break };
        let Some(body) = bytes.get(at + 2..at + length) else { break };
        let keep = match marker {
            0xE0 => body.starts_with(b"JFIF\0"),
            0xE2 => body.starts_with(b"ICC_PROFILE\0"),
            // Says whether the colours are RGB, YCbCr or CMYK.
            0xEE => body.starts_with(b"Adobe"),
            0xC0..=0xCF | 0xDA..=0xDF => true,
            _ => false,
        };
        if keep {
            out.extend([0xFF, marker]);
            out.extend(&bytes[at..at + length]);
        } else if marker == 0xE1 && body.starts_with(EXIF_HEADER) && !exif_done {
            exif_done = true;
            if let Some(tiff) = Exif::read(body).write() {
                out.extend([0xFF, 0xE1]);
                out.extend(((2 + EXIF_HEADER.len() + tiff.len()) as u16).to_be_bytes());
                out.extend(EXIF_HEADER);
                out.extend(tiff);
            }
        }
        at += length;
        if marker == 0xDA {
            let end = scan_end(bytes, at);
            out.extend(&bytes[at..end]);
            at = end;
        }
    }
    out
}

/// Where the compressed data starting at `from` stops: at the next real
/// marker, not an escaped 0xFF or a restart marker, or the end of the file.
fn scan_end(bytes: &[u8], from: usize) -> usize {
    let mut at = from;
    while let Some(skipped) = bytes[at..].iter().position(|b| *b == 0xFF) {
        at += skipped;
        match bytes.get(at + 1) {
            Some(0xC0..=0xCF | 0xD9..=0xEF | 0xFE) => return at,
            _ => at += 1,
        }
    }
    bytes.len()
}

// ---------------------------------------------------------------------------
// PNG
// ---------------------------------------------------------------------------

const PNG_SIGNATURE: &[u8] = b"\x89PNG\r\n\x1a\n";

/// Copies the chunks that say how the picture looks, animation included; the
/// text chunks (XMP is one) and anything unknown stay behind.
fn png(bytes: &[u8]) -> Vec<u8> {
    let mut out = Vec::with_capacity(bytes.len());
    out.extend(PNG_SIGNATURE);
    let mut rest = &bytes[PNG_SIGNATURE.len()..];
    while let Some((length, after)) = rest.split_first_chunk::<4>() {
        let Some(kind) = after.first_chunk::<4>() else { break };
        // The length leaves out itself, the type and the checksum. A chunk cut
        // short is copied as far as it goes: half a picture still shows.
        let size = (u32::from_be_bytes(*length) as usize).saturating_add(12).min(rest.len());
        let (chunk, next) = rest.split_at(size);
        rest = next;
        match kind {
            b"IHDR" | b"PLTE" | b"IDAT" | b"IEND" | b"CgBI" | b"tRNS" | b"gAMA" | b"cHRM" | b"sRGB" | b"iCCP" | b"cICP" | b"mDCV" | b"mDCv"
            | b"cLLI" | b"cLLi" | b"sBIT" | b"bKGD" | b"hIST" | b"pHYs" | b"sPLT" | b"acTL" | b"fcTL" | b"fdAT" => out.extend(chunk),
            b"eXIf" => {
                if let Some(tiff) = Exif::read(&chunk[8..]).write() {
                    out.extend((tiff.len() as u32).to_be_bytes());
                    let start = out.len();
                    out.extend(b"eXIf");
                    out.extend(tiff);
                    let sum = crc32(&out[start..]);
                    out.extend(sum.to_be_bytes());
                }
            }
            _ => {}
        }
        if kind == b"IEND" {
            break;
        }
    }
    out
}

/// The checksum PNG ends a chunk with.
fn crc32(bytes: &[u8]) -> u32 {
    !bytes.iter().fold(!0, |crc: u32, byte| {
        (0..8).fold(crc ^ u32::from(*byte), |crc, _| if crc & 1 == 1 { (crc >> 1) ^ 0xEDB8_8320 } else { crc >> 1 })
    })
}

// ---------------------------------------------------------------------------
// WebP
// ---------------------------------------------------------------------------

fn webp(bytes: &[u8]) -> Vec<u8> {
    const HAS_XMP: u8 = 0x04;
    const HAS_EXIF: u8 = 0x08;

    let mut out = Vec::with_capacity(bytes.len());
    out.extend(&bytes[..12]);
    let mut flags_at = None;
    let mut rest = &bytes[12..];
    while let Some((kind, after)) = rest.split_first_chunk::<4>() {
        let Some(length) = after.first_chunk::<4>().map(|l| u32::from_le_bytes(*l) as usize) else { break };
        // Chunks are padded to an even length, which the length leaves out.
        let size = length.saturating_add(8 + length % 2).min(rest.len());
        let (chunk, next) = rest.split_at(size);
        rest = next;
        match kind {
            b"VP8X" if size > 8 => {
                flags_at = Some(out.len() + 8);
                out.extend(chunk);
                out[flags_at.unwrap_or_default()] &= !(HAS_XMP | HAS_EXIF);
            }
            b"VP8 " | b"VP8L" | b"ALPH" | b"ANIM" | b"ANMF" | b"ICCP" => out.extend(chunk),
            b"EXIF" => {
                if let (Some(tiff), Some(flags)) = (Exif::read(&chunk[8..]).write(), flags_at) {
                    out[flags] |= HAS_EXIF;
                    out.extend(b"EXIF");
                    // Always even: nothing in it has an odd length.
                    out.extend((tiff.len() as u32).to_le_bytes());
                    out.extend(tiff);
                }
            }
            _ => {}
        }
    }
    let size = (out.len() - 8) as u32;
    out[4..8].copy_from_slice(&size.to_le_bytes());
    out
}

// ---------------------------------------------------------------------------
// HEIC and AVIF
// ---------------------------------------------------------------------------

/// Reads numbers off the front of a box.
struct Reader<'a>(&'a [u8]);

impl Reader<'_> {
    /// A big-endian number of `size` bytes; some fields are 0 bytes wide.
    fn number(&mut self, size: usize) -> Option<u64> {
        let (head, rest) = self.0.split_at_checked(size)?;
        self.0 = rest;
        (size <= 8).then(|| head.iter().fold(0, |n, b| n << 8 | u64::from(*b)))
    }
}

/// One box of the file: its type, and where in the file its header starts
/// and its contents lie.
struct Boxed {
    kind: [u8; 4],
    start: usize,
    contents: std::ops::Range<usize>,
}

/// The boxes filling `range`, up to the first that isn't one.
fn boxes(bytes: &[u8], range: std::ops::Range<usize>) -> Vec<Boxed> {
    let mut found = Vec::new();
    let mut start = range.start;
    while let Some(header) = bytes.get(start..range.end).and_then(|b| b.first_chunk::<8>()) {
        let kind = [header[4], header[5], header[6], header[7]];
        let (header_size, size) = match u32::from_be_bytes([header[0], header[1], header[2], header[3]]) {
            0 => (8, range.end - start),
            1 => match bytes.get(start + 8..range.end).and_then(|b| Reader(b).number(8)) {
                Some(size) => (16, usize::try_from(size).unwrap_or(usize::MAX)),
                None => break,
            },
            size => (8, size as usize),
        };
        let Some(end) = start.checked_add(size).filter(|end| size >= header_size && *end <= range.end) else { break };
        found.push(Boxed { kind, start, contents: start + header_size..end });
        start = end;
    }
    found
}

fn is_heif(bytes: &[u8]) -> bool {
    // The main brand, a version, then the others it's compatible with.
    boxes(bytes, 0..bytes.len().min(4096)).first().is_some_and(|b| {
        b.kind == *b"ftyp"
            && bytes[b.contents.clone()].as_chunks::<4>().0.iter().any(|brand| {
                matches!(brand, b"heic" | b"heix" | b"hevc" | b"hevx" | b"heim" | b"heis" | b"mif1" | b"mif2" | b"msf1" | b"avif" | b"avis")
            })
    })
}

/// Blanks the metadata where it lies. The file says where everything is by
/// its position, so nothing may move. `None` if it can't be made out.
fn heif(mut bytes: Vec<u8>) -> Option<Vec<u8>> {
    let top = boxes(&bytes, 0..bytes.len());
    let meta = top.iter().find(|b| b.kind == *b"meta")?;
    let inside = boxes(&bytes, meta.contents.start + 4..meta.contents.end);
    let contents = |kind: &[u8; 4]| inside.iter().find(|b| b.kind == *kind).map(|b| b.contents.clone());

    let mut blank = Vec::new();
    if let Some(items) = contents(b"iinf") {
        let mut about = Reader(&bytes[items.clone()]);
        let version = about.number(4)? >> 24;
        let first = items.start + if version == 0 { 6 } else { 8 };
        let mut unwanted = Vec::new();
        for item in boxes(&bytes, first..items.end).iter().filter(|b| b.kind == *b"infe") {
            let mut r = Reader(&bytes[item.contents.clone()]);
            let id = match r.number(4)? >> 24 {
                2 => r.number(2)?,
                3 => r.number(4)?,
                // Too old to have a type, so never EXIF or XMP.
                _ => continue,
            };
            r.number(2)?;
            match r.0.first_chunk()? {
                b"Exif" => unwanted.push((id, true)),
                // XMP, the one thing kept as a `mime` item in practice.
                b"mime" => unwanted.push((id, false)),
                _ => {}
            }
        }
        if !unwanted.is_empty() {
            let places = item_places(&bytes[contents(b"iloc")?], contents(b"idat"), bytes.len())?;
            for (id, exif) in unwanted {
                blank.push((places.iter().find(|(item, _)| *item == id)?.1.clone()?, exif));
            }
        }
    }

    for (places, exif) in blank {
        let mut filler = Vec::new();
        if exif {
            let old: Vec<u8> = places.iter().flat_map(|p| &bytes[p.clone()]).copied().collect();
            // A length to skip, then the TIFF block.
            let tiff = Reader(&old).number(4).and_then(|skip| old.get(4usize.checked_add(skip as usize)?..)).unwrap_or_default();
            // The item has to stay, so it says "upright" when it said nothing.
            let kept = Exif { orientation: Some(1), ..Exif::default() };
            filler = Some(Exif::read(tiff)).filter(|e| *e != Exif::default()).unwrap_or(kept).write()?;
            filler.splice(0..0, [0; 4]);
            if filler.len() > old.len() {
                filler.clear();
            }
        }
        let mut filler = filler.into_iter();
        for place in places {
            bytes[place].fill_with(|| filler.next().unwrap_or(if exif { 0 } else { b' ' }));
        }
    }

    // Other boxes beside the picture are the maker's own: a motion photo's
    // video, for one.
    for b in &top {
        if !matches!(&b.kind, b"ftyp" | b"meta" | b"mdat" | b"moov" | b"moof" | b"mfra" | b"sidx" | b"styp" | b"free" | b"skip") {
            bytes[b.start + 4..b.start + 8].copy_from_slice(b"free");
            bytes[b.contents.clone()].fill(0);
        }
    }
    // Nor does anything that isn't a box belong at the end.
    bytes.truncate(top.last()?.contents.end);
    Some(bytes)
}

type Places = Vec<std::ops::Range<usize>>;

/// Where each item's data lies in the file, by item id, from the `iloc` box.
/// An item kept somewhere we can't reach has `None`.
fn item_places(iloc: &[u8], idat: Option<std::ops::Range<usize>>, file_size: usize) -> Option<Vec<(u64, Option<Places>)>> {
    let mut r = Reader(iloc);
    let version = r.number(4)? >> 24;
    let sizes = r.number(2)? as usize;
    let (offset_size, length_size, base_size) = (sizes >> 12, sizes >> 8 & 15, sizes >> 4 & 15);
    let index_size = if version == 0 { 0 } else { sizes & 15 };
    let id_size = if version < 2 { 2 } else { 4 };

    let mut items = Vec::new();
    for _ in 0..r.number(id_size)? {
        let id = r.number(id_size)?;
        let method = if version == 0 { 0 } else { r.number(2)? & 15 };
        let elsewhere = r.number(2)? != 0;
        let base = r.number(base_size)?;
        let within = match method {
            0 => Some(0..file_size),
            1 => idat.clone(),
            _ => None,
        }
        .filter(|_| !elsewhere);
        let mut places = Some(Vec::new());
        for _ in 0..r.number(2)? {
            r.number(index_size)?;
            let (offset, length) = (r.number(offset_size)?, r.number(length_size)?);
            let place = within.as_ref().and_then(|within| {
                let start = within.start.checked_add(usize::try_from(base.checked_add(offset)?).ok()?)?;
                let end = start.checked_add(usize::try_from(length).ok()?)?;
                // No length means "all of it", which metadata never is.
                (length > 0 && end <= within.end).then_some(start..end)
            });
            match (place, &mut places) {
                (Some(place), Some(places)) => places.push(place),
                _ => places = None,
            }
        }
        items.push((id, places));
    }
    Some(items)
}

#[cfg(test)]
mod tests {
    use image::{DynamicImage, ImageDecoder, ImageEncoder, RgbImage, metadata::Orientation};

    use super::*;

    /// 54° 41′ 13″ north, as EXIF stores it.
    const LATITUDE: [u8; 24] = [0, 0, 0, 54, 0, 0, 0, 1, 0, 0, 0, 41, 0, 0, 0, 1, 0, 0, 0, 13, 0, 0, 0, 1];
    const XMP: &[u8] = br#"<x:xmpmeta xmlns:x="adobe:ns:meta/"><exif:GPSLatitude>54,41.2N</exif:GPSLatitude></x:xmpmeta>"#;
    const PROFILE: &[u8] = b"not a real colour profile, but nobody looks";

    /// What a phone held sideways in Vilnius writes: orientation 6, and where.
    fn phone_exif() -> Vec<u8> {
        let mut tiff = b"MM\0*\0\0\0\x08".to_vec();
        tiff.extend(b"\0\x03"); // at 8
        tiff.extend(b"\x01\x12\0\x03\0\0\0\x01\0\x06\0\0"); // orientation: 6
        tiff.extend(b"\x87\x69\0\x04\0\0\0\x01\0\0\0\x32"); // EXIF, at 50
        tiff.extend(b"\x88\x25\0\x04\0\0\0\x01\0\0\0\x44"); // GPS, at 68
        tiff.extend([0; 4]);
        tiff.extend(b"\0\x01\xA0\x01\0\x03\0\0\0\x01\xFF\xFF\0\0\0\0\0\0"); // colour space: uncalibrated
        tiff.extend(b"\0\x02");
        tiff.extend(b"\0\x01\0\x02\0\0\0\x02N\0\0\0"); // north
        tiff.extend(b"\0\x02\0\x05\0\0\0\x03\0\0\0\x62"); // latitude, at 98
        tiff.extend([0; 4]);
        tiff.extend(LATITUDE);
        tiff
    }

    fn picture() -> RgbImage {
        RgbImage::from_fn(24, 16, |x, y| image::Rgb([(x * 10) as u8, (y * 15) as u8, 90]))
    }

    fn encode(mut encoder: impl ImageEncoder, exif: bool) {
        encoder.set_icc_profile(PROFILE.to_vec()).unwrap();
        if exif {
            encoder.set_exif_metadata(phone_exif()).unwrap();
        }
        encoder.write_image(&picture(), 24, 16, image::ExtendedColorType::Rgb8).unwrap();
    }

    fn has(bytes: &[u8], what: &[u8]) -> bool {
        bytes.windows(what.len()).any(|w| w == what)
    }

    /// Orientation, colour profile and pixels, as the decoder horo draws
    /// pictures with sees them.
    fn looks(mut decoder: impl ImageDecoder) -> (Orientation, Option<Vec<u8>>, DynamicImage) {
        (decoder.orientation().unwrap(), decoder.icc_profile().unwrap(), DynamicImage::from_decoder(decoder).unwrap())
    }

    fn check(before: &[u8], decode: impl Fn(&[u8]) -> (Orientation, Option<Vec<u8>>, DynamicImage)) -> Vec<u8> {
        assert!(has(before, &LATITUDE) && has(before, b"GPSLatitude"), "the test picture has a location to begin with");
        let after = strip_location(before.to_vec()).unwrap();
        assert!(!has(&after, &LATITUDE) && !has(&after, b"GPSLatitude"));
        let looks = decode(&after);
        assert_eq!(looks.0, Orientation::Rotate90);
        assert_eq!(looks.1.as_deref(), Some(PROFILE));
        assert_eq!(looks, decode(before));
        assert_eq!(strip_location(after.clone()).unwrap(), after, "a second pass changes nothing");
        after
    }

    fn jpeg_with(exif: bool) -> Vec<u8> {
        let mut bytes = Vec::new();
        encode(image::codecs::jpeg::JpegEncoder::new_with_quality(&mut bytes, 90), exif);
        bytes
    }

    fn segment(marker: u8, body: &[u8]) -> Vec<u8> {
        let mut out = vec![0xFF, marker];
        out.extend((body.len() as u16 + 2).to_be_bytes());
        out.extend(body);
        out
    }

    #[test]
    fn jpeg_loses_its_location_and_nothing_you_can_see() {
        let mut before = jpeg_with(true);
        let xmp = [&b"http://ns.adobe.com/xap/1.0/\0"[..], XMP].concat();
        let extra = [segment(0xE1, &xmp), segment(0xED, b"Photoshop 3.0\0Vilnius"), segment(0xFE, b"Vilnius")].concat();
        before.splice(2..2, extra);
        before.extend(b"a motion photo's video, shot in Vilnius");

        let after = check(&before, |b| looks(image::codecs::jpeg::JpegDecoder::new(std::io::Cursor::new(b)).unwrap()));
        assert!(!has(&after, b"Vilnius"));

        // Not just pixels that decode the same: every byte but the EXIF is
        // the one the camera wrote.
        let exif = [EXIF_HEADER, &Exif::read(&phone_exif()).write().unwrap()].concat();
        let exif = segment(0xE1, &exif);
        let at = after.windows(exif.len()).position(|w| w == exif).expect("the orientation is still there");
        let mut without = after.clone();
        without.drain(at..at + exif.len());
        assert_eq!(without, jpeg_with(false));
    }

    #[test]
    fn jpeg_scans_survive_restart_markers_and_escapes() {
        let mut bytes = vec![0xFF, 0xD8];
        bytes.extend(segment(0xDA, b"one"));
        bytes.extend([1, 0xFF, 0x00, 2, 0xFF, 0xD3, 3, 0xFF, 0xFF]);
        let comment_at = bytes.len();
        bytes.extend(segment(0xDA, b"two"));
        bytes.extend([4, 0xFF, 0xD9]);
        let mut commented = bytes.clone();
        commented.splice(comment_at..comment_at, segment(0xFE, b"Vilnius"));
        assert_eq!(strip_location(commented).unwrap(), strip_location(bytes.clone()).unwrap());
        assert!(has(&strip_location(bytes).unwrap(), &[1, 0xFF, 0x00, 2, 0xFF, 0xD3, 3]));
    }

    #[test]
    fn png_loses_its_location() {
        let mut before = Vec::new();
        encode(image::codecs::png::PngEncoder::new(&mut before), true);
        let mut text = b"iTXtXML:com.adobe.xmp\0\0\0\0\0".to_vec();
        text.extend(XMP);
        let mut chunk = (text.len() as u32 - 4).to_be_bytes().to_vec();
        chunk.extend(&text);
        chunk.extend(crc32(&text).to_be_bytes());
        // Right after the header, which is always 25 bytes.
        before.splice(33..33, chunk);
        check(&before, |b| looks(image::codecs::png::PngDecoder::new(std::io::Cursor::new(b)).unwrap()));
    }

    #[test]
    fn webp_loses_its_location() {
        let mut before = Vec::new();
        encode(image::codecs::webp::WebPEncoder::new_lossless(&mut before), true);
        before.extend(b"XMP ");
        before.extend((XMP.len() as u32).to_le_bytes());
        before.extend(XMP);
        before.resize(before.len().next_multiple_of(2), 0);
        before[20] |= 0x04;
        let size = before.len() as u32 - 8;
        before[4..8].copy_from_slice(&size.to_le_bytes());
        let after = check(&before, |b| looks(image::codecs::webp::WebPDecoder::new(std::io::Cursor::new(b)).unwrap()));
        assert_eq!(after[20] & 0x0C, 0x08, "it says it has EXIF and no XMP");
    }

    fn boxed(kind: &[u8], contents: &[u8]) -> Vec<u8> {
        [&(contents.len() as u32 + 8).to_be_bytes(), kind, contents].concat()
    }

    /// A HEIC with a picture, its EXIF and its XMP; `method` 0 keeps them in
    /// the file at large, as phones do.
    fn heic(method: u8) -> Vec<u8> {
        let exif = [&6u32.to_be_bytes(), EXIF_HEADER, &phone_exif()].concat();
        let parts: [&[u8]; 3] = [b"the picture itself", &exif, XMP];
        let ftyp = boxed(b"ftyp", b"heic\0\0\0\0mif1heic");
        let infe = |id: u8, kind: &[u8]| boxed(b"infe", &[&[2, 0, 0, 0, 0, id, 0, 0], kind, b"\0"].concat());
        let iinf = boxed(b"iinf", &[&[0, 0, 0, 0, 0, 3][..], &infe(1, b"hvc1"), &infe(2, b"Exif"), &infe(3, b"mime")].concat());
        let build = |start: usize| {
            let mut iloc = vec![1, 0, 0, 0, 0x44, 0, 0, 3];
            let mut at = start;
            for (i, part) in parts.iter().enumerate() {
                iloc.extend([0, i as u8 + 1, 0, method, 0, 0, 0, 1]);
                iloc.extend((at as u32).to_be_bytes());
                iloc.extend((part.len() as u32).to_be_bytes());
                at += part.len();
            }
            [&[0; 4][..], &iinf, &boxed(b"iloc", &iloc)].concat()
        };
        if method == 1 {
            return [ftyp, boxed(b"meta", &[build(0), boxed(b"idat", &parts.concat())].concat())].concat();
        }
        let start = ftyp.len() + boxed(b"meta", &build(0)).len() + 8;
        [ftyp, boxed(b"meta", &build(start)), boxed(b"mdat", &parts.concat()), boxed(b"mpvd", b"a video, shot in Vilnius")].concat()
    }

    #[test]
    fn heic_loses_its_location_with_nothing_moved() {
        for method in [0, 1] {
            let before = heic(method);
            assert!(has(&before, &LATITUDE) && has(&before, b"GPSLatitude"));
            let after = strip_location(before.clone()).unwrap();
            assert!(!has(&after, &LATITUDE) && !has(&after, b"GPSLatitude") && !has(&after, b"Vilnius"));
            assert_eq!(after.len(), before.len());
            let picture = before.windows(18).position(|w| w == b"the picture itself").unwrap();
            assert_eq!(&after[..picture + 18], &before[..picture + 18]);
            let tiff = &after[picture + 18 + 4..];
            assert_eq!(Exif::read(tiff), Exif::read(&phone_exif()));
        }
    }

    #[test]
    fn heic_that_hides_its_metadata_is_refused() {
        assert!(strip_location(heic(2)).is_err());
    }

    #[test]
    fn exif_keeps_only_what_changes_the_picture() {
        for exif in [
            Exif { orientation: Some(6), color_space: Some(0xFFFF), interop: Some(*b"R03\0") },
            Exif { orientation: Some(3), ..Exif::default() },
            Exif { interop: Some(*b"R98\0"), ..Exif::default() },
        ] {
            assert_eq!(Exif::read(&exif.write().unwrap()), exif);
        }
        assert_eq!(Exif::read(b"II*\0\x08\0\0\0\x01\0\x12\x01\x03\0\x01\0\0\0\x08\0\0\0").orientation, Some(8));
        assert_eq!(Exif::default().write(), None);
        assert_eq!(Exif::read(b"MM\0*\xFF\xFF\xFF\xFF\0"), Exif::default());
    }

    #[test]
    fn other_files_are_left_alone() {
        for bytes in [&b""[..], b"hello", b"GIF89a...", b"\0\0\0\x14ftypisom\0\0\0\0isom", b"II*\0"] {
            assert_eq!(strip_location(bytes.to_vec()).unwrap(), bytes);
        }
    }

    /// Cut short anywhere, a picture neither panics nor keeps its location.
    #[test]
    fn broken_pictures_dont_panic() {
        let mut png = Vec::new();
        encode(image::codecs::png::PngEncoder::new(&mut png), true);
        let mut webp = Vec::new();
        encode(image::codecs::webp::WebPEncoder::new_lossless(&mut webp), true);
        for whole in [jpeg_with(true), png, webp, heic(0), heic(1)] {
            for end in 0..whole.len() {
                if let Ok(after) = strip_location(whole[..end].to_vec()) {
                    assert!(!has(&after, &LATITUDE), "cut at {end}");
                }
            }
        }
    }
}
