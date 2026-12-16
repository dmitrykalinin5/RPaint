//! The chooser already granted a specific file (possibly through a portal).
//! Confirm what will be written there; never change its name or open it here.

use super::*;
use files::{ExportProfile, SaveOptions};

#[derive(Clone, Copy)]
pub(super) struct Request {
    pub(super) profile: ExportProfile,
    pub(super) loses_alpha: bool,
    pub(super) flatten: bool,
    pub(super) discard: bool,
    pub(super) overwrite: bool,
    pub(super) options: SaveOptions,
}

impl Request {
    fn button(self) -> &'static str {
        if self.flatten && self.discard {
            "Сохранить без слоёв"
        } else if self.overwrite {
            "Заменить"
        } else {
            "Сохранить"
        }
    }

    fn details(self, ext: &str) -> String {
        let mut lines = Vec::new();
        if self.overwrite {
            lines.push("Файл с этим именем уже существует и будет заменён.");
        }
        match self.profile {
            ExportProfile::Project => lines.push("Слои, их видимость и прозрачность сохранятся."),
            ExportProfile::PreserveAlpha => lines.push("Формат сохраняет прозрачность."),
            ExportProfile::Jpeg => {
                lines.push("JPEG сжимает изображение с потерями даже при качестве 100.")
            }
            ExportProfile::Gif => lines.push("Один кадр, до 256 цветов. Оттенки могут измениться."),
            ExportProfile::WhiteMatte => lines.push(match ext {
                "pgm" => "Изображение сохранится в оттенках серого.",
                "pbm" => "Останутся только чёрный и белый цвета, без полутонов.",
                _ => "Полноцветное изображение без прозрачности.",
            }),
        }
        if self.loses_alpha {
            lines.push(if self.profile == ExportProfile::Gif {
                "Полупрозрачные пиксели станут полностью прозрачными или непрозрачными."
            } else {
                "Прозрачные участки получат белый фон. Для прозрачности выберите PNG."
            });
        }
        if self.flatten {
            lines.push("Видимые слои объединятся, скрытые не попадут в файл.");
            lines.push(if self.discard {
                "Несохранённые изменения слоёв будут потеряны. Чтобы оставить их, отмените действие и сохраните проект .rpaint."
            } else {
                "Для дальнейшего редактирования слоёв сохраните проект .rpaint."
            });
        }
        lines.join("\n")
    }
}

// Sample only the centre, aligned to JPEG's 8×8 blocks. No full-size image,
// filesystem access or references into the live editor while the slider moves.
struct Sample {
    width: u32,
    height: u32,
    rgb: Vec<u8>,
}

impl Sample {
    fn from_doc(doc: &Document) -> Self {
        let width = doc.width.min(192);
        let height = doc.height.min(96);
        let left = (doc.width - width) / 16 * 8;
        let top = (doc.height - height) / 16 * 8;
        let mut rgba = Vec::with_capacity((width * height * 4) as usize);
        for y in top..top + height {
            for x in left..left + width {
                rgba.extend_from_slice(&doc.pixel(x as i32, y as i32));
            }
        }
        Self {
            width,
            height,
            rgb: files::on_white(rgba),
        }
    }

    fn jpeg(&self, quality: u8) -> image::ImageResult<Vec<u8>> {
        let mut buf = Vec::new();
        image::codecs::jpeg::JpegEncoder::new_with_quality(&mut buf, quality).encode(
            &self.rgb,
            self.width,
            self.height,
            image::ExtendedColorType::Rgb8,
        )?;
        let decoded = image::load_from_memory_with_format(&buf, image::ImageFormat::Jpeg)?;
        Ok(decoded.into_rgb8().into_raw())
    }

    fn render(&self, picture: &gtk::Picture, quality: u8) {
        let texture = self.jpeg(quality).ok().map(|pixels| {
            gdk::MemoryTexture::new(
                self.width as i32,
                self.height as i32,
                gdk::MemoryFormat::R8g8b8,
                &glib::Bytes::from_owned(pixels),
                self.width as usize * 3,
            )
        });
        picture.set_paintable(texture.as_ref());
    }
}

