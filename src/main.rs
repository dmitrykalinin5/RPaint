mod canvas_cache;
mod canvas_input;
mod canvas_render;
mod canvas_resize;
mod canvas_selection;
mod curve_tool;
mod edit;
mod engine;
mod files;
mod paint_import;
mod polygon_tool;
mod recovery;
mod selection_geometry;
mod shape_tool;
mod ui;
mod view_prefs;
mod workflow;

use engine::{Brush, Color, Document, Rect, Shape};
use gtk::{cairo, gdk, gio, glib, prelude::*};
use std::cell::{OnceCell, RefCell};
use std::path::PathBuf;
use std::rc::Rc;

type Point = (i32, i32);
const APP_ID: &str = "io.github.dmitrykalinin5.RPaint";
const PAD: f64 = 20.0;
const BLACK: Color = [0, 0, 0, 255];
const WHITE: Color = [255; 4];

#[derive(Clone, Debug)]
struct Selection {
    area: Rect,
    path: Option<Vec<Point>>,
}
struct Floating {
    area: Rect,
    pixels: Vec<u8>,
    preview: Option<cairo::ImageSurface>,
}
#[derive(Clone)]
enum Drag {
    Stroke {
        point: Point,
        brush: Brush,
        color: Color,
    },
    Select {
        start: Point,
        end: Point,
        free: Option<Vec<Point>>,
    },
    Move {
        source: Selection,
        start: Point,
        end: Point,
        copy: bool,
    },
    Position {
        start: Point,
        original: Rect,
    },
    ResizeRegion {
        source: Selection,
        start: Point,
        handle: selection_geometry::Handle,
        target: Rect,
        floating: bool,
        preview: Option<cairo::ImageSurface>,
    },
    Canvas {
        handle: canvas_resize::Handle,
        start: (f64, f64),
        end: (u32, u32),
        matte: workflow::CanvasMatte,
    },
}

