//! Standalone straight-alpha sRGB raster editor. Storage order is RGBA,
//! row-major, with layer zero at the bottom. Input positions are pixel
//! centres; rectangles use half-open extents. Use edit_if_changed() for atomic
//! actions and a single checkpoint() for a multi-event brush stroke.
use std::collections::VecDeque;
use std::convert::TryInto;
use std::sync::Arc;

pub type Color = [u8; 4];
type Point = (i32, i32);
const CLEAR: Color = [0; 4];
pub const MAX_SIDE: u32 = 32768;
pub const MAX_PIXELS: usize = 64 * 1024 * 1024;
pub const MAX_LAYERS: usize = 256;
const HISTORY_BYTES: usize = 192 * 1024 * 1024;
const HISTORY_STEPS: usize = 80;
const MAX_BRUSH: u32 = 1024;

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Layer {
    pub name: String,
    pub visible: bool,
    pub pixels: Vec<u8>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Default)]
pub struct Rect {
    pub x: i32,
    pub y: i32,
    pub w: u32,
    pub h: u32,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Shape {
    Line,
    Rectangle,
    RoundedRectangle,
    Ellipse,
    Triangle,
    RightTriangle,
    Diamond,
    Pentagon,
    Hexagon,
    ArrowLeft,
    ArrowRight,
    ArrowUp,
    ArrowDown,
    Star,
    Heart,
    Lightning,
    SpeechBubble,
    Curve,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[allow(clippy::enum_variant_names)]
pub enum Brush {
    Pencil,
    Brush,
    Calligraphy,
    Airbrush,
    Marker,
    Crayon,
    Oil,
    Watercolor,
    Eraser,
}

#[derive(Clone, Debug)]
pub struct Document {
    pub width: u32,
    pub height: u32,
    pub layers: Vec<Layer>,
    pub active: usize,
    undo: VecDeque<Arc<Frame>>,
    redo: VecDeque<Arc<Frame>>,
    tip: Option<StrokeTip>,
}

#[derive(Debug)]
struct Frame {
    layers: Vec<(String, bool, Packed)>,
    width: u32,
    height: u32,
    active: usize,
    bytes: usize,
}

#[derive(Debug)]
enum Packed {
    Literal(Vec<u8>),
    Rle(Vec<u8>),
}

impl Packed {
    // Pack repeated RGBA pixels, not individual bytes. A high bit in a
    // length means the next 4 bytes repeat. Very noisy images stay raw.
    fn new(raw: &[u8]) -> Self {
        const REPEAT: u32 = 1 << 31;
        let (p, tail) = raw.as_chunks::<4>();
        debug_assert!(tail.is_empty());
        let mut encoded = Vec::new();
        let mut first = 0;
        let mut i = 0;
        while i + 2 < p.len() {
            if p[i] != p[i + 1] || p[i] != p[i + 2] {
                i += 1;
                // Don't wastefully scan a full photograph for unlikely runs.
                if i > 65_536 && first == 0 {
                    return Self::Literal(raw.to_vec());
                }
                continue;
            }
            if i > first {
                encoded.extend_from_slice(&((i - first) as u32).to_le_bytes());
                encoded.extend_from_slice(&raw[first * 4..i * 4]);
            }
            let start = i;
            i += 3;
            while i < p.len() && p[i] == p[start] {
                i += 1;
            }
            encoded.extend_from_slice(&(((i - start) as u32) | REPEAT).to_le_bytes());
            encoded.extend_from_slice(&p[start]);
            first = i;
            if encoded.len() >= raw.len() * 3 / 4 {
                return Self::Literal(raw.to_vec());
            }
        }
        if first == 0 || encoded.len() + (p.len() - first) * 4 + 4 >= raw.len() {
            return Self::Literal(raw.to_vec());
        }
        if first < p.len() {
            encoded.extend_from_slice(&((p.len() - first) as u32).to_le_bytes());
            encoded.extend_from_slice(&raw[first * 4..]);
        }
        encoded.shrink_to_fit();
        Self::Rle(encoded)
    }
    fn bytes(&self) -> usize {
        match self {
            Self::Literal(v) | Self::Rle(v) => v.capacity(),
        }
    }
    // A block is its encoded data and decoded byte length. Literal blocks
    // have matching lengths; repeated pixels store just the four RGBA bytes.
    fn runs(mut src: &[u8]) -> impl Iterator<Item = (&[u8], usize)> {
        std::iter::from_fn(move || {
            if src.is_empty() {
                return None;
            }
            let head = u32::from_le_bytes(src[..4].try_into().unwrap());
            let bytes = (head & 0x7fff_ffff) as usize * 4;
            let stored = if head >> 31 == 1 { 4 } else { bytes };
            let (block, tail) = src[4..].split_at(stored);
            src = tail;
            Some((block, bytes))
        })
    }

    fn unpack(&self, len: usize) -> Vec<u8> {
        let v = match self {
            Self::Literal(v) => return v.clone(),
            Self::Rle(v) => v,
        };
        let mut out = Vec::with_capacity(len);
        for (block, bytes) in Self::runs(v) {
            if bytes == block.len() {
                out.extend_from_slice(block);
            } else {
                let start = out.len();
                out.resize(start + bytes, 0);
                out[start..]
                    .as_chunks_mut::<4>()
                    .0
                    .fill(block.try_into().unwrap());
            }
        }
        debug_assert_eq!(out.len(), len);
        out
    }

    // Compare the staged snapshot without allocating an unpacked layer.
    fn matches(&self, mut pixels: &[u8]) -> bool {
        let v = match self {
            Self::Literal(v) => return pixels == v,
            Self::Rle(v) => v,
        };
        for (block, bytes) in Self::runs(v) {
            let Some((line, tail)) = pixels.split_at_checked(bytes) else {
                return false;
            };
            let equal = if bytes == block.len() {
                line == block
            } else {
                let color: Color = block.try_into().unwrap();
                line.as_chunks::<4>().0.iter().all(|&pixel| pixel == color)
            };
            if !equal {
                return false;
            }
            pixels = tail;
        }
        pixels.is_empty()
    }
}

impl Frame {
    fn new(doc: &Document) -> Arc<Self> {
        let mut bytes = std::mem::size_of::<Self>();
        let layers = doc
            .layers
            .iter()
            .map(|layer| {
                let pixels = Packed::new(&layer.pixels);
                bytes += pixels.bytes() + layer.name.len() + std::mem::size_of::<Layer>();
                (layer.name.clone(), layer.visible, pixels)
            })
            .collect();
        Arc::new(Self {
            layers,
            bytes,
            width: doc.width,
            height: doc.height,
            active: doc.active,
        })
    }

    fn matches(&self, doc: &Document) -> bool {
        if self.width != doc.width
            || self.height != doc.height
            || self.active != doc.active
            || self.layers.len() != doc.layers.len()
        {
            return false;
        }
        // Most edits touch only the active layer. Check it before scanning
        // every unchanged layer beneath it in a large project.
        let matches_layer = |i: usize| {
            let (name, visible, pixels) = &self.layers[i];
            let layer = &doc.layers[i];
            *name == layer.name && *visible == layer.visible && pixels.matches(&layer.pixels)
        };
        matches_layer(self.active)
            && (0..self.layers.len()).all(|i| i == self.active || matches_layer(i))
    }
}

/// Straight-alpha Porter-Duff source-over, retaining precision until the
/// final divide. A transparent source does not change hidden destination RGB.
fn over(dst: &mut Color, src: Color) {
    if src[3] == 0 {
        return;
    }
    if src[3] == 255 || dst[3] == 0 {
        *dst = src;
        return;
    }
    let a = u32::from(src[3]) * 255;
    let b = u32::from(dst[3]) * (255 - u32::from(src[3]));
    let sum = a + b;
    for i in 0..3 {
        dst[i] = ((a * u32::from(src[i]) + b * u32::from(dst[i]) + sum / 2) / sum) as u8;
    }
    dst[3] = ((sum + 127) / 255) as u8;
}

fn blend_slice(dest: &mut [u8], src: &[u8]) {
    for (d, s) in dest
        .as_chunks_mut::<4>()
        .0
        .iter_mut()
        .zip(src.as_chunks::<4>().0)
    {
        over(d, *s);
    }
}

// (destination x, destination y, source x, source y, width, height).
// Use i64 for clipping arbitrary signed cursor/clipboard coordinates.
fn clip(
    x: i32,
    y: i32,
    w: u32,
    h: u32,
    dw: u32,
    dh: u32,
) -> Option<(usize, usize, usize, usize, usize, usize)> {
    let (x, y) = (i64::from(x), i64::from(y));
    let (dx, dy) = (x.max(0), y.max(0));
    let (right, bottom) = (
        (x + i64::from(w)).min(i64::from(dw)),
        (y + i64::from(h)).min(i64::from(dh)),
    );
    if right <= dx || bottom <= dy {
        return None;
    }
    Some((
        dx as usize,
        dy as usize,
        (dx - x) as usize,
        (dy - y) as usize,
        (right - dx) as usize,
        (bottom - dy) as usize,
    ))
}

fn extract(src: &[u8], width: u32, height: u32, r: Rect) -> Vec<u8> {
    if !Document::valid_size(r.w, r.h) {
        return Vec::new();
    }
    let mut out = vec![0; r.w as usize * r.h as usize * 4];
    if let Some((sx, sy, dx, dy, w, h)) = clip(r.x, r.y, r.w, r.h, width, height) {
        for j in 0..h {
            let a = ((sy + j) * width as usize + sx) * 4;
            let b = ((dy + j) * r.w as usize + dx) * 4;
            out[b..b + w * 4].copy_from_slice(&src[a..a + w * 4]);
        }
    }
    out
}

impl Document {
    pub fn valid_size(w: u32, h: u32) -> bool {
        Self::valid_layers(w, h, 1)
    }
    pub fn valid_layers(w: u32, h: u32, count: usize) -> bool {
        (1..=MAX_SIDE).contains(&w)
            && (1..=MAX_SIDE).contains(&h)
            && (1..=MAX_LAYERS).contains(&count)
            && w as usize * h as usize <= MAX_PIXELS / count
    }
    pub fn can_resize(&self, w: u32, h: u32) -> bool {
        Self::valid_layers(w, h, self.layers.len())
    }
    pub fn can_add_layer(&self) -> bool {
        Self::valid_layers(self.width, self.height, self.layers.len() + 1)
    }
    /// For UI-created canvases, validate input before calling. Invalid sizes
    /// return a safe blank pixel rather than allocating unbounded memory.
    pub fn new(w: u32, h: u32) -> Self {
        let (w, h) = if Self::valid_size(w, h) {
            (w, h)
        } else {
            (1, 1)
        };
        Self::from_rgba(w, h, vec![255; w as usize * h as usize * 4]).unwrap()
    }
    pub fn from_rgba(w: u32, h: u32, rgba: Vec<u8>) -> Option<Self> {
        Self::from_layers(
            w,
            h,
            vec![Layer {
                name: "Фон".into(),
                visible: true,
                pixels: rgba,
            }],
            0,
        )
    }
    pub fn from_layers(w: u32, h: u32, layers: Vec<Layer>, active: usize) -> Option<Self> {
        if active >= layers.len()
            || !Self::valid_layers(w, h, layers.len())
            || layers
                .iter()
                .any(|l| l.pixels.len() != w as usize * h as usize * 4)
        {
            return None;
        }
        Some(Self {
            width: w,
            height: h,
            layers,
            active,
            undo: VecDeque::new(),
            redo: VecDeque::new(),
            tip: None,
        })
    }
    pub fn preview_clone(&self) -> Self {
        Self {
            width: self.width,
            height: self.height,
            layers: self.layers.clone(),
            active: self.active,
            undo: VecDeque::new(),
            redo: VecDeque::new(),
            tip: None,
        }
    }
    pub fn can_undo(&self) -> bool {
        !self.undo.is_empty()
    }
    pub fn can_redo(&self) -> bool {
        !self.redo.is_empty()
    }
    pub fn checkpoint(&mut self) {
        self.tip = None;
        self.push_checkpoint(Frame::new(self));
    }

    fn push_checkpoint(&mut self, before: Arc<Frame>) {
        self.redo.clear();
        self.undo.push_back(before);
        self.trim(true);
    }

    /// One synchronous edit, without nested checkpoints or history commands.
    /// Stage its inverse, but only invalidate redo and evict old history after
    /// a real document change. A rejected or identical edit is not a new branch.
    pub fn edit_if_changed(&mut self, edit: impl FnOnce(&mut Self)) -> bool {
        let before = Frame::new(self);
        let tip = self.tip.take();
        edit(self);
        if before.matches(self) {
            self.tip = tip;
            return false;
        }
        self.push_checkpoint(before);
        true
    }
    fn trim(&mut self, keep_undo: bool) {
        let mut bytes: usize = self.undo.iter().chain(&self.redo).map(|s| s.bytes).sum();
        // Keep at least the immediate inverse even for a single large photo.
        while self.undo.len() + self.redo.len() > 1
            && (self.undo.len() + self.redo.len() > HISTORY_STEPS || bytes > HISTORY_BYTES)
        {
            let drop_undo = if keep_undo {
                self.undo.len() > 1
            } else {
                self.redo.len() <= 1
            };
            let removed = if drop_undo {
                self.undo.pop_front()
            } else {
                self.redo.pop_front()
            };
            bytes -= removed.unwrap().bytes;
        }
    }
    fn restore(&mut self, snapshot: &Frame) {
        self.tip = None;
        self.layers.clear();
        self.width = snapshot.width;
        self.height = snapshot.height;
        self.active = snapshot.active;
        let len = self.width as usize * self.height as usize * 4;
        for (name, visible, pixels) in &snapshot.layers {
            self.layers.push(Layer {
                name: name.clone(),
                visible: *visible,
                pixels: pixels.unpack(len),
            });
        }
    }
    pub fn undo(&mut self) -> bool {
        let Some(frame) = self.undo.pop_back() else {
            return false;
        };
        self.redo.push_back(Frame::new(self));
        self.trim(false);
        self.restore(&frame);
        true
    }
    pub fn redo(&mut self) -> bool {
        let Some(frame) = self.redo.pop_back() else {
            return false;
        };
        self.undo.push_back(Frame::new(self));
        self.trim(true);
        self.restore(&frame);
        true
    }
    pub fn pixel(&self, x: i32, y: i32) -> Color {
        if x < 0 || y < 0 || x >= self.width as i32 || y >= self.height as i32 {
            return CLEAR;
        }
        let i = y as usize * self.width as usize + x as usize;
        let mut visible = self.layers.iter().filter(|l| l.visible);
        let Some(bottom) = visible.next() else {
            return CLEAR;
        };
        let mut result = bottom.pixels.as_chunks::<4>().0[i];
        for layer in visible {
            over(&mut result, layer.pixels.as_chunks::<4>().0[i]);
        }
        result
    }
    pub fn flatten(&self) -> Vec<u8> {
        let mut visible = self.layers.iter().filter(|l| l.visible);
        let Some(bottom) = visible.next() else {
            return vec![0; self.width as usize * self.height as usize * 4];
        };
        let mut out = bottom.pixels.clone();
        for layer in visible {
            blend_slice(&mut out, &layer.pixels);
        }
        out
    }
    pub fn add_layer(&mut self) {
        if !self.can_add_layer() {
            return;
        }
        self.active += 1;
        self.layers.insert(
            self.active,
            Layer {
                name: format!("Слой {}", self.layers.len() + 1),
                visible: true,
                pixels: vec![0; self.width as usize * self.height as usize * 4],
            },
        );
    }
    pub fn duplicate_layer(&mut self) {
        if !self.can_add_layer() {
            return;
        }
        let mut layer = self.layers[self.active].clone();
        layer.name.push_str(" — копия");
        self.active += 1;
        self.layers.insert(self.active, layer);
    }
    pub fn remove_layer(&mut self) {
        if self.layers.len() > 1 {
            self.layers.remove(self.active);
            self.active = self.active.min(self.layers.len() - 1);
        }
    }
    pub fn move_layer(&mut self, delta: i32) {
        let target =
            (self.active as i64 + i64::from(delta)).clamp(0, self.layers.len() as i64 - 1) as usize;
        if target != self.active {
            let l = self.layers.remove(self.active);
            self.layers.insert(target, l);
            self.active = target;
        }
    }
    pub fn merge_down(&mut self) {
        if self.active == 0 {
            return;
        }
        let src = self.layers.remove(self.active);
        self.active -= 1;
        let dest = &mut self.layers[self.active];
        // Merging layers never makes invisible content suddenly visible.
        if src.visible && !dest.visible {
            dest.pixels = src.pixels;
        } else if src.visible == dest.visible {
            blend_slice(&mut dest.pixels, &src.pixels);
        }
        dest.visible |= src.visible;
    }
    pub fn toggle_layer(&mut self, index: usize) {
        if let Some(l) = self.layers.get_mut(index) {
            l.visible = !l.visible;
        }
    }
    pub fn invert_colors(&mut self) {
        for color in self.layers[self.active].pixels.as_chunks_mut::<4>().0 {
            for c in &mut color[..3] {
                *c = 255 - *c;
            }
        }
    }
    pub fn copy_rect(&self, rect: Rect) -> Vec<u8> {
        extract(
            &self.layers[self.active].pixels,
            self.width,
            self.height,
            rect,
        )
    }
    pub fn clear_rect(&mut self, r: Rect) {
        if let Some((x, y, _, _, w, h)) = clip(r.x, r.y, r.w, r.h, self.width, self.height) {
            let p = &mut self.layers[self.active].pixels;
            for j in y..y + h {
                let i = (j * self.width as usize + x) * 4;
                p[i..i + w * 4].fill(0);
            }
        }
    }
    pub fn paste(&mut self, x: i32, y: i32, w: u32, h: u32, rgba: &[u8]) {
        if !Self::valid_size(w, h) || rgba.len() != w as usize * h as usize * 4 {
            return;
        }
        if let Some((dx, dy, sx, sy, width, height)) = clip(x, y, w, h, self.width, self.height) {
            let dest = &mut self.layers[self.active].pixels;
            for j in 0..height {
                let a = ((sy + j) * w as usize + sx) * 4;
                let b = ((dy + j) * self.width as usize + dx) * 4;
                blend_slice(&mut dest[b..b + width * 4], &rgba[a..a + width * 4]);
            }
        }
    }
    pub fn crop(&mut self, rect: Rect) {
        if !self.can_resize(rect.w, rect.h) {
            return;
        }
        if rect.x == 0 && rect.y == 0 && rect.w == self.width && rect.h == self.height {
            return;
        }
        for layer in &mut self.layers {
            layer.pixels = extract(&layer.pixels, self.width, self.height, rect);
        }
        self.width = rect.w;
        self.height = rect.h;
    }
    pub fn resize_canvas(&mut self, w: u32, h: u32) {
        self.crop(Rect { x: 0, y: 0, w, h });
    }
}

// Precompute taps for an alpha-correct bilinear resize. Sampling at pixel
// centres gives identity for unchanged dimensions and clamps the edges.
fn taps(old: usize, new: usize) -> Vec<(usize, usize, u32)> {
    (0..new)
        .map(|p| {
            let src =
                ((p as f64 + 0.5) * old as f64 / new as f64 - 0.5).clamp(0.0, (old - 1) as f64);
            let a = src as usize;
            (
                a,
                (a + 1).min(old - 1),
                ((src - a as f64) * 256.0).round() as u32,
            )
        })
        .collect()
}

fn bilinear(p: [Color; 4], x: u32, y: u32) -> Color {
    if x == 0 && y == 0 {
        return p[0];
    }
    let weights = [(256 - x) * (256 - y), x * (256 - y), (256 - x) * y, x * y];
    let mut total = 0;
    let mut premul = [0_u32; 3];
    for (c, w) in p.iter().copied().zip(weights) {
        let a = w * u32::from(c[3]);
        total += a;
        for j in 0..3 {
            premul[j] += a * u32::from(c[j]);
        }
    }
    let alpha = ((total + 32768) >> 16) as u8;
    if alpha == 0 {
        return CLEAR;
    }
    let mut color = [0, 0, 0, alpha];
    for j in 0..3 {
        color[j] = ((premul[j] + total / 2) / total) as u8;
    }
    color
}

impl Document {
    /// Insert a *new* bottom layer without painting over existing pixels.
    pub fn insert_background(&mut self, color: Color) {
        if !self.can_add_layer() {
            return;
        }
        let mut pixels = vec![0; self.width as usize * self.height as usize * 4];
        pixels.as_chunks_mut::<4>().0.fill(color);
        self.layers.insert(
            0,
            Layer {
                name: "Фон".into(),
                visible: true,
                pixels,
            },
        );
        self.active += 1;
    }
    pub fn set_background_visible(&mut self, visible: bool) {
        self.layers[0].visible = visible;
    }
    /// Repaint the entire bottom layer. Undoable when preceded by checkpoint.
    pub fn set_background(&mut self, color: Color) {
        self.layers[0].pixels.as_chunks_mut::<4>().0.fill(color);
    }
    pub fn resize_image(&mut self, w: u32, h: u32) {
        if !self.can_resize(w, h) || (w, h) == (self.width, self.height) {
            return;
        }
        let (sw, sh, dw, dh) = (
            self.width as usize,
            self.height as usize,
            w as usize,
            h as usize,
        );
        let xs = taps(sw, dw);
        let ys = taps(sh, dh);
        for layer in &mut self.layers {
            let from = layer.pixels.as_chunks::<4>().0;
            let mut out = vec![0; dw * dh * 4];
            for (row, &(y0, y1, fy)) in out.as_chunks_mut::<4>().0.chunks_exact_mut(dw).zip(&ys) {
                let top = &from[y0 * sw..(y0 + 1) * sw];
                let bottom = &from[y1 * sw..(y1 + 1) * sw];
                for (p, &(x0, x1, fx)) in row.iter_mut().zip(&xs) {
                    *p = bilinear([top[x0], top[x1], bottom[x0], bottom[x1]], fx, fy);
                }
            }
            layer.pixels = out;
        }
        self.width = w;
        self.height = h;
    }
    pub fn resize_image_nearest(&mut self, w: u32, h: u32) {
        if !self.can_resize(w, h) || (w, h) == (self.width, self.height) {
            return;
        }
        let (sw, sh, dw, dh) = (
            self.width as usize,
            self.height as usize,
            w as usize,
            h as usize,
        );
        for layer in &mut self.layers {
            let from = layer.pixels.as_chunks::<4>().0;
            let mut out = vec![0; dw * dh * 4];
            for (y, row) in out.as_chunks_mut::<4>().0.chunks_exact_mut(dw).enumerate() {
                let sy = (2 * y + 1) * sh / (2 * dh);
                for (x, p) in row.iter_mut().enumerate() {
                    let sx = (2 * x + 1) * sw / (2 * dw);
                    *p = from[sy * sw + sx];
                }
            }
            layer.pixels = out;
        }
        self.width = w;
        self.height = h;
    }
    /// Positive quarter-turns are clockwise in screen coordinates.
    pub fn rotate(&mut self, turns: i32) {
        let steps = turns.rem_euclid(4);
        if steps == 0 {
            return;
        }
        if steps == 2 {
            for layer in &mut self.layers {
                layer.pixels.as_chunks_mut::<4>().0.reverse();
            }
            return;
        }
        let (w, h) = (self.width as usize, self.height as usize);
        for layer in &mut self.layers {
            let mut out = vec![0; layer.pixels.len()];
            let dest = out.as_chunks_mut::<4>().0;
            let src = layer.pixels.as_chunks::<4>().0;
            for (y, row) in src.chunks_exact(w).enumerate() {
                for (x, &p) in row.iter().enumerate() {
                    let i = if steps == 1 {
                        x * h + (h - 1 - y)
                    } else {
                        (w - 1 - x) * h + y
                    };
                    dest[i] = p;
                }
            }
            layer.pixels = out;
        }
        std::mem::swap(&mut self.width, &mut self.height);
    }
    pub fn flip(&mut self, horizontal: bool) {
        let w = self.width as usize;
        let h = self.height as usize;
        for layer in &mut self.layers {
            let pixels = layer.pixels.as_chunks_mut::<4>().0;
            if horizontal {
                for row in pixels.chunks_exact_mut(w) {
                    row.reverse();
                }
            } else {
                for y in 0..h / 2 {
                    let (a, b) = pixels.split_at_mut((h - 1 - y) * w);
                    a[y * w..(y + 1) * w].swap_with_slice(&mut b[..w]);
                }
            }
        }
    }

    pub fn fill(&mut self, x: i32, y: i32, color: Color) {
        self.fill_tolerance(x, y, color, 0);
    }

    /// Iterative 4-connected flood. A bitset distinguishes visited pixels
    /// even if the replacement colour is itself within the tolerance.
    pub fn fill_tolerance(&mut self, x: i32, y: i32, color: Color, tol: u8) {
        if x < 0 || y < 0 || x >= self.width as i32 || y >= self.height as i32 {
            return;
        }
        let (w, h) = (self.width as usize, self.height as usize);
        let pixels = self.layers[self.active].pixels.as_chunks_mut::<4>().0;
        let start = y as usize * w + x as usize;
        let target = pixels[start];
        if tol == 0 && target == color {
            return;
        }
        if tol == 255 || (pixels[0] == target && pixels.iter().all(|&p| p == target)) {
            pixels.fill(color);
            return;
        }
        let matches = |c: Color| {
            if c[3] == 0 && target[3] == 0 {
                return true;
            }
            if tol == 0 {
                return c == target;
            }
            c.iter().zip(target).all(|(&a, b)| a.abs_diff(b) <= tol)
        };
        // Exact replacement outside the matching gamut doubles as a
        // visitation marker. Only allocate the extra 1 bit/pixel otherwise.
        let mut seen = if matches(color) {
            vec![0_u64; pixels.len().div_ceil(64)]
        } else {
            Vec::new()
        };
        let available = |i: usize, px: &[Color], seen: &[u64]| {
            (seen.is_empty() || seen[i / 64] & (1_u64 << (i % 64)) == 0) && matches(px[i])
        };
        let mut seeds = vec![start as u32];
        while let Some(seed) = seeds.pop() {
            let i = seed as usize;
            if !available(i, pixels, &seen) {
                continue;
            }
            let row = (i / w) * w;
            let mut first = i;
            let mut end = i + 1;
            while first > row && available(first - 1, pixels, &seen) {
                first -= 1;
            }
            while end < row + w && available(end, pixels, &seen) {
                end += 1;
            }
            pixels[first..end].fill(color);
            if !seen.is_empty() {
                for p in first..end {
                    seen[p / 64] |= 1_u64 << (p % 64);
                }
            }
            for next in [row.checked_sub(w), (row + w < w * h).then_some(row + w)]
                .iter()
                .copied()
                .flatten()
            {
                let mut in_run = false;
                for p in next + (first - row)..next + (end - row) {
                    let ok = available(p, pixels, &seen);
                    if ok && !in_run {
                        seeds.push(p as u32);
                    }
                    in_run = ok;
                }
            }
        }
    }
}

// A stable coordinate hash gives textured brushes reproducible previews.
fn noise(x: i32, y: i32, seed: u32) -> f64 {
    let mut bits =
        (x as u32).wrapping_mul(0x9e37_79b9) ^ (y as u32).wrapping_mul(0x85eb_ca6b) ^ seed;
    bits ^= bits >> 16;
    bits = bits.wrapping_mul(0x7feb_352d);
    bits ^= bits >> 15;
    bits = bits.wrapping_mul(0x846c_a68b);
    f64::from(bits ^ (bits >> 16)) / f64::from(u32::MAX)
}

fn paint_coverage(dst: &mut Color, mut color: Color, coverage: f64) {
    if coverage <= 0.0 {
        return;
    }
    if coverage < 1.0 {
        color[3] = (f64::from(color[3]) * coverage).round() as u8;
    }
    over(dst, color);
}

// Clip before Bresenham to keep out-of-bounds inputs inexpensive and
// differences comfortably inside the signed integer range.
fn line_points(a: Point, b: Point, w: i32, h: i32) -> Option<(Point, Point)> {
    let (x, y) = (f64::from(a.0), f64::from(a.1));
    let (dx, dy) = (f64::from(b.0) - x, f64::from(b.1) - y);
    let mut t0 = 0.0_f64;
    let mut t1 = 1.0_f64;
    for (p, q) in [
        (-dx, x),
        (dx, f64::from(w - 1) - x),
        (-dy, y),
        (dy, f64::from(h - 1) - y),
    ] {
        if p == 0.0 {
            if q < 0.0 {
                return None;
            }
        } else if p < 0.0 {
            t0 = t0.max(q / p);
        } else {
            t1 = t1.min(q / p);
        }
        if t0 > t1 {
            return None;
        }
    }
    let at = |t: f64| {
        (
            ((x + t * dx).round() as i32).clamp(0, w - 1),
            ((y + t * dy).round() as i32).clamp(0, h - 1),
        )
    };
    Some((at(t0), at(t1)))
}

fn erase(dst: &mut Color, strength: u8) {
    if strength == 0 {
        return;
    }
    dst[3] = ((u32::from(dst[3]) * (255 - u32::from(strength)) + 127) / 255) as u8;
    if dst[3] == 0 {
        *dst = CLEAR;
    }
}

// Retain only the footprint of the preceding dab, not a canvas-sized
// stencil. A marker held still or moved one pixel at a time must not
// become opaque merely because a device sent more pointer events.
#[derive(Clone, Copy, Debug, Default)]
struct Dab {
    original: Color,
    alpha: u8,
}
#[derive(Clone, Debug)]
struct StrokeTip {
    center: Point,
    brush: Brush,
    size: u32,
    color: Color,
    layer: usize,
    cells: Vec<Dab>,
}
impl StrokeTip {
    fn index(&self, x: i32, y: i32) -> Option<usize> {
        let n = i64::from(self.size) + 4;
        let x = i64::from(x) - i64::from(self.center.0) + n / 2;
        let y = i64::from(y) - i64::from(self.center.1) + n / 2;
        if x >= 0 && x < n && y >= 0 && y < n {
            Some((y * n + x) as usize)
        } else {
            None
        }
    }
}
fn hairline(
    px: &mut [Color],
    w: i32,
    h: i32,
    a: Point,
    b: Point,
    mut dab: impl FnMut(i32, i32, &mut Color),
) {
    let Some(((mut x, mut y), (x1, y1))) = line_points(a, b, w, h) else {
        return;
    };
    let (dx, dy) = ((x1 - x).abs(), -(y1 - y).abs());
    let (sx, sy) = ((x1 - x).signum(), (y1 - y).signum());
    let mut err = dx + dy;
    loop {
        let dst = &mut px[(y * w + x) as usize];
        dab(x, y, dst);
        if x == x1 && y == y1 {
            break;
        }
        let twice = err * 2;
        if twice >= dy {
            err += dy;
            x += sx;
        }
        if twice <= dx {
            err += dx;
            y += sy;
        }
    }
}

impl Document {
    /// Cover a swept nib using the distance to the segment rather than
    /// stamping at fixed intervals. The cost scales with painted area,
    /// not stroke length times the full area of the brush.
    pub fn stroke(&mut self, brush: Brush, from: Point, to: Point, size: u32, color: Color) {
        let w = self.width as i32;
        let h = self.height as i32;
        let active = self.active;
        let px = self.layers[active].pixels.as_chunks_mut::<4>().0;
        let size = size.clamp(1, MAX_BRUSH);
        let previous = self.tip.take().filter(|t| {
            from != to
                && t.center == from
                && t.brush == brush
                && t.size == size
                && t.color == color
                && t.layer == active
        });
        // Only a pointer-down dot starts a tracked gesture. Shape edges
        // and self-contained programmatic lines do not need a stencil.
        if (from == to || previous.is_some())
            && (color[3] < 255 || !matches!(brush, Brush::Pencil | Brush::Eraser))
        {
            self.tip = Some(StrokeTip {
                center: to,
                brush,
                size,
                color,
                layer: self.active,
                cells: vec![Dab::default(); (size as usize + 4).pow(2)],
            });
        }
        let current = &mut self.tip;
        let mut dab = |x: i32, y: i32, dst: &mut Color, ink: Color| {
            if let Some(tip) = current.as_mut() {
                let old = previous
                    .as_ref()
                    .and_then(|t| t.index(x, y).map(|i| t.cells[i]))
                    .unwrap_or_default();
                let base = if old.alpha > 0 { old.original } else { *dst };
                if let Some(i) = tip.index(x, y) {
                    tip.cells[i] = Dab {
                        original: base,
                        alpha: old.alpha.max(ink[3]),
                    };
                }
                if ink[3] <= old.alpha {
                    return;
                }
                *dst = base;
            }
            if brush == Brush::Eraser {
                erase(dst, ink[3]);
            } else {
                over(dst, ink);
            }
        };
        if size == 1 && matches!(brush, Brush::Pencil | Brush::Eraser) {
            hairline(px, w, h, from, to, |x, y, dst| dab(x, y, dst, color));
            return;
        }
        let radius = f64::from(size) * 0.5;
        let shift = if size.is_multiple_of(2) { 0.5 } else { 0.0 };
        let (ax, ay) = (f64::from(from.0) + shift, f64::from(from.1) + shift);
        let (bx, by) = (f64::from(to.0) + shift, f64::from(to.1) + shift);
        let (dx, dy) = (bx - ax, by - ay);
        let nib = |x: f64, y: f64| match brush {
            Brush::Calligraphy if size >= 3 => {
                let v = std::f64::consts::FRAC_1_SQRT_2;
                ((x - y) * v, (x + y) * v * 3.1)
            }
            _ => (x, y),
        };
        let (vx, vy) = nib(dx, dy);
        let len_sq = vx * vx + vy * vy;
        let pad = radius + 1.0;
        let ymin = ((ay.min(by) - pad).ceil() as i32).max(0);
        let ymax = ((ay.max(by) + pad).floor() as i32).min(h - 1);
        for y in ymin..=ymax {
            let fy = f64::from(y);
            // Restrict each scanline to the horizontal footprint of the
            // segment inside this height band. In particular, distant
            // diagonal strokes shouldn't scan an entire screen-sized box.
            let (xmin, xmax) = if dy.abs() < 1e-12 {
                (ax.min(bx), ax.max(bx))
            } else {
                let x1 = ax + dx * ((fy - ay - pad) / dy).clamp(0.0, 1.0);
                let x2 = ax + dx * ((fy - ay + pad) / dy).clamp(0.0, 1.0);
                (x1.min(x2), x1.max(x2))
            };
            let x0 = ((xmin - pad).ceil() as i32).max(0);
            let x1 = ((xmax + pad).floor() as i32).min(w - 1);
            for x in x0..=x1 {
                let (u, v) = nib(f64::from(x) - ax, fy - ay);
                let t = if len_sq > 0.0 {
                    ((u * vx + v * vy) / len_sq).clamp(0.0, 1.0)
                } else {
                    0.0
                };
                let (ox, oy) = (u - t * vx, v - t * vy);
                let dst = &mut px[(y * w + x) as usize];
                if brush == Brush::Eraser {
                    if ox.abs().max(oy.abs()) < radius {
                        dab(x, y, dst, color);
                    }
                    continue;
                }
                let d = (ox * ox + oy * oy).sqrt();
                if d >= radius + 0.5 {
                    continue;
                }
                let edge = (radius + 0.5 - d).min(1.0);
                let mut ink = color;
                let coverage = match brush {
                    Brush::Pencil => {
                        if d <= radius {
                            1.0
                        } else {
                            0.0
                        }
                    }
                    Brush::Brush | Brush::Calligraphy => edge,
                    Brush::Marker => edge * 0.52,
                    Brush::Watercolor => {
                        let wet = (1.0 - d / (radius + 0.5)).max(0.0);
                        edge * (0.14 + 0.28 * wet) * (0.78 + 0.22 * noise(x, y, 153))
                    }
                    Brush::Oil => {
                        let ripple = noise(x / 7, y, 2061);
                        let tone = 0.87 + 0.22 * ripple;
                        for c in &mut ink[..3] {
                            *c = (f64::from(*c) * tone).round().min(255.0) as u8;
                        }
                        edge * (0.64 + 0.36 * ripple)
                    }
                    Brush::Crayon => edge * (0.05 + 0.95 * noise(x, y, 401)),
                    Brush::Airbrush => {
                        let amt = (1.0 - d / (radius + 0.5)).max(0.0);
                        if d < 0.8 || noise(x, y, 319) < 0.40 * amt {
                            edge * (0.45 + 0.55 * amt)
                        } else {
                            0.0
                        }
                    }
                    Brush::Eraser => unreachable!(),
                };
                ink[3] = (f64::from(ink[3]) * coverage).round() as u8;
                dab(x, y, dst, ink);
            }
        }
    }

    /// Cubic Bézier with two user-controlled bends, sampled more densely on
    /// long paths. Consecutive samples always connect (even for huge inputs).
    pub fn curve(&mut self, from: Point, c1: Point, c2: Point, to: Point, size: u32, color: Color) {
        let length = |p: Point, q: Point| {
            (f64::from(q.0) - f64::from(p.0)).hypot(f64::from(q.1) - f64::from(p.1))
        };
        let n = ((length(from, c1) + length(c1, c2) + length(c2, to)).sqrt() * 3.0)
            .ceil()
            .clamp(8.0, 1024.0) as usize;
        let mut last = from;
        for i in 1..=n {
            let t = i as f64 / n as f64;
            let u = 1.0 - t;
            let value = |a: i32, b: i32, c: i32, d: i32| {
                (u * u * u * f64::from(a)
                    + 3.0 * u * u * t * f64::from(b)
                    + 3.0 * u * t * t * f64::from(c)
                    + t * t * t * f64::from(d))
                .round() as i32
            };
            let pt = (
                value(from.0, c1.0, c2.0, to.0),
                value(from.1, c1.1, c2.1, to.1),
            );
            if pt != last || (i == 1 && from == to && from == c1 && from == c2) {
                self.stroke(Brush::Brush, last, pt, size, color);
                last = pt;
            }
        }
    }
}

impl Document {
    /// Closed polygon, even-odd winding (including self-intersections).
    pub fn polygon(
        &mut self,
        pts: &[Point],
        size: u32,
        outline: Option<Color>,
        fill: Option<Color>,
    ) {
        if pts.is_empty() {
            return;
        }
        if pts.len() < 3 {
            if let Some(ink) = outline.or(fill) {
                self.stroke(Brush::Brush, pts[0], pts[pts.len() - 1], size, ink);
            }
            return;
        }
        let edges = || {
            pts.iter()
                .copied()
                .zip(pts.iter().copied().cycle().skip(1))
                .take(pts.len())
        };
        if let Some(color) = fill {
            let ymin = pts.iter().map(|p| p.1).min().unwrap().max(0);
            let max_pt = pts.iter().map(|p| p.1).max().unwrap();
            let ymax = max_pt.min(self.height as i32 - 1);
            let mut xs = Vec::with_capacity(pts.len().min(4096));
            let w = self.width as i32;
            let px = self.layers[self.active].pixels.as_chunks_mut::<4>().0;
            for y in ymin..=ymax {
                xs.clear();
                let scan = f64::from(y) - if y == max_pt { 1e-6 } else { 0.0 };
                for ((x0, y0), (x1, y1)) in edges() {
                    let (ya, yb) = (f64::from(y0), f64::from(y1));
                    if (ya > scan) != (yb > scan) {
                        let t = (scan - ya) / (yb - ya);
                        xs.push(f64::from(x0) + (f64::from(x1) - f64::from(x0)) * t);
                    }
                }
                xs.sort_unstable_by(f64::total_cmp);
                for span in xs.as_chunks::<2>().0 {
                    let a = ((span[0] - 1e-6).ceil() as i32).max(0);
                    let b = ((span[1] + 1e-6).floor() as i32).min(w - 1);
                    if b < a {
                        continue;
                    }
                    let row = &mut px[(y * w + a) as usize..=(y * w + b) as usize];
                    if color[3] == 255 {
                        row.fill(color);
                    } else {
                        for p in row {
                            over(p, color);
                        }
                    }
                }
            }
        }
        if let Some(color) = outline {
            for (p, q) in edges() {
                if p != q {
                    self.stroke(Brush::Brush, p, q, size, color);
                }
            }
        }
    }

    pub fn shape(
        &mut self,
        kind: Shape,
        from: Point,
        to: Point,
        size: u32,
        outline: Option<Color>,
        fill: Option<Color>,
    ) {
        let Some(ink) = outline.or(fill) else {
            return;
        };
        let size = size.clamp(1, MAX_BRUSH);
        let x0 = f64::from(from.0.min(to.0));
        let y0 = f64::from(from.1.min(to.1));
        let x1 = f64::from(from.0.max(to.0));
        let y1 = f64::from(from.1.max(to.1));
        let (w, h) = (x1 - x0, y1 - y0);
        if kind == Shape::Line || w == 0.0 || h == 0.0 {
            self.stroke(Brush::Brush, from, to, size, ink);
            return;
        }
        if kind == Shape::Curve {
            self.curve(from, (from.0, to.1), (to.0, from.1), to, size, ink);
            return;
        }
        if matches!(
            kind,
            Shape::Rectangle | Shape::RoundedRectangle | Shape::Ellipse
        ) {
            let (cx, cy) = ((x0 + x1) / 2.0, (y0 + y1) / 2.0);
            let (rx, ry) = (w / 2.0, h / 2.0);
            let corner = if kind == Shape::RoundedRectangle {
                (rx.min(ry) * 0.35).min(36.0)
            } else {
                0.0
            };
            let half = if outline.is_some() {
                f64::from(size) / 2.0
            } else {
                0.0
            };
            let top = ((y0 - half - 1.0).floor() as i32).max(0);
            let bottom = ((y1 + half + 1.0).ceil() as i32).min(self.height as i32 - 1);
            let left = ((x0 - half - 1.0).floor() as i32).max(0);
            let right = ((x1 + half + 1.0).ceil() as i32).min(self.width as i32 - 1);
            let px = self.layers[self.active].pixels.as_chunks_mut::<4>().0;
            if left > right {
                return;
            }
            // Evaluate distance only across a narrow contour. The interior
            // of a full-HD oval can be copied as spans instead of computing
            // two square roots for each of its two million pixels. Bounds
            // follow from |grad r| <= 1 / min(rx,ry) for a normalized ellipse.
            let band = half + 1.0;
            let threshold = band / rx.min(ry);
            let clipped = |x: f64| (x as i32).clamp(left, right + 1);
            for y in top..=bottom {
                let v = (f64::from(y) - cy).abs();
                let (outer, inner) = if kind == Shape::Ellipse {
                    let scaled = v / ry;
                    let hi = 1.0 + threshold;
                    let lo = 1.0 - threshold;
                    if scaled > hi {
                        continue;
                    }
                    let span = |r: f64| rx * (r * r - scaled * scaled).max(0.0).sqrt();
                    (span(hi), if scaled < lo { span(lo) } else { -1.0 })
                } else {
                    let inner = if v > ry - band {
                        -1.0
                    } else if v > ry - corner {
                        rx - corner - band
                    } else {
                        rx - band
                    };
                    (rx + band, inner)
                };
                let begin = clipped((cx - outer).floor());
                let end = clipped((cx + outer).ceil() + 1.0);
                if begin >= end {
                    continue;
                }
                let (mid0, mid1) = if inner >= 0.0 {
                    (
                        clipped((cx - inner).ceil()),
                        clipped((cx + inner).floor() + 1.0),
                    )
                } else {
                    (begin, begin)
                };
                if let (Some(c), true) = (fill, mid0 < mid1) {
                    let base = y as usize * self.width as usize;
                    let row = &mut px[base + mid0 as usize..base + mid1 as usize];
                    if c[3] == 255 {
                        row.fill(c);
                    } else {
                        for p in row {
                            over(p, c);
                        }
                    }
                }
                for x in (begin..mid0).chain(mid1..end) {
                    let u = (f64::from(x) - cx).abs();
                    let distance = if kind == Shape::Ellipse {
                        // Distance approximation normalized by the local
                        // gradient, keeping outline width near-constant.
                        let (a, b) = (u / rx, v / ry);
                        let r = (a * a + b * b).sqrt();
                        let (gx, gy) = (a / rx, b / ry);
                        if r < 1e-10 {
                            -rx.min(ry)
                        } else {
                            r * (r - 1.0) / (gx * gx + gy * gy).sqrt()
                        }
                    } else {
                        let (a, b) = (u - rx + corner, v - ry + corner);
                        let (dx, dy) = (a.max(0.), b.max(0.));
                        (dx * dx + dy * dy).sqrt() + a.max(b).min(0.) - corner
                    };
                    let dst = &mut px[(y as usize * self.width as usize) + x as usize];
                    if let Some(c) = fill {
                        paint_coverage(dst, c, 1.0 - distance);
                    }
                    if let Some(c) = outline {
                        paint_coverage(dst, c, half + 0.5 - distance.abs());
                    }
                }
            }
            return;
        }

        let path = shape_path(kind, from, to);
        self.polygon(&path, size, outline, fill);
    }
}

/// Vertices shared by the UI's vector preview and the final raster.
/// Closed contours are returned without repeating the initial point.
/// Ellipses, rectangles, lines and cubic curves have direct renderers.
pub fn shape_path(kind: Shape, from: Point, to: Point) -> Vec<Point> {
    let x0 = f64::from(from.0.min(to.0));
    let y0 = f64::from(from.1.min(to.1));
    let x1 = f64::from(from.0.max(to.0));
    let y1 = f64::from(from.1.max(to.1));
    let (w, h) = (x1 - x0, y1 - y0);
    let point = |u: f64, v: f64| ((x0 + u * w).round() as i32, (y0 + v * h).round() as i32);

    if w == 0.0 || h == 0.0 {
        return vec![from, to];
    }
    let mut path = Vec::with_capacity(24);
    let points: &[(f64, f64)] = match kind {
        Shape::Triangle => &[(0.5, 0.), (1., 1.), (0., 1.)],
        Shape::RightTriangle => &[(0., 0.), (1., 1.), (0., 1.)],
        Shape::Diamond => &[(0.5, 0.), (1., 0.5), (0.5, 1.), (0., 0.5)],
        Shape::Pentagon => &[(0.5, 0.), (1., 0.38), (0.81, 1.), (0.19, 1.), (0., 0.38)],
        Shape::Hexagon => &[
            (0.25, 0.),
            (0.75, 0.),
            (1., 0.5),
            (0.75, 1.),
            (0.25, 1.),
            (0., 0.5),
        ],
        Shape::ArrowLeft | Shape::ArrowRight | Shape::ArrowUp | Shape::ArrowDown => {
            for (u, v) in [
                (0., 0.27),
                (0.57, 0.27),
                (0.57, 0.),
                (1., 0.5),
                (0.57, 1.),
                (0.57, 0.73),
                (0., 0.73),
            ] {
                path.push(match kind {
                    Shape::ArrowLeft => point(1. - u, v),
                    Shape::ArrowUp => point(v, 1. - u),
                    Shape::ArrowDown => point(v, u),
                    _ => point(u, v),
                });
            }
            &[]
        }
        Shape::Star => &[
            (0.50, 0.),
            (0.62, 0.37),
            (1., 0.38),
            (0.70, 0.61),
            (0.81, 1.),
            (0.5, 0.76),
            (0.19, 1.),
            (0.3, 0.61),
            (0., 0.38),
            (0.38, 0.37),
        ],
        Shape::Lightning => &[
            (0.53, 0.),
            (1., 0.),
            (0.57, 0.42),
            (0.92, 0.42),
            (0.17, 1.),
            (0.40, 0.57),
            (0.05, 0.57),
        ],
        Shape::SpeechBubble => &[
            (0.05, 0.),
            (0.95, 0.),
            (1., 0.07),
            (1., 0.69),
            (0.95, 0.76),
            (0.49, 0.76),
            (0.19, 1.),
            (0.25, 0.76),
            (0.05, 0.76),
            (0., 0.69),
            (0., 0.07),
        ],
        Shape::Heart => {
            let n = (w.max(h).sqrt() * 9.).clamp(32., 512.) as usize;
            for i in 0..n {
                let t = std::f64::consts::TAU * i as f64 / n as f64;
                let x = 0.5 + 0.5 * t.sin().powi(3);
                let y = 13. * t.cos() - 5. * (2. * t).cos() - 2. * (3. * t).cos() - (4. * t).cos();
                path.push(point(x, (11.924 - y) / 28.924));
            }
            &[]
        }
        _ => return Vec::new(),
    };
    path.extend(points.iter().map(|&(x, y)| point(x, y)));
    path.dedup();

    path
}

#[cfg(test)]
mod tests {
    use super::*;
    const RED: Color = [255, 0, 0, 255];
    const BLUE: Color = [0, 0, 255, 255];
    const WHITE: Color = [255; 4];
    const BLACK: Color = [0, 0, 0, 255];

    fn patterned(w: u32, h: u32) -> Document {
        Document::from_rgba(
            w,
            h,
            (0..w * h)
                .flat_map(|i| [(i + 1) as u8, 0, 0, 255])
                .collect(),
        )
        .unwrap()
    }
    fn ids(doc: &Document) -> Vec<u8> {
        doc.layers[doc.active]
            .pixels
            .as_chunks::<4>()
            .0
            .iter()
            .map(|p| p[0])
            .collect()
    }
    fn rect(x: i32, y: i32, w: u32, h: u32) -> Rect {
        Rect { x, y, w, h }
    }
    fn rng(state: &mut u32) -> u32 {
        *state = state.wrapping_mul(1_664_525).wrapping_add(1_013_904_223);
        *state
    }

    #[test]
    fn size_and_layer_guards_reject_invalid_geometry() {
        assert!(!Document::valid_size(0, 1));
        assert!(!Document::valid_size(1, 0));
        assert!(!Document::valid_size(u32::MAX, u32::MAX));
        assert!(!Document::valid_size(32768, 32768));
        assert!(Document::valid_layers(4096, 4096, 4));
        assert!(!Document::valid_layers(4096, 4096, 5));
        assert!(!Document::valid_layers(1, 1, 0));
        assert!(!Document::valid_layers(1, 1, usize::MAX));
        assert!(Document::from_layers(1, 1, vec![], 0).is_none());
        assert!(Document::from_rgba(2, 2, vec![0; 15]).is_none());
        let mut d = Document::new(0, 0);
        assert_eq!((d.width, d.height), (1, 1));
        let old = d.layers.clone();
        d.paste(0, 0, u32::MAX, u32::MAX, &[]);
        d.paste(0, 0, 1, 1, &[1, 2, 3]);
        d.crop(rect(0, 0, 0, 1));
        d.resize_canvas(u32::MAX, 0);
        d.resize_image(1, u32::MAX);
        d.toggle_layer(usize::MAX);
        d.remove_layer();
        d.merge_down();
        assert_eq!(d.layers, old);
        assert_eq!(d.pixel(-1, 0), CLEAR);
        assert!(d.copy_rect(rect(0, 0, u32::MAX, 5)).is_empty());
    }
    #[test]
    fn layer_slots_at_limit_do_not_allocate_more() {
        let mut d = Document::new(1, 1);
        for _ in 1..MAX_LAYERS {
            d.add_layer();
        }
        assert!(!d.can_add_layer());
        d.add_layer();
        d.duplicate_layer();
        d.insert_background(RED);
        assert_eq!(d.layers.len(), MAX_LAYERS);
        assert_eq!(d.active, MAX_LAYERS - 1);
        assert!(!d.can_resize(513, 512));
    }
    #[test]
    fn alpha_correct_composition_visibility_and_merge() {
        let mut d = Document::new(3, 3);
        d.fill(0, 0, BLUE);
        d.add_layer();
        d.paste(1, 1, 1, 1, &[255, 0, 0, 128]);
        assert_eq!(d.pixel(1, 1), [128, 0, 127, 255]);
        assert_eq!(d.pixel(0, 1), BLUE);
        d.toggle_layer(0);
        assert_eq!(d.pixel(1, 1), [255, 0, 0, 128]);
        assert_eq!(d.pixel(2, 2), CLEAR);
        d.toggle_layer(1);
        assert_eq!(d.flatten(), vec![0; 36]);
        d.toggle_layer(0);
        d.toggle_layer(1);
        let before = d.flatten();
        d.merge_down();
        assert_eq!(before, d.flatten());
        assert_eq!(d.layers.len(), 1);
        assert_eq!(d.active, 0);
        d.invert_colors();
        assert_eq!(d.pixel(0, 0), [255, 255, 0, 255]);
    }
    #[test]
    fn every_displayed_pixel_matches_flatten() {
        let mut d = Document::new(31, 13);
        let mut seed = 123;
        for _ in 0..5 {
            d.add_layer();
            for c in &mut d.layers[d.active].pixels {
                *c = (rng(&mut seed) >> 24) as u8;
            }
        }
        for visibility in 0..64 {
            for (i, l) in d.layers.iter_mut().enumerate() {
                l.visible = visibility & (1 << i) != 0;
            }
            let flat = d.flatten();
            for (i, color) in flat.as_chunks::<4>().0.iter().enumerate() {
                assert_eq!(*color, d.pixel(i as i32 % 31, i as i32 / 31));
            }
        }
    }
    #[test]
    fn source_over_keeps_straight_alpha_for_translucent_layers() {
        let mut d = [0, 0, 255, 128];
        over(&mut d, [255, 0, 0, 128]);
        assert_eq!(d, [170, 0, 85, 192]);
        let mut empty = [60, 80, 10, 0];
        over(&mut empty, [77, 30, 40, 1]);
        assert_eq!(empty, [77, 30, 40, 1]);
        over(&mut empty, [255, 255, 255, 0]);
        assert_eq!(empty, [77, 30, 40, 1]);
    }
    #[test]
    fn background_and_reorder_keep_active_layer() {
        let mut d = Document::new(2, 2);
        d.clear_rect(rect(0, 0, 1, 1));
        d.insert_background(BLUE);
        assert_eq!(d.active, 1);
        assert_eq!(d.pixel(0, 0), BLUE);
        assert_eq!(d.pixel(1, 1), WHITE);
        d.set_background_visible(false);
        assert_eq!(d.pixel(0, 0), CLEAR);
        d.set_background_visible(true);
        d.set_background(RED);
        assert_eq!(d.pixel(0, 0), RED);
        d.move_layer(i32::MIN);
        assert_eq!(d.active, 0);
        assert_eq!(d.pixel(1, 1), RED);
        d.move_layer(i32::MAX);
        assert_eq!(d.active, 1);
        d.duplicate_layer();
        assert_eq!(d.active, 2);
        d.clear_rect(rect(0, 0, 2, 2));
        assert_eq!(d.pixel(1, 1), WHITE);
        d.remove_layer();
        assert_eq!(d.active, 1);
    }
    #[test]
    fn raw_and_compressed_history_roundtrip_bytes() {
        let mut seed = 1;
        for count in [1, 2, 3, 7, 32, 89, 128, 255, 1024, 65_539] {
            for threshold in [0, 1, 8, 66, 100] {
                let mut raw = Vec::new();
                let mut current = CLEAR;
                for _ in 0..count {
                    if rng(&mut seed) % 100 < threshold {
                        current = rng(&mut seed).to_le_bytes();
                    }
                    raw.extend_from_slice(&current);
                }
                let packed = Packed::new(&raw);
                assert_eq!(packed.unpack(raw.len()), raw);
                assert!(packed.matches(&raw));
                assert!(!packed.matches(&raw[1..]));
                let last = raw.len() - 1;
                raw[last] ^= 1;
                assert!(!packed.matches(&raw));
            }
        }
        assert!(Packed::new(&vec![0; 200_000]).bytes() < 100);
    }
    #[test]
    fn no_op_preserves_both_history_stacks_and_later_edits_branch_once() {
        let mut d = Document::new(32, 32);
        assert!(d.edit_if_changed(Document::duplicate_layer));
        assert!(d.edit_if_changed(|doc| doc.toggle_layer(0)));
        assert!(d.undo());
        // A symmetric rotation on a uniform canvas, and a rejected layer move.
        assert!(!d.edit_if_changed(|doc| doc.rotate(1)));
        assert!(!d.edit_if_changed(|doc| doc.move_layer(1)));
        assert!(d.redo());
        assert!(!d.layers[0].visible);
        assert!(d.undo());
        assert!(d.edit_if_changed(|doc| doc.layers[0].name.push('!')));
        assert!(!d.can_redo());
        assert!(d.undo());
        assert!(d.layers[0].visible);
        assert!(!d.layers[0].name.ends_with('!'));
        assert!(d.undo());
        assert_eq!(d.layers.len(), 1);
        assert!(!d.can_undo());
        // Identical pixels, different dimensions, still a real edit.
        let mut d = Document::new(8, 4);
        assert!(d.edit_if_changed(|doc| doc.rotate(1)));
        assert_eq!((d.width, d.height), (4, 8));
        assert!(d.undo());
        assert_eq!((d.width, d.height), (8, 4));
    }
    #[test]
    fn undo_redo_restore_every_layer_and_geometry_atomically() {
        let mut d = patterned(12, 9);
        let initial = d.layers.clone();
        d.checkpoint();
        d.add_layer();
        d.fill(5, 5, [12, 90, 120, 56]);
        d.toggle_layer(0);
        d.layers[1].name = "Слой \u{2603}".into();
        d.rotate(1);
        let rotated = d.layers.clone();
        assert!(d.can_undo());
        assert!(!d.can_redo());
        assert!(!d.preview_clone().can_undo());
        assert!(d.undo());
        assert_eq!(d.layers, initial);
        assert!(!d.undo());
        assert_eq!((d.width, d.height, d.active), (12, 9, 0));
        assert!(d.redo());
        assert_eq!(d.layers, rotated);
        assert_eq!((d.width, d.height, d.active), (9, 12, 1));
        assert!(!d.redo());
        assert!(d.undo());
        d.checkpoint();
        d.resize_canvas(7, 6);
        assert!(!d.can_redo());
        assert!(d.undo());
        assert_eq!(d.layers, initial);
    }
    #[test]
    fn history_length_bounded_and_bidirectional() {
        let mut d = Document::new(1, 1);
        for i in 1..=200 {
            d.checkpoint();
            d.fill(0, 0, [i, 7, 42, 255]);
        }
        for _ in 0..HISTORY_STEPS {
            assert!(d.undo());
        }
        assert!(!d.undo());
        assert_eq!(d.pixel(0, 0)[0], 120);
        for _ in 0..HISTORY_STEPS {
            assert!(d.redo());
        }
        assert!(!d.redo());
        assert_eq!(d.pixel(0, 0)[0], 200);
    }
    #[test]
    fn crop_and_clipboard_preserve_offsets_and_clip() {
        let mut d = patterned(3, 2);
        let p = d.copy_rect(rect(-1, -1, 3, 3));
        assert_eq!(p.len(), 36);
        assert_eq!(
            p.as_chunks::<4>()
                .0
                .iter()
                .map(|c| c[0])
                .collect::<Vec<_>>(),
            [0, 0, 0, 0, 1, 2, 0, 4, 5]
        );
        d.clear_rect(rect(i32::MAX, i32::MAX, u32::MAX, u32::MAX));
        assert_eq!(ids(&d), [1, 2, 3, 4, 5, 6]);
        d.clear_rect(rect(1, -1, 5, 2));
        assert_eq!(ids(&d), [1, 0, 0, 4, 5, 6]);
        d.paste(-1, -1, 3, 3, &p);
        assert_eq!(ids(&d), [1, 2, 0, 4, 5, 6]);
        d.crop(rect(1, 0, 2, 3));
        assert_eq!(ids(&d), [2, 0, 5, 6, 0, 0]);
        d.resize_canvas(3, 2);
        assert_eq!(ids(&d), [2, 0, 0, 5, 6, 0]);
        d.crop(rect(i32::MIN, i32::MIN, 3, 2));
        assert_eq!(d.flatten(), vec![0; 24]);
    }
    #[test]
    fn rotation_and_mirrors_handle_non_square_and_hidden_layers() {
        let mut d = patterned(3, 2);
        d.duplicate_layer();
        d.toggle_layer(0);
        let start = d.layers.clone();
        d.rotate(1);
        assert_eq!(ids(&d), [4, 1, 5, 2, 6, 3]);
        assert_eq!(d.layers[0].pixels, d.layers[1].pixels);
        d.rotate(-1);
        assert_eq!(d.layers, start);
        d.rotate(2);
        assert_eq!(ids(&d), [6, 5, 4, 3, 2, 1]);
        d.flip(true);
        assert_eq!(ids(&d), [4, 5, 6, 1, 2, 3]);
        d.flip(false);
        assert_eq!(d.layers, start);
        for _ in 0..4 {
            d.rotate(-5);
        }
        assert_eq!(d.layers, start);
    }
    #[test]
    fn resize_resamples_premultiplied_then_returns_straight_rgba() {
        let mut d = Document::from_rgba(2, 1, vec![255, 0, 0, 255, 0, 0, 255, 0]).unwrap();
        d.resize_image(3, 3);
        assert_eq!(d.pixel(0, 0), RED);
        assert_eq!(d.pixel(1, 1), [255, 0, 0, 128]);
        assert_eq!(d.pixel(2, 2)[3], 0);
        let mut d = patterned(2, 2);
        d.resize_image_nearest(4, 4);
        assert_eq!(ids(&d), [1, 1, 2, 2, 1, 1, 2, 2, 3, 3, 4, 4, 3, 3, 4, 4]);
    }
    #[test]
    fn flood_stays_connected_and_tolerates_its_own_replacement() {
        let mut d = Document::new(5, 5);
        d.stroke(Brush::Pencil, (2, 0), (2, 4), 1, BLACK);
        d.fill(0, 0, RED);
        assert_eq!(d.pixel(1, 4), RED);
        assert_eq!(d.pixel(4, 4), WHITE);
        d.fill_tolerance(0, 0, [245, 0, 0, 255], 10);
        assert_eq!(d.pixel(1, 4), [245, 0, 0, 255]);
        d.fill_tolerance(0, 0, BLUE, 255);
        assert_eq!(d.flatten(), BLUE.repeat(25));
        d.fill(4, 4, CLEAR);
        assert_eq!(d.flatten(), vec![0; 100]);
    }
    #[test]
    fn span_flood_matches_independent_bfs() {
        const W: usize = 17;
        const H: usize = 19;
        let mut seed = 88;
        for trial in 0..80 {
            let tol = [0, 4, 9, 255][trial % 4];
            let mut raw = vec![0_u8; W * H * 4];
            for px in raw.as_chunks_mut::<4>().0 {
                *px = [((rng(&mut seed) >> 16) % 16) as u8, 0, 0, 255];
            }
            let start = (rng(&mut seed) as usize) % (W * H);
            let mut d = Document::from_rgba(W as u32, H as u32, raw.clone()).unwrap();
            let replace = [trial as u8 % 16, 0, 0, 255];
            d.fill_tolerance((start % W) as i32, (start / W) as i32, replace, tol);
            let mut seen = [false; W * H];
            let mut q = VecDeque::from([start]);
            let colors = raw.as_chunks_mut::<4>().0;
            let source = colors[start][0];
            while let Some(i) = q.pop_front() {
                if seen[i] || source.abs_diff(colors[i][0]) > tol {
                    continue;
                }
                seen[i] = true;
                colors[i] = replace;
                if i >= W {
                    q.push_back(i - W);
                }
                if i + W < W * H {
                    q.push_back(i + W);
                }
                if i % W != 0 {
                    q.push_back(i - 1);
                }
                if i % W != W - 1 {
                    q.push_back(i + 1);
                }
            }
            assert_eq!(d.layers[0].pixels, raw, "flood {trial}");
        }
    }
    #[test]
    fn pencil_is_pixel_precise_and_eraser_exposes_underlying_layer() {
        let mut d = Document::new(8, 8);
        d.add_layer();
        d.stroke(Brush::Pencil, (-90, 0), (800, 0), 1, BLUE);
        d.stroke(Brush::Pencil, (3, 3), (3, 3), 1, RED);
        assert_eq!(d.pixel(0, 0), BLUE);
        assert_eq!(d.pixel(7, 0), BLUE);
        assert_eq!(d.pixel(3, 3), RED);
        assert_eq!(d.pixel(3, 4), WHITE);
        d.stroke(Brush::Eraser, (3, 3), (3, 3), 1, BLACK);
        assert_eq!(d.pixel(3, 3), WHITE);
        assert_eq!(
            &d.layers[1].pixels[(3 * 8 + 3) * 4..(3 * 8 + 4) * 4],
            &CLEAR
        );
    }
    #[test]
    fn eraser_respects_pressure_and_clears_hidden_rgb_at_zero_alpha() {
        let mut d = Document::new(4, 4);
        d.set_background(RED);
        d.stroke(Brush::Eraser, (0, 0), (3, 3), 1, [0, 0, 0, 128]);
        assert_eq!(d.pixel(0, 0), [255, 0, 0, 127]);
        d.stroke(Brush::Eraser, (0, 0), (3, 3), 1, [0, 0, 0, 0]);
        assert_eq!(d.pixel(0, 0), [255, 0, 0, 127]);
        d.stroke(Brush::Eraser, (0, 0), (3, 3), 1, BLACK);
        for k in 0..4 {
            assert_eq!(d.pixel(k, k), CLEAR);
        }
        assert_eq!(d.pixel(3, 0), RED);
    }
    #[test]
    fn transparent_strokes_do_not_stamp_darker_seams_at_pointer_events() {
        for brush in [
            Brush::Pencil,
            Brush::Brush,
            Brush::Eraser,
            Brush::Calligraphy,
            Brush::Marker,
            Brush::Crayon,
            Brush::Oil,
            Brush::Watercolor,
            Brush::Airbrush,
        ] {
            for size in [1, 4, 11, 26] {
                let mut slow = Document::new(80, 40);
                let mut fast = slow.preview_clone();
                let color = [181, 19, 3, 155];
                fast.stroke(brush, (15, 20), (63, 20), size, color);
                slow.checkpoint();
                slow.stroke(brush, (15, 20), (15, 20), size, color);
                for x in 15..63 {
                    slow.stroke(brush, (x, 20), (x + 1, 20), size, color);
                }
                let changed = fast.layers[0]
                    .pixels
                    .iter()
                    .zip(&slow.layers[0].pixels)
                    .filter(|(a, b)| a != b)
                    .count();
                assert_eq!(changed, 0, "stroke {brush:?} width {size}");
                slow.checkpoint();
                slow.stroke(brush, (63, 20), (63, 20), size, color);
                assert!(slow.undo());
                assert_eq!(slow.layers, fast.layers);
            }
        }
    }
    #[test]
    fn every_nib_draws_a_reproducible_distinct_stroke() {
        let mut drawings = std::collections::HashSet::new();
        for b in [
            Brush::Pencil,
            Brush::Brush,
            Brush::Calligraphy,
            Brush::Airbrush,
            Brush::Marker,
            Brush::Crayon,
            Brush::Oil,
            Brush::Watercolor,
            Brush::Eraser,
        ] {
            let mut d = Document::new(44, 29);
            let mut repeat = d.preview_clone();
            for doc in [&mut d, &mut repeat] {
                doc.stroke(b, (4, 4), (40, 23), 9, [34, 63, 91, 255]);
            }
            assert_eq!(d.flatten(), repeat.flatten());
            assert_ne!(d.pixel(4, 4), WHITE, "nib {b:?}");
            assert!(drawings.insert(d.flatten()), "duplicate nib {:?}", b);
        }
    }
    #[test]
    fn each_shape_can_be_drawn_reversed_and_clipped() {
        let mut drawings = std::collections::HashSet::new();
        for kind in [
            Shape::Line,
            Shape::Rectangle,
            Shape::RoundedRectangle,
            Shape::Ellipse,
            Shape::Triangle,
            Shape::RightTriangle,
            Shape::Diamond,
            Shape::Pentagon,
            Shape::Hexagon,
            Shape::ArrowLeft,
            Shape::ArrowRight,
            Shape::ArrowUp,
            Shape::ArrowDown,
            Shape::Star,
            Shape::Heart,
            Shape::Lightning,
            Shape::SpeechBubble,
            Shape::Curve,
        ] {
            let mut d = Document::new(60, 40);
            d.shape(kind, (55, 35), (5, 5), 2, Some(BLACK), Some(BLUE));
            let out = d.flatten();
            assert!(
                out.as_chunks::<4>().0.contains(&BLACK),
                "outline {:?}",
                kind
            );
            if !matches!(kind, Shape::Line | Shape::Curve) {
                assert!(out.as_chunks::<4>().0.contains(&BLUE), "fill {:?}", kind);
            }
            assert!(drawings.insert(out), "duplicate {:?}", kind);
            d.shape(kind, (-100, -100), (8, 8), 3, None, Some(BLUE));
        }
    }
    #[test]
    fn unclipped_rectangle_fill_and_bent_curve() {
        let mut d = Document::new(32, 32);
        d.shape(
            Shape::Rectangle,
            (4, 4),
            (21, 21),
            1,
            Some(BLACK),
            Some(RED),
        );
        assert_eq!(d.pixel(4, 12), BLACK);
        assert_eq!(d.pixel(12, 12), RED);
        assert_eq!(d.pixel(3, 12), WHITE);
        d.curve((1, 1), (1, 30), (29, 30), (29, 1), 3, BLUE);
        assert_eq!(d.pixel(1, 1), BLUE);
        assert_eq!(d.pixel(29, 1), BLUE);
        assert_eq!(d.pixel(15, 23), BLUE);
    }
    #[test]
    fn signed_extremes_cannot_overflow_or_allocate_from_untrusted_geometry() {
        let mut d = Document::new(17, 17);
        let a = (i32::MIN, i32::MIN);
        let b = (i32::MAX, i32::MAX);
        d.stroke(Brush::Pencil, a, b, 1, BLACK);
        assert_eq!(d.pixel(8, 8), BLACK);
        d.stroke(Brush::Brush, b, a, u32::MAX, BLUE);
        d.stroke(Brush::Eraser, a, a, u32::MAX, BLACK);
        d.shape(Shape::Ellipse, a, b, 1, Some(RED), Some(RED));
        d.polygon(&[a, b, (i32::MIN, i32::MAX)], 2, Some(BLACK), Some(WHITE));
        d.paste(i32::MIN, i32::MAX, 1, 1, &RED);
        assert_eq!(d.layers[0].pixels.len(), 17 * 17 * 4);
    }
}