fn jpeg_controls(body: &gtk::Box, sample: Sample, quality: u8) -> gtk::SpinButton {
    let row = gtk::Box::new(gtk::Orientation::Horizontal, 16);
    let frame = gtk::Frame::new(None);
    let picture = gtk::Picture::new();
    picture.set_can_shrink(false);
    picture.set_tooltip_text(Some("Центр изображения после сжатия, масштаб 100 %"));
    picture.set_halign(gtk::Align::Center);
    picture.set_valign(gtk::Align::Center);
    frame.set_child(Some(&picture));
    frame.set_valign(gtk::Align::Center);
    row.append(&frame);

    let group = gtk::Box::new(gtk::Orientation::Vertical, 4);
    group.set_hexpand(true);
    group.set_valign(gtk::Align::Center);
    let label = gtk::Label::new(Some("Качество JPEG"));
    let spin = gtk::SpinButton::with_range(1., 100., 1.);
    spin.set_numeric(true);
    spin.set_value(quality.clamp(1, 100).into());
    spin.set_halign(gtk::Align::Center);
    spin.set_tooltip_text(Some(
        "От 1 до 100. Чем выше качество, тем больше файл. Alt+Q",
    ));
    label.set_mnemonic_widget(Some(&spin));
    let scale = gtk::Scale::new(gtk::Orientation::Horizontal, Some(&spin.adjustment()));
    scale.set_draw_value(false);
    scale.set_round_digits(0);
    scale.set_tooltip_text(Some("Качество JPEG"));
    group.append(&label);
    group.append(&spin);
    group.append(&scale);
    row.append(&group);
    body.append(&row);

    let refresh = move |s: &gtk::SpinButton| sample.render(&picture, s.value_as_int() as u8);
    refresh(&spin);
    spin.connect_value_changed(refresh);
    spin
}

fn shortcuts(d: &gtk::MessageDialog, quality: Option<gtk::SpinButton>) {
    let keys = gtk::EventControllerKey::new();
    keys.set_propagation_phase(gtk::PropagationPhase::Capture);
    let dialog = d.downgrade();
    keys.connect_key_pressed(move |_, key, _, mods| {
        let Some(dialog) = dialog.upgrade() else {
            return glib::Propagation::Proceed;
        };
        let alt = mods == gdk::ModifierType::ALT_MASK;
        if alt && matches!(key, gdk::Key::s | gdk::Key::S) {
            dialog.response(gtk::ResponseType::Accept);
        } else if alt
            && matches!(key, gdk::Key::q | gdk::Key::Q)
            && let Some(spin) = &quality
        {
            spin.grab_focus();
            spin.select_region(0, -1);
        } else if matches!(key, gdk::Key::Return | gdk::Key::KP_Enter)
            && let Some(spin) = &quality
            && gtk::prelude::GtkWindowExt::focus(&dialog)
                .is_some_and(|f| f.is_ancestor(spin) || f == *spin)
        {
            // Enter inside the field commits its number, never a file write.
            spin.update();
        } else {
            return glib::Propagation::Proceed;
        }
        glib::Propagation::Stop
    });
    d.add_controller(keys);
}