struct State {
    doc: Document,
    file: Option<PathBuf>,
    tool: String,
    primary: Color,
    secondary: Color,
    zoom: f64,
    grid: bool,
    rulers: bool,
    transparent_selection: bool,
    outline: bool,
    shape_fill: bool,
    selection: Option<Selection>,
    floating: Option<Floating>,
    polygon_draft: Option<polygon_tool::PolygonDraft>,
    curve: Option<curve_tool::Curve>,
    shape_draft: Option<shape_tool::ShapeDraft>,
    drag: Option<Drag>,
    cursor: Option<Point>,
    cache: canvas_cache::TileCache,
    dirty: bool,
    revision: u64,
    layer_signature: Option<(usize, Vec<(String, bool)>)>,
}
impl Default for State {
    fn default() -> Self {
        Self {
            doc: workflow::blank(900, 600),
            file: None,
            tool: "pencil".into(),
            primary: BLACK,
            secondary: WHITE,
            zoom: 1.0,
            grid: false,
            rulers: false,
            transparent_selection: false,
            outline: true,
            shape_fill: false,
            selection: None,
            floating: None,
            polygon_draft: None,
            curve: None,
            shape_draft: None,
            drag: None,
            cursor: None,
            cache: Default::default(),
            dirty: false,
            revision: 0,
            layer_signature: None,
        }
    }
}
impl State {
    fn has_drawing_draft(&self) -> bool {
        self.curve.is_some() || self.shape_draft.is_some() || self.polygon_draft.is_some()
    }
    fn changed(&mut self) {
        self.cache.clear();
        self.mark_modified();
    }
    fn stroke_changed(&mut self, from: Point, to: Point, size: u32) {
        self.cache.invalidate_stroke(from, to, size);
        self.mark_modified();
    }
    fn mark_modified(&mut self) {
        self.dirty = true;
        self.revision = self.revision.wrapping_add(1);
    }
    fn loaded(&mut self, doc: Document, path: Option<PathBuf>) {
        self.doc = doc;
        self.file = path;
        self.drag = None;
        self.selection = None;
        self.floating = None;
        self.polygon_draft = None;
        self.curve = None;
        self.shape_draft = None;
        self.cache.clear();
        self.dirty = false;
        self.layer_signature = None;
        self.revision = self.revision.wrapping_add(1);
    }
    fn active_colors(&self, secondary: bool, opacity: f64) -> (Color, Color) {
        let (mut front, mut back) = if secondary {
            (self.secondary, self.primary)
        } else {
            (self.primary, self.secondary)
        };
        front[3] = (f64::from(front[3]) * opacity).round() as u8;
        back[3] = (f64::from(back[3]) * opacity).round() as u8;
        (front, back)
    }
}
struct Editor {
    recovery: workflow::recovery_ui::RecoveryManager,
    jpeg_quality: std::cell::Cell<u8>,
    zoom_anchor: std::cell::Cell<Option<canvas_input::ZoomAnchor>>,
    ui: OnceCell<ui::Ui>,
    state: RefCell<State>,
    file_dialog: RefCell<Option<workflow::FileDialog>>,
}
impl Editor {
    fn ui(&self) -> &ui::Ui {
        self.ui.get().expect("display constructed")
    }
    fn start(app: &gtk::Application) -> Rc<Self> {
        let editor = Rc::new(Self {
            recovery: workflow::recovery_ui::RecoveryManager::new(),
            jpeg_quality: std::cell::Cell::new(files::SaveOptions::default().jpeg_quality),
            zoom_anchor: Default::default(),
            ui: OnceCell::new(),
            state: RefCell::new(State::default()),
            file_dialog: RefCell::default(),
        });
        let weak = Rc::downgrade(&editor);
        let ui = ui::build(
            app,
            Rc::new(move |action| {
                if let Some(ed) = weak.upgrade() {
                    ed.action(action)
                }
            }),
        );
        assert!(editor.ui.set(ui).is_ok());
        editor.wire();
        editor.wire_recovery();
        editor.refresh();
        editor
    }
    fn wire(self: &Rc<Self>) {
        let u = self.ui();
        let weak = Rc::downgrade(self);
        u.canvas.set_draw_func(move |_, ctx, w, h| {
            if let Some(ed) = weak.upgrade() {
                ed.paint(ctx, w, h)
            }
        });
        self.wire_file_drop();
        u.canvas.set_focusable(true);
        // The entire (potentially scrolled) canvas receives focus for drawing
        // shortcuts. Focusing it must not change the document under the pointer.
        if let Some(viewport) = u.scroller.child().and_downcast::<gtk::Viewport>() {
            viewport.set_scroll_to_focus(false);
        }
        let drag = gtk::GestureDrag::new();
        drag.set_button(0);
        drag.set_exclusive(true);
        let weak = Rc::downgrade(self);
        drag.connect_drag_begin(move |gesture, x, y| {
            if let Some(ed) = weak.upgrade() {
                let button = gesture.current_button();
                if button == 1 || button == 3 {
                    ed.ui().canvas.grab_focus();
                    ed.begin(x, y, button == 3, gesture.current_event_state())
                }
            }
        });
        let weak = Rc::downgrade(self);
        drag.connect_drag_update(move |gesture, dx, dy| {
            if let (Some(ed), Some((x, y))) = (weak.upgrade(), gesture.start_point()) {
                ed.drag_to(x + dx, y + dy, gesture.current_event_state());
            }
        });
        let weak = Rc::downgrade(self);
        drag.connect_drag_end(move |gesture, dx, dy| {
            if let (Some(ed), Some((x, y))) = (weak.upgrade(), gesture.start_point()) {
                ed.finish(x + dx, y + dy, gesture.current_event_state());
            }
        });
        let weak = Rc::downgrade(self);
        drag.connect_cancel(move |_, _| {
            if let Some(ed) = weak.upgrade() {
                ed.cancel_canvas_resize();
            }
        });
        u.canvas.add_controller(drag);
        let weak = Rc::downgrade(self);
        u.canvas_resize_preview.set_draw_func(move |_, c, _, _| {
            if let Some(ed) = weak.upgrade() {
                ed.draw_canvas_resize_preview(c);
            }
        });
        let motion = gtk::EventControllerMotion::new();
        let weak = Rc::downgrade(self);
        let moved = move |motion: &gtk::EventControllerMotion, x, y| {
            if let Some(ed) = weak.upgrade() {
                let pos = {
                    let s = ed.state.borrow();
                    doc_point(&s, x, y)
                };
                let mut s = ed.state.borrow_mut();
                s.cursor = Some(pos);
                let polygon = s.polygon_draft.is_some();
                let preview = polygon || s.rulers;
                drop(s);
                if polygon {
                    ed.polygon_move(x, y, motion.current_event_state());
                }
                ed.update_canvas_cursor(x, y);
                ed.status();
                if preview {
                    ed.ui().canvas.queue_draw();
                }
            }
        };
        motion.connect_enter(moved.clone());
        motion.connect_motion(moved);
        let weak = Rc::downgrade(self);
        motion.connect_leave(move |_| {
            if let Some(ed) = weak.upgrade() {
                let had_polygon = {
                    let mut s = ed.state.borrow_mut();
                    s.cursor = None;
                    if !matches!(s.drag, Some(Drag::Canvas { .. })) {
                        ed.ui()
                            .canvas
                            .set_cursor_from_name(Some(default_canvas_cursor(&s.tool)));
                    }
                    s.polygon_draft.is_some()
                };
                if had_polygon {
                    ed.ui().canvas.queue_draw();
                }
                ed.status()
            }
        });
        u.canvas.add_controller(motion);
        self.wire_zoom();
        canvas_render::wire_viewport(u);
        for control in [&u.size, &u.opacity] {
            let weak = Rc::downgrade(self);
            control.connect_value_changed(move |_| {
                if let Some(ed) = weak.upgrade()
                    && {
                        let s = ed.state.borrow();
                        s.shape_draft.is_some() || s.polygon_draft.is_some()
                    }
                {
                    ed.ui().canvas.queue_draw();
                }
            });
        }
        let weak = Rc::downgrade(self);
        u.zoom.connect_value_changed(move |z| {
            if let Some(ed) = weak.upgrade() {
                ed.commit_inline();
                ed.state.borrow_mut().zoom = z.value() / 100.0;
                ed.refresh();
            }
        });
        let key = gtk::EventControllerKey::new();
        key.set_propagation_phase(gtk::PropagationPhase::Capture);
        let weak = Rc::downgrade(self);
        key.connect_key_pressed(move |_, k, code, mods| {
            let Some(ed) = weak.upgrade() else {
                return glib::Propagation::Proceed;
            };
            if k == gdk::Key::Escape && ed.cancel_canvas_resize() {
                return glib::Propagation::Stop;
            }
            if ed.ui().canvas.has_css_class("rp-text-editing") {
                return glib::Propagation::Proceed;
            }
            let ctrl = mods.contains(gdk::ModifierType::CONTROL_MASK);
            let shift = mods.contains(gdk::ModifierType::SHIFT_MASK);
            let key = if ctrl {
                workflow::inline_text::shortcut_key(k, code)
            } else {
                k.to_lower()
            };
            let editing_geometry = {
                let s = ed.state.borrow();
                s.shape_draft.is_some() || s.polygon_draft.is_some()
            };
            if editing_geometry
                && ed.ui().canvas.has_focus()
                && !ctrl
                && !mods.contains(gdk::ModifierType::ALT_MASK)
            {
                let step = if shift { 10 } else { 1 };
                let nudge = match key {
                    gdk::Key::Left => Some((-step, 0)),
                    gdk::Key::Right => Some((step, 0)),
                    gdk::Key::Up => Some((0, -step)),
                    gdk::Key::Down => Some((0, step)),
                    _ => None,
                };
                if let Some((dx, dy)) = nudge
                    && !ed.file_dialog_active()
                    && (ed.nudge_shape(dx, dy) || ed.nudge_polygon(dx, dy))
                {
                    return glib::Propagation::Stop;
                }
            }
            let action = match (key, ctrl, shift) {
                (gdk::Key::n, true, false) => "new",
                (gdk::Key::q, true, false) => "quit",
                (gdk::Key::o, true, false) => "open",
                (gdk::Key::s, true, false) => "save",
                (gdk::Key::s, true, true) | (gdk::Key::F12, false, _) => "save-as",
                (gdk::Key::z, true, false) => "undo",
                (gdk::Key::y, true, false) | (gdk::Key::z, true, true) => "redo",
                (gdk::Key::x, true, false) => "cut",
                (gdk::Key::c, true, false) => "copy",
                (gdk::Key::c, true, true) => "copy-all",
                (gdk::Key::v, true, false) => "paste",
                (gdk::Key::a, true, false) => "select-all",
                (gdk::Key::n, true, true) => "clear-canvas",
                (gdk::Key::i, true, true) => "invert",
                (gdk::Key::d, true, false) => "deselect",
                (gdk::Key::e, true, false) => "image-properties",
                (gdk::Key::w, true, false) => "resize",
                (gdk::Key::p, true, false) => "print",
                (gdk::Key::r, true, false) => "rulers",
                (gdk::Key::g, true, false) => "grid",
                (gdk::Key::h, true, true) => "background",
                (gdk::Key::b, true, true) => "background-color",
                (gdk::Key::Page_Up, true, _)
                | (gdk::Key::plus, true, _)
                | (gdk::Key::equal, true, _) => "zoom-in",
                (gdk::Key::Page_Down, true, _) | (gdk::Key::minus, true, _) => "zoom-out",
                (gdk::Key::_0, true, false) => "zoom-100",
                (gdk::Key::F11, false, _) => "view-fullscreen",
                (gdk::Key::Delete, false, _) => "delete",
                (gdk::Key::Escape, false, _) => "deselect",
                (gdk::Key::Return | gdk::Key::KP_Enter, false, _)
                    if ed.state.borrow().has_drawing_draft() =>
                {
                    "commit-drawing-draft"
                }
                (gdk::Key::Return, false, _) if ed.state.borrow().floating.is_some() => {
                    "commit-paste"
                }
                (gdk::Key::Return, false, _) if ed.state.borrow().selection.is_some() => "deselect",
                _ => return glib::Propagation::Proceed,
            };
            ed.action(action);
            glib::Propagation::Stop
        });
        u.window.add_controller(key);
        let weak = Rc::downgrade(self);
        u.window.connect_close_request(move |_| {
            let Some(ed) = weak.upgrade() else {
                return glib::Propagation::Proceed;
            };
            if ed.file_dialog_active() {
                return glib::Propagation::Stop;
            }
            ed.commit_inline();
            ed.commit_drawing_draft();
            if !ed.state.borrow().dirty && ed.state.borrow().floating.is_none() {
                ed.recovery_before_close();
                return glib::Propagation::Proceed;
            }
            // The close request has already been handled. Only destroy this window
            // once the user discards changes or a requested save has succeeded.
            ed.guard(Box::new(|ed| {
                ed.recovery_before_close();
                ed.ui().window.destroy();
            }));
            glib::Propagation::Stop
        });
    }
    fn refresh(self: &Rc<Self>) {
        let u = self.ui();
        let (width, height, title, tool, p, sig) = {
            let s = self.state.borrow();
            let name = s
                .file
                .as_ref()
                .and_then(|f| f.file_name())
                .map(|x| x.to_string_lossy())
                .unwrap_or("Без имени".into());
            (
                f64::from(s.doc.width) * s.zoom,
                f64::from(s.doc.height) * s.zoom,
                format!(
                    "{}{name}",
                    if s.dirty || s.floating.is_some() || s.has_drawing_draft() {
                        "● "
                    } else {
                        ""
                    }
                ),
                s.tool.clone(),
                (s.primary, s.secondary),
                (
                    s.doc.active,
                    s.doc
                        .layers
                        .iter()
                        .map(|l| (l.name.clone(), l.visible))
                        .collect::<Vec<_>>(),
                ),
            )
        };
        u.canvas
            .set_content_width((width.ceil() + PAD * 2.0) as i32);
        u.canvas
            .set_content_height((height.ceil() + PAD * 2.0) as i32);
        u.canvas.queue_draw();
        u.set_title(&title);
        u.sync(&tool, p.0, p.1);
        {
            let s = self.state.borrow();
            u.history(
                s.floating.is_some() || s.has_drawing_draft() || s.doc.can_undo(),
                s.floating.is_none() && !s.has_drawing_draft() && s.doc.can_redo(),
            );
        }
        let changed = self.state.borrow().layer_signature.as_ref() != Some(&sig);
        if changed {
            self.state.borrow_mut().layer_signature = Some(sig.clone());
            while let Some(w) = u.layers.first_child() {
                u.layers.remove(&w);
            }
            for (i, (name, visible)) in sig.1.iter().enumerate().rev() {
                let row = gtk::Box::new(gtk::Orientation::Horizontal, 4);
                row.add_css_class("rpaint-layer-row");
                let eye = ui::layer_eye(*visible);
                let weak = Rc::downgrade(self);
                eye.connect_clicked(move |_| {
                    if let Some(ed) = weak.upgrade() {
                        ed.change_doc(|d| d.toggle_layer(i));
                    }
                });
                let label = gtk::Button::with_label(name);
                label.set_hexpand(true);
                label.set_halign(gtk::Align::Fill);
                if let Some(inner) = label.child().and_downcast::<gtk::Label>() {
                    inner.set_max_width_chars(12);
                    inner.set_ellipsize(gtk::pango::EllipsizeMode::End);
                }
                label.set_tooltip_text(Some(name));
                label.add_css_class(if i == sig.0 {
                    "suggested-action"
                } else {
                    "flat"
                });
                let weak = Rc::downgrade(self);
                label.connect_clicked(move |_| {
                    if let Some(ed) = weak.upgrade() {
                        ed.commit_drawing_draft();
                        let mut s = ed.state.borrow_mut();
                        s.doc.active = i;
                        s.selection = None;
                        drop(s);
                        ed.refresh();
                    }
                });
                row.append(&eye);
                row.append(&label);
                let rename = ui::layer_rename();
                let weak = Rc::downgrade(self);
                rename.connect_clicked(move |_| {
                    if let Some(ed) = weak.upgrade() {
                        ed.rename_layer(i)
                    }
                });
                row.append(&rename);
                u.layers.append(&row);
            }
        }
        self.status();
    }
    fn status(&self) {
        let s = self.state.borrow();
        let pos = s
            .cursor
            .filter(|&p| inside(&s.doc, p))
            .map(|(x, y)| format!("{x}, {y} пкс"))
            .unwrap_or_default();
        let sel = s
            .selection
            .as_ref()
            .map(|r| format!("       Выделение: {} × {}", r.area.w, r.area.h))
            .unwrap_or_default();
        let hint = if let Some(shape) = &s.shape_draft {
            format!(
                "    Фигура {:.1}° · Enter: применить · Esc: отменить",
                shape.angle_degrees()
            )
        } else if let Some(polygon) = &s.polygon_draft {
            if polygon.editing() {
                "    Вершины · Enter: применить · Esc: отменить".into()
            } else {
                "    Замкните контур или нажмите Enter".into()
            }
        } else if s.curve.is_some() {
            "    Кривая: маркеры · Enter: применить · Esc: отменить".into()
        } else if s.tool == "curve" {
            "    Протяните начальный отрезок кривой".into()
        } else {
            String::new()
        };
        let (w, h) = match s.drag {
            Some(Drag::Canvas { end, .. }) if s.doc.can_resize(end.0, end.1) => end,
            _ => (s.doc.width, s.doc.height),
        };
        self.ui()
            .status
            .set_text(&format!("{pos}       {w} × {h} пкс{sel}{hint}",));
    }
    fn commit_drawing_draft(self: &Rc<Self>) {
        self.commit_curve();
        self.commit_polygon();
        if self.commit_shape() {
            self.ui().canvas.set_cursor_from_name(Some("crosshair"));
        }
    }
    fn cancel_drawing_draft(self: &Rc<Self>) {
        if self.cancel_shape() {
            self.ui().canvas.set_cursor_from_name(Some("crosshair"));
        }
        self.cancel_curve();
        self.cancel_polygon();
    }
    fn change_doc(self: &Rc<Self>, f: impl FnOnce(&mut Document)) {
        self.commit_drawing_draft();
        {
            let mut s = self.state.borrow_mut();
            if s.doc.edit_if_changed(f) {
                s.changed();
            }
        }
        self.refresh();
    }
    fn zoom_step(&self, bigger: bool) {
        let z = self.ui().zoom.value();
        let steps = [
            10., 12.5, 25., 33., 50., 67., 75., 100., 125., 150., 200., 300., 400., 600., 800.,
            1200., 1600.,
        ];
        let val = if bigger {
            steps.into_iter().find(|&x| x > z + 0.001).unwrap_or(1600.)
        } else {
            steps
                .into_iter()
                .rev()
                .find(|&x| x < z - 0.001)
                .unwrap_or(10.)
        };
        self.ui().zoom.set_value(val);
    }
    fn action(self: &Rc<Self>, a: &str) {
        if self.file_dialog_active() {
            return;
        }
        // A view change must not accept a draft, a floating paste or live text.
        if a == "zoom-exact" {
            self.zoom_dialog();
            return;
        }
        if matches!(a, "recent" | "recover") {
            self.workflow(a);
            return;
        }
        self.commit_inline();
        if let Some((kind, hex)) = a.split_once(':') {
            match kind {
                "primary" | "secondary" => {
                    if let Some(color) = parse_color(hex) {
                        let mut s = self.state.borrow_mut();
                        if kind == "primary" {
                            s.primary = color
                        } else {
                            s.secondary = color
                        }
                    }
                }
                "outline" => self.state.borrow_mut().outline = hex != "none",
                "fill-style" => self.state.borrow_mut().shape_fill = hex != "none",
                _ => return,
            }
            self.refresh();
            return;
        }
        if a == "commit-drawing-draft" {
            self.commit_drawing_draft();
            return;
        }
        let (editing_draft, editing_shape, editing_polygon) = {
            let s = self.state.borrow();
            (
                s.has_drawing_draft(),
                s.shape_draft.is_some(),
                s.polygon_draft.is_some(),
            )
        };
        if editing_shape {
            match a {
                "rotate-right" => {
                    self.rotate_shape(90.);
                    return;
                }
                "rotate-left" => {
                    self.rotate_shape(-90.);
                    return;
                }
                "rotate-custom" | "rotate-arbitrary" => {
                    self.rotate_shape_dialog();
                    return;
                }
                _ => {}
            }
        }
        if editing_draft {
            match a {
                "deselect" | "delete" | "undo" => {
                    self.cancel_drawing_draft();
                    return;
                }
                "redo" => return,
                "zoom-in" | "zoom-out" | "zoom-fit" | "zoom-100" | "grid" | "rulers" | "layers"
                | "view-fullscreen" | "swap-colors" => {}
                "edit-color" | "edit-color-secondary" if editing_shape || editing_polygon => {}
                _ => self.commit_drawing_draft(),
            }
        }
        let pending = self.state.borrow().floating.is_some();
        if pending {
            match a {
                "deselect" | "delete" | "undo" => {
                    let mut s = self.state.borrow_mut();
                    s.floating = None;
                    s.selection = None;
                    s.drag = None;
                    drop(s);
                    self.refresh();
                    return;
                }
                "commit-paste" => {
                    self.finish_paste();
                    self.refresh();
                    return;
                }
                "rotate-right" | "rotate-left" | "flip-horizontal" | "flip-vertical" => {
                    self.rotate_or_reflect(a);
                    self.refresh();
                    return;
                }
                "copy" | "copy-all" | "cut" | "zoom-in" | "zoom-out" | "zoom-fit" | "zoom-100"
                | "grid" | "rulers" | "layers" => {}
                _ => self.finish_paste(),
            }
        }
        match a {
            "new" => self.guard(Box::new(|ed| {
                ed.state
                    .borrow_mut()
                    .loaded(workflow::blank(900, 600), None);
                ed.recovery_mark_clean();
                ed.refresh();
            })),
            "open"
            | "save"
            | "save-as"
            | "save-project"
            | "export"
            | "paste-from"
            | "print"
            | "resize"
            | "image-properties"
            | "image-skew"
            | "rotate-arbitrary"
            | "edit-color"
            | "edit-color-secondary"
            | "background-color"
            | "rotate-custom" => self.workflow(a),
            "quit" => self.ui().window.close(),
            "undo" | "redo" => {
                let mut s = self.state.borrow_mut();
                let changed = if a == "undo" {
                    s.doc.can_undo() && s.doc.undo()
                } else {
                    s.doc.can_redo() && s.doc.redo()
                };
                if changed {
                    s.selection = None;
                    s.drag = None;
                    s.polygon_draft = None;
                    s.changed();
                }
            }
            "cut" | "copy" | "copy-all" | "paste" => self.clipboard(a),
            "select-all" => {
                let mut s = self.state.borrow_mut();
                s.tool = "select".into();
                s.selection = Some(Selection {
                    area: full(&s.doc),
                    path: None,
                });
            }
            "deselect" => {
                let mut s = self.state.borrow_mut();
                s.selection = None;
                s.polygon_draft = None;
                s.drag = None;
            }
            "delete" => {
                let sel = self.state.borrow().selection.clone();
                if let Some(sel) = sel {
                    self.change_doc(|d| edit::clear_selection(d, sel.area, sel.path.as_deref()));
                }
            }
            "clear-canvas" => self.change_doc(|d| d.clear_rect(full(d))),
            "crop" => {
                let sel = self.state.borrow_mut().selection.take();
                if let Some(s) = sel {
                    self.change_doc(|d| d.crop(s.area));
                }
            }
            "invert" => {
                let sel = self.state.borrow().selection.clone();
                self.change_doc(|d| match sel {
                    Some(s) => edit::invert_selection(d, s.area, s.path.as_deref()),
                    None => edit::invert(d, None),
                });
            }
            "rotate-right" | "rotate-left" | "flip-horizontal" | "flip-vertical" => {
                self.rotate_or_reflect(a)
            }
            "swap-colors" => {
                let mut s = self.state.borrow_mut();
                let old = s.primary;
                s.primary = s.secondary;
                s.secondary = old;
            }
            "selection-transparent" => {
                let mut s = self.state.borrow_mut();
                s.transparent_selection = !s.transparent_selection;
            }
            "grid" => {
                let mut s = self.state.borrow_mut();
                s.grid = !s.grid;
            }
            "rulers" => {
                let mut s = self.state.borrow_mut();
                s.rulers = !s.rulers;
            }
            "layers" => self
                .ui()
                .layer_panel
                .set_visible(!self.ui().layer_panel.is_visible()),
            "layer-add" => self.change_doc(Document::add_layer),
            "layer-delete" => self.change_doc(Document::remove_layer),
            "layer-up" => self.change_doc(|d| d.move_layer(1)),
            "layer-down" => self.change_doc(|d| d.move_layer(-1)),
            "layer-duplicate" => self.change_doc(Document::duplicate_layer),
            "layer-merge" => self.change_doc(Document::merge_down),
            "background" => self.change_doc(workflow::toggle_background),
            "remove-background" => {
                let t = self.ui().tolerance.value() as u8;
                self.change_doc(|d| edit::remove_background(d, t.max(24)));
            }
            "zoom-in" => self.zoom_step(true),
            "zoom-out" => self.zoom_step(false),
            "zoom-100" => self.ui().zoom.set_value(100.0),
            "zoom-fit" => {
                let doc = self.state.borrow();
                let u = self.ui();
                let z = ((f64::from(u.scroller.width()) - PAD * 2.0) / f64::from(doc.doc.width))
                    .min((f64::from(u.scroller.height()) - PAD * 2.0) / f64::from(doc.doc.height));
                drop(doc);
                u.zoom.set_value((z * 100.0).clamp(10.0, 1600.0).floor());
            }
            "view-fullscreen" => {
                let w = &self.ui().window;
                if w.is_fullscreen() {
                    w.unfullscreen();
                } else {
                    w.fullscreen();
                }
            }
            tool if brush(tool).is_some()
                || shape(tool).is_some()
                || [
                    "select",
                    "select-free",
                    "fill",
                    "picker",
                    "text",
                    "zoom-tool",
                    "polygon",
                ]
                .contains(&tool) =>
            {
                let mut s = self.state.borrow_mut();
                s.tool = tool.to_owned();
                s.polygon_draft = None;
                s.drag = None;
                if !matches!(tool, "select" | "select-free") {
                    s.selection = None;
                }
            }
            _ => return,
        }
        self.refresh();
    }
    fn update_canvas_cursor(&self, x: f64, y: f64) {
        let s = self.state.borrow();
        let canvas = &self.ui().canvas;
        let size = self.ui().size.value() as u32;
        let cursor = match s.drag {
            Some(Drag::Canvas { handle, .. }) => handle.cursor(),
            _ => shape_tool::cursor(&s, x, y, size)
                .or_else(|| polygon_tool::cursor(&s, x, y, size))
                .or_else(|| available_canvas_handle(&s, x, y).map(|h| h.cursor()))
                .unwrap_or_else(|| default_canvas_cursor(&s.tool)),
        };
        if canvas.cursor().and_then(|c| c.name()).as_deref() != Some(cursor) {
            canvas.set_cursor_from_name(Some(cursor));
        }
    }

