//! Local image and project I/O. Bitmap formats export the visible composite.
//! The private RPaint v1 format keeps the complete editable stack, including
//! RGB beneath fully transparent pixels. No browser, GDK plugin or network I/O.

use crate::engine::{Document, Layer, MAX_PIXELS, MAX_SIDE};
use crate::paint_import;
use flate2::{Compression, bufread::GzDecoder, write::GzEncoder};
use image::{
    DynamicImage, ExtendedColorType, ImageDecoder, ImageFormat, ImageReader, Limits,
    codecs::jpeg::JpegEncoder, write_buffer_with_format,
};
use std::fs::{self, File, Metadata, OpenOptions, Permissions};
use std::io::{self, BufRead, BufReader, BufWriter, Read, Seek, Write};
use std::os::unix::fs::{MetadataExt, OpenOptionsExt, PermissionsExt};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};

/// The first extension of a group is the default when picking that format.
/// These are writable on every build, not just machines with matching plugins.
pub const FORMATS: &[(&str, &[&str])] = &[
    ("PNG", &["png"]),
    ("Проект RPaint со слоями", &["rpaint"]),
    ("JPEG", &["jpg", "jpeg", "jpe", "jfif"]),
    ("BMP", &["bmp"]),
    ("GIF · один кадр", &["gif"]),
    ("TIFF", &["tif", "tiff"]),
    ("WebP без потерь", &["webp"]),
    ("Значок ICO · до 256 × 256", &["ico"]),
    ("Netpbm", &["pnm", "pam", "ppm", "pgm", "pbm"]),
];

const MAGIC: &[u8; 8] = b"RPAINT\r\n";
const VERSION: u16 = 1;
const MAX_NAME: usize = 4096;
pub(crate) const MAX_FILE: u64 = 512 * 1024 * 1024;
const MAX_DECODE: u64 = (MAX_PIXELS as u64) * 8;
const BAD_PROJECT: &str = "Файл проекта RPaint повреждён или имеет неверную структуру.";
const BAD_SIZE: &str = "Недопустимый размер изображения или слишком много слоёв.";
const BAD_FORMAT: &str =
    "Выберите формат файла по расширению: PNG, RPAINT, JPEG, BMP, GIF, TIFF, WebP, ICO или Netpbm.";

fn read_err(e: impl std::fmt::Display) -> String {
    format!("Не удалось прочитать изображение: {e}")
}

fn write_err(e: impl std::fmt::Display) -> String {
    format!("Не удалось сохранить файл: {e}")
}

fn extension(path: &Path) -> String {
    path.extension()
        .and_then(|s| s.to_str())
        .unwrap_or_default()
        .to_ascii_lowercase()
}

/// Keep renamed Microsoft Paint projects on the same Save As path as .paint.
/// A recent item can have been replaced by a FIFO since it was opened.
pub fn is_paint_source(path: &Path) -> bool {
    if extension(path) == "paint" {
        return true;
    }
    let Ok(mut file) = OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NONBLOCK)
        .open(path)
    else {
        return false;
    };
    file.metadata().is_ok_and(|m| m.is_file())
        && read_exact::<32>(&mut file).is_ok_and(|header| &header == paint_import::FTYP)
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct SaveOptions {
    /// Valid range: 1..=100. Other formats ignore this field.
    pub jpeg_quality: u8,
}

impl Default for SaveOptions {
    fn default() -> Self {
        Self { jpeg_quality: 95 }
    }
}

/// What this writer actually does, rather than what a format might support.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ExportProfile {
    Project,
    PreserveAlpha,
    Jpeg,
    WhiteMatte,
    Gif,
}

pub fn export_profile(path: &Path) -> Option<ExportProfile> {
    match extension(path).as_str() {
        "rpaint" => Some(ExportProfile::Project),
        "png" | "webp" | "bmp" | "ico" | "tif" | "tiff" | "pam" => {
            Some(ExportProfile::PreserveAlpha)
        }
        "jpg" | "jpeg" | "jpe" | "jfif" => Some(ExportProfile::Jpeg),
        "pnm" | "ppm" | "pgm" | "pbm" => Some(ExportProfile::WhiteMatte),
        "gif" => Some(ExportProfile::Gif),
        _ => None,
    }
}

/// Check the visible composite, not individual layers. Match engine::over's
/// integer rounding without allocating a second full-size RGBA bitmap.
pub fn loses_transparency(doc: &Document, profile: ExportProfile) -> bool {
    let binary = match profile {
        ExportProfile::Project | ExportProfile::PreserveAlpha => return false,
        ExportProfile::Jpeg | ExportProfile::WhiteMatte => false,
        ExportProfile::Gif => true,
    };
    if validate_document(doc).is_err() {
        return false;
    }
    let visible: Vec<_> = doc
        .layers
        .iter()
        .filter(|layer| layer.visible)
        .map(|layer| layer.pixels.as_chunks::<4>().0)
        .collect();
    let Some((bottom, above)) = visible.split_first() else {
        // No visible layers: transparent black, already representable by GIF.
        return !binary;
    };
    bottom.iter().enumerate().any(|(index, pixel)| {
        let mut alpha = u32::from(pixel[3]);
        for layer in above {
            if alpha == 255 {
                break;
            }
            let src = u32::from(layer[index][3]);
            alpha = src + (alpha * (255 - src) + 127) / 255;
        }
        alpha != 255 && (!binary || alpha != 0)
    })
}

