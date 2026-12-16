#[path = "export_dialog.rs"]
mod export_dialog;
#[path = "inline_text.rs"]
pub(crate) mod inline_text;
#[path = "recent.rs"]
mod recent;
#[path = "recovery_ui.rs"]
pub(crate) mod recovery_ui;

use super::*;
use std::path::Path;

pub(super) type Continuation = Box<dyn FnOnce(&Rc<Editor>)>;
pub(super) const BACKGROUND: &str = "Фон · RPaint";

#[derive(Clone, Copy, PartialEq, Eq)]
enum SaveIntent {
    Current,
    Choose,
    Project,
    Export,
}

// Keep the native chooser alive until its response, including when a portal
// supplies the dialog. Only one file operation may own the editor at a time.
#[derive(Clone)]
pub(super) enum FileDialog {
    Question(gtk::MessageDialog),
    Chooser(gtk::FileChooserNative),
}

pub(super) fn blank(w: u32, h: u32) -> Document {
    let mut doc = Document::new(w, h);
    // Keep a separate backdrop. Hiding or changing it must not change drawn pixels.
    if u64::from(w) * u64::from(h) <= 32 * 1024 * 1024 {
        doc.layers[0].name = BACKGROUND.into();
        doc.add_layer();
        if doc.layers.len() > 1 {
            doc.layers[1].name = "Слой 1".into();
        }
    }
    doc
}
fn is_background_layer(name: &str) -> bool {
    matches!(name, BACKGROUND | crate::paint_import::PAINT_BACKGROUND)
}
fn has_background(d: &Document) -> bool {
    d.layers.len() > 1
        && d.layers
            .first()
            .is_some_and(|l| is_background_layer(&l.name))
}
#[derive(Clone, Copy)]
pub(super) struct CanvasMatte {
    pub color: Color,
    pub visible: bool,
}
/// Keep a real backdrop (even when hidden), leave a transparent import
/// transparent, and give an opaque single-plane image the usual white paper.
pub(super) fn canvas_matte(d: &Document) -> CanvasMatte {
    let bottom = &d.layers[0];
    let pixels = bottom.pixels.as_chunks::<4>().0;
    if has_background(d) {
        CanvasMatte {
            color: if bottom.name == crate::paint_import::PAINT_BACKGROUND || pixels[0][3] == 255 {
                pixels[0]
            } else {
                WHITE
            },
            visible: bottom.visible,
        }
    } else if bottom.visible && pixels.iter().all(|p| p[3] == 255) {
        CanvasMatte {
            color: WHITE,
            visible: true,
        }
    } else {
        CanvasMatte {
            color: [0; 4],
            visible: false,
        }
    }
}

fn resize_paper(d: &mut Document, w: u32, h: u32) {
    let color = if w > d.width || h > d.height {
        canvas_matte(d).color
    } else {
        [0; 4]
    };
    d.resize_canvas(w, h, color);
}

fn uniform_background(d: &Document) -> bool {
    let bg = &d.layers[0].pixels;
    bg.get(0..4)
        .is_some_and(|first| bg.as_chunks::<4>().0.iter().all(|p| p == first))
}
fn setup_background(d: &mut Document, p: Color) {
    if has_background(d) && uniform_background(d) {
        d.set_background(p);
    } else {
        let n = d.layers.len();
        let rename_old = has_background(d);
        d.insert_background(p);
        if d.layers.len() > n {
            if rename_old {
                d.layers[1].name = "Сохранённый фон".into();
            }
            d.layers[0].name = BACKGROUND.into();
        }
    }
}
pub(super) fn toggle_background(d: &mut Document) {
    if has_background(d) {
        d.set_background_visible(!d.layers[0].visible);
    } else if d.can_add_layer() {
        let n = d.layers.len();
        setup_background(d, WHITE);
        if d.layers.len() > n {
            d.toggle_layer(0);
        }
    }
}
impl Editor {
    pub(super) fn workflow(self: &Rc<Self>, a: &str) {
        match a {
            "open" => self.guard(Box::new(|ed| ed.choose_open(false))),
            "recent" => self.recent_dialog(),
            "recover" => self.offer_recovery(true),
            "save" => self.save_then(SaveIntent::Current, None),
            "save-as" => self.save_then(SaveIntent::Choose, None),
            "save-project" => self.save_then(SaveIntent::Project, None),
            "export" => self.save_then(SaveIntent::Export, None),
            "paste-from" => self.choose_open(true),
            "print" => self.print_document(),
            "resize" => self.sizing("Масштаб и наклон", true),
            "image-properties" => self.sizing("Свойства изображения", false),
            "image-skew" => self.skew_dialog(false),
            "rotate-custom" | "rotate-arbitrary" => self.skew_dialog(true),
            "edit-color" | "edit-color-secondary" | "background-color" => self.pick_color(a),
            _ => {}
        }
    }
    pub(super) fn file_dialog_active(&self) -> bool {
        let active = self.file_dialog.borrow().clone();
        match active {
            Some(FileDialog::Question(d)) => d.present(),
            Some(FileDialog::Chooser(d)) => {
                if !d.is_visible() {
                    d.show();
                }
            }
            None => return false,
        }
        true
    }

    pub(super) fn ask(
        self: &Rc<Self>,
        dialog: gtk::MessageDialog,
        respond: impl FnOnce(&Rc<Self>, gtk::ResponseType) + 'static,
    ) {
        let once = RefCell::new(Some(respond));
        let weak = Rc::downgrade(self);
        dialog.connect_response(move |d, r| {
            // GtkDialog::close would emit a nested DeleteEvent response,
            // stealing the pending action from the original button click.
            let Some(respond) = once.take() else { return };
            d.destroy();
            if let Some(ed) = weak.upgrade() {
                ed.file_dialog.take();
                respond(&ed, r);
            }
        });
        self.file_dialog
            .replace(Some(FileDialog::Question(dialog.clone())));
        dialog.present();
    }