    fn quit_canvas_resize_preview(&self) {
        let ui = self.ui();
        ui.canvas_resize_preview.set_visible(false);
        ui.canvas.queue_draw();
        ui.scroller.set_cursor(None);
        let tool = &self.state.borrow().tool;
        ui.canvas
            .set_cursor_from_name(Some(default_canvas_cursor(tool)));
    }

    fn cancel_canvas_resize(&self) -> bool {
        let mut s = self.state.borrow_mut();
        if !matches!(s.drag, Some(Drag::Canvas { .. })) {
            return false;
        }
        s.drag = None;
        drop(s);
        self.quit_canvas_resize_preview();
        self.status();
        true
    }

    fn begin(self: &Rc<Self>, x: f64, y: f64, secondary: bool, mods: gdk::ModifierType) {
        self.commit_inline();
        if !secondary {
            let mut s = self.state.borrow_mut();
            if let Some(handle) = available_canvas_handle(&s, x, y) {
                s.drag = Some(Drag::Canvas {
                    handle,
                    start: ((x - PAD) / s.zoom, (y - PAD) / s.zoom),
                    end: (s.doc.width, s.doc.height),
                    matte: workflow::canvas_matte(&s.doc),
                });
                drop(s);
                self.ui().canvas.set_cursor_from_name(Some(handle.cursor()));
                self.ui()
                    .scroller
                    .set_cursor_from_name(Some(handle.cursor()));
                self.ui().canvas_resize_preview.set_visible(true);
                self.ui().canvas.queue_draw();
                return;
            }
        }
        let settle = {
            let s = self.state.borrow();
            s.floating.is_some() && (shape(&s.tool).is_some() || s.tool == "polygon")
        };
        if settle {
            self.finish_paste();
        }
        if self.curve_press(x, y, secondary, mods)
            || self.shape_press(x, y, secondary, mods)
            || self.polygon_press(x, y, secondary, mods)
        {
            return;
        }
        let mut s = self.state.borrow_mut();
        let p = doc_point(&s, x, y);
        if !secondary
            && matches!(s.tool.as_str(), "select" | "select-free")
            && let Some(drag) = self.resizing_region(&s, x, y, p)
        {
            s.drag = Some(drag);
            drop(s);
            self.ui().canvas.queue_draw();
            return;
        }
        if let Some(area) = s.floating.as_ref().map(|f| f.area) {
            if !secondary && contains(area, p) {
                s.drag = Some(Drag::Position {
                    start: p,
                    original: area,
                });
                return;
            }
            drop(s);
            self.finish_paste();
            s = self.state.borrow_mut();
        }
        let tool = s.tool.clone();
        let size = self.ui().size.value() as u32;
        let (color, _) = s.active_colors(secondary, self.ui().opacity.value() / 100.);
        let in_doc = inside(&s.doc, p);
        match tool.as_str() {
            "zoom-tool" if in_doc => {
                drop(s);
                self.zoom_at(!secondary, x, y);
                return;
            }
            "fill" if in_doc => {
                let tol = self.ui().tolerance.value() as u8;
                if s.doc.edit_if_changed(|doc| {
                    if tol == 0 {
                        doc.fill(p.0, p.1, color);
                    } else {
                        doc.fill_tolerance(p.0, p.1, color, tol);
                    }
                }) {
                    s.changed();
                }
            }
            "picker" if in_doc => {
                let c = s.doc.pixel(p.0, p.1);
                if secondary {
                    s.secondary = c
                } else {
                    s.primary = c
                };
            }
            "text" if in_doc => {
                drop(s);
                self.inline_text(p);
                return;
            }
            "select" | "select-free" if !secondary => {
                let src = s
                    .selection
                    .as_ref()
                    .filter(|sel| {
                        contains(sel.area, p)
                            && sel
                                .path
                                .as_ref()
                                .is_none_or(|v| edit::polygon_contains(v, p))
                    })
                    .cloned();
                s.drag = if let Some(source) = src {
                    Some(Drag::Move {
                        source,
                        start: p,
                        end: p,
                        copy: mods.contains(gdk::ModifierType::CONTROL_MASK),
                    })
                } else if in_doc {
                    s.selection = None;
                    Some(Drag::Select {
                        start: p,
                        end: p,
                        free: (tool == "select-free").then_some(vec![p]),
                    })
                } else {
                    s.selection = None;
                    None
                };
            }
            _ => {
                if let Some(brush) = brush(&tool).filter(|_| in_doc || near_doc(&s, p)) {
                    let color = if matches!(brush, Brush::Eraser) {
                        [
                            0,
                            0,
                            0,
                            (self.ui().opacity.value() * 255.0 / 100.0).round() as u8,
                        ]
                    } else {
                        color
                    };
                    s.doc.checkpoint();
                    s.doc.stroke(brush, p, p, size, color);
                    s.stroke_changed(p, p, size);
                    s.drag = Some(Drag::Stroke {
                        point: p,
                        brush,
                        color,
                    });
                }
            }
        }
        drop(s);
        self.refresh();
    }
    fn drag_to(self: &Rc<Self>, x: f64, y: f64, mods: gdk::ModifierType) {
        if self.curve_move(x, y, mods)
            || self.shape_move(x, y, mods)
            || self.polygon_move(x, y, mods)
        {
            return;
        }
        let mut s = self.state.borrow_mut();
        let p = doc_point(&s, x, y);
        let Some(mut drag) = s.drag.take() else {
            return;
        };
        let sw = self.ui().size.value() as u32;
        let lock = mods.contains(gdk::ModifierType::SHIFT_MASK);
        match &mut drag {
            Drag::Stroke {
                point,
                brush,
                color,
            } if *point != p => {
                s.doc.stroke(*brush, *point, p, sw, *color);
                s.stroke_changed(*point, p, sw);
                *point = p;
            }
            Drag::Select { start, end, free } => {
                let p = clip_point(&s.doc, p);
                *end = if lock && free.is_none() {
                    clip_point(&s.doc, constrain(*start, p, false))
                } else {
                    p
                };
                if let Some(v) = free
                    && v.last() != Some(&p)
                    && v.len() < 16384
                {
                    v.push(p);
                }
            }
            Drag::Move { end, .. } => *end = p,
            Drag::Position { start, original } => {
                if let Some(f) = &mut s.floating {
                    f.area.x = original.x + p.0 - start.0;
                    f.area.y = original.y + p.1 - start.1;
                }
                s.selection = s.floating.as_ref().map(|f| Selection {
                    area: f.area,
                    path: None,
                });
            }
            Drag::ResizeRegion {
                source,
                start,
                handle,
                target,
                ..
            } => {
                let rect = selection_geometry::drag_extent(source.area, *handle, *start, p, lock);
                if Document::valid_size(rect.w, rect.h) {
                    *target = rect;
                }
            }
            Drag::Canvas {
                handle, start, end, ..
            } => {
                *end = handle.target(
                    (s.doc.width, s.doc.height),
                    *start,
                    ((x - PAD) / s.zoom, (y - PAD) / s.zoom),
                );
            }
            _ => {}
        }
        let resizing = matches!(drag, Drag::Canvas { .. });
        s.drag = Some(drag);
        drop(s);
        if resizing {
            self.ui().canvas_resize_preview.queue_draw();
            self.status();
        } else {
            self.ui().canvas.queue_draw();
        }
    }
    fn finish(self: &Rc<Self>, x: f64, y: f64, mods: gdk::ModifierType) {
        if self.curve_release(x, y, mods)
            || self.shape_release(x, y, mods)
            || self.polygon_release(x, y, mods)
        {
            return;
        }
        self.drag_to(x, y, mods);
        let mut s = self.state.borrow_mut();
        let resizing = matches!(s.drag, Some(Drag::Canvas { .. }));
        let original = (s.doc.width, s.doc.height);
        match s.drag.take() {
            Some(Drag::Select { start, end, free }) => {
                s.selection = if let Some(v) = free.filter(|p| p.len() >= 3) {
                    let min_x = v.iter().map(|p| p.0).min().unwrap_or(start.0);
                    let max_x = v.iter().map(|p| p.0).max().unwrap_or(end.0);
                    let min_y = v.iter().map(|p| p.1).min().unwrap_or(start.1);
                    let max_y = v.iter().map(|p| p.1).max().unwrap_or(end.1);
                    Some(Selection {
                        area: rect((min_x, min_y), (max_x, max_y)),
                        path: Some(v),
                    })
                } else if start != end {
                    Some(Selection {
                        area: rect(start, end),
                        path: None,
                    })
                } else {
                    None
                };
            }
            Some(Drag::Move {
                source,
                start,
                end,
                copy,
            }) if end != start => {
                let (dx, dy) = (end.0 - start.0, end.1 - start.1);
                let mut dst = source.area;
                dst.x += dx;
                dst.y += dy;
                let key = s.transparent_selection.then_some(s.secondary);
                if edit::transfer_selection(
                    &mut s.doc,
                    source.area,
                    (dst.x, dst.y),
                    source.path.as_deref(),
                    copy,
                    key,
                ) {
                    s.selection = Some(Selection {
                        area: dst,
                        path: source.path.map(|mut ps| {
                            for p in &mut ps {
                                p.0 += dx;
                                p.1 += dy;
                            }
                            ps
                        }),
                    });
                    s.changed();
                }
            }
            Some(Drag::ResizeRegion {
                source,
                target,
                floating,
                ..
            }) => {
                self.install_scaled_region(&mut s, source, target, floating);
            }
            Some(Drag::Canvas {
                end: (w, h), matte, ..
            }) if s.doc.can_resize(w, h) && (w, h) != (s.doc.width, s.doc.height) => {
                s.doc.checkpoint();
                s.doc.resize_canvas(w, h, matte.color);
                s.selection = None;
                s.changed();
            }
            _ => {}
        }
        let size_unchanged = original == (s.doc.width, s.doc.height);
        drop(s);
        if resizing {
            self.quit_canvas_resize_preview();
            if size_unchanged {
                self.update_canvas_cursor(x, y);
            }
        }
        self.refresh();
    }
    fn paint(&self, c: &cairo::Context, w: i32, h: i32) {
        let s = self.state.borrow();
        let z = s.zoom;
        let dw = f64::from(s.doc.width);
        let dh = f64::from(s.doc.height);
        let dark = self.ui().window.has_css_class("rpaint-dark");
        color(
            c,
            if dark {
                [36, 37, 42, 255]
            } else {
                [230, 231, 236, 255]
            },
        );
        let _ = c.paint();
        let _ = c.save();
        c.translate(PAD, PAD);
        c.set_source_rgba(0., 0., 0., 0.17);
        c.rectangle(3., 3., dw * z, dh * z);
        let _ = c.fill();
        let _ = c.save();
        canvas_render::clip_canvas(c, dw * z, dh * z);
        canvas_render::clip_viewport(c, self.ui());
        // Pattern in screen pixels so transparency is legible at every magnification.
        checker(c, dark);
        let opacity = self.ui().opacity.value() / 100.;
        canvas_render::draw_on_monitor(
            c,
            &s,
            self.ui().size.value() as u32,
            opacity,
            canvas_render::monitor_scale(self.ui()),
        );
        curve_tool::draw_guides(c, &s);
        polygon_tool::draw_guides(c, &s, opacity);
        if s.grid && z >= 4.0 {
            let (left, top, right, bottom) = c.clip_extents().unwrap_or((0., 0., dw * z, dh * z));
            c.set_source_rgba(0.1, 0.12, 0.15, 0.25);
            c.set_line_width(1.);
            for i in ((left / z) as u32)..=((right / z) as u32).min(s.doc.width) {
                let x = f64::from(i) * z + 0.5;
                c.move_to(x, top);
                c.line_to(x, bottom);
            }
            for i in ((top / z) as u32)..=((bottom / z) as u32).min(s.doc.height) {
                let y = f64::from(i) * z + 0.5;
                c.move_to(left, y);
                c.line_to(right, y);
            }
            let _ = c.stroke();
        }
        match &s.drag {
            Some(Drag::Select { start, end, free }) => {
                if let Some(points) = free {
                    dash_path(c, points, z, 0, 0, false)
                } else {
                    dash_rect(c, rect(*start, *end), z);
                }
            }
            Some(Drag::Move {
                source,
                start,
                end,
                copy,
            }) => {
                let (dx, dy) = (end.0 - start.0, end.1 - start.1);
                if let Some(surf) = surface(
                    source.area.w,
                    source.area.h,
                    &selection_pixels(&s, source, false),
                ) {
                    if !*copy {
                        let _ = c.save();
                        if let Some(poly) = &source.path {
                            trace(c, poly, z, 0, 0, true)
                        } else {
                            c.rectangle(
                                f64::from(source.area.x) * z,
                                f64::from(source.area.y) * z,
                                f64::from(source.area.w) * z,
                                f64::from(source.area.h) * z,
                            );
                        }
                        c.clip();
                        checker(c, dark);
                        let _ = c.restore();
                    }
                    let _ = c.save();
                    c.scale(z, z);
                    let _ = c.set_source_surface(
                        &surf,
                        f64::from(source.area.x + dx),
                        f64::from(source.area.y + dy),
                    );
                    c.source().set_filter(cairo::Filter::Nearest);
                    let _ = c.paint();
                    let _ = c.restore();
                }
                if let Some(poly) = &source.path {
                    dash_path(c, poly, z, dx, dy, true)
                } else {
                    let mut area = source.area;
                    area.x += dx;
                    area.y += dy;
                    dash_rect(c, area, z);
                }
            }
            Some(Drag::ResizeRegion {
                source,
                target,
                floating,
                preview,
                ..
            }) => {
                canvas_selection::paint_scaled_region(
                    c,
                    source,
                    *target,
                    *floating,
                    preview.as_ref(),
                    z,
                    dark,
                );
            }
            _ => {
                if let Some(sel) = s.selection.as_ref().filter(|_| s.floating.is_none()) {
                    if let Some(points) = &sel.path {
                        dash_path(c, points, z, 0, 0, true)
                    } else {
                        dash_rect(c, sel.area, z);
                    }
                    selection_geometry::handles(c, sel.area, z);
                }
            }
        }
        if let Some(f) = s
            .floating
            .as_ref()
            .filter(|_| !matches!(s.drag, Some(Drag::ResizeRegion { .. })))
        {
            if let Some(surf) = &f.preview {
                let _ = c.save();
                c.scale(z, z);
                let _ = c.set_source_surface(surf, f64::from(f.area.x), f64::from(f.area.y));
                c.source().set_filter(cairo::Filter::Nearest);
                let _ = c.paint();
                let _ = c.restore();
            }
            dash_rect(c, f.area, z);
            selection_geometry::handles(c, f.area, z);
        }
        let _ = c.restore();
        if !matches!(s.drag, Some(Drag::Canvas { .. })) {
            c.set_source_rgba(0.34, 0.37, 0.44, 0.4);
            c.set_line_width(1.);
            c.rectangle(-0.5, -0.5, dw * z + 1., dh * z + 1.);
            let _ = c.stroke();
            for (_, x, y) in canvas_resize::handles(dw * z, dh * z) {
                c.rectangle(x - 3., y - 3., 6., 6.);
                color(c, WHITE);
                let _ = c.fill_preserve();
                color(c, [110, 114, 128, 255]);
                let _ = c.stroke();
            }
        }
        shape_tool::draw_handles(c, &s);
        polygon_tool::draw_handles(c, &s);
        if s.rulers {
            rulers(c, z, w, h, dark);
        }
        let _ = c.restore();
    }
}
fn selection_pixels(s: &State, sel: &Selection, visible: bool) -> Vec<u8> {
    let area = sel.area;
    let mut px = s.doc.copy_rect(area);
    if visible {
        let rgba = s.doc.flatten();
        for y in 0..area.h {
            for x in 0..area.w {
                let sx = i64::from(area.x) + i64::from(x);
                let sy = i64::from(area.y) + i64::from(y);
                let at = ((y as usize * area.w as usize) + x as usize) * 4;
                if let Some(dst) = px.get_mut(at..at + 4) {
                    if sx >= 0
                        && sy >= 0
                        && sx < i64::from(s.doc.width)
                        && sy < i64::from(s.doc.height)
                    {
                        let start = (sy as usize * s.doc.width as usize + sx as usize) * 4;
                        dst.copy_from_slice(&rgba[start..start + 4]);
                    } else {
                        dst.fill(0);
                    }
                }
            }
        }
    }
    if let Some(ps) = &sel.path {
        edit::mask_pixels(area, &mut px, ps);
    }
    if s.transparent_selection {
        for p in px.as_chunks_mut::<4>().0 {
            if p[0..3] == s.secondary[0..3] {
                p.fill(0);
            }
        }
    }
    px
}
fn rect(a: Point, b: Point) -> Rect {
    Rect {
        x: a.0.min(b.0),
        y: a.1.min(b.1),
        w: a.0.abs_diff(b.0) + 1,
        h: a.1.abs_diff(b.1) + 1,
    }
}
fn full(d: &Document) -> Rect {
    Rect {
        x: 0,
        y: 0,
        w: d.width,
        h: d.height,
    }
}
fn contains(r: Rect, p: Point) -> bool {
    p.0 >= r.x
        && p.1 >= r.y
        && i64::from(p.0) < i64::from(r.x) + i64::from(r.w)
        && i64::from(p.1) < i64::from(r.y) + i64::from(r.h)
}
fn inside(d: &Document, p: Point) -> bool {
    contains(full(d), p)
}
fn near_doc(s: &State, p: Point) -> bool {
    p.0 >= -8 && p.1 >= -8 && p.0 <= s.doc.width as i32 + 8 && p.1 <= s.doc.height as i32 + 8
}
fn clip_point(d: &Document, p: Point) -> Point {
    (
        p.0.clamp(0, d.width as i32 - 1),
        p.1.clamp(0, d.height as i32 - 1),
    )
}
fn doc_point(s: &State, x: f64, y: f64) -> Point {
    (
        ((x - PAD) / s.zoom).floor().clamp(-32768., 32768.) as i32,
        ((y - PAD) / s.zoom).floor().clamp(-32768., 32768.) as i32,
    )
}
fn constrain(a: Point, b: Point, line: bool) -> Point {
    let (dx, dy) = (b.0 - a.0, b.1 - a.1);
    let x = dx.abs();
    let y = dy.abs();
    if line && x > 2 * y {
        return (b.0, a.1);
    }
    if line && y > 2 * x {
        return (a.0, b.1);
    }
    let n = x.max(y);
    (
        a.0 + if dx < 0 { -n } else { n },
        a.1 + if dy < 0 { -n } else { n },
    )
}
fn default_canvas_cursor(tool: &str) -> &'static str {
    match tool {
        "text" => "text",
        "zoom-tool" => "zoom-in",
        "picker" => "cell",
        _ => "crosshair",
    }
}