/// Detect by file signature, not path or translated filename.
pub fn open(path: &Path) -> Result<Document, String> {
    let check = |meta: Metadata| -> Result<(), String> {
        if !meta.is_file() {
            return Err("Выберите обычный файл изображения.".into());
        }
        if meta.len() > MAX_FILE {
            return Err("Размер файла превышает 512 МиБ.".into());
        }
        Ok(())
    };
    check(fs::metadata(path).map_err(read_err)?)?;
    let file = File::open(path).map_err(read_err)?;
    check(file.metadata().map_err(read_err)?)?;
    let mut input = BufReader::new(file);
    let head = input.fill_buf().map_err(read_err)?;
    if head.starts_with(paint_import::FTYP) || extension(path) == "paint" {
        return paint_import::read(input).map_err(str::to_owned);
    }
    if head.starts_with(MAGIC) {
        return read_project(input);
    }
    let mut reader = ImageReader::new(input)
        .with_guessed_format()
        .map_err(read_err)?;
    // Some desktop editors store associated (premultiplied) alpha in TIFF.
    // image's TIFF decoder supplies the stored components as-is. Query tag
    // 338 on the same descriptor, then rewind before decoding the pixels.
    let associated = if reader.format() == Some(ImageFormat::Tiff) {
        let mut input = reader.into_inner();
        let associated = tiff::decoder::Decoder::new(&mut input)
            .and_then(|mut t| t.get_tag_u16_vec(tiff::tags::Tag::ExtraSamples))
            .is_ok_and(|values| values.first() == Some(&1));
        input.rewind().map_err(read_err)?;
        reader = ImageReader::with_format(input, ImageFormat::Tiff);
        associated
    } else {
        false
    };
    let mut limits = Limits::default();
    limits.max_image_width = Some(MAX_SIDE);
    limits.max_image_height = Some(MAX_SIDE);
    limits.max_alloc = Some(MAX_DECODE);
    reader.limits(limits);
    let mut decoder = reader.into_decoder().map_err(read_err)?;
    let (w, h) = decoder.dimensions();
    // ImageReader::into_decoder doesn't itself budget the decoded output, and
    // a cap on each axis alone does not bound the area of a square picture.
    if !Document::valid_size(w, h) || decoder.total_bytes() > MAX_DECODE {
        return Err(BAD_SIZE.into());
    }
    let orientation = decoder.orientation().ok();
    let mut img = DynamicImage::from_decoder(decoder).map_err(read_err)?;
    if let Some(orientation) = orientation {
        img.apply_orientation(orientation);
    }
    let mut rgba = img.into_rgba8();
    if associated {
        for p in rgba.pixels_mut() {
            let a = u32::from(p.0[3]);
            if (1..255).contains(&a) {
                for channel in &mut p.0[..3] {
                    *channel = ((u32::from(*channel) * 255 + a / 2) / a).min(255) as u8;
                }
            }
        }
    }
    Document::from_rgba(rgba.width(), rgba.height(), rgba.into_raw()).ok_or_else(|| BAD_SIZE.into())
}

/// A bitmap editor can only keep one frame/page. If the source contains more,
/// callers should use Save As on the imported picture. The on-disk safety check
/// in save() also protects a newly chosen destination that happens to be animated.
pub fn requires_copy(path: &Path) -> bool {
    if extension(path) == "paint" {
        return true;
    }
    let checked = || -> Option<bool> {
        let file = File::open(path).ok()?;
        let meta = file.metadata().ok()?;
        if !meta.is_file() || meta.len() > MAX_FILE {
            return Some(true);
        }
        let mut input = BufReader::new(file);
        let head = input.fill_buf().ok()?;
        if head.starts_with(paint_import::FTYP) {
            return Some(true);
        }
        if head.starts_with(MAGIC) {
            return Some(extension(path) != "rpaint");
        }
        let Ok(fmt) = image::guess_format(head) else {
            // Some file choosers create an empty placeholder before save.
            // Non-image data is never accepted by open() in the first place.
            return Some(false);
        };
        let ext = extension(path);
        let normalized = if ext == "jpe" { "jpg" } else { &ext };
        if ImageFormat::from_extension(normalized) != Some(fmt)
            || !FORMATS
                .iter()
                .any(|(_, group)| group.contains(&ext.as_str()))
        {
            return Some(true);
        }
        Some(match fmt {
            ImageFormat::Gif => gif_has_more_frames(input)?,
            ImageFormat::Png => {
                let mut limits = Limits::default();
                limits.max_image_width = Some(MAX_SIDE);
                limits.max_image_height = Some(MAX_SIDE);
                limits.max_alloc = Some(MAX_DECODE);
                let png = image::codecs::png::PngDecoder::with_limits(input, limits).ok()?;
                png.is_apng().ok()?
                    || png.color_type().bytes_per_pixel() > png.color_type().channel_count()
            }
            ImageFormat::WebP => image::codecs::webp::WebPDecoder::new(input)
                .ok()?
                .has_animation(),
            ImageFormat::Tiff => {
                let mut tiff = tiff::decoder::Decoder::new(input).ok()?;
                tiff.more_images()
                    || tiff
                        .get_tag_u16_vec(tiff::tags::Tag::BitsPerSample)
                        .is_ok_and(|bits| bits.iter().any(|&v| v > 8))
            }
            ImageFormat::Ico => u16::from_le_bytes(head.get(4..6)?.try_into().ok()?) > 1,
            _ => false,
        })
    };
    checked().unwrap_or(true)
}

