//! Read-only import of the Windows Paint HEIF/MIAF project profile.
//! See tests/fixtures/mspaint for the original sample, scope and pixel oracle.
//! This is deliberately not a generic HEIF decoder. Unknown item properties
//! (e.g. visibility, crop or colour transforms) must not be silently ignored.

use crate::engine::{Document, Layer, MAX_LAYERS};
use flate2::{Decompress, FlushDecompress, Status};
use std::collections::{BTreeMap, BTreeSet};
use std::io::{BufRead, Read, Seek, SeekFrom};

pub(super) const FTYP: &[u8; 32] = b"\0\0\0\x20ftypmif1\0\0\0\0mif1gcmiisoamiaf";
pub(crate) const PAINT_BACKGROUND: &str = "Фон Paint";
const MAX_META: usize = 64 * 1024;
const INVALID: &str = "Повреждён или обрезан проект Microsoft Paint.";
const UNSUPPORTED: &str = "Этот вариант проекта Microsoft Paint не поддерживается. Нужны слои BGRA8 в размер холста без смещения и дополнительных свойств.";
const SIZE: &str = "Проект Microsoft Paint слишком большой: проверьте размер холста и количество слоёв вместе с фоном.";
type Result<T> = std::result::Result<T, &'static str>;

fn check(ok: bool) -> Result<()> {
    if ok { Ok(()) } else { Err(INVALID) }
}

/// Each nested box is bounded by its parent. There is no recursive box walk.
struct Fields<'a>(&'a [u8]);

impl<'a> Fields<'a> {
    fn bytes<const N: usize>(&mut self) -> Result<[u8; N]> {
        let (data, rest) = self.0.split_first_chunk().ok_or(INVALID)?;
        self.0 = rest;
        Ok(*data)
    }

    fn u16(&mut self) -> Result<u16> {
        Ok(u16::from_be_bytes(self.bytes()?))
    }

    fn u32(&mut self) -> Result<u32> {
        Ok(u32::from_be_bytes(self.bytes()?))
    }

    fn expect(&mut self, value: &[u8]) -> Result<()> {
        self.0 = self.0.strip_prefix(value).ok_or(UNSUPPORTED)?;
        Ok(())
    }

    fn child(&mut self, tag: &[u8; 4]) -> Result<Self> {
        let n = self.u32()?.checked_sub(8).ok_or(INVALID)? as usize;
        self.expect(tag)?;
        let (body, rest) = self.0.split_at_checked(n).ok_or(INVALID)?;
        self.0 = rest;
        Ok(Self(body))
    }

    fn exact(&mut self, tag: &[u8; 4], bytes: &[u8]) -> Result<()> {
        let mut child = self.child(tag)?;
        child.expect(bytes)?;
        child.end()
    }

    fn end(self) -> Result<()> {
        if self.0.is_empty() {
            Ok(())
        } else {
            Err(UNSUPPORTED)
        }
    }
}

#[derive(Clone, Copy)]
struct Extent {
    offset: u64,
    size: u64,
}

struct Project {
    width: u32,
    height: u32,
    fill: [u8; 4],
    layers: Vec<Extent>,
}

/// One checked, shared property table. cmpd declares R,G,B,A and uncC
/// explicitly indexes those channels as 2,1,0,3 in packed, top-down rows.
fn properties(mut props: Fields<'_>, mut ids: BTreeSet<u16>, primary: u16) -> Result<(u32, u32)> {
    let mut table = props.child(b"ipco")?;
    table.exact(b"cmpC", b"\0\0\0\0defl\0")?;
    let mut dims = table.child(b"ispe")?;
    dims.expect(&[0; 4])?;
    let size = (dims.u32()?, dims.u32()?);
    dims.end()?;
    table.exact(b"colr", b"nclx\0\x01\0\x0d\0\0\x80")?;
    table.exact(b"cmpd", &[0, 0, 0, 4, 0, 4, 0, 5, 0, 6, 0, 7])?;
    let mut layout = table.child(b"uncC")?;
    layout.expect(b"\0\0\0\0gene\0\0\0\x04")?;
    for index in [2, 1, 0, 3] {
        layout.expect(&[0, index, 7, 0, 0])?;
    }
    layout.expect(&[0, 1])?;
    layout.expect(&[0; 22])?;
    layout.end()?;
    table.exact(b"pixi", &[0, 0, 0, 0, 4, 8, 8, 8, 8])?;
    table.end()?;

    let mut links = props.child(b"ipma")?;
    props.end()?;
    links.expect(&[0; 4])?;
    check(links.u32()? as usize == ids.len())?;
    while !ids.is_empty() {
        let id = links.u16()?;
        check(ids.remove(&id))?;
        if id == primary {
            links.expect(&[2, 2, 6])?;
        } else {
            links.expect(&[6, 0x81, 2, 3, 0x84, 0x85, 6])?;
        }
    }
    links.end()?;
    Ok(size)
}

