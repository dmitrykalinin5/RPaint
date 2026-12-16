//! Inline text sessions: the input lives above the actual canvas. Only a
//! successful commit changes pixels; Escape/cancellation never enters history.
use super::*;
use gtk::{Align, Justification, Orientation, pango};

const ACTIVE: &str = "rp-text-editing";
const GROUP: &str = "rp-inline";
const ACCEPT: &str = "rp-inline.accept";
const CANCEL: &str = "rp-inline.cancel";

// Prefer the actual keyboard groups; an XKB session with only Russian
// installed has no Latin group, so fall back to the standard ЙЦУКЕН positions.
fn latin_equivalent(c: char) -> Option<char> {
    "йцукенгшщзхъфывапролджэячсмитьбю"
        .chars()
        .zip("qwertyuiop[]asdfghjkl;'zxcvbnm,.".chars())
        .find_map(|(ru, en)| (ru == c).then_some(en))
}

pub(crate) fn shortcut_key(k: gdk::Key, code: u32) -> gdk::Key {
    let key = k.to_lower();
    let Some(c) = key.to_unicode().filter(|c| !c.is_ascii()) else {
        return key;
    };
    gdk::Display::default()
        .and_then(|d| d.map_keycode(code))
        .and_then(|entries| {
            entries
                .into_iter()
                .map(|(_, key)| key.to_lower())
                .find(|key| key.to_unicode().is_some_and(|c| c.is_ascii_alphabetic()))
        })
        .or_else(|| latin_equivalent(c).and_then(|ch| gdk::Key::from_name(ch.to_string())))
        .unwrap_or(key)
}

fn translated_edit(view: &gtk::TextView, key: gdk::Key, shift: bool) -> bool {
    if !view.has_focus() {
        return false;
    }
    let b = view.buffer();
    match key {
        gdk::Key::a => view.emit_select_all(true),
        gdk::Key::x => view.emit_cut_clipboard(),
        gdk::Key::c => view.emit_copy_clipboard(),
        gdk::Key::v => view.emit_paste_clipboard(),
        gdk::Key::z if !shift && b.can_undo() => b.undo(),
        gdk::Key::z | gdk::Key::y if b.can_redo() && (shift || key == gdk::Key::y) => b.redo(),
        _ => return false,
    }
    true
}