pub(super) fn confirm(
    ed: &Rc<Editor>,
    path: &Path,
    request: Request,
    accept: impl FnOnce(&Rc<Editor>, SaveOptions) + 'static,
) {
    let ext = path
        .extension()
        .and_then(|s| s.to_str())
        .unwrap_or_default()
        .to_ascii_lowercase();
    let format = match ext.as_str() {
        "jpg" | "jpeg" | "jpe" | "jfif" => "JPEG".into(),
        "tif" | "tiff" => "TIFF".into(),
        "webp" => "WebP".into(),
        "rpaint" => "RPaint".into(),
        _ => ext.to_ascii_uppercase(),
    };
    let heading = if request.profile == ExportProfile::Project {
        "Сохранить проект RPaint?".to_owned()
    } else {
        format!("Экспорт в {format}")
    };
    let warning = request.overwrite || request.flatten || request.loses_alpha;
    let dialog = gtk::MessageDialog::builder()
        .transient_for(&ed.ui().window)
        .modal(true)
        .message_type(if warning {
            gtk::MessageType::Warning
        } else {
            gtk::MessageType::Other
        })
        .title("Параметры экспорта")
        .text(heading)
        .build();
    let body = gtk::Box::new(gtk::Orientation::Vertical, 12);
    body.set_margin_start(24);
    body.set_margin_end(24);
    body.set_margin_bottom(20);
    let display = path
        .file_name()
        .unwrap_or_default()
        .to_string_lossy()
        .replace(char::is_control, "�");
    let file = gtk::Label::new(Some(&display));
    file.set_ellipsize(gtk::pango::EllipsizeMode::Middle);
    file.set_max_width_chars(42);
    file.set_tooltip_text(Some(&path.to_string_lossy().replace(char::is_control, "�")));
    file.add_css_class("dim-label");
    body.append(&file);

    let quality = (request.profile == ExportProfile::Jpeg).then(|| {
        let sample = Sample::from_doc(&ed.state.borrow().doc);
        jpeg_controls(&body, sample, request.options.jpeg_quality)
    });
    let text = gtk::Label::new(Some(&request.details(&ext)));
    text.set_wrap(true);
    text.set_wrap_mode(gtk::pango::WrapMode::WordChar);
    text.set_max_width_chars(47);
    text.set_xalign(0.);
    body.append(&text);
    dialog.content_area().append(&body);

    let cancel = dialog.add_button("Отмена", gtk::ResponseType::Cancel);
    let save = dialog.add_button(request.button(), gtk::ResponseType::Accept);
    save.set_tooltip_text(Some("Подтвердить запись файла (Alt+S)"));
    dialog.set_default_response(gtk::ResponseType::Cancel);
    gtk::prelude::GtkWindowExt::set_focus(&dialog, Some(&cancel));
    shortcuts(&dialog, quality.clone());
    ed.ask(dialog, move |ed, response| {
        if response == gtk::ResponseType::Accept {
            let mut options = request.options;
            if let Some(spin) = quality {
                spin.update();
                options.jpeg_quality = spin.value_as_int().clamp(1, 100) as u8;
            }
            accept(ed, options);
        }
    });
}

#[cfg(test)]
mod tests {
    use super::*;

    fn request(profile: ExportProfile) -> Request {
        Request {
            profile,
            loses_alpha: false,
            flatten: false,
            discard: false,
            overwrite: false,
            options: SaveOptions::default(),
        }
    }

    #[test]
    fn closing_a_layered_export_requires_explicit_discard() {
        let mut r = request(ExportProfile::Jpeg);
        r.flatten = true;
        r.overwrite = true;
        r.loses_alpha = true;
        assert_eq!(r.button(), "Заменить");
        assert!(!r.details("jpg").contains("будут потеряны"));
        r.discard = true;
        assert_eq!(r.button(), "Сохранить без слоёв");
        let text = r.details("jpg");
        for warning in [
            "белый фон",
            "будет заменён",
            "скрытые",
            "будут потеряны",
            ".rpaint",
        ] {
            assert!(text.contains(warning));
        }
    }

    #[test]
    fn transparency_and_palette_descriptions_match_writers() {
        let mut r = request(ExportProfile::Gif);
        assert!(r.details("gif").contains("256"));
        assert!(!r.details("gif").contains("Полупрозрачные"));
        r.loses_alpha = true;
        assert!(r.details("gif").contains("Полупрозрачные"));
        assert!(!r.details("gif").contains("белый фон"));
        r.profile = ExportProfile::WhiteMatte;
        assert!(r.details("pgm").contains("серого"));
        assert!(r.details("pbm").contains("без полутонов"));
        assert!(r.details("ppm").contains("белый фон"));
    }

    #[test]
    fn preview_is_bounded_and_uses_visible_pixels_on_white() {
        let mut d = Document::new(513, 333);
        d.layers[0].pixels.fill(0);
        d.add_layer();
        let pixels = d.layers[1].pixels.as_chunks_mut::<4>().0;
        for (i, p) in pixels.iter_mut().enumerate() {
            *p = [(i % 251) as u8, 0, 0, 128];
        }
        let visible = Sample::from_doc(&d);
        assert_eq!((visible.width, visible.height), (192, 96));
        assert_eq!(visible.rgb.len(), 192 * 96 * 3);
        assert_eq!(visible.rgb[1..3], [127, 127]);
        assert_ne!(visible.jpeg(1).unwrap(), visible.jpeg(100).unwrap());
        d.layers[1].visible = false;
        assert!(Sample::from_doc(&d).rgb.iter().all(|&v| v == 255));
        assert_eq!(
            Sample::from_doc(&Document::new(1, 1))
                .jpeg(95)
                .unwrap()
                .len(),
            3
        );
    }
}