fn parse_meta(mut meta: Fields<'_>, start: u64, end: u64) -> Result<Project> {
    meta.expect(&[0; 4])?;
    let mut handler = meta.child(b"hdlr")?;
    handler.expect(&[0; 8])?;
    handler.expect(b"pict")?;
    handler.expect(&[0; 13])?;
    handler.end()?;

    let mut pitm = meta.child(b"pitm")?;
    pitm.expect(&[0; 4])?;
    let primary = pitm.u16()?;
    pitm.end()?;

    let mut info = meta.child(b"iinf")?;
    info.expect(&[0; 4])?;
    let count = usize::from(info.u16()?);
    // One iovl and N unci items become one editable fill and N layers.
    if !(2..=MAX_LAYERS).contains(&count) {
        return Err(SIZE);
    }
    let mut ids = BTreeSet::new();
    for _ in 0..count {
        let mut item = info.child(b"infe")?;
        item.expect(&[2, 0, 0, 0])?;
        let id = item.u16()?;
        check(id != 0 && ids.insert(id))?;
        item.expect(&[0, 0])?; // no protection scheme
        item.expect(if id == primary { b"iovl\0" } else { b"unci\0" })?;
        item.end()?;
    }
    info.end()?;
    check(ids.contains(&primary))?;

    // Each unci has one absolute extent, with no external data reference.
    // The overlay has one idat-relative extent. Validate *all* ranges and
    // references before allocating a single pixel or inflating any stream.
    let mut loc = meta.child(b"iloc")?;
    loc.expect(&[1, 0, 0, 0, 0x44, 0])?;
    check(usize::from(loc.u16()?) == count)?;
    let mut extents = BTreeMap::new();
    for _ in 0..count {
        let id = loc.u16()?;
        check(ids.contains(&id))?;
        loc.expect(&[0, u8::from(id == primary), 0, 0, 0, 1])?;
        let offset = u64::from(loc.u32()?);
        let size = u64::from(loc.u32()?);
        check(size > 0 && extents.insert(id, Extent { offset, size }).is_none())?;
    }
    loc.end()?;
    let inline = extents.remove(&primary).ok_or(INVALID)?;
    let mut spans: Vec<_> = extents.values().copied().collect();
    spans.sort_unstable_by_key(|e| e.offset);
    let mut next = start;
    for e in spans {
        check(e.offset == next && e.offset + e.size <= end)?;
        next += e.size;
    }
    check(next == end)?;

    let (width, height) = properties(meta.child(b"iprp")?, ids, primary)?;
    if !Document::valid_layers(width, height, count) {
        return Err(SIZE);
    }
    let mut refs = meta.child(b"iref")?;
    refs.expect(&[0; 4])?;
    let mut order = refs.child(b"dimg")?;
    refs.end()?;
    check(order.u16()? == primary && usize::from(order.u16()?) == count - 1)?;
    let mut layers = Vec::with_capacity(count - 1);
    for _ in 1..count {
        // dimg order, not file offset or item number, determines z-order.
        layers.push(extents.remove(&order.u16()?).ok_or(INVALID)?);
    }
    order.end()?;

    let mut overlay = meta.child(b"idat")?;
    meta.end()?;
    check(inline.offset == 0 && inline.size == overlay.0.len() as u64)?;
    overlay.expect(&[0, 0])?; // v0, short dimensions and offsets
    let mut fill = [0; 4];
    for channel in &mut fill {
        *channel = (overlay.u16()? >> 8) as u8;
    }
    check(u32::from(overlay.u16()?) == width && u32::from(overlay.u16()?) == height)?;
    for _ in &layers {
        overlay.expect(&[0; 4])?; // signed x/y both zero
    }
    overlay.end()?;
    Ok(Project {
        width,
        height,
        fill,
        layers,
    })
}