// Inspect GIF data sub-block lengths, not compressed bytes. Looking for a
// literal 0x2C in compressed data misidentifies many static GIFs. Avoid
// decoding a second frame and allocating another entire canvas.
fn gif_has_more_frames(mut input: impl BufRead + Seek) -> Option<bool> {
    let skip_table = |inp: &mut dyn Seek, flags: u8| -> Option<()> {
        if flags & 0x80 != 0 {
            inp.seek(io::SeekFrom::Current(6 << (flags & 7))).ok()?;
        }
        Some(())
    };
    let header = read_exact::<13>(&mut input).ok()?;
    skip_table(&mut input, header[10])?;
    let mut seen = false;
    loop {
        match read_exact::<1>(&mut input).ok()?[0] {
            0x3B => return Some(false),
            0x21 => {
                read_exact::<1>(&mut input).ok()?;
            } // extension label
            0x2C => {
                if seen {
                    return Some(true);
                }
                seen = true;
                let descriptor = read_exact::<9>(&mut input).ok()?;
                skip_table(&mut input, descriptor[8])?;
                read_exact::<1>(&mut input).ok()?; // LZW minimum code size
            }
            _ => return None,
        }
        loop {
            let count = read_exact::<1>(&mut input).ok()?[0] as usize;
            if count == 0 {
                break;
            }
            let mut chunk = [0; 255];
            input.read_exact(&mut chunk[..count]).ok()?;
        }
    }
}

/// Save to a private sibling, finish encoding, flush and sync before a single
/// atomic rename. Failure never truncates the previous image.
pub fn save(path: &Path, doc: &Document) -> Result<(), String> {
    save_with_options(path, doc, SaveOptions::default())
}

pub fn save_with_options(path: &Path, doc: &Document, options: SaveOptions) -> Result<(), String> {
    if extension(path) == "paint" {
        return Err("Проекты Microsoft Paint доступны только для чтения. Сохраните копию в формате .rpaint.".into());
    }
    let profile = export_profile(path).ok_or(BAD_FORMAT)?;
    if profile == ExportProfile::Jpeg && !(1..=100).contains(&options.jpeg_quality) {
        return Err("Качество JPEG должно быть от 1 до 100.".into());
    }
    atomic_write(path, |out| {
        if profile == ExportProfile::Project {
            write_project(out, doc)
        } else {
            validate_document(doc)?;
            write_bitmap(out, doc, &extension(path), options)
        }
    })
}

fn validate_document(doc: &Document) -> Result<(), String> {
    if !Document::valid_layers(doc.width, doc.height, doc.layers.len())
        || doc.active >= doc.layers.len()
    {
        return Err(BAD_SIZE.into());
    }
    let len = doc.width as usize * doc.height as usize * 4;
    if doc.layers.iter().any(|l| l.pixels.len() != len) {
        return Err(BAD_PROJECT.into());
    }
    Ok(())
}

// Layout: MAGIC + u16 LE version + exactly one gzip member. Uncompressed
// content: u32 LE width, height, count, active id; then bottom-to-top layers
// (u8 visibility, u16 LE name length, UTF-8 name, width * height * 4 raw RGBA).
// The gzip CRC covers dimensions and layer metadata as well as pixel bytes.
pub(crate) fn write_project(mut out: impl Write, doc: &Document) -> Result<(), String> {
    validate_document(doc)?;
    out.write_all(MAGIC).map_err(write_err)?;
    out.write_all(&VERSION.to_le_bytes()).map_err(write_err)?;
    let mut gzip = GzEncoder::new(out, Compression::fast());
    for x in [
        doc.width,
        doc.height,
        doc.layers.len() as u32,
        doc.active as u32,
    ] {
        gzip.write_all(&x.to_le_bytes()).map_err(write_err)?;
    }
    for layer in &doc.layers {
        let name = layer.name.as_bytes();
        if name.len() > MAX_NAME || name.contains(&0) {
            return Err("Недопустимое или слишком длинное имя слоя.".into());
        }
        gzip.write_all(&[u8::from(layer.visible)])
            .map_err(write_err)?;
        gzip.write_all(&(name.len() as u16).to_le_bytes())
            .map_err(write_err)?;
        gzip.write_all(name).map_err(write_err)?;
        gzip.write_all(&layer.pixels).map_err(write_err)?;
    }
    gzip.finish().map_err(write_err)?;
    Ok(())
}

fn read_exact<const N: usize>(input: &mut impl Read) -> Result<[u8; N], String> {
    let mut bytes = [0; N];
    input.read_exact(&mut bytes).map_err(|_| BAD_PROJECT)?;
    Ok(bytes)
}

pub(crate) fn read_project(mut input: impl BufRead) -> Result<Document, String> {
    if &read_exact::<8>(&mut input)? != MAGIC {
        return Err(BAD_PROJECT.into());
    }
    if u16::from_le_bytes(read_exact(&mut input)?) != VERSION {
        return Err("Эта версия проекта RPaint не поддерживается.".into());
    }
    let mut data = GzDecoder::new(input);
    let w = u32::from_le_bytes(read_exact(&mut data)?);
    let h = u32::from_le_bytes(read_exact(&mut data)?);
    let count = u32::from_le_bytes(read_exact(&mut data)?) as usize;
    let active = u32::from_le_bytes(read_exact(&mut data)?) as usize;
    if !Document::valid_layers(w, h, count) || active >= count {
        return Err(BAD_SIZE.into());
    }
    let len = w as usize * h as usize * 4;
    let mut layers = Vec::with_capacity(count);
    for _ in 0..count {
        let visible = match read_exact::<1>(&mut data)?[0] {
            0 => false,
            1 => true,
            _ => return Err(BAD_PROJECT.into()),
        };
        let name_len = u16::from_le_bytes(read_exact(&mut data)?) as usize;
        if name_len > MAX_NAME {
            return Err(BAD_PROJECT.into());
        }
        let mut name = vec![0; name_len];
        data.read_exact(&mut name).map_err(|_| BAD_PROJECT)?;
        if name.contains(&0) {
            return Err(BAD_PROJECT.into());
        }
        let name = String::from_utf8(name).map_err(|_| BAD_PROJECT)?;
        let mut pixels = vec![0; len];
        data.read_exact(&mut pixels).map_err(|_| BAD_PROJECT)?;
        layers.push(Layer {
            name,
            visible,
            pixels: pixels.into(),
        });
    }
    // Reading one byte beyond the expected size forces the decoder to validate
    // its footer. Reject both extra pixels and trailing streams, without ever
    // inflating an unbounded Vec from an untrusted file.
    if data.read(&mut [0]).map_err(|_| BAD_PROJECT)? != 0
        || !data.into_inner().fill_buf().map_err(read_err)?.is_empty()
    {
        return Err(BAD_PROJECT.into());
    }
    Document::from_layers(w, h, layers, active).ok_or_else(|| BAD_PROJECT.into())
}