    fn choose(
        self: &Rc<Self>,
        dialog: gtk::FileChooserNative,
        accept: impl FnOnce(&Rc<Self>, PathBuf, Option<glib::GString>) + 'static,
    ) {
        dialog.set_modal(true);
        let once = RefCell::new(Some(accept));
        let weak = Rc::downgrade(self);
        dialog.connect_response(move |d, r| {
            let Some(accept) = once.take() else { return };
            let path = d.file().and_then(|f| f.path());
            let filter = d.filter().and_then(|f| f.name());
            d.destroy();
            let Some(ed) = weak.upgrade() else { return };
            ed.file_dialog.take();
            if r == gtk::ResponseType::Accept {
                if let Some(path) = path {
                    accept(&ed, path, filter);
                } else {
                    ed.error("Файл недоступен", "Выберите файл на этом компьютере.");
                }
            }
        });
        self.file_dialog
            .replace(Some(FileDialog::Chooser(dialog.clone())));
        dialog.show();
    }

    pub(super) fn guard(self: &Rc<Self>, then: Continuation) {
        if self.file_dialog_active() {
            return;
        }
        self.commit_inline();
        self.commit_drawing_draft();
        self.finish_paste();
        if !self.state.borrow().dirty {
            then(self);
            return;
        }
        let d = gtk::MessageDialog::builder()
            .transient_for(&self.ui().window)
            .modal(true)
            .message_type(gtk::MessageType::Question)
            .text("Сохранить изменения?")
            .secondary_text("Несохранённые изменения будут потеряны.")
            .build();
        d.add_buttons(&[
            ("Отмена", gtk::ResponseType::Cancel),
            ("Не сохранять", gtk::ResponseType::Reject),
            ("Сохранить", gtk::ResponseType::Accept),
        ]);
        d.set_default_response(gtk::ResponseType::Accept);
        self.ask(d, move |ed, r| match r {
            gtk::ResponseType::Accept => ed.save_then(SaveIntent::Current, Some(then)),
            gtk::ResponseType::Reject => then(ed),
            _ => {}
        });
    }
    fn error(&self, heading: &str, detail: &str) {
        let dlg = gtk::MessageDialog::builder()
            .transient_for(&self.ui().window)
            .modal(true)
            .message_type(gtk::MessageType::Error)
            .text(heading)
            .secondary_text(detail)
            .build();
        dlg.add_button("Закрыть", gtk::ResponseType::Close);
        dlg.connect_response(|d, _| d.destroy());
        dlg.present();
    }
    pub(super) fn open_path(self: &Rc<Self>, path: PathBuf) {
        match files::open(&path) {
            Ok(doc) => {
                recent::record(&path);
                self.state.borrow_mut().loaded(doc, Some(path));
                self.recovery_mark_clean();
                self.refresh();
            }
            Err(err) => self.error("Не удалось открыть изображение", &err),
        }
    }
    fn filters(chooser: &gtk::FileChooserNative, save: bool, preferred: &str, images_only: bool) {
        let all = gtk::FileFilter::new();
        all.set_name(Some("Поддерживаемые изображения и проекты"));
        let mut chosen = None;
        for (name, exts) in files::FORMATS {
            if images_only && exts.contains(&"rpaint") {
                continue;
            }

            let f = gtk::FileFilter::new();
            f.set_name(Some(name));
            for ext in *exts {
                f.add_pattern(&format!("*.{ext}"));
                f.add_pattern(&format!("*.{}", ext.to_ascii_uppercase()));
                all.add_pattern(&format!("*.{ext}"));
                all.add_pattern(&format!("*.{}", ext.to_ascii_uppercase()));
            }
            if save && exts.contains(&preferred) {
                chosen = Some(f.clone());
            }
            chooser.add_filter(&f);
        }
        if !save {
            let paint = gtk::FileFilter::new();
            paint.set_name(Some("Проект Microsoft Paint · импорт"));
            paint.add_pattern("*.[pP][aA][iI][nN][tT]");
            all.add_pattern("*.[pP][aA][iI][nN][tT]");
            chooser.add_filter(&paint);
            let any = gtk::FileFilter::new();
            any.set_name(Some("Все файлы"));
            any.add_pattern("*");
            chooser.add_filter(&all);
            chooser.add_filter(&any);
            chooser.set_filter(&all);
        } else if let Some(f) = chosen {
            chooser.set_filter(&f);
        }
    }
    fn choose_open(self: &Rc<Self>, paste: bool) {
        let d = gtk::FileChooserNative::new(
            Some(if paste {
                "Вставить из файла"
            } else {
                "Открыть изображение"
            }),
            Some(&self.ui().window),
            gtk::FileChooserAction::Open,
            Some("Открыть"),
            Some("Отмена"),
        );
        Self::filters(&d, false, "", false);
        self.choose(d, move |ed, path, _| {
            if paste {
                match files::open(&path) {
                    Ok(doc) => ed.insert_pixels(doc.width, doc.height, &doc.flatten()),
                    Err(err) => ed.error("Не удалось вставить изображение", &err),
                }
            } else {
                ed.open_path(path);
            }
        });
    }
    fn save_then(self: &Rc<Self>, intent: SaveIntent, then: Option<Continuation>) {
        let (current, layered) = {
            let s = self.state.borrow();
            (s.file.clone(), needs_project(&s.doc))
        };
        let paint_project = current.as_deref().is_some_and(files::is_paint_source);
        let safe_current = current.as_ref().filter(|path| {
            !paint_project && !files::requires_copy(path) && files::export_profile(path).is_some()
        });
        if intent == SaveIntent::Current
            && let Some(path) = safe_current.filter(|p| {
                !layered || files::export_profile(p) == Some(files::ExportProfile::Project)
            })
        {
            self.prepare_write(path.clone(), intent, then, false, false);
            return;
        }
        let preferred = if intent == SaveIntent::Export {
            "png"
        } else if intent == SaveIntent::Project || layered || paint_project {
            "rpaint"
        } else {
            safe_current
                .and_then(|p| p.extension().and_then(|s| s.to_str()))
                .unwrap_or("png")
        };
        let name = current
            .as_ref()
            .and_then(|p| p.file_stem())
            .and_then(|n| n.to_str())
            .unwrap_or("Без имени");
        let duplicate = current.is_some() && safe_current.is_none();
        let d = gtk::FileChooserNative::new(
            Some(if intent == SaveIntent::Export {
                "Экспортировать изображение"
            } else if preferred == "rpaint" {
                "Сохранить проект"
            } else {
                "Сохранить как"
            }),
            Some(&self.ui().window),
            gtk::FileChooserAction::Save,
            Some(if intent == SaveIntent::Export {
                "Выбрать файл"
            } else {
                "Сохранить"
            }),
            Some("Отмена"),
        );
        if paint_project && intent != SaveIntent::Export {
            let f = gtk::FileFilter::new();
            f.set_name(Some("Копия проекта RPaint со слоями"));
            f.add_pattern("*.rpaint");
            f.add_pattern("*.RPAINT");
            d.add_filter(&f);
            d.set_filter(&f);
        } else {
            Self::filters(&d, true, preferred, intent == SaveIntent::Export);
        }
        let default = preferred.to_ascii_lowercase();
        let suffix = if intent == SaveIntent::Export {
            " — экспорт"
        } else if duplicate {
            " — копия"
        } else {
            ""
        };
        let proposed = format!("{name}{suffix}.{preferred}");
        d.set_current_name(&proposed);
        self.choose(d,move |ed,mut out,filtername|{
            let ext=filtername.as_ref().and_then(|n|files::FORMATS.iter().find(|f| f.0==n.as_str())).map(|t|t.1[0]).unwrap_or(&default);
            let unchanged=out.file_name().is_some_and(|n|n==std::ffi::OsStr::new(&proposed));
            let portal=std::env::var_os("FLATPAK_ID").is_some()||out.starts_with(glib::user_runtime_dir().join("doc"));
            let missing_extension=out.extension().is_none();
            // The granted portal path is exact. A typed, supported extension
            // always wins over a toolbar filter; the next dialog names it.
            let appended=missing_extension||!portal&&unchanged&&ext!=default;
            if appended{
                if portal{
                    ed.error("Укажите расширение","В файловом диалоге введите полное имя с расширением выбранного формата.");
                    return;
                }
                out.set_extension(ext);
            }
            if duplicate&&current.as_ref().is_some_and(|p|same_path(p,&out)){
                ed.error("Исходник не перезаписан","Оригинал содержит данные, которые нельзя сохранить в текущем виде. Выберите другое имя для редактируемой копии.");
                return;
            }
            let overwrite=appended&&out.exists();
            ed.prepare_write(out,intent,then,overwrite,true);
        });
    }