fn header(input: &mut impl Read) -> Result<([u8; 4], u64)> {
    let mut buf = [0; 8];
    input.read_exact(&mut buf).map_err(|_| INVALID)?;
    let mut fields = Fields(&buf);
    let len = fields.u32()?.checked_sub(8).ok_or(INVALID)?;
    Ok((fields.bytes()?, u64::from(len)))
}

fn inflate(input: &mut (impl BufRead + Seek), e: Extent, bytes: usize) -> Result<Vec<u8>> {
    input.seek(SeekFrom::Start(e.offset)).map_err(|_| INVALID)?;
    let mut stream = input.take(e.size);
    // Raw RFC 1951. Do not equate reader EOF with a valid end-of-stream marker.
    // A one-byte sentinel catches oversized output without an unbounded Vec.
    let mut data = vec![0; bytes + 1];
    let mut codec = Decompress::new(false);
    loop {
        let chunk = stream.fill_buf().map_err(|_| INVALID)?;
        let (before, written) = (codec.total_in(), codec.total_out() as usize);
        let flush = if chunk.is_empty() {
            FlushDecompress::Finish
        } else {
            FlushDecompress::None
        };
        let status = codec
            .decompress(chunk, &mut data[written..], flush)
            .map_err(|_| INVALID)?;
        let used = codec.total_in() - before;
        stream.consume(used as usize);
        let n = codec.total_out() as usize;
        if status == Status::StreamEnd {
            check(n == bytes && codec.total_in() == e.size)?;
            break;
        }
        check(n <= bytes && (used != 0 || n > written))?;
    }
    data.truncate(bytes);
    for pixel in data.as_chunks_mut::<4>().0 {
        pixel.swap(0, 2);
    }
    Ok(data)
}