fn write_bitmap(
    mut out: impl Write + Seek,
    doc: &Document,
    ext: &str,
    options: SaveOptions,
) -> Result<(), String> {
    let (w, h) = (doc.width, doc.height);
    if ext == "ico" && w.max(h) > 256 {
        return Err("Для ICO уменьшите изображение до 256 × 256 пикселей или меньше.".into());
    }
    if ext == "webp" && w.max(h) > 16384 {
        return Err("Для WebP каждая сторона должна быть не больше 16 384 пикселей.".into());
    }
    let mut rgba = doc.flatten();
    let format = match ext {
        "png" => ImageFormat::Png,
        "bmp" => ImageFormat::Bmp,
        "webp" => ImageFormat::WebP,
        "tif" | "tiff" => {
            // The generic image encoder currently omits TIFF tag 338. Explicitly
            // mark the fourth component as *straight* alpha so that libtiff and
            // ImageMagick do not interpret it as an unrelated data channel.
            let mut encoder = tiff::encoder::TiffEncoder::new(out).map_err(write_err)?;
            let mut page = encoder
                .new_image::<tiff::encoder::colortype::RGB8>(w, h)
                .map_err(write_err)?;
            page.extra_samples(&[tiff::tags::ExtraSamples::UnassociatedAlpha])
                .map_err(write_err)?;
            return page.write_data(&rgba).map_err(write_err);
        }
        "gif" => {
            // GIF can store one transparent palette entry, no partial alpha.
            for px in rgba.as_chunks_mut::<4>().0 {
                if px[3] < 128 {
                    px.fill(0);
                } else {
                    px[3] = 255;
                }
            }
            return image::codecs::gif::GifEncoder::new_with_speed(out, 10)
                .encode(&rgba, w, h, ExtendedColorType::Rgba8)
                .map_err(write_err);
        }
        "ico" => ImageFormat::Ico,
        "pam" => ImageFormat::Pnm,
        "jpg" | "jpeg" | "jpe" | "jfif" => {
            let rgb = on_white(rgba);
            return JpegEncoder::new_with_quality(out, options.jpeg_quality)
                .encode(&rgb, w, h, ExtendedColorType::Rgb8)
                .map_err(write_err);
        }
        "pnm" | "ppm" | "pgm" | "pbm" => {
            return write_netpbm(out, ext, w, h, on_white(rgba)).map_err(write_err);
        }
        _ => return Err(BAD_FORMAT.into()),
    };
    write_buffer_with_format(&mut out, &rgba, w, h, ExtendedColorType::Rgba8, format)
        .map_err(write_err)
}

/// Compact in-place. Formats without alpha must not turn erased pixels black.
pub(crate) fn on_white(mut rgba: Vec<u8>) -> Vec<u8> {
    let n = rgba.len() / 4;
    for i in 0..n {
        let a = u32::from(rgba[i * 4 + 3]);
        for c in 0..3 {
            let v = u32::from(rgba[i * 4 + c]);
            rgba[i * 3 + c] = ((v * a + 255 * (255 - a) + 127) / 255) as u8;
        }
    }
    rgba.truncate(n * 3);
    rgba
}

fn write_netpbm(
    mut out: impl Write,
    ext: &str,
    w: u32,
    h: u32,
    mut rgb: Vec<u8>,
) -> io::Result<()> {
    if ext == "ppm" || ext == "pnm" {
        write!(out, "P6\n{w} {h}\n255\n")?;
        return out.write_all(&rgb);
    }
    let n = rgb.len() / 3;
    for i in 0..n {
        let r = u32::from(rgb[i * 3]);
        let g = u32::from(rgb[i * 3 + 1]);
        let b = u32::from(rgb[i * 3 + 2]);
        rgb[i] = ((299 * r + 587 * g + 114 * b + 500) / 1000) as u8;
    }
    rgb.truncate(n);
    if ext == "pgm" {
        write!(out, "P5\n{w} {h}\n255\n")?;
        return out.write_all(&rgb);
    }
    write!(out, "P4\n{w} {h}\n")?;
    for row in rgb.chunks_exact(w as usize) {
        for group in row.chunks(8) {
            let mut bits = 0u8;
            for (i, &v) in group.iter().enumerate() {
                if v < 128 {
                    bits |= 0x80 >> i;
                }
            }
            out.write_all(&[bits])?;
        }
    }
    Ok(())
}

struct Pending {
    path: PathBuf,
    committed: bool,
}
impl Drop for Pending {
    fn drop(&mut self) {
        if !self.committed {
            let _ = fs::remove_file(&self.path);
        }
    }
}

fn destination(path: &Path) -> Result<Option<Metadata>, String> {
    match fs::symlink_metadata(path) {
        Err(err) if err.kind() == io::ErrorKind::NotFound => Ok(None),
        Err(err) => Err(write_err(err)),
        Ok(meta) if !meta.is_file() => {
            Err("Нельзя заменять ссылку, каталог или устройство. Выберите другой файл.".into())
        }
        Ok(meta) if meta.permissions().readonly() => {
            Err("Файл только для чтения. Сохраните копию под другим именем.".into())
        }
        Ok(meta) => Ok(Some(meta)),
    }
}