fn invoke(canvas: &glib::WeakRef<gtk::DrawingArea>, action: &str) {
    if let Some(area) = canvas.upgrade() {
        let _ = area.activate_action(action, None);
    }
}
fn toggle(label: &str, tip: &str) -> gtk::ToggleButton {
    let b = gtk::ToggleButton::with_label(label);
    b.set_tooltip_text(Some(tip));
    b.set_focus_on_click(false);
    b.update_property(&[gtk::accessible::Property::Label(tip)]);
    b
}
fn font_menu(view: &gtk::TextView) -> gtk::DropDown {
    let mut families: Vec<_> = view
        .pango_context()
        .list_families()
        .into_iter()
        .map(|f| f.name().to_string())
        .collect();
    families.push("Sans".to_owned());
    families.sort_unstable();
    families.dedup();
    let selected = families.iter().position(|f| f == "Sans").unwrap_or(0) as u32;
    let labels: Vec<_> = families.iter().map(String::as_str).collect();
    let d = gtk::DropDown::from_strings(&labels);
    d.set_enable_search(true);
    d.set_tooltip_text(Some("Шрифт"));
    d.set_selected(selected);
    let list = gtk::SignalListItemFactory::new();
    list.connect_setup(|_, item| {
        if let Some(i) = item.downcast_ref::<gtk::ListItem>() {
            let l = gtk::Label::builder()
                .max_width_chars(13)
                .width_chars(10)
                .xalign(0.)
                .ellipsize(pango::EllipsizeMode::End)
                .build();
            i.set_child(Some(&l));
        }
    });
    list.connect_bind(|_, item| {
        if let Some(i) = item.downcast_ref::<gtk::ListItem>()
            && let Some(l) = i.child().and_downcast::<gtk::Label>()
            && let Some(s) = i.item().and_downcast::<gtk::StringObject>()
        {
            l.set_text(&s.string());
        }
    });
    d.set_factory(Some(&list));
    d
}
#[derive(Clone)]
struct Format {
    family: gtk::DropDown,
    size: gtk::SpinButton,
    bold: gtk::ToggleButton,
    italic: gtk::ToggleButton,
    underline: gtk::ToggleButton,
    background: gtk::ToggleButton,
    align: gtk::DropDown,
}
impl Format {
    fn description(&self, zoom: f64) -> pango::FontDescription {
        let mut d = pango::FontDescription::new();
        if let Some(f) = self
            .family
            .selected_item()
            .and_downcast::<gtk::StringObject>()
        {
            d.set_family(&f.string());
        } else {
            d.set_family("Sans");
        }
        d.set_size((self.size.value() * zoom * f64::from(pango::SCALE)).round() as i32);
        if self.bold.is_active() {
            d.set_weight(pango::Weight::Bold);
        }
        if self.italic.is_active() {
            d.set_style(pango::Style::Italic);
        }
        d
    }
    fn alignment(&self) -> pango::Alignment {
        match self.align.selected() {
            1 => pango::Alignment::Center,
            2 => pango::Alignment::Right,
            _ => pango::Alignment::Left,
        }
    }
}
fn css_color(c: Color) -> String {
    format!(
        "rgba({}, {}, {}, {:.4})",
        c[0],
        c[1],
        c[2],
        f64::from(c[3]) / 255.
    )
}
fn preview_css(fg: Color, bg: Option<Color>) -> String {
    let paper = bg.map_or_else(|| "transparent".to_owned(), css_color);
    let ink = css_color(fg);
    format!(
        r#"
    .rpaint .rp-inline-bar {{
        background-color: #fbfcfe;
        color: #202225;
        border: 1px solid #c9cdd5;
        border-radius: 7px;
        padding: 5px;
        box-shadow: 0 2px 6px alpha(black, .15);
    }}
    .rpaint.dark .rp-inline-bar {{
        color: #f3f5f8;
        background-color: #2e3034;
        border-color: #51555e;
    }}
    .rpaint .rp-inline-bar button, .rpaint .rp-inline-bar spinbutton {{
        min-height: 24px; min-width: 20px; padding: 0 5px;
        margin: 0;
    }}
    .rpaint .rp-inline-bar button:checked {{ background: #186abc; color: white; }}
    .rpaint .rp-inline-fr {{ border: 1px dashed #147dcc; background: {paper}; }}
    .rpaint .rp-inline-fr textview, .rpaint .rp-inline-fr textview text {{
        color: {ink}; caret-color: #168ce1; background: transparent; padding: 0; border: 0;
    }}
    .rpaint .rp-inline-fr textview text selection {{background-color: #2974bd; color: white;}}
    "#
    )
}

/// Preserve the point under the click. Only the toolbar moves away from an
/// edge. The editing box is allowed to be very narrow at the end of the page.
fn box_size(remaining: (i32, i32), zoom: f64) -> (i32, i32, i32) {
    let (w, h) = remaining;
    let doc_width = w.min((380. / zoom).round().max(1.) as i32).max(1);
    let screen_width = (f64::from(doc_width) * zoom).ceil() as i32;
    let screen_height = (f64::from(h) * zoom).ceil() as i32;
    (
        doc_width,
        screen_width.clamp(24, 380),
        screen_height.clamp(36, 140),
    )
}
fn anchor(x: f32, y: f32) -> (i32, i32) {
    ((x.round() as i32).max(0), (y.round() as i32).max(0))
}
fn at(widget: &impl IsA<gtk::Widget>, x: i32, y: i32) {
    let widget = widget.as_ref();
    widget.set_halign(Align::Start);
    widget.set_valign(Align::Start);
    widget.set_margin_start(x.max(0));
    widget.set_margin_top(y.max(0));
}
impl Editor {
    pub(crate) fn commit_inline(&self) {
        let canvas = &self.ui().canvas;
        if canvas.has_css_class(ACTIVE) {
            let _ = canvas.activate_action(ACCEPT, None);
        }
    }
    pub(crate) fn inline_text(self: &Rc<Self>, origin: Point) {
        self.commit_inline();
        let canvas = &self.ui().canvas;
        let (zoom, ww, hh, fg, bg) = {
            let s = self.state.borrow();
            (
                s.zoom,
                s.doc.width as i32 - origin.0,
                s.doc.height as i32 - origin.1,
                s.primary,
                s.secondary,
            )
        };
        if ww < 1 || hh < 1 {
            return;
        }
        let (layout_width, screen_width, screen_height) = box_size((ww, hh), zoom);
        let x = PAD + f64::from(origin.0) * zoom;
        let y = PAD + f64::from(origin.1) * zoom;
        let view = gtk::TextView::builder()
            .wrap_mode(gtk::WrapMode::WordChar)
            .accepts_tab(true)
            .hexpand(true)
            .vexpand(true)
            .build();
        view.set_widget_name("rp-text-input");
        view.update_property(&[gtk::accessible::Property::Label("Текст на рисунке")]);
        let frame = gtk::ScrolledWindow::builder()
            .hscrollbar_policy(gtk::PolicyType::Never)
            .vscrollbar_policy(gtk::PolicyType::Automatic)
            .width_request(screen_width)
            .height_request(screen_height)
            .child(&view)
            .build();
        frame.add_css_class("rp-inline-fr");
        let size = gtk::SpinButton::with_range(1., 512., 1.);
        size.set_value(22.);
        size.set_width_chars(3);
        size.set_tooltip_text(Some("Размер шрифта, пт"));
        let align = gtk::DropDown::from_strings(&["Слева", "По центру", "Справа"]);
        align.set_tooltip_text(Some("Выравнивание текста"));
        let format = Rc::new(Format {
            family: font_menu(&view),
            size,
            bold: toggle("Ж", "Полужирный (Ctrl+B)"),
            italic: toggle("К", "Курсив (Ctrl+I)"),
            underline: toggle("Ч", "Подчёркнутый (Ctrl+U)"),
            background: toggle("Фон", "Залить фон вторым цветом"),
            align,
        });
        let accept = gtk::Button::with_label("Готово");
        accept.set_tooltip_text(Some("Применить текст (Ctrl+Enter)"));
        accept.add_css_class("suggested-action");
        let cancel = gtk::Button::with_label("×");
        cancel.set_tooltip_text(Some("Отменить (Esc)"));
        cancel.update_property(&[gtk::accessible::Property::Label("Отменить ввод")]);
        let toolbar = gtk::Box::new(Orientation::Vertical, 4);
        toolbar.add_css_class("rp-inline-bar");
        let top = gtk::Box::new(Orientation::Horizontal, 4);
        let bottom = gtk::Box::new(Orientation::Horizontal, 4);
        format.family.set_hexpand(true);
        top.append(&format.family);
        top.append(&format.size);
        top.append(&format.align);
        for b in [
            &format.bold,
            &format.italic,
            &format.underline,
            &format.background,
        ] {
            bottom.append(b);
        }
        let spacer = gtk::Box::new(Orientation::Horizontal, 0);
        spacer.set_hexpand(true);
        bottom.append(&spacer);
        bottom.append(&accept);
        bottom.append(&cancel);
        toolbar.append(&top);
        toolbar.append(&bottom);

        let css = gtk::CssProvider::new();
        let display = gtk::prelude::WidgetExt::display(canvas);
        gtk::style_context_add_provider_for_display(
            &display,
            &css,
            gtk::STYLE_PROVIDER_PRIORITY_APPLICATION + 5,
        );
        let tag = gtk::TextTag::new(Some("rp-ink"));
        let buffer = view.buffer();
        buffer.set_enable_undo(true);
        buffer.tag_table().add(&tag);
        let mark = tag.clone();
        buffer.connect_changed(move |buf| buf.apply_tag(&mark, &buf.start_iter(), &buf.end_iter()));
        let update = {
            let wv = view.downgrade();
            let fmt = Rc::downgrade(&format);
            let cs = css.clone();
            Rc::new(move || {
                let (Some(v), Some(f)) = (wv.upgrade(), fmt.upgrade()) else {
                    return;
                };
                tag.set_font_desc(Some(&f.description(zoom)));
                tag.set_underline(if f.underline.is_active() {
                    pango::Underline::Single
                } else {
                    pango::Underline::None
                });
                v.set_justification(match f.align.selected() {
                    1 => Justification::Center,
                    2 => Justification::Right,
                    _ => Justification::Left,
                });
                cs.load_from_data(&preview_css(fg, f.background.is_active().then_some(bg)));
                v.queue_draw();
            })
        };
        for button in [
            &format.bold,
            &format.italic,
            &format.underline,
            &format.background,
        ] {
            let f = update.clone();
            button.connect_toggled(move |_| f());
        }
        let f = update.clone();
        format.size.connect_value_changed(move |_| f());
        for menu in [&format.family, &format.align] {
            let f = update.clone();
            menu.connect_selected_notify(move |_| f());
        }
        update();

        let overlay = canvas.parent().and_downcast::<gtk::Overlay>();
        let pop = if let Some(container) = &overlay {
            let pt = gtk::graphene::Point::new(x as f32, y as f32);
            let mapped = canvas.compute_point(container, &pt).unwrap_or(pt);
            let (left, top) = anchor(mapped.x(), mapped.y());
            let (vw, vh) = (container.width(), container.height());
            let (tw, th) = (
                toolbar.measure(Orientation::Horizontal, -1).1,
                toolbar.measure(Orientation::Vertical, -1).1,
            );
            let adj = &self.ui().scroller;
            let (sx, sy) = (
                adj.hadjustment().value() as i32,
                adj.vadjustment().value() as i32,
            );
            let ax = (left - 4)
                .max(sx)
                .min((sx + adj.width().min(vw) - tw - 10).max(sx));
            let ay = if top - th - 6 >= sy {
                top - th - 6
            } else {
                (top + screen_height + 6)
                    .min(sy + adj.height().min(vh) - th - 4)
                    .max(sy)
            };
            at(&frame, left, top);
            at(&toolbar, ax, ay);
            container.add_overlay(&frame);
            container.add_overlay(&toolbar);
            None
        } else {
            // A minimal embedding can still use the same editor without an overlay.
            let box_ = gtk::Box::new(Orientation::Vertical, 4);
            box_.append(&toolbar);
            box_.append(&frame);
            let p = gtk::Popover::new();
            p.set_parent(canvas);
            p.set_child(Some(&box_));
            p.set_pointing_to(Some(&gdk::Rectangle::new(x as i32, y as i32, 1, 1)));
            p.set_position(gtk::PositionType::Bottom);
            Some(p)
        };
        canvas.add_css_class(ACTIVE);
        let group = gio::SimpleActionGroup::new();
        let ended = Rc::new(std::cell::Cell::new(false));
        let finish = {
            let weak = Rc::downgrade(self);
            let format = format.clone();
            let f = frame.downgrade();
            let t = toolbar.downgrade();
            let outer = overlay.as_ref().map(gtk::prelude::ObjectExt::downgrade);
            let floating = pop.as_ref().map(gtk::prelude::ObjectExt::downgrade);
            let buffer = buffer.clone();
            Rc::new(move |apply: bool| {
                if ended.replace(true) {
                    return;
                }
                let Some(ed) = weak.upgrade() else { return };
                let area = &ed.ui().canvas;
                area.remove_css_class(ACTIVE);
                let text = buffer.text(&buffer.start_iter(), &buffer.end_iter(), true);
                format.size.update();
                let desc = format.description(1.);
                let style = TextStyle {
                    desc: &desc,
                    underline: format.underline.is_active(),
                    alignment: format.alignment(),
                    fg,
                    bg: format.background.is_active().then_some(bg),
                };
                if let Some(parent) = outer.as_ref().and_then(|w| w.upgrade()) {
                    if let Some(w) = f.upgrade() {
                        parent.remove_overlay(&w);
                    }
                    if let Some(w) = t.upgrade() {
                        parent.remove_overlay(&w);
                    }
                }
                if let Some(p) = floating.as_ref().and_then(|w| w.upgrade()) {
                    p.popdown();
                    if p.parent().is_some() {
                        p.unparent();
                    }
                }
                area.insert_action_group(GROUP, None::<&gio::SimpleActionGroup>);
                gtk::style_context_remove_provider_for_display(&display, &css);
                area.grab_focus();
                if apply
                    && !text.is_empty()
                    && let Some((w, h, bytes)) = text_pixels(&text, layout_width, hh, style)
                {
                    ed.change_doc(|doc| doc.paste(origin.0, origin.1, w, h, &bytes));
                }
            })
        };
        for (name, apply) in [("accept", true), ("cancel", false)] {
            let action = gio::SimpleAction::new(name, None);
            let done = finish.clone();
            action.connect_activate(move |_, _| done(apply));
            group.add_action(&action);
        }
        canvas.insert_action_group(GROUP, Some(&group));
        for (b, action) in [(&accept, ACCEPT), (&cancel, CANCEL)] {
            let wa = canvas.downgrade();
            b.connect_clicked(move |_| invoke(&wa, action));
        }
        for element in [
            frame.upcast_ref::<gtk::Widget>(),
            toolbar.upcast_ref::<gtk::Widget>(),
        ] {
            let events = gtk::EventControllerKey::new();
            events.set_propagation_phase(gtk::PropagationPhase::Capture);
            let wa = canvas.downgrade();
            let fmt = Rc::downgrade(&format);
            let weak = Rc::downgrade(self);
            let wv = view.downgrade();
            events.connect_key_pressed(move |_, key, code, mods| {
                let ctrl = mods.contains(gdk::ModifierType::CONTROL_MASK)
                    && !mods.contains(gdk::ModifierType::ALT_MASK);
                let shift = mods.contains(gdk::ModifierType::SHIFT_MASK);
                let t = if ctrl {
                    shortcut_key(key, code)
                } else {
                    key.to_lower()
                };
                if ctrl
                    && t != key.to_lower()
                    && wv.upgrade().is_some_and(|v| translated_edit(&v, t, shift))
                {
                    return glib::Propagation::Stop;
                }
                if key == gdk::Key::Escape {
                    invoke(&wa, CANCEL);
                } else if ctrl && matches!(key, gdk::Key::Return | gdk::Key::KP_Enter) {
                    invoke(&wa, ACCEPT);
                } else if ctrl && !shift && matches!(t, gdk::Key::b | gdk::Key::i | gdk::Key::u) {
                    if let Some(f) = fmt.upgrade() {
                        let b = if t == gdk::Key::b {
                            &f.bold
                        } else if t == gdk::Key::i {
                            &f.italic
                        } else {
                            &f.underline
                        };
                        b.set_active(!b.is_active());
                    }
                } else {
                    let action = match (t, ctrl, shift) {
                        (gdk::Key::s, true, false) => "save",
                        (gdk::Key::s, true, true) | (gdk::Key::F12, false, _) => "save-as",
                        (gdk::Key::n, true, false) => "new",
                        (gdk::Key::o, true, false) => "open",
                        (gdk::Key::q, true, false) => "quit",
                        (gdk::Key::p, true, false) => "print",
                        _ => return glib::Propagation::Proceed,
                    };
                    invoke(&wa, ACCEPT);
                    if let Some(ed) = weak.upgrade() {
                        ed.action(action);
                    }
                }
                glib::Propagation::Stop
            });
            element.add_controller(events);
        }
        if let Some(p) = pop {
            let wa = canvas.downgrade();
            p.connect_closed(move |_| invoke(&wa, ACCEPT));
            p.popup();
        }
        view.grab_focus();
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn keeps_text_in_image_and_scales_screen_bounds() {
        assert_eq!(box_size((500, 300), 1.), (380, 380, 140));
        assert_eq!(box_size((200, 70), 2.), (190, 380, 140));
        assert_eq!(box_size((30, 20), 0.5), (30, 24, 36));
        assert_eq!(box_size((1, 1), 16.), (1, 24, 36));
    }
    #[test]
    fn shortcuts_for_a_russian_only_keymap() {
        let mapped: String = "ыишгфчсмяном"
            .chars()
            .filter_map(latin_equivalent)
            .collect();
        assert_eq!(mapped, "sbiuaxcvzyjv");
        assert_eq!(latin_equivalent('s'), None);
    }
    #[test]
    fn ink_preserves_alpha() {
        assert_eq!(css_color([12, 99, 235, 128]), "rgba(12, 99, 235, 0.5020)");
    }
}