    fn prepare_write(
        self: &Rc<Self>,
        out: PathBuf,
        intent: SaveIntent,
        then: Option<Continuation>,
        overwrite: bool,
        via_chooser: bool,
    ) {
        if intent != SaveIntent::Export
            && self
                .state
                .borrow()
                .file
                .as_deref()
                .is_some_and(files::is_paint_source)
            && files::export_profile(&out) != Some(files::ExportProfile::Project)
        {
            self.error(
                "Исходный .paint не изменён",
                "Сохраните редактируемую копию с расширением .rpaint. Для плоского изображения используйте «Экспортировать…».",
            );
            return;
        }
        let Some(profile) = files::export_profile(&out) else {
            self.error(
                "Формат не поддерживается",
                "Выберите расширение из списка форматов сохранения.",
            );
            return;
        };
        if intent == SaveIntent::Export && profile == files::ExportProfile::Project {
            self.error(
                "Выберите формат картинки",
                "Для редактируемого файла .rpaint используйте «Сохранить проект…».",
            );
            return;
        }
        let (flatten, loses_alpha) = {
            let s = self.state.borrow();
            (
                profile != files::ExportProfile::Project && needs_project(&s.doc),
                files::loses_transparency(&s.doc, profile),
            )
        };
        let options = files::SaveOptions {
            jpeg_quality: self.jpeg_quality.get(),
        };
        let export_only = intent == SaveIntent::Export || flatten;
        let loses_color = out
            .extension()
            .and_then(|ext| ext.to_str())
            .is_some_and(|ext| ext.eq_ignore_ascii_case("pgm") || ext.eq_ignore_ascii_case("pbm"));
        if intent == SaveIntent::Export
            || loses_color
            || flatten
            || overwrite
            || loses_alpha
            || via_chooser
                && matches!(
                    profile,
                    files::ExportProfile::Jpeg | files::ExportProfile::Gif
                )
        {
            let path = out.clone();
            export_dialog::confirm(
                self,
                &out,
                export_dialog::Request {
                    profile,
                    loses_alpha,
                    flatten,
                    discard: then.is_some(),
                    overwrite,
                    options,
                },
                move |ed, options| ed.write(path, then, export_only, profile, options),
            );
        } else {
            self.write(out, then, export_only, profile, options);
        }
    }