fn atomic_write(
    path: &Path,
    encode: impl FnOnce(&mut BufWriter<File>) -> Result<(), String>,
) -> Result<(), String> {
    let dir = path
        .parent()
        .filter(|d| !d.as_os_str().is_empty())
        .unwrap_or(Path::new("."));
    let old = destination(path)?;
    if old.is_some() && requires_copy(path) {
        return Err("Исходный файл содержит несколько кадров, данные высокой точности или имеет другое расширение. Сохраните копию под новым именем.".into());
    }
    static COUNTER: AtomicU64 = AtomicU64::new(0);
    let (mut temporary, file) = (0..64)
        .find_map(|_| {
            let id = COUNTER.fetch_add(1, Ordering::Relaxed);
            let temp = dir.join(format!(".rpaint-{}-{id}.tmp", std::process::id()));
            match OpenOptions::new()
                .write(true)
                .create_new(true)
                .mode(0o600)
                .open(&temp)
            {
                Ok(f) => Some(Ok((
                    Pending {
                        path: temp,
                        committed: false,
                    },
                    f,
                ))),
                Err(e) if e.kind() == io::ErrorKind::AlreadyExists => None,
                Err(e) => Some(Err(write_err(e))),
            }
        })
        .unwrap_or_else(|| Err("Не удалось создать временный файл.".into()))?;
    let mut out = BufWriter::with_capacity(64 * 1024, file);
    encode(&mut out)?;
    out.flush().map_err(write_err)?;
    if let Some(meta) = &old {
        out.get_ref()
            .set_permissions(Permissions::from_mode(meta.mode() & 0o777))
            .map_err(write_err)?;
    }
    out.get_ref().sync_all().map_err(write_err)?;
    drop(out);
    let stamp = |m: &Metadata| {
        (
            m.dev(),
            m.ino(),
            m.len(),
            m.mtime(),
            m.mtime_nsec(),
            m.ctime(),
            m.ctime_nsec(),
        )
    };
    if old.as_ref().map(stamp) != destination(path)?.as_ref().map(stamp) {
        return Err(
            "Во время сохранения файл изменился. Сохраните копию под другим именем.".into(),
        );
    }
    fs::rename(&temporary.path, path).map_err(write_err)?;
    temporary.committed = true;
    // The content has already been committed. Some portal and network
    // filesystems don't implement directory fsync, so don't report a false
    // save failure *after* replacing the destination.
    let _ = File::open(dir).and_then(|d| d.sync_all());
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Cursor;
    use std::os::unix::fs::symlink;

    struct Scratch(PathBuf);
    impl Scratch {
        fn new() -> Self {
            static N: AtomicU64 = AtomicU64::new(0);
            let d = std::env::temp_dir().join(format!(
                "rpaint-files-test-{}-{}",
                std::process::id(),
                N.fetch_add(1, Ordering::Relaxed)
            ));
            fs::create_dir(&d).unwrap();
            Self(d)
        }
    }
    impl Drop for Scratch {
        fn drop(&mut self) {
            fs::remove_dir_all(&self.0).unwrap();
        }
    }

    fn sample() -> Document {
        let mut doc = Document::new(4, 3);
        doc.layers[0].name = "Небо 🌤".to_string();
        doc.layers[0].pixels = [
            0, 0, 0, 0, 11, 77, 201, 140, 180, 90, 110, 255, 0, 0, 0, 255,
        ]
        .repeat(3)
        .into();
        doc.add_layer();
        doc.layers[1].name = "Скрытый шар".into();
        doc.layers[1].pixels.fill(89);
        doc.layers[1].visible = false;
        doc.add_layer();
        doc.layers[2].name = "Дерево".into();
        doc.layers[2].pixels[8..12].copy_from_slice(&[42, 0, 25, 117]);
        doc.active = 1;
        doc
    }

    #[test]
    fn paint_import_is_read_only_even_when_renamed_and_saves_as_native_project() {
        let d = Scratch::new();
        let source = include_bytes!("../tests/fixtures/mspaint/sample.paint");
        let native = d.0.join("Копия.rpaint");
        let paint = d.0.join("Оригинал.PaInT");
        assert!(is_paint_source(&paint));
        assert!(requires_copy(&paint));
        assert_eq!(export_profile(&paint), None);
        assert!(save(&paint, &sample()).is_err());
        assert!(!paint.exists());
        for path in [paint, d.0.join("renamed.png"), d.0.join("renamed.rpaint")] {
            fs::write(&path, source).unwrap();
            let doc = open(&path).unwrap();
            assert_eq!((doc.width, doc.height, doc.layers.len()), (333, 271, 5));
            assert!(is_paint_source(&path));
            assert!(requires_copy(&path));
            assert!(save(&path, &doc).is_err());
            assert_eq!(fs::read(&path).unwrap(), source);
            save(&native, &doc).unwrap();
            let restored = open(&native).unwrap();
            assert!(!is_paint_source(&native));
            assert!(!requires_copy(&native));
            assert_eq!(restored.active, doc.active);
            assert_eq!(restored.layers, doc.layers);
        }
    }

    #[test]
    fn native_round_trip_keeps_every_layer_but_not_undo() {
        let d = Scratch::new();
        let p = d.0.join("Мой рисунок.RPAINT");
        let mut doc = sample();
        doc.checkpoint();
        doc.layers[0].pixels[0] = 123;
        save(&p, &doc).unwrap();
        let restored = open(&p).unwrap();
        assert_eq!(
            (restored.width, restored.height, restored.active),
            (4, 3, 1)
        );
        assert_eq!(doc.layers, restored.layers);
        assert!(!restored.can_undo() && !restored.can_redo());
        assert_eq!(doc.flatten(), restored.flatten());
    }

    #[test]
    fn all_advertised_extensions_are_writable_and_content_detected() {
        let d = Scratch::new();
        let doc = sample();
        let opaque = Document::new(4, 3);
        for &(_, exts) in FORMATS {
            for &ext in exts {
                let p = d.0.join(format!("Иконка.{}", ext.to_ascii_uppercase()));
                let profile = export_profile(&p).unwrap();
                let expected = match ext {
                    "rpaint" => ExportProfile::Project,
                    "gif" => ExportProfile::Gif,
                    "jpg" | "jpeg" | "jpe" | "jfif" => ExportProfile::Jpeg,
                    "pnm" | "ppm" | "pgm" | "pbm" => ExportProfile::WhiteMatte,
                    _ => ExportProfile::PreserveAlpha,
                };
                assert_eq!(profile, expected, "{ext}");
                assert!(!loses_transparency(&opaque, profile), "{ext}");
                assert_eq!(
                    loses_transparency(&doc, profile),
                    !matches!(
                        profile,
                        ExportProfile::Project | ExportProfile::PreserveAlpha
                    ),
                    "{ext}"
                );
                save(&p, &doc).unwrap_or_else(|e| panic!("save {ext}: {e}"));
                let renamed = d.0.join("без расширения");
                fs::rename(&p, &renamed).unwrap();
                let restored = open(&renamed).unwrap_or_else(|e| panic!("open {ext}: {e}"));
                assert_eq!((restored.width, restored.height), (4, 3), "{ext}");
                match ext {
                    "gif" => {
                        assert_eq!(restored.pixel(0, 0)[3], 0);
                        assert_eq!(restored.pixel(1, 0)[3], 255);
                    }
                    "jpg" | "jpeg" | "jpe" | "jfif" | "pnm" | "ppm" | "pgm" | "pbm" => {
                        assert!(restored.pixel(0, 0).iter().all(|&b| b > 241), "{ext}");
                        assert_eq!(restored.pixel(3, 1)[3], 255, "{ext}");
                    }
                    _ => assert_eq!(restored.flatten(), doc.flatten(), "{ext}"),
                }
                save(&p, &opaque).unwrap();
                assert_eq!(open(&p).unwrap().flatten(), opaque.flatten(), "{ext}");
            }
        }
    }

    #[test]
    fn jpeg_quality_changes_size_and_error_and_defaults_to_95() {
        let d = Scratch::new();
        let p = d.0.join("рисунок.JPG");
        let mut doc = Document::new(64, 64);
        // A deterministic high-frequency monochrome signal isolates the
        // quantizer from JPEG chroma subsampling and uniform-image edge cases.
        let mut seed = 0x1357_9bdf_u32;
        for px in doc.layers[0].pixels.as_chunks_mut::<4>().0 {
            seed = seed.wrapping_mul(1664525).wrapping_add(1013904223);
            px[..3].fill((seed >> 24) as u8);
        }
        let reference = doc.flatten();
        let encode = |jpeg_quality| {
            save_with_options(&p, &doc, SaveOptions { jpeg_quality }).unwrap();
            let stored = fs::read(&p).unwrap();
            let error: u64 = open(&p)
                .unwrap()
                .flatten()
                .iter()
                .zip(&reference)
                .map(|(a, b)| u64::from(a.abs_diff(*b)))
                .sum();
            (stored, error)
        };
        let (small, high_error) = encode(1);
        let (large, low_error) = encode(100);
        assert!(small.len() < large.len());
        assert!(low_error < high_error);
        let (default, _) = encode(95);
        save(&p, &doc).unwrap();
        assert_eq!(fs::read(&p).unwrap(), default);
        assert_eq!(SaveOptions::default().jpeg_quality, 95);
        for suffix in ["jpeg", "JPE", "JFIF"] {
            let alias = p.with_extension(suffix);
            save_with_options(&alias, &doc, SaveOptions { jpeg_quality: 1 }).unwrap();
            assert_eq!(fs::read(alias).unwrap(), small);
        }
    }

    #[test]
    fn transparency_warnings_follow_visible_alpha_including_rounding_and_gif_cutoff() {
        use ExportProfile::*;
        let mut doc = Document::new(1, 1);
        doc.add_layer();
        doc.layers[1].pixels[3] = 100;
        assert!(!loses_transparency(&doc, Jpeg)); // opaque bottom layer
        doc.layers[0].visible = false;
        assert!(loses_transparency(&doc, Jpeg));
        assert!(loses_transparency(&doc, Gif));
        doc.layers[1].visible = false;
        assert!(loses_transparency(&doc, WhiteMatte)); // all hidden
        assert!(!loses_transparency(&doc, Gif));
        doc.layers[0].visible = true;
        assert!(!loses_transparency(&doc, Gif)); // hidden translucent top
        assert!(!loses_transparency(&doc, WhiteMatte));
        doc.layers[1].visible = true;
        for bottom in 0..=255 {
            doc.layers[0].pixels[3] = bottom;
            for top in 0..=255 {
                doc.layers[1].pixels[3] = top;
                let alpha = doc.pixel(0, 0)[3];
                assert_eq!(loses_transparency(&doc, Jpeg), alpha < 255);
                assert_eq!(loses_transparency(&doc, Gif), (1..=254).contains(&alpha));
            }
        }
        let d = Scratch::new();
        let p = d.0.join("cutoff.gif");
        let mut doc = Document::new(2, 1);
        doc.layers[0].pixels[3] = 127;
        doc.layers[0].pixels[7] = 128;
        save(&p, &doc).unwrap();
        let converted = open(&p).unwrap();
        assert_eq!(converted.pixel(0, 0)[3], 0);
        assert_eq!(converted.pixel(1, 0)[3], 255);
        assert!(!loses_transparency(&converted, Gif));
    }

    #[test]
    fn custom_options_never_bypass_safe_save_and_project_checks() {
        let d = Scratch::new();
        let path = d.0.join("preview.jpeg");
        let doc = sample();
        save(&path, &doc).unwrap();
        let original = fs::read(&path).unwrap();
        let valid = SaveOptions { jpeg_quality: 50 };
        for jpeg_quality in [0, 101, 255] {
            assert!(save_with_options(&path, &doc, SaveOptions { jpeg_quality }).is_err());
        }
        let link = d.0.join("link.jpeg");
        symlink(&path, &link).unwrap();
        assert!(save_with_options(&link, &doc, valid).is_err());
        assert!(link.is_symlink());
        let wrong = d.0.join("wrong.jpg");
        let png = d.0.join("safe.png");
        save_with_options(&png, &doc, SaveOptions { jpeg_quality: 0 }).unwrap();
        assert_eq!(open(&png).unwrap().flatten(), doc.flatten());
        fs::rename(&png, &wrong).unwrap();
        let before = fs::read(&wrong).unwrap();
        assert!(save_with_options(&wrong, &doc, valid).is_err());
        assert_eq!(fs::read(&wrong).unwrap(), before);
        let mut broken = doc.clone();
        broken.layers[0].pixels.pop();
        assert!(save_with_options(&path, &broken, valid).is_err());
        let mut bytes = vec![];
        assert!(write_project(&mut bytes, &broken).is_err());
        assert!(bytes.is_empty());
        assert_eq!(fs::read(&path).unwrap(), original);
        assert_eq!(d.0.read_dir().unwrap().count(), 3);
        assert_eq!(export_profile(Path::new("unsupported.psd")), None);
        assert_eq!(export_profile(Path::new("no-extension")), None);
    }

    #[test]
    fn jpeg_exif_orientation_is_applied_before_open() {
        let d = Scratch::new();
        let p = d.0.join("camera.jpg");
        save(&p, &Document::new(3, 8)).unwrap();
        let mut jpg = fs::read(&p).unwrap();
        // APP1: TIFF little-endian, orientation tag 0x112 = 6 (rotate 90°).
        let app1 = b"\xff\xe1\x00\x22Exif\x00\x00II*\0\x08\0\0\0\x01\0\x12\x01\x03\0\x01\0\0\0\x06\0\0\0\0\0\0\0";
        jpg.splice(2..2, app1.iter().copied());
        fs::write(&p, jpg).unwrap();
        let doc = open(&p).unwrap();
        assert_eq!((doc.width, doc.height), (8, 3));
    }

    #[test]
    fn project_rejects_truncation_bad_crc_unexpected_suffix_and_version() {
        let mut bytes = vec![];
        write_project(&mut bytes, &sample()).unwrap();
        for end in 0..bytes.len() {
            assert!(read_project(Cursor::new(&bytes[..end])).is_err(), "{end}");
        }
        let mut invalid = bytes.clone();
        let crc = invalid.len() - 8;
        invalid[crc] ^= 1;
        assert!(read_project(Cursor::new(&invalid)).is_err());
        invalid = bytes.clone();
        invalid[8] = 9;
        assert!(read_project(Cursor::new(&invalid)).is_err());
        bytes.extend_from_within(..);
        assert!(read_project(Cursor::new(bytes)).is_err());
    }

    fn invalid_payload(header: [u32; 4], bytes: &[u8]) {
        let mut input = MAGIC.to_vec();
        input.extend_from_slice(&VERSION.to_le_bytes());
        let mut zip = GzEncoder::new(&mut input, Compression::fast());
        for v in header {
            zip.write_all(&v.to_le_bytes()).unwrap();
        }
        zip.write_all(bytes).unwrap();
        zip.finish().unwrap();
        assert!(read_project(Cursor::new(input)).is_err());
    }

    #[test]
    fn rejects_bad_geometry_indices_visibility_names_and_overruns() {
        for h in [
            [0, 1, 1, 0],
            [1, 1, 0, 0],
            [u32::MAX, u32::MAX, u32::MAX, 0],
            [MAX_SIDE, MAX_SIDE, 1, 0],
            [8192, 8192, 2, 0],
            [1, 1, 257, 0],
            [1, 1, 1, 1],
        ] {
            invalid_payload(h, &[]);
        }
        for b in [
            &[2, 0, 0, 1, 2, 3, 4][..],
            &[0, 255, 255],
            &[0, 1, 0, 255, 1, 2, 3, 4],
            &[1, 1, 0, 0, 1, 2, 3, 4],
            &[1, 0, 0, 1, 2, 3, 4, 5],
        ] {
            invalid_payload([1, 1, 1, 0], b);
        }
    }

    #[test]
    fn rejects_unknown_formats_and_large_raster_headers() {
        let d = Scratch::new();
        let p = d.0.join("bad.png");
        for raw in [
            &b"not an image"[..],
            b"P6\n32768 32768\n255\n",
            b"P6\n65536 1\n255\n",
        ] {
            fs::write(&p, raw).unwrap();
            assert!(open(&p).is_err());
        }
        assert!(open(&d.0).is_err());
        assert!(save(&d.0.join("wrong.psd"), &sample()).is_err());
        assert!(save(&d.0.join("no-extension"), &sample()).is_err());
        let mut broken = sample();
        broken.layers[0].pixels.truncate(3);
        assert!(save(&p, &broken).is_err());
    }

    #[test]
    fn failed_write_cleanup_and_concurrent_save_detection() {
        let d = Scratch::new();
        let p = d.0.join("existing.ico");
        fs::write(&p, b"old image").unwrap();
        assert!(save(&p, &Document::new(257, 1)).is_err());
        assert_eq!(fs::read(&p).unwrap(), b"old image");
        assert!(
            atomic_write(&p, |out| {
                out.write_all(b"partial").unwrap();
                Err("simulated failure".to_owned())
            })
            .is_err()
        );
        assert_eq!(fs::read(&p).unwrap(), b"old image");
        assert!(
            atomic_write(&p, |out| {
                out.write_all(b"ours").unwrap();
                fs::write(&p, b"changed by another app").unwrap();
                Ok(())
            })
            .is_err()
        );
        assert_eq!(fs::read(&p).unwrap(), b"changed by another app");
        assert_eq!(d.0.read_dir().unwrap().count(), 1);
    }

    #[test]
    fn rejects_symlinks_and_read_only_destinations_preserves_permissions() {
        let d = Scratch::new();
        let p = d.0.join("existing.png");
        let link = d.0.join("link.png");
        fs::write(&p, b"original").unwrap();
        symlink(&p, &link).unwrap();
        assert!(save(&link, &sample()).is_err());
        assert!(link.is_symlink());
        fs::set_permissions(&p, Permissions::from_mode(0o400)).unwrap();
        assert!(save(&p, &sample()).is_err());
        assert_eq!(fs::read(&p).unwrap(), b"original");
        fs::set_permissions(&p, Permissions::from_mode(0o640)).unwrap();
        save(&p, &sample()).unwrap();
        assert_eq!(fs::metadata(&p).unwrap().mode() & 0o777, 0o640);
        assert_eq!(open(&link).unwrap().flatten(), sample().flatten());
    }

    #[test]
    fn refuses_to_flatten_animation_multipage_tiff_and_hi_depth_images_in_place() {
        let d = Scratch::new();
        let gif = d.0.join("animation.gif");
        let tif = d.0.join("pages.tif");
        let png = d.0.join("16bit.png");
        let wrong_ext = d.0.join("renamed.jpg");
        {
            let mut writer = image::codecs::gif::GifEncoder::new(File::create(&gif).unwrap());
            for value in [44, 99] {
                writer
                    .encode(&[value; 12], 2, 2, ExtendedColorType::Rgb8)
                    .unwrap();
            }
        }
        {
            let mut writer = tiff::encoder::TiffEncoder::new(File::create(&tif).unwrap()).unwrap();
            for value in [44, 99] {
                writer
                    .write_image::<tiff::encoder::colortype::RGB8>(2, 2, &[value; 12])
                    .unwrap();
            }
        }
        write_buffer_with_format(
            &mut File::create(&png).unwrap(),
            &[25; 8],
            2,
            2,
            ExtendedColorType::L16,
            ImageFormat::Png,
        )
        .unwrap();
        fs::copy(&png, &wrong_ext).unwrap();
        for path in [gif, tif, png, wrong_ext] {
            let before = fs::read(&path).unwrap();
            let doc = open(&path).unwrap();
            assert!(requires_copy(&path), "{}", path.display());
            assert!(save(&path, &doc).is_err());
            assert_eq!(fs::read(path).unwrap(), before);
        }
    }

    #[test]
    fn ordinary_repeated_saves_work_in_every_advertised_format() {
        let d = Scratch::new();
        for &(_, exts) in FORMATS {
            for &ext in exts {
                let p = d.0.join(format!("same.{ext}"));
                File::create(&p).unwrap();
                save(&p, &sample()).unwrap();
                assert!(!requires_copy(&p), "{ext}");
                save(&p, &Document::new(8, 8)).unwrap();
                assert_eq!(open(&p).unwrap().width, 8);
            }
        }
    }

    #[test]
    fn associated_tiff_alpha_is_not_applied_twice() {
        let d = Scratch::new();
        let p = d.0.join("associated.tif");
        {
            let mut writer = tiff::encoder::TiffEncoder::new(File::create(&p).unwrap()).unwrap();
            let mut image = writer
                .new_image::<tiff::encoder::colortype::RGB8>(2, 1)
                .unwrap();
            image
                .extra_samples(&[tiff::tags::ExtraSamples::AssociatedAlpha])
                .unwrap();
            image
                .write_data(&[100, 50, 5, 128, 10, 20, 30, 255])
                .unwrap();
        }
        let doc = open(&p).unwrap();
        assert_eq!(doc.pixel(0, 0), [199, 100, 10, 128]);
        assert_eq!(doc.pixel(1, 0), [10, 20, 30, 255]);
    }

    #[test]
    fn tiff_marks_alpha_for_non_rust_readers() {
        let d = Scratch::new();
        let p = d.0.join("alpha.tiff");
        save(&p, &sample()).unwrap();
        let mut reader = tiff::decoder::Decoder::new(File::open(&p).unwrap()).unwrap();
        let tags = reader
            .get_tag_u16_vec(tiff::tags::Tag::ExtraSamples)
            .unwrap();
        assert_eq!(tags, [2]); // Unassociated alpha, not separate image data.
    }

    #[test]
    fn project_save_error_after_metadata_does_not_replace_an_existing_file() {
        let d = Scratch::new();
        let p = d.0.join("prior.rpaint");
        let mut doc = sample();
        save(&p, &doc).unwrap();
        let old = fs::read(&p).unwrap();
        doc.layers[2].name = "x".repeat(MAX_NAME + 1);
        assert!(save(&p, &doc).is_err());
        assert_eq!(fs::read(&p).unwrap(), old);
        assert_eq!(d.0.read_dir().unwrap().count(), 1);
    }

    #[test]
    fn matte_alpha_and_odd_width_monochrome_rows_are_correct() {
        assert_eq!(
            on_white(vec![0, 20, 255, 0, 255, 0, 100, 128, 1, 2, 3, 255]),
            [255, 255, 255, 255, 127, 177, 1, 2, 3]
        );
        let d = Scratch::new();
        let p = d.0.join("stripes.pbm");
        let mut doc = Document::new(9, 2);
        doc.layers[0].pixels[8 * 4..8 * 4 + 3].fill(0);
        doc.layers[0].pixels[9 * 4..9 * 4 + 3].fill(0);
        save(&p, &doc).unwrap();
        assert_eq!(open(&p).unwrap().flatten(), doc.flatten());
    }
}