pub(super) fn read(mut input: impl BufRead + Seek) -> Result<Document> {
    let mut ftyp = [0; 32];
    input.read_exact(&mut ftyp).map_err(|_| INVALID)?;
    if &ftyp != FTYP {
        return Err(UNSUPPORTED);
    }
    let (tag, len) = header(&mut input)?;
    if &tag != b"meta" || len > MAX_META as u64 {
        return Err(UNSUPPORTED);
    }
    let mut meta = vec![0; len as usize];
    input.read_exact(&mut meta).map_err(|_| INVALID)?;
    let (mut tag, mut len) = header(&mut input)?;
    if &tag == b"free" {
        input
            .seek(SeekFrom::Current(len as i64))
            .map_err(|_| INVALID)?;
        (tag, len) = header(&mut input)?;
    }
    let start = input.stream_position().map_err(|_| INVALID)?;
    let end = input.seek(SeekFrom::End(0)).map_err(|_| INVALID)?;
    check(&tag == b"mdat" && start + len == end && end <= crate::files::MAX_FILE)?;
    let project = parse_meta(Fields(&meta), start, end)?;
    let pixels = project.width as usize * project.height as usize;
    let mut layers = vec![Layer {
        name: PAINT_BACKGROUND.into(),
        visible: true,
        pixels: project.fill.repeat(pixels).into(),
    }];
    for (i, span) in project.layers.into_iter().enumerate() {
        layers.push(Layer {
            name: format!("Слой {}", i + 1),
            visible: true,
            pixels: inflate(&mut input, span, pixels * 4)?.into(),
        });
    }
    let active = layers.len() - 1;
    Document::from_layers(project.width, project.height, layers, active).ok_or(INVALID)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::{BufReader, Cursor};

    const SOURCE: &[u8] = include_bytes!("../tests/fixtures/mspaint/sample.paint");

    fn crc(bytes: &[u8]) -> u32 {
        let mut crc = flate2::Crc::new();
        crc.update(bytes);
        crc.sum()
    }

    fn payload(tag: &[u8; 4]) -> usize {
        SOURCE.windows(4).position(|w| w == tag).unwrap() + 4
    }

    #[test]
    fn paint_fixture_matches_independent_rgba_and_composition_oracle() {
        // Odd buffer size also splits raw DEFLATE streams across many reads.
        let doc = read(BufReader::with_capacity(127, Cursor::new(SOURCE))).unwrap();
        assert_eq!((doc.width, doc.height, doc.active), (333, 271, 4));
        assert_eq!(doc.layers.len(), 5);
        assert!(doc.layers.iter().all(|l| l.visible));
        assert_eq!(doc.layers[0].name, PAINT_BACKGROUND);
        assert!(
            doc.layers[0]
                .pixels
                .as_chunks::<4>()
                .0
                .iter()
                .all(|p| *p == [107, 107, 107, 255])
        );
        let expected = [
            (0xd1ea_d6ff, 23_886),
            (0x8063_a1d7, 16_278),
            (0xd4d2_672a, 17_078),
            (0x2e90_d0b5, 1_075),
        ];
        for (i, (layer, (sum, partial))) in doc.layers[1..].iter().zip(expected).enumerate() {
            assert_eq!(layer.name, format!("Слой {}", i + 1));
            assert_eq!(crc(&layer.pixels), sum);
            assert_eq!(
                layer
                    .pixels
                    .as_chunks::<4>()
                    .0
                    .iter()
                    .filter(|p| (1..=254).contains(&p[3]))
                    .count(),
                partial
            );
        }
        assert_eq!(crc(&doc.flatten()), 0x2d85_bafd);
    }

    #[test]
    fn paint_layer_order_comes_from_dimg_not_storage_offsets() {
        let mut changed = SOURCE.to_vec();
        let dimg = payload(b"dimg");
        changed.swap(dimg + 5, dimg + 11);
        let doc = read(Cursor::new(changed)).unwrap();
        assert_eq!(crc(&doc.layers[1].pixels), 0x2e90_d0b5);
        assert_eq!(crc(&doc.layers[4].pixels), 0xd1ea_d6ff);
    }

    #[test]
    fn paint_rejects_bad_boxes_or_unknown_properties_before_decoding() {
        for cut in (0..=678).chain([26799, 49446, 73419, SOURCE.len() - 1]) {
            assert!(read(Cursor::new(&SOURCE[..cut])).is_err(), "cut {cut}");
        }
        let mut changed = SOURCE.to_vec();
        changed.push(0);
        assert!(read(Cursor::new(&changed)).is_err());

        for (tag, offset, value) in [
            (b"ftyp", 0, 0),    // not mif1
            (b"pitm", 5, 1),    // primary is an image
            (b"iinf", 4, 255),  // item count exceeds the layer budget
            (b"infe", 3, 1),    // hidden item flag
            (b"iloc", 13, 1),   // external reference
            (b"iloc", 19, 0),   // points outside mdat
            (b"iloc", 35, 166), // overlap
            (b"iloc", 20, 255), // extent exceeds file
            (b"cmpC", 4, b'z'), // unknown compression
            (b"ispe", 4, 255),  // dimension over limit
            (b"colr", 7, 1),    // non-sRGB transfer
            (b"uncC", 13, 0),   // invalid channel layout
            (b"pixi", 5, 16),   // not 8-bit
            (b"ipma", 11, 0),   // missing compression property
            (b"dimg", 7, 1),    // duplicate layer
            (b"dimg", 7, 5),    // circular reference
            (b"idat", 13, 0),   // inconsistent canvas height
            (b"idat", 15, 1),   // unimplemented displacement
            (b"mdat", 0, 255),  // invalid DEFLATE block
        ] {
            let mut changed = SOURCE.to_vec();
            let index = payload(tag) + offset;
            assert_ne!(changed[index], value);
            changed[index] = value;
            assert!(read(Cursor::new(changed)).is_err(), "{tag:?} + {offset}");
        }
        for (tag, size) in [(b"meta", u32::MAX), (b"iprp", 7), (b"ipco", 65535)] {
            let mut changed = SOURCE.to_vec();
            let index = payload(tag) - 8;
            changed[index..index + 4].copy_from_slice(&size.to_be_bytes());
            assert!(read(Cursor::new(changed)).is_err());
        }
    }

    #[test]
    fn paint_total_layer_budget_checked_even_when_each_layer_fits() {
        let mut changed = SOURCE.to_vec();
        let dims = payload(b"ispe") + 4;
        for i in [dims, dims + 4] {
            changed[i..i + 4].copy_from_slice(&4096u32.to_be_bytes());
        }
        // 4 source layers fit, but the fifth (canvas fill) does not.
        assert_eq!(read(Cursor::new(changed)).unwrap_err(), SIZE);
    }

    #[test]
    fn paint_inflate_rejects_truncated_overlong_and_wrong_pixel_counts() {
        for (size, bytes) in [
            (26120, 360972),
            (26122, 360972),
            (26121, 360968),
            (26121, 360976),
        ] {
            let span = Extent { offset: 678, size };
            assert!(inflate(&mut Cursor::new(SOURCE), span, bytes).is_err());
        }
    }
}