    fn write(
        self: &Rc<Self>,
        out: PathBuf,
        then: Option<Continuation>,
        export_only: bool,
        profile: files::ExportProfile,
        options: files::SaveOptions,
    ) {
        let result = if profile == files::ExportProfile::Jpeg {
            files::save_with_options(&out, &self.state.borrow().doc, options)
        } else {
            files::save(&out, &self.state.borrow().doc)
        };
        match result {
            Ok(()) => {
                if profile == files::ExportProfile::Jpeg {
                    self.jpeg_quality.set(options.jpeg_quality);
                }
                if !export_only {
                    recent::record(&out);
                    {
                        let mut s = self.state.borrow_mut();
                        s.file = Some(out);
                        s.dirty = false;
                    }
                    self.recovery_mark_clean();
                }
                self.refresh();
                if let Some(then) = then {
                    then(self);
                }
            }
            Err(err) => self.error("Не удалось сохранить файл", &err),
        }
    }
    pub(super) fn clipboard(self: &Rc<Self>, action: &str) {
        let board = self.ui().window.clipboard();
        if action == "paste" {
            let ed = Rc::downgrade(self);
            board.read_texture_async(None::<&gio::Cancellable>, move |result| {
                let Some(ed) = ed.upgrade() else {
                    return;
                };
                match result {
                    Ok(Some(tex)) => {
                        let (w, h) = (tex.width() as u32, tex.height() as u32);
                        if !Document::valid_size(w, h) {
                            ed.error(
                                "Изображение слишком большое",
                                "Размеры изображения в буфере обмена превышают предел редактора.",
                            );
                            return;
                        }
                        if let Some(pix) = gdk::pixbuf_get_from_texture(&tex) {
                            let mut rgba = Vec::with_capacity(w as usize * h as usize * 4);
                            let b = pix.read_pixel_bytes();
                            let row = pix.rowstride() as usize;
                            let ch = pix.n_channels() as usize;
                            for y in 0..h as usize {
                                let start = y * row;
                                for p in b[start..start + w as usize * ch].chunks_exact(ch) {
                                    rgba.extend_from_slice(&[
                                        p[0],
                                        p[1],
                                        p[2],
                                        p.get(3).copied().unwrap_or(255),
                                    ]);
                                }
                            }
                            ed.insert_pixels(w, h, &rgba);
                        }
                    }
                    Ok(None) => ed.error(
                        "Нет изображения в буфере обмена",
                        "Скопируйте изображение и повторите вставку.",
                    ),
                    Err(err) => ed.error("Не удалось вставить изображение", &err.to_string()),
                }
            });
            return;
        }
        let floating = {
            let s = self.state.borrow();
            s.floating.as_ref().map(|f| (f.area, f.pixels.clone()))
        };
        if let Some((area, pixels)) = floating {
            let b = glib::Bytes::from_owned(pixels);
            let tex = gdk::MemoryTexture::new(
                area.w as i32,
                area.h as i32,
                gdk::MemoryFormat::R8g8b8a8,
                &b,
                area.w as usize * 4,
            );
            board.set_texture(&tex);
            if action == "cut" {
                let mut s = self.state.borrow_mut();
                s.floating = None;
                s.selection = None;
                drop(s);
                self.refresh();
            }
            return;
        }
        let (sel, pixels) = {
            let s = self.state.borrow();
            let sel = s.selection.clone().unwrap_or_else(|| Selection {
                area: full(&s.doc),
                path: None,
            });
            (
                sel.clone(),
                selection_pixels(&s, &sel, action == "copy-all"),
            )
        };
        if pixels.len() != sel.area.w as usize * sel.area.h as usize * 4 || pixels.is_empty() {
            return;
        }
        let b = glib::Bytes::from_owned(pixels);
        let tex = gdk::MemoryTexture::new(
            sel.area.w as i32,
            sel.area.h as i32,
            gdk::MemoryFormat::R8g8b8a8,
            &b,
            sel.area.w as usize * 4,
        );
        board.set_texture(&tex);
        if action == "cut" {
            self.change_doc(|d| edit::clear_selection(d, sel.area, sel.path.as_deref()));
        }
    }
    fn insert_pixels(self: &Rc<Self>, w: u32, h: u32, rgba: &[u8]) {
        self.finish_paste();
        let mut s = self.state.borrow_mut();
        let target_w = w.max(s.doc.width);
        let target_h = h.max(s.doc.height);
        if !fits(&s.doc, target_w, target_h) || rgba.len() != w as usize * h as usize * 4 {
            drop(s);
            self.error(
                "Не хватает места на холсте",
                "Размер изображения превышает предел для текущего числа слоёв.",
            );
            return;
        }
        let area = Rect { x: 0, y: 0, w, h };
        s.tool = "select".into();
        s.selection = Some(Selection { area, path: None });
        s.floating = Some(Floating {
            area,
            pixels: rgba.to_vec(),
            preview: surface(w, h, rgba),
        });
        drop(s);
        self.refresh();
    }
    pub(super) fn finish_paste(&self) {
        let mut s = self.state.borrow_mut();
        let Some(f) = s.floating.take() else { return };
        let dst = f.area;
        let w = s
            .doc
            .width
            .max((i64::from(dst.x) + i64::from(dst.w)).max(1) as u32);
        let h = s
            .doc
            .height
            .max((i64::from(dst.y) + i64::from(dst.h)).max(1) as u32);
        let changed = s.doc.edit_if_changed(|doc| {
            if (w != doc.width || h != doc.height) && fits(doc, w, h) {
                resize_paper(doc, w, h);
            }
            doc.paste(dst.x, dst.y, dst.w, dst.h, &f.pixels);
        });
        s.selection = None;
        if changed {
            s.changed();
        }
    }
    pub(super) fn rename_layer(self: &Rc<Self>, i: usize) {
        let Some(old) = self
            .state
            .borrow()
            .doc
            .layers
            .get(i)
            .map(|l| l.name.clone())
        else {
            return;
        };
        if i == 0 && is_background_layer(&old) {
            return;
        }
        let dlg = self.dialog("Переименовать слой", "ОК");
        let entry = gtk::Entry::new();
        entry.set_max_length(96);
        entry.set_text(&old);
        entry.set_activates_default(true);
        dialog_box(&dlg).append(&entry);
        let ed = Rc::downgrade(self);
        dlg.connect_response(move |d, r| {
            if r == gtk::ResponseType::Accept {
                let value = entry.text();
                let value = value.trim();
                if let Some(ed) = ed.upgrade()
                    && !value.is_empty()
                    && !is_background_layer(value)
                    && value != old.as_str()
                {
                    ed.change_doc(|doc| {
                        if let Some(l) = doc.layers.get_mut(i) {
                            l.name = value.to_owned();
                        }
                    });
                }
            }
            d.destroy();
        });
        dlg.present();
    }
    fn dialog(&self, title: &str, apply: &str) -> gtk::Dialog {
        let dlg = gtk::Dialog::with_buttons(
            Some(title),
            Some(&self.ui().window),
            gtk::DialogFlags::MODAL,
            &[
                ("Отмена", gtk::ResponseType::Cancel),
                (apply, gtk::ResponseType::Accept),
            ],
        );
        dlg.set_default_response(gtk::ResponseType::Accept);
        dlg.set_default_width(370);
        dlg
    }
    fn pick_color(self: &Rc<Self>, kind: &str) {
        let p = {
            let s = self.state.borrow();
            if kind == "edit-color-secondary" {
                s.secondary
            } else {
                s.primary
            }
        };
        let title = if kind == "background-color" {
            "Цвет фона"
        } else {
            "Изменение цвета"
        };
        let d = gtk::ColorChooserDialog::new(Some(title), Some(&self.ui().window));
        d.set_modal(true);
        d.set_use_alpha(kind != "background-color");
        d.set_rgba(&gdk::RGBA::new(
            f32::from(p[0]) / 255.,
            f32::from(p[1]) / 255.,
            f32::from(p[2]) / 255.,
            f32::from(p[3]) / 255.,
        ));
        let weak = Rc::downgrade(self);
        let target = kind.to_string();
        d.connect_response(move |dlg, ret| {
            let q = dlg.rgba();
            let b = |x: f32| (x * 255.).round() as u8;
            let c = [b(q.red()), b(q.green()), b(q.blue()), b(q.alpha())];
            dlg.destroy();
            if ret != gtk::ResponseType::Ok {
                return;
            }
            if let Some(ed) = weak.upgrade() {
                if target == "background-color" {
                    ed.change_doc(|doc| setup_background(doc, c));
                } else {
                    let mut s = ed.state.borrow_mut();
                    if target == "edit-color-secondary" {
                        s.secondary = c
                    } else {
                        s.primary = c
                    };
                    drop(s);
                    ed.refresh();
                }
            }
        });
        d.present();
    }
    fn sizing(self: &Rc<Self>, title: &str, scale: bool) {
        let (w, h) = {
            let s = self.state.borrow();
            (s.doc.width, s.doc.height)
        };
        let d = self.dialog(title, "ОК");
        let box_ = dialog_box(&d);
        let per = gtk::CheckButton::with_label("В процентах");
        if scale {
            box_.append(&per);
        }
        let lock = gtk::CheckButton::with_label("Сохранять пропорции");
        lock.set_active(scale);
        let width = gtk::SpinButton::with_range(1., f64::from(engine::MAX_SIDE), 1.);
        width.set_value(f64::from(w));
        let height = gtk::SpinButton::with_range(1., f64::from(engine::MAX_SIDE), 1.);
        height.set_value(f64::from(h));
        box_.append(&field("Ширина", &width));
        box_.append(&field("Высота", &height));
        box_.append(&lock);
        let smooth = gtk::CheckButton::with_label("Сглаживание");
        smooth.set_active(true);
        if scale {
            box_.append(&smooth);
        } else {
            let label = gtk::Label::new(Some("Меняет границы холста без растягивания рисунка."));
            label.set_wrap(true);
            label.set_xalign(0.);
            box_.append(&label);
        }
        let busy = Rc::new(std::cell::Cell::new(false));
        let h_weak = height.downgrade();
        let ratio = f64::from(h) / f64::from(w);
        let q = busy.clone();
        let lk = lock.clone();
        let p = per.clone();
        width.connect_value_changed(move |x| {
            if !lk.is_active() || q.get() {
                return;
            }
            q.set(true);
            if let Some(y) = h_weak.upgrade() {
                y.set_value(if p.is_active() {
                    x.value()
                } else {
                    (x.value() * ratio).round()
                });
            }
            q.set(false);
        });
        let w_weak = width.downgrade();
        let q = busy.clone();
        let lk = lock.clone();
        let p = per.clone();
        height.connect_value_changed(move |y| {
            if !lk.is_active() || q.get() {
                return;
            }
            q.set(true);
            if let Some(x) = w_weak.upgrade() {
                x.set_value(if p.is_active() {
                    y.value()
                } else {
                    (y.value() / ratio).round()
                });
            }
            q.set(false);
        });
        let q = busy;
        let xs = width.clone();
        let ys = height.clone();
        per.connect_toggled(move |check| {
            q.set(true);
            xs.set_value(if check.is_active() {
                100.
            } else {
                f64::from(w)
            });
            ys.set_value(if check.is_active() {
                100.
            } else {
                f64::from(h)
            });
            q.set(false);
        });
        let weak = Rc::downgrade(self);
        d.connect_response(move |dlg, ret| {
            if ret != gtk::ResponseType::Accept {
                dlg.destroy();
                return;
            }
            if let Some(ed) = weak.upgrade() {
                let pair = if per.is_active() {
                    (
                        (f64::from(w) * width.value() / 100.).round().max(1.) as u32,
                        (f64::from(h) * height.value() / 100.).round().max(1.) as u32,
                    )
                } else {
                    (width.value_as_int() as u32, height.value_as_int() as u32)
                };
                if !fits(&ed.state.borrow().doc, pair.0, pair.1) {
                    dlg.destroy();
                    ed.error(
                        "Слишком большой холст",
                        "Уменьшите размеры или число слоёв.",
                    );
                    return;
                }
                dlg.destroy();
                if pair != (w, h) {
                    ed.state.borrow_mut().selection = None;
                    ed.change_doc(|doc| {
                        if scale {
                            if smooth.is_active() {
                                doc.resize_image(pair.0, pair.1);
                            } else {
                                doc.resize_image_nearest(pair.0, pair.1);
                            }
                        } else {
                            resize_paper(doc, pair.0, pair.1);
                        }
                    });
                }
            } else {
                dlg.destroy();
            }
        });
        d.present();
    }
    fn skew_dialog(self: &Rc<Self>, rotate: bool) {
        let d = self.dialog(
            if rotate {
                "Поворот"
            } else {
                "Наклон"
            },
            "Применить",
        );
        let bx = dialog_box(&d);
        let x = gtk::SpinButton::with_range(
            if rotate { -360. } else { -89. },
            if rotate { 360. } else { 89. },
            1.,
        );
        x.set_digits(1);
        let y = gtk::SpinButton::with_range(-89., 89., 1.);
        y.set_digits(1);
        bx.append(&field(
            if rotate {
                "Угол в градусах"
            } else {
                "По горизонтали, °"
            },
            &x,
        ));
        if !rotate {
            bx.append(&field("По вертикали, °", &y));
        }
        let weak = Rc::downgrade(self);
        d.connect_response(move |d, r| {
            d.destroy();
            if r != gtk::ResponseType::Accept {
                return;
            }
            let Some(ed) = weak.upgrade() else { return };
            let mut s = ed.state.borrow_mut();
            if x.value() == 0. && (rotate || y.value() == 0.) {
                return;
            }
            if rotate && let Some(sel) = s.selection.clone() {
                let pix = selection_pixels(&s, &sel, false);
                if let Some((w, h, pix)) =
                    edit::rotate_pixels(sel.area.w, sel.area.h, &pix, x.value())
                {
                    let dx = sel.area.x + (sel.area.w as i32 - w as i32) / 2;
                    let dy = sel.area.y + (sel.area.h as i32 - h as i32) / 2;
                    let area = Rect { x: dx, y: dy, w, h };
                    let key = s.transparent_selection.then_some(s.secondary);
                    if !edit::commit_selection(
                        &mut s.doc,
                        sel.area,
                        area,
                        sel.path.as_deref(),
                        false,
                        key,
                        &pix,
                    ) {
                        return;
                    }
                    s.selection = sel.path.is_none().then_some(Selection { area, path: None });
                    s.changed();
                    drop(s);
                    ed.refresh();
                    return;
                }
                drop(s);
                ed.error(
                    "Не удалось повернуть выделение",
                    "Результат слишком большой.",
                );
                return;
            }
            // Transform a history-free copy. A rejected geometry must not consume undo/redo.
            let mut preview = s.doc.preview_clone();
            let ok = if rotate {
                edit::rotate_arbitrary(&mut preview, x.value())
            } else {
                edit::skew(&mut preview, x.value(), y.value())
            };
            if !ok {
                drop(s);
                ed.error(
                    "Размер результата превышает предел",
                    "Уменьшите угол или размер изображения.",
                );
                return;
            }
            if (s.doc.width, s.doc.height, s.doc.active)
                == (preview.width, preview.height, preview.active)
                && s.doc.layers == preview.layers
            {
                return;
            }
            s.doc.checkpoint();
            s.doc.width = preview.width;
            s.doc.height = preview.height;
            s.doc.layers = preview.layers;
            s.doc.active = preview.active;
            s.selection = None;
            s.changed();
            drop(s);
            ed.refresh();
        });
        d.present();
    }
    pub(super) fn rotate_shape_dialog(self: &Rc<Self>) {
        let Some(angle) = self
            .state
            .borrow()
            .shape_draft
            .as_ref()
            .map(|d| d.angle_degrees())
        else {
            return;
        };
        let d = gtk::MessageDialog::builder()
            .transient_for(&self.ui().window)
            .modal(true)
            .message_type(gtk::MessageType::Other)
            .title("Повернуть фигуру")
            .text("Угол фигуры")
            .secondary_text("Положительный угол поворачивает по часовой стрелке.")
            .build();
        let angle_field = gtk::SpinButton::with_range(-360.0, 360.0, 0.5);
        angle_field.set_digits(1);
        angle_field.set_value(angle);
        angle_field.set_halign(gtk::Align::Center);
        let keys = gtk::EventControllerKey::new();
        keys.set_propagation_phase(gtk::PropagationPhase::Capture);
        let dialog = d.downgrade();
        keys.connect_key_pressed(move |_, key, _, _| {
            if matches!(key, gdk::Key::Return | gdk::Key::KP_Enter)
                && let Some(d) = dialog.upgrade()
            {
                d.response(gtk::ResponseType::Accept);
                glib::Propagation::Stop
            } else {
                glib::Propagation::Proceed
            }
        });
        angle_field.add_controller(keys);
        angle_field.set_margin_top(12);
        angle_field.set_margin_bottom(12);
        angle_field.set_tooltip_text(Some("Угол в градусах"));
        d.content_area().append(&angle_field);
        d.add_buttons(&[
            ("Отмена", gtk::ResponseType::Cancel),
            ("Применить", gtk::ResponseType::Accept),
        ]);
        d.set_default_response(gtk::ResponseType::Accept);
        gtk::prelude::GtkWindowExt::set_focus(&d, Some(&angle_field));
        self.ask(d, move |ed, response| {
            if response == gtk::ResponseType::Accept {
                angle_field.update();
                ed.set_shape_angle(angle_field.value());
            }
        });
    }