fn available_canvas_handle(s: &State, x: f64, y: f64) -> Option<canvas_resize::Handle> {
    if s.drag.is_some()
        || s.has_drawing_draft()
        || s.floating.is_some()
        || (matches!(s.tool.as_str(), "select" | "select-free")
            && s.selection.as_ref().is_some_and(|selection| {
                selection_geometry::hit(selection.area, s.zoom, x - PAD, y - PAD).is_some()
            }))
    {
        return None;
    }
    resize_handle(s, x, y)
}

fn resize_handle(s: &State, x: f64, y: f64) -> Option<canvas_resize::Handle> {
    canvas_resize::hit(
        f64::from(s.doc.width) * s.zoom,
        f64::from(s.doc.height) * s.zoom,
        x - PAD,
        y - PAD,
    )
}
fn parse_color(hex: &str) -> Option<Color> {
    let s = hex.strip_prefix('#')?;
    if !matches!(s.len(), 6 | 8) || !s.bytes().all(|b| b.is_ascii_hexdigit()) {
        return None;
    };
    let n = u32::from_str_radix(s, 16).ok()?;
    if s.len() == 8 {
        return Some(n.to_be_bytes());
    }
    Some([(n >> 16) as u8, (n >> 8) as u8, n as u8, 255])
}
fn brush(t: &str) -> Option<Brush> {
    Some(match t {
        "pencil" => Brush::Pencil,
        "brush" => Brush::Brush,
        "oil" => Brush::Oil,
        "calligraphy" => Brush::Calligraphy,
        "watercolor" => Brush::Watercolor,
        "crayon" => Brush::Crayon,
        "marker" => Brush::Marker,
        "eraser" => Brush::Eraser,
        "airbrush" => Brush::Airbrush,
        _ => return None,
    })
}
fn shape(t: &str) -> Option<Shape> {
    Some(match t {
        "line" => Shape::Line,
        "curve" => Shape::Curve,
        "rectangle" => Shape::Rectangle,
        "rounded-rectangle" => Shape::RoundedRectangle,
        "ellipse" => Shape::Ellipse,
        "triangle" => Shape::Triangle,
        "right-triangle" => Shape::RightTriangle,
        "diamond" => Shape::Diamond,
        "pentagon" => Shape::Pentagon,
        "hexagon" => Shape::Hexagon,
        "arrow-left" => Shape::ArrowLeft,
        "arrow-right" => Shape::ArrowRight,
        "arrow-up" => Shape::ArrowUp,
        "arrow-down" => Shape::ArrowDown,
        "star" => Shape::Star,
        "heart" => Shape::Heart,
        "lightning" => Shape::Lightning,
        "speech-bubble" => Shape::SpeechBubble,
        _ => return None,
    })
}
fn color(c: &cairo::Context, p: Color) {
    c.set_source_rgba(
        f64::from(p[0]) / 255.,
        f64::from(p[1]) / 255.,
        f64::from(p[2]) / 255.,
        f64::from(p[3]) / 255.,
    );
}
fn surface(w: u32, h: u32, rgba: &[u8]) -> Option<cairo::ImageSurface> {
    let bytes = (w as usize).checked_mul(h as usize)?.checked_mul(4)?;
    if rgba.len() != bytes || w == 0 || h == 0 {
        return None;
    }
    let mut dst = vec![0; bytes];
    for (p, d) in rgba
        .as_chunks::<4>()
        .0
        .iter()
        .zip(dst.as_chunks_mut::<4>().0.iter_mut())
    {
        let a = u32::from(p[3]);
        let premul = |x: u8| (u32::from(x) * a + 127) / 255;
        let value = (a << 24) | (premul(p[0]) << 16) | (premul(p[1]) << 8) | premul(p[2]);
        d.copy_from_slice(&value.to_ne_bytes());
    }
    cairo::ImageSurface::create_for_data(
        dst,
        cairo::Format::ARgb32,
        w as i32,
        h as i32,
        w as i32 * 4,
    )
    .ok()
}
fn checker(c: &cairo::Context, dark: bool) {
    // Repeating tile avoids iterating a huge canvas in zoomed/out-of-view regions.
    if let Ok(tile) = cairo::ImageSurface::create(cairo::Format::Rgb24, 20, 20) {
        if let Ok(t) = cairo::Context::new(&tile) {
            color(&t, if dark { [62, 64, 70, 255] } else { WHITE });
            let _ = t.paint();
            color(
                &t,
                if dark {
                    [80, 82, 89, 255]
                } else {
                    [217, 220, 226, 255]
                },
            );
            t.rectangle(0., 0., 10., 10.);
            t.rectangle(10., 10., 10., 10.);
            let _ = t.fill();
        }
        let pattern = cairo::SurfacePattern::create(&tile);
        pattern.set_extend(cairo::Extend::Repeat);
        canvas_render::set_checker_pattern(c, &pattern);
        let _ = c.set_source(pattern);
        let _ = c.paint();
    }
}
fn trace(c: &cairo::Context, points: &[Point], z: f64, dx: i32, dy: i32, close: bool) {
    for (i, &(x, y)) in points.iter().enumerate() {
        let (x, y) = (f64::from(x + dx) * z + 0.5, f64::from(y + dy) * z + 0.5);
        if i == 0 {
            c.move_to(x, y)
        } else {
            c.line_to(x, y)
        }
    }
    if close {
        c.close_path();
    }
}
fn dashed(c: &cairo::Context) {
    let _ = c.save();
    c.set_line_width(1.);
    color(c, WHITE);
    let _ = c.stroke_preserve();
    c.set_dash(&[4., 4.], 0.);
    color(c, [9, 38, 86, 255]);
    let _ = c.stroke();
    let _ = c.restore();
}
fn dash_rect(c: &cairo::Context, r: Rect, z: f64) {
    c.rectangle(
        f64::from(r.x) * z + 0.5,
        f64::from(r.y) * z + 0.5,
        f64::from(r.w) * z,
        f64::from(r.h) * z,
    );
    dashed(c);
}
fn dash_path(c: &cairo::Context, ps: &[Point], z: f64, dx: i32, dy: i32, close: bool) {
    trace(c, ps, z, dx, dy, close);
    dashed(c);
}
fn rulers(c: &cairo::Context, z: f64, w: i32, h: i32, dark: bool) {
    color(
        c,
        if dark {
            [50, 52, 58, 255]
        } else {
            [245, 246, 250, 255]
        },
    );
    c.rectangle(-PAD, -PAD, f64::from(w), 16.);
    c.rectangle(-PAD, -PAD, 16., f64::from(h));
    let _ = c.fill();
    color(
        c,
        if dark {
            [230, 232, 240, 255]
        } else {
            [66, 68, 76, 255]
        },
    );
    c.set_font_size(8.);
    c.set_line_width(1.);
    let step = if z < 0.5 {
        100
    } else if z < 2.0 {
        50
    } else if z < 5.0 {
        20
    } else {
        10
    };
    for i in (0..=((f64::from(w) / z) as i32).min(16384)).step_by(step) {
        let t = f64::from(i) * z + 0.5;
        c.move_to(t, -10.);
        c.line_to(t, -4.);
        let _ = c.stroke();
        c.move_to(t + 2., -11.);
        let _ = c.show_text(&i.to_string());
    }
    for i in (0..=((f64::from(h) / z) as i32).min(16384)).step_by(step) {
        let t = f64::from(i) * z + 0.5;
        c.move_to(-9., t);
        c.line_to(-4., t);
        let _ = c.stroke();
    }
}
fn main() -> glib::ExitCode {
    if std::env::args_os().nth(1).is_some_and(|s| s == "--version") {
        println!("RPaint {}", env!("CARGO_PKG_VERSION"));
        return glib::ExitCode::SUCCESS;
    }
    let app = gtk::Application::builder()
        .application_id(APP_ID)
        .flags(gio::ApplicationFlags::HANDLES_OPEN)
        .build();
    let holder: Rc<RefCell<Option<Rc<Editor>>>> = Rc::new(RefCell::new(None));
    let local = holder.clone();
    app.connect_activate(move |app| {
        let editor = local
            .borrow_mut()
            .get_or_insert_with(|| Editor::start(app))
            .clone();
        editor.ui().window.present();
        editor.offer_recovery(false);
    });
    let local = holder.clone();
    app.connect_open(move |app, list, _| {
        let editor = local
            .borrow_mut()
            .get_or_insert_with(|| Editor::start(app))
            .clone();
        editor.ui().window.present();
        if let Some(p) = list.first().and_then(gio::File::path) {
            editor.guard(Box::new(move |ed| ed.open_path(p)));
        }
        editor.offer_recovery(false);
    });
    app.run()
}
#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn rect_and_clip() {
        let d = Document::new(12, 10);
        let r = rect((8, 7), (3, 2));
        assert_eq!((r.x, r.y, r.w, r.h), (3, 2, 6, 6));
        assert!(contains(r, (8, 7)));
        assert!(!contains(r, (9, 7)));
        assert_eq!(clip_point(&d, (-1, 500)), (0, 9));
    }
    #[test]
    fn color_parser() {
        assert_eq!(parse_color("#fd02aB"), Some([253, 2, 171, 255]));
        assert_eq!(parse_color("#абч"), None);
    }
    #[test]
    fn coords_at_zoom() {
        let s = State {
            zoom: 2.,
            ..State::default()
        };
        assert_eq!(doc_point(&s, 24., 27.), (2, 3));
        assert_eq!(doc_point(&s, 16., 18.), (-2, -1));
    }
}