    #[allow(deprecated)]
    fn print_document(&self) {
        let s = self.state.borrow();
        let Some(image) = surface(s.doc.width, s.doc.height, &s.doc.flatten()) else {
            return;
        };
        let (w, h) = (f64::from(s.doc.width), f64::from(s.doc.height));
        drop(s);
        let print = gtk::PrintOperation::new();
        print.set_n_pages(1);
        print.connect_draw_page(move |_, ctx, _| {
            let cc = ctx.cairo_context();
            let z = (ctx.width() / w).min(ctx.height() / h);
            cc.translate((ctx.width() - w * z) / 2., (ctx.height() - h * z) / 2.);
            cc.scale(z, z);
            let _ = cc.set_source_surface(&image, 0., 0.);
            let _ = cc.paint();
        });
        if let Err(e) = print.run(
            gtk::PrintOperationAction::PrintDialog,
            Some(&self.ui().window),
        ) {
            self.error("Не удалось открыть печать", &e.to_string());
        }
    }
}
fn needs_project(doc: &Document) -> bool {
    if doc
        .layers
        .iter()
        .enumerate()
        .any(|(i, l)| !l.visible && (i != 0 || !has_background(doc)))
    {
        return true;
    }
    if doc.layers.len() <= 1 {
        return false;
    }
    if !has_background(doc) || doc.layers.len() > 2 {
        return true;
    }
    // An ordinary new drawing over a uniform backdrop behaves like a flattened raster.
    let bg = &doc.layers[0].pixels;
    bg.get(0..4)
        .is_some_and(|px| bg.as_chunks::<4>().0.iter().any(|p| p != px))
}
fn fits(doc: &Document, w: u32, h: u32) -> bool {
    Document::valid_size(w, h)
        && u64::from(w) * u64::from(h) * doc.layers.len() as u64 <= 64 * 1024 * 1024
}
fn same_path(a: &Path, b: &Path) -> bool {
    a == b
        || match (a.canonicalize(), b.canonicalize()) {
            (Ok(a), Ok(b)) => a == b,
            _ => false,
        }
}
fn dialog_box(d: &gtk::Dialog) -> gtk::Box {
    let b = d.content_area();
    b.set_spacing(12);
    b.set_margin_top(16);
    b.set_margin_bottom(16);
    b.set_margin_start(16);
    b.set_margin_end(16);
    b
}
fn field<W: IsA<gtk::Widget>>(label: &str, w: &W) -> gtk::Box {
    let b = gtk::Box::new(gtk::Orientation::Horizontal, 12);
    let l = gtk::Label::new(Some(label));
    l.set_hexpand(true);
    l.set_xalign(0.);
    b.append(&l);
    b.append(w);
    b
}
struct TextStyle<'a> {
    desc: &'a gtk::pango::FontDescription,
    underline: bool,
    alignment: gtk::pango::Alignment,
    fg: Color,
    bg: Option<Color>,
}
fn text_pixels(text: &str, ww: i32, hh: i32, style: TextStyle<'_>) -> Option<(u32, u32, Vec<u8>)> {
    if ww <= 0 || hh <= 0 {
        return None;
    }
    let scratch = cairo::ImageSurface::create(cairo::Format::ARgb32, 1, 1).ok()?;
    let cc = cairo::Context::new(&scratch).ok()?;
    let layout = pangocairo::functions::create_layout(&cc);
    layout.set_font_description(Some(style.desc));
    layout.set_text(text);
    layout.set_wrap(gtk::pango::WrapMode::WordChar);
    layout.set_alignment(style.alignment);
    if style.underline {
        let attrs = gtk::pango::AttrList::new();
        attrs.insert(gtk::pango::AttrInt::new_underline(
            gtk::pango::Underline::Single,
        ));
        layout.set_attributes(Some(&attrs));
    }
    let natural = layout.pixel_size().0;
    let width = if style.alignment == gtk::pango::Alignment::Left {
        (natural + 4).min(ww).max(1)
    } else {
        ww.max(1)
    };
    layout.set_width((width - 2).max(1) * gtk::pango::SCALE);
    let h = (layout.pixel_size().1 + 4).min(hh).max(1);
    let mut image = cairo::ImageSurface::create(cairo::Format::ARgb32, width, h).ok()?;
    let ctx = cairo::Context::new(&image).ok()?;
    if let Some(back) = style.bg {
        color(&ctx, back);
        let _ = ctx.paint();
    }
    color(&ctx, style.fg);
    ctx.move_to(1., 1.);
    pangocairo::functions::update_layout(&ctx, &layout);
    pangocairo::functions::show_layout(&ctx, &layout);
    drop(ctx);
    let stride = image.stride() as usize;
    let data = image.data().ok()?;
    let mut rgba = Vec::with_capacity(width as usize * h as usize * 4);
    for row in data.chunks_exact(stride).take(h as usize) {
        for p in row[..width as usize * 4].as_chunks::<4>().0 {
            let v = u32::from_ne_bytes(*p);
            let a = v >> 24;
            let u = |n: u32| (n * 255 + a / 2).checked_div(a).unwrap_or(0).min(255) as u8;
            rgba.extend_from_slice(&[u((v >> 16) & 255), u((v >> 8) & 255), u(v & 255), a as u8]);
        }
    }
    Some((width as u32, h as u32, rgba))
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn added_background_never_erases_pixels() {
        let mut d = Document::new(3, 3);
        d.stroke(Brush::Pencil, (1, 1), (1, 1), 1, [255, 17, 200, 255]);
        let old = d.layers[0].pixels.clone();
        setup_background(&mut d, [0, 50, 0, 255]);
        assert_eq!(d.layers[1].pixels, old);
        toggle_background(&mut d);
        assert_eq!(d.pixel(1, 1), [255, 17, 200, 255]);
    }
    #[test]
    fn paper_expansion_extends_only_background_and_round_trips_history() {
        let mut d = blank(2, 2);
        setup_background(&mut d, [11, 21, 31, 255]);
        // An erased pixel in the old backdrop must stay transparent even
        // though its new rows/columns receive the background colour.
        d.layers[0].pixels[4..8].copy_from_slice(&[7, 37, 71, 0]);
        d.layers[1].pixels[..8].copy_from_slice(&[91, 23, 44, 128, 22, 33, 99, 0]);
        d.add_layer();
        d.layers[2].pixels[..4].copy_from_slice(&[101, 102, 103, 255]);
        d.toggle_layer(2);
        let before = d.layers.clone();
        let original_active = d.active;
        assert!(d.edit_if_changed(|doc| resize_paper(doc, 4, 3)));
        assert_eq!((d.width, d.height, d.active), (4, 3, original_active));
        for (i, layer) in d.layers.iter().enumerate() {
            assert_eq!(layer.name, before[i].name);
            assert_eq!(layer.visible, before[i].visible);
            for y in 0..3 {
                for x in 0..4 {
                    let p = (y * 4 + x) * 4;
                    if x < 2 && y < 2 {
                        let j = (y * 2 + x) * 4;
                        assert_eq!(&layer.pixels[p..p + 4], &before[i].pixels[j..j + 4]);
                    } else {
                        let expected = if i == 0 { [11, 21, 31, 255] } else { [0; 4] };
                        assert_eq!(layer.pixels[p..p + 4], expected);
                    }
                }
            }
        }
        let after = d.layers.clone();
        assert!(d.undo() && !d.can_undo());
        assert_eq!((d.width, d.height, d.active), (2, 2, original_active));
        assert_eq!(d.layers, before);
        assert!(d.redo() && !d.can_redo());
        assert_eq!((d.width, d.height, d.active), (4, 3, original_active));
        assert_eq!(d.layers, after);
    }

    #[test]
    fn paper_expansion_does_not_flatten_a_hidden_background() {
        let mut d = blank(2, 2);
        setup_background(&mut d, [11, 21, 31, 255]);
        toggle_background(&mut d);
        assert!(!canvas_matte(&d).visible);
        resize_paper(&mut d, 3, 5);
        assert!(d.flatten().iter().all(|&b| b == 0));
        toggle_background(&mut d);
        assert_eq!(&d.flatten()[(14 * 4)..], &[11, 21, 31, 255]);
    }

    #[test]
    fn paper_continues_imported_paint_background_color_and_alpha() {
        let mut d = blank(2, 2);
        d.layers[0].name = crate::paint_import::PAINT_BACKGROUND.into();
        let fill = [44, 99, 123, 32];
        d.set_background(fill);
        assert!(canvas_matte(&d).visible);
        resize_paper(&mut d, 3, 5);
        assert_eq!(&d.layers[0].pixels[14 * 4..], &fill);
        assert_eq!(&d.flatten()[14 * 4..], &fill);
    }

    #[test]
    fn paper_resize_crops_without_resampling_and_respects_import_alpha() {
        let mut opaque = Document::from_rgba(2, 2, [12, 73, 193, 255].repeat(4)).unwrap();
        resize_paper(&mut opaque, 1, 3);
        assert_eq!(
            opaque.layers[0].pixels.as_slice(),
            [12, 73, 193, 255, 12, 73, 193, 255, 255, 255, 255, 255],
        );
        let mut alpha = Document::from_rgba(2, 1, vec![7, 13, 19, 63, 23, 111, 32, 0]).unwrap();
        resize_paper(&mut alpha, 3, 2);
        assert_eq!(
            alpha.layers[0].pixels.as_slice(),
            [
                7, 13, 19, 63, 23, 111, 32, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0,
            ]
        );
        resize_paper(&mut alpha, 1, 1);
        assert_eq!(alpha.layers[0].pixels.as_slice(), [7, 13, 19, 63]);
        resize_paper(&mut alpha, 2, 1);
        assert_eq!(
            alpha.layers[0].pixels.as_slice(),
            [7, 13, 19, 63, 0, 0, 0, 0]
        );
    }

    #[test]
    fn normal_drawing_is_not_a_project_by_default() {
        let mut d = blank(3, 3);
        assert!(has_background(&d));
        assert!(!needs_project(&d));
        d.add_layer();
        assert!(needs_project(&d));
    }
    #[test]
    fn hidden_painted_layers_are_saved_as_a_project() {
        let mut raster = Document::new(4, 4);
        raster.toggle_layer(0);
        assert!(needs_project(&raster));
        let mut drawing = blank(4, 4);
        drawing.toggle_layer(1);
        assert!(needs_project(&drawing));
        drawing.toggle_layer(1);
        drawing.toggle_layer(0);
        assert!(!needs_project(&drawing));
    }
}
