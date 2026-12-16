//! Native RPaint shell. The editor owns the document and receives the same
//! actions from all entry points. All artwork here is drawn locally at the
//! target scale, with no icon-theme or SVG-loader assumptions.
use gtk::{Align, Orientation::*, cairo, gdk, glib, prelude::*};
use std::cell::{Cell, RefCell};
use std::f64::consts::{PI, TAU};
use std::rc::Rc;

type Color = [u8; 4];
type On = Rc<dyn Fn(&str)>;
type Action = (&'static str, &'static str, &'static str);
type StyleKey = Rc<Cell<&'static str>>;
type Recent = Rc<RefCell<Vec<Color>>>;

#[derive(Clone)]
pub struct Ui {
    pub window: gtk::ApplicationWindow,
    pub canvas: gtk::DrawingArea,
    pub canvas_resize_preview: gtk::DrawingArea,
    pub layers: gtk::ListBox,
    pub layer_panel: gtk::Box,
    pub status: gtk::Label,
    pub zoom: gtk::Scale,
    pub scroller: gtk::ScrolledWindow,
    pub size: gtk::Scale,
    pub opacity: gtk::Scale,
    pub tolerance: gtk::Scale,
    history_buttons: HistoryButtons,
    icons: Rc<Vec<(&'static str, gtk::Button)>>,
    brush_icon: gtk::DrawingArea,
    current_brush: StyleKey,
    compact_shape: CompactShape,
    main_chip: Chip,
    second_chip: Chip,
    recent: Recent,
    customs: Rc<Vec<gtk::DrawingArea>>,
    size_group: gtk::Box,
    opacity_group: gtk::Box,
    tolerance_group: gtk::Box,
    slider_tray: gtk::Box,
    previous_tool: Rc<RefCell<String>>,
}

#[derive(Clone, Default)]
struct HistoryButtons {
    undo: Vec<gtk::Button>,
    redo: Vec<gtk::Button>,
}
impl HistoryButtons {
    fn register(&mut self, id: &str, b: &gtk::Button) {
        let (controls, label) = match id {
            "undo" => (&mut self.undo, "Отменить (Ctrl+Z)"),
            "redo" => (&mut self.redo, "Повторить (Ctrl+Y)"),
            _ => return,
        };
        b.update_property(&[gtk::accessible::Property::Label(label)]);
        controls.push(b.clone());
    }
}

impl Ui {
    /// Reflect history availability in the quick actions and the Edit popup.
    /// No widget-tree search or action emission during a drawing gesture.
    pub fn history(&self, undo: bool, redo: bool) {
        for (buttons, enabled) in [
            (&self.history_buttons.undo, undo),
            (&self.history_buttons.redo, redo),
        ] {
            for b in buttons {
                if b.is_sensitive() != enabled {
                    b.set_sensitive(enabled);
                    b.update_state(&[gtk::accessible::State::Disabled(!enabled)]);
                }
            }
        }
    }

    pub fn set_title(&self, title: &str) {
        let suffix = " — RPaint";
        let title = format!("{}{suffix}", title.strip_suffix(suffix).unwrap_or(title));
        if self.window.title().as_deref() != Some(title.as_str()) {
            self.window.set_title(Some(&title));
        }
    }

    /// Keep decoration separate from actions, so refreshing the UI cannot
    /// start an edit or change the values of any of the editor's controls.
    pub fn sync(&self, tool: &str, primary: Color, secondary: Color) {
        if self.previous_tool.borrow().as_str() != tool {
            self.previous_tool.replace(tool.to_owned());
            self.canvas.set_cursor_from_name(Some(match tool {
                "text" => "text",
                "zoom-tool" => "zoom-in",
                "picker" => "cell",
                _ => "crosshair",
            }));
            let brush = BRUSHES.iter().find(|row| row.0 == tool);
            let shape = tool == "polygon" || SHAPES.iter().any(|row| row.0 == tool);
            let selected = SHAPES.iter().find(|row| row.0 == tool);
            if let Some(s) = selected {
                self.compact_shape.0.set(s.0);
                self.compact_shape.1.queue_draw();
            }
            set_class(&self.compact_shape.2, "chosen", selected.is_some());
            if let Some(b) = brush {
                self.current_brush.set(b.0);
                self.brush_icon.queue_draw();
            }
            for (id, b) in self.icons.iter() {
                let active = *id == tool
                    || (*id == "layers" && self.layer_panel.is_visible())
                    || (*id == "brush" && brush.is_some())
                    || (*id == "select" && tool == "select-free");
                set_class(b, "chosen", active);
                if *id == "brush" {
                    let name = brush.map_or("Кисть", |v| v.1);
                    b.set_tooltip_text(Some(name));
                }
            }
            let stroke = matches!(tool, "pencil" | "eraser") || brush.is_some();
            self.slider_tray
                .set_visible(stroke || shape || tool == "fill");
            self.size_group.set_visible(stroke || shape);
            self.opacity_group.set_visible(stroke || shape);
            self.tolerance_group.set_visible(tool == "fill");
        }
        let mut changed = false;
        for (chip, value) in [(&self.main_chip, primary), (&self.second_chip, secondary)] {
            if chip.0.replace(value) != value {
                chip.1.queue_draw();
                let mut recent = self.recent.borrow_mut();
                changed |= remember(&mut recent, value);
            }
        }
        if changed {
            let items = self.recent.borrow();
            for (i, swatch) in self.customs.iter().enumerate() {
                if let Some(value) = items.get(i)
                    && let Some(control) = swatch.parent()
                {
                    let hint = format!(
                        "{} · ПКМ — дополнительный цвет",
                        color_code(*value).to_uppercase()
                    );
                    control.set_tooltip_text(Some(&hint));
                    control.update_property(&[gtk::accessible::Property::Label(&hint)]);
                }
                swatch.queue_draw();
            }
        }
    }
}

fn set_class(w: &impl IsA<gtk::Widget>, name: &str, enabled: bool) {
    if enabled {
        w.add_css_class(name);
    } else {
        w.remove_css_class(name);
    }
}

const BRUSHES: &[Action] = &[
    ("brush", "Кисть", ""),
    ("calligraphy", "Каллиграфическое перо", ""),
    ("airbrush", "Распылитель", ""),
    ("oil", "Масляная кисть", ""),
    ("crayon", "Восковой мелок", ""),
    ("marker", "Маркер", ""),
    ("watercolor", "Акварель", ""),
];

const SHAPES: &[Action] = &[
    ("line", "Линия", ""),
    ("curve", "Кривая", ""),
    ("ellipse", "Овал", ""),
    ("rectangle", "Прямоугольник", ""),
    ("rounded-rectangle", "Скруглённый прямоугольник", ""),
    ("triangle", "Треугольник", ""),
    ("right-triangle", "Прямоугольный треугольник", ""),
    ("diamond", "Ромб", ""),
    ("pentagon", "Пятиугольник", ""),
    ("hexagon", "Шестиугольник", ""),
    ("arrow-right", "Стрелка вправо", ""),
    ("arrow-left", "Стрелка влево", ""),
    ("arrow-up", "Стрелка вверх", ""),
    ("arrow-down", "Стрелка вниз", ""),
    ("star", "Звезда", ""),
    ("speech-bubble", "Выноска", ""),
    ("heart", "Сердце", ""),
    ("lightning", "Молния", ""),
];

const PALETTE: [u32; 20] = [
    0x000000, 0x7f7f7f, 0x880015, 0xed1c24, 0xff7f27, 0xfff200, 0x22b14c, 0x00a2e8, 0x3f48cc,
    0xa349a4, 0xffffff, 0xc3c3c3, 0xb97a57, 0xffaec9, 0xffc90e, 0xefe4b0, 0xb5e61d, 0x99d9ea,
    0x7092be, 0xc8bfe7,
];

fn unpack(hex: u32) -> Color {
    [(hex >> 16) as u8, (hex >> 8) as u8, hex as u8, 255]
}
// Keep alpha as part of a recent color's identity. Translucent custom
// black, for example, is not the same swatch as the default solid black.
fn remember(recent: &mut Vec<Color>, color: Color) -> bool {
    if PALETTE.iter().any(|rgb| unpack(*rgb) == color) || recent.contains(&color) {
        return false;
    }
    recent.insert(0, color);
    recent.truncate(10);
    true
}
fn color_code([r, g, b, a]: Color) -> String {
    if a == 255 {
        format!("#{r:02x}{g:02x}{b:02x}")
    } else {
        format!("#{r:02x}{g:02x}{b:02x}{a:02x}")
    }
}
fn ink(c: &cairo::Context, col: Color) {
    c.set_source_rgba(
        col[0] as f64 / 255.,
        col[1] as f64 / 255.,
        col[2] as f64 / 255.,
        col[3] as f64 / 255.,
    );
}
fn line(c: &cairo::Context, pts: &[(f64, f64)]) {
    c.new_path();
    if let Some((x, y)) = pts.first() {
        c.move_to(*x, *y);
    }
    for (x, y) in pts.iter().skip(1) {
        c.line_to(*x, *y);
    }
}
fn closed(c: &cairo::Context, pts: &[(f64, f64)]) {
    line(c, pts);
    c.close_path();
}
fn round(c: &cairo::Context, x: f64, y: f64, w: f64, h: f64, r: f64) {
    c.new_sub_path();
    c.arc(x + w - r, y + r, r, 1.5 * PI, TAU);
    c.arc(x + w - r, y + h - r, r, 0., 0.5 * PI);
    c.arc(x + r, y + h - r, r, 0.5 * PI, PI);
    c.arc(x + r, y + r, r, PI, 1.5 * PI);
    c.close_path();
}
fn disk(c: &cairo::Context, x: f64, y: f64, r: f64) {
    c.new_sub_path();
    c.arc(x, y, r, 0., TAU);
    c.close_path();
}
fn polygon(c: &cairo::Context, n: usize, r: f64, offset: f64, inner: f64) {
    c.new_path();
    for i in 0..n {
        let a = offset + i as f64 * TAU / n as f64;
        let size = if i % 2 == 0 { r } else { inner };
        let (x, y) = (12. + size * a.cos(), 12. + size * a.sin());
        if i == 0 {
            c.move_to(x, y);
        } else {
            c.line_to(x, y);
        }
    }
    c.close_path();
}

// All pictograms share one 24-unit grid. Coordinate space is independent of
// the display's backing scale, and our neutral line art follows the GTK color.
fn paint_glyph(c: &cairo::Context, name: &str, fg: gdk::RGBA) {
    let color = |rgb| ink(c, unpack(rgb));
    let normal = || {
        c.set_source_rgba(
            fg.red() as f64,
            fg.green() as f64,
            fg.blue() as f64,
            fg.alpha() as f64,
        )
    };
    let fill = |rgb| {
        color(rgb);
        let _ = c.fill();
        normal();
    };
    let tint = |rgb| {
        color(rgb);
        let _ = c.fill_preserve();
        normal();
        let _ = c.stroke();
    };
    let finish = || {
        let _ = c.stroke();
    };
    let path = |pts: &[(f64, f64)]| {
        line(c, pts);
        finish();
    };
    let circle = |x, y, r| {
        disk(c, x, y, r);
        finish();
    };
    let dot = |x, y, r, rgb| {
        disk(c, x, y, r);
        fill(rgb);
    };
    normal();
    c.set_line_width(1.65);
    c.set_line_cap(cairo::LineCap::Round);
    c.set_line_join(cairo::LineJoin::Round);
    match name {
        "logo" => {
            c.move_to(21.3, 11.);
            c.curve_to(22., 4., 14., 0.7, 8., 3.);
            c.curve_to(0.5, 5., 0.6, 17., 6.5, 20.);
            c.curve_to(10., 22.5, 16., 21., 13.4, 17.1);
            c.curve_to(10., 11.7, 20.8, 16., 21.3, 11.);
            fill(0x3989e2);
            dot(6., 12., 1.9, 0xffc142);
            dot(8.7, 7.2, 1.9, 0xff7786);
            dot(14., 6., 1.9, 0x90f4d0);
            closed(c, &[(12., 15.), (21., 3.), (23., 5.), (15., 17.)]);
            fill(0xff9827);
            c.move_to(15.8, 15.8);
            c.curve_to(17., 21., 11., 22., 8.5, 21.);
            c.curve_to(12., 20., 10., 14., 15.8, 15.8);
            fill(0x404a66);
        }
        "save" | "save-as" | "save-project" => {
            closed(
                c,
                &[
                    (4., 3.),
                    (17., 3.),
                    (21., 7.),
                    (21., 21.),
                    (3., 21.),
                    (3., 4.),
                ],
            );
            if name == "save" {
                tint(0x91cfff);
            } else {
                finish();
            }
            round(c, 7., 3., 9., 6., 0.8);
            tint(0xffffff);
            round(c, 7., 14., 10., 7., 1.1);
            tint(0xf9fcff);
            if name == "save-as" {
                path(&[(14., 19.), (21., 12.)]);
            }
        }
        "undo" | "redo" => {
            if name == "redo" {
                c.translate(24., 0.);
                c.scale(-1., 1.);
            }
            path(&[(8., 4.), (2.5, 9.5), (8., 15.)]);
            c.move_to(3., 9.5);
            c.line_to(14., 9.5);
            c.curve_to(20., 9.5, 22., 15., 20., 20.);
            finish();
        }
        "cut" => {
            path(&[(8., 15.5), (19.5, 3.)]);
            path(&[(15.7, 15.5), (4.5, 3.)]);
            disk(c, 6., 18., 3.1);
            tint(0x92cdff);
            disk(c, 18., 18., 3.1);
            tint(0x92cdff);
        }
        "copy" | "copy-all" | "export" | "layer-duplicate" => {
            round(c, 3., 7., 13., 14., 2.);
            finish();
            round(c, 8., 3., 13., 14., 2.);
            tint(0xc0e2ff);
        }
        "paste" | "paste-from" => {
            round(c, 4., 4., 14., 16., 2.);
            tint(0xffd47e);
            round(c, 8., 2., 6., 4., 1.);
            tint(0xfff0cf);
            round(c, 10., 9., 11., 13., 1.7);
            tint(0xf6faff);
            color(0x638dba);
            path(&[(13., 13.), (18., 13.)]);
            path(&[(13., 16.5), (16., 16.5)]);
        }
        "new" => {
            closed(
                c,
                &[(5., 2.5), (14., 2.5), (19., 7.5), (19., 21.5), (5., 21.5)],
            );
            finish();
            path(&[(14., 3.), (14., 8.), (19., 8.)]);
        }
        "recent" | "recover" => {
            circle(12., 12., 8.5);
            path(&[(12., 7.), (12., 12.), (15.8, 14.2)]);
        }
        "open" => {
            closed(
                c,
                &[
                    (2., 5.),
                    (9., 5.),
                    (11., 8.),
                    (21., 8.),
                    (21., 19.),
                    (2., 19.),
                ],
            );
            tint(0xffca4e);
            closed(c, &[(5., 11.), (22., 11.), (20., 19.), (2., 19.)]);
            tint(0xffdf8d);
        }
        "print" => {
            round(c, 6., 2., 12., 7., 1.);
            finish();
            round(c, 2., 7., 20., 11., 1.5);
            finish();
            round(c, 6., 13., 12., 9., 1.);
            tint(0xf2f7ff);
        }
        "select" | "select-all" | "deselect" | "selection-transparent" => {
            c.set_dash(&[2.7, 2.7], 0.);
            c.rectangle(3., 4., 18., 15.);
            finish();
            c.set_dash(&[], 0.);
            if name == "select" {
                closed(c, &[(12., 11.), (21., 15.), (17., 16.5), (15., 21.)]);
                tint(0x8bc7ff);
            }
            if name == "selection-transparent" {
                c.rectangle(9., 9., 6., 6.);
                fill(0x929292);
            }
        }
        "select-free" => {
            c.set_dash(&[2., 2.8], 0.);
            c.move_to(5., 6.);
            c.curve_to(12., 2., 23., 3., 21., 11.);
            c.curve_to(20., 20., 11., 21., 9., 15.);
            c.curve_to(8., 11., -2., 11., 5., 6.);
            finish();
        }
        "crop" => {
            path(&[(6., 2.), (6., 18.), (22., 18.)]);
            path(&[(2., 6.), (18., 6.), (18., 22.)]);
            color(0x1682da);
            path(&[(10., 14.), (21., 3.)]);
        }
        "resize" | "zoom-fit" => {
            if name == "resize" {
                c.set_dash(&[2., 2.3], 0.);
                c.rectangle(3., 3., 18., 18.);
                finish();
                c.set_dash(&[], 0.);
                c.rectangle(3., 11., 10., 10.);
                tint(0x9bd2ff);
                path(&[(14., 10.), (21., 3.)]);
            } else {
                for _ in 0..4 {
                    path(&[(3., 9.), (3., 3.), (9., 3.)]);
                    c.translate(24., 0.);
                    c.rotate(PI / 2.);
                }
            }
        }
        "rotate-right" | "rotate-left" | "rotate-arbitrary" => {
            if name == "rotate-left" {
                c.translate(24., 0.);
                c.scale(-1., 1.);
            }
            c.arc(11.5, 12.5, 8., -0.1, 1.82 * PI);
            finish();
            path(&[(17.5, 2.), (18.5, 8.), (12.5, 7.)]);
            c.rectangle(9., 10., 5., 5.);
            tint(0x8fccff);
        }
        "flip-horizontal" | "flip-vertical" => {
            if name == "flip-vertical" {
                c.translate(24., 0.);
                c.rotate(PI / 2.);
            }
            closed(c, &[(9., 4.), (2., 19.), (9., 19.)]);
            tint(0x9ed4fc);
            closed(c, &[(15., 4.), (22., 19.), (15., 19.)]);
            finish();
            c.set_dash(&[2., 2.], 0.);
            path(&[(12., 2.), (12., 22.)]);
        }
        "image-skew" => {
            closed(c, &[(8., 4.), (22., 4.), (16., 20.), (2., 20.)]);
            tint(0xb4dcff);
        }
        "remove-background" | "background" => {
            c.set_line_width(1.4);
            round(c, 3., 3., 18., 18., 2.);
            finish();
            for x in 0..4 {
                for y in 0..4 {
                    if (x + y) % 2 == 0 {
                        c.rectangle(4. + x as f64 * 4., 4. + y as f64 * 4., 4., 4.);
                        fill(0xb6c1ca);
                    }
                }
            }
            closed(
                c,
                &[(4., 18.), (10., 10.), (14., 15.), (17., 12.), (20., 18.)],
            );
            fill(0x26a386);
            if name == "remove-background" {
                path(&[(4., 21.), (21., 3.)]);
            }
        }
        "image-properties" => {
            circle(12., 12., 9.);
            path(&[(12., 11.), (12., 17.)]);
            dot(12., 7., 1.2, 0x3492d7);
        }
        "pencil" | "crayon" | "marker" => {
            closed(
                c,
                &[(3., 21.), (4.5, 15.), (16.8, 2.7), (21.3, 7.2), (9., 19.5)],
            );
            tint(if name == "marker" {
                0x9cdb67
            } else if name == "crayon" {
                0xea7a96
            } else {
                0xffcc48
            });
            closed(c, &[(3., 21.), (4.5, 15.), (9., 19.5)]);
            tint(0xffe6c6);
            path(&[(14., 5.5), (18.5, 10.)]);
        }
        "fill" | "fill-style:solid" | "fill-style:none" => {
            c.move_to(2., 12.);
            c.line_to(11., 3.);
            c.line_to(19., 11.);
            c.line_to(10., 20.);
            c.close_path();
            tint(0xb9e3ff);
            c.move_to(5., 9.);
            c.curve_to(2., -1., 10., 0., 11., 10.);
            finish();
            c.move_to(20., 14.);
            c.curve_to(24., 19., 23., 21., 20., 21.);
            c.curve_to(17., 21., 16., 19., 20., 14.);
            fill(0x008dec);
            if name == "fill-style:none" {
                color(0xdd4b3b);
                path(&[(3., 21.), (21., 3.)]);
            }
        }
        "text" => {
            c.set_line_width(2.);
            path(&[(4., 20.), (11.5, 3.), (12.5, 3.), (20., 20.)]);
            path(&[(7., 14.), (17., 14.)]);
        }
        "eraser" => {
            closed(
                c,
                &[(2., 15.), (13., 4.), (21., 12.), (12., 21.), (8., 21.)],
            );
            tint(0xffa7b9);
            closed(
                c,
                &[(2., 15.), (7., 10.), (15., 18.), (12., 21.), (8., 21.)],
            );
            tint(0xb5ddff);
            path(&[(9., 21.), (22., 21.)]);
        }
        "picker" => {
            closed(c, &[(3., 21.), (4., 16.), (14., 6.), (18., 10.), (8., 20.)]);
            tint(0xc2e6ff);
            closed(c, &[(12., 8.), (18., 2.), (22., 6.), (16., 12.)]);
            tint(0x559ae7);
            path(&[(11., 6.), (18., 13.)]);
        }
        "zoom-tool" | "zoom-in" | "zoom-out" => {
            if name == "zoom-tool" {
                disk(c, 10., 10., 7.);
                tint(0xbce6ff);
                c.set_line_width(2.5);
                path(&[(15., 15.), (21., 21.)]);
            } else {
                path(&[(5., 12.), (19., 12.)]);
                if name == "zoom-in" {
                    path(&[(12., 5.), (12., 19.)]);
                }
            }
        }
        "brush" | "calligraphy" | "oil" | "watercolor" => {
            let paint = match name {
                "oil" => 0xffa11f,
                "watercolor" => 0x47c3bf,
                "calligraphy" => 0x6659bd,
                _ => 0x2a97ed,
            };
            c.move_to(10., 14.);
            c.curve_to(10., 8., 19., 1., 21., 2.5);
            c.curve_to(23., 4., 15., 14., 12., 16.);
            c.close_path();
            tint(0xf6aa47);
            c.move_to(13., 15.);
            c.curve_to(14., 20., 8., 23., 2., 20.5);
            c.curve_to(7., 19., 4., 11., 11., 12.5);
            c.close_path();
            tint(paint);
            path(&[(10., 10.), (14., 14.)]);
        }
        "airbrush" => {
            round(c, 3., 10., 10., 12., 1.5);
            tint(0x8dcfff);
            c.rectangle(5., 6., 6., 4.);
            finish();
            path(&[(6., 3.), (10., 3.)]);
            for (x, y) in [
                (15., 6.),
                (18., 4.),
                (18., 8.),
                (21., 2.),
                (21., 6.),
                (21., 10.),
            ] {
                dot(x, y, 1., 0x1698ed);
            }
        }
        "line" => path(&[(3., 21.), (21., 3.)]),
        "curve" => {
            c.move_to(3., 20.);
            c.curve_to(1., -8., 24., 32., 21., 4.);
            finish();
        }
        "rectangle" | "rounded-rectangle" | "outline:solid" | "outline:none" => {
            round(
                c,
                2.5,
                4.5,
                19.,
                15.,
                if name == "rounded-rectangle" {
                    3.5
                } else {
                    0.25
                },
            );
            finish();
            if name == "outline:none" {
                color(0xe8573d);
                path(&[(3., 21.), (21., 3.)]);
            }
        }
        "ellipse" => {
            c.translate(12., 12.);
            c.scale(1.2, 1.);
            circle(0., 0., 8.);
        }
        "triangle" => {
            closed(c, &[(12., 3.), (22., 20.), (2., 20.)]);
            finish();
        }
        "right-triangle" => {
            closed(c, &[(3., 3.), (21., 21.), (3., 21.)]);
            finish();
        }
        "diamond" => {
            polygon(c, 4, 10., 0., 10.);
            finish();
        }
        "pentagon" => {
            polygon(c, 5, 10., -PI / 2., 10.);
            finish();
        }
        "hexagon" => {
            polygon(c, 6, 10., -PI / 2., 10.);
            finish();
        }
        "polygon" => {
            closed(
                c,
                &[
                    (2., 17.),
                    (4., 5.),
                    (16., 2.),
                    (15., 9.),
                    (22., 18.),
                    (9., 22.),
                ],
            );
            finish();
        }
        "star" => {
            polygon(c, 10, 10.6, -PI / 2., 5.1);
            finish();
        }
        "arrow-up" | "arrow-down" | "arrow-left" | "arrow-right" => {
            c.translate(12., 12.);
            c.rotate(match name {
                "arrow-up" => -PI / 2.,
                "arrow-down" => PI / 2.,
                "arrow-left" => PI,
                _ => 0.,
            });
            closed(
                c,
                &[
                    (-10., -4.),
                    (0., -4.),
                    (0., -9.),
                    (10., 0.),
                    (0., 9.),
                    (0., 4.),
                    (-10., 4.),
                ],
            );
            finish();
        }
        "speech-bubble" => {
            closed(
                c,
                &[
                    (3., 3.),
                    (21., 3.),
                    (21., 16.),
                    (13., 16.),
                    (7., 21.),
                    (7., 16.),
                    (3., 16.),
                ],
            );
            finish();
        }
        "heart" => {
            c.move_to(12., 21.);
            c.curve_to(-9., 6., 7., -1., 12., 7.);
            c.curve_to(17., -1., 33., 6., 12., 21.);
            finish();
        }
        "lightning" => {
            closed(
                c,
                &[
                    (13., 2.),
                    (4., 13.),
                    (11., 13.),
                    (9., 22.),
                    (20., 9.),
                    (13., 9.),
                ],
            );
            finish();
        }
        "edit-color" | "background-color" => {
            for i in 0..24 {
                let a = TAU * i as f64 / 24.;
                c.move_to(12., 12.);
                c.arc(12., 12., 10.5, a, a + TAU / 24. + 0.04);
                c.close_path();
                let f = |v: f64| (0.50 + 0.50 * (a + v).cos()).clamp(0., 1.);
                c.set_source_rgb(f(0.), f(-TAU / 3.), f(TAU / 3.));
                let _ = c.fill();
            }
            disk(c, 12., 12., 5.);
            fill(0xffffff);
        }
        "swap-colors" => {
            path(&[(3., 8.), (20., 8.), (16., 4.)]);
            path(&[(21., 16.), (4., 16.), (8., 20.)]);
        }
        "layer-visible" | "layer-hidden" => {
            c.move_to(1.7, 12.);
            c.curve_to(6.5, 2.4, 17.5, 2.4, 22.3, 12.);
            c.curve_to(17.5, 21.6, 6.5, 21.6, 1.7, 12.);
            c.close_path();
            finish();
            circle(12., 12., 3.4);
            if name == "layer-hidden" {
                c.set_line_width(2.4);
                path(&[(3., 3.), (21., 21.)]);
            }
        }
        "layer-rename" => {
            closed(
                c,
                &[(3., 21.), (4., 16.), (16.6, 3.4), (20.6, 7.4), (8., 20.)],
            );
            finish();
            path(&[(14.5, 5.5), (18.5, 9.5)]);
        }
        "layers" | "layer-merge" => {
            closed(c, &[(2., 7.5), (12., 2.5), (22., 7.5), (12., 12.5)]);
            tint(0x87ceff);
            path(&[(2., 12.), (12., 17.), (22., 12.)]);
            path(&[(2., 16.5), (12., 21.5), (22., 16.5)]);
        }
        "layer-up" | "layer-down" => {
            if name == "layer-down" {
                c.translate(0., 24.);
                c.scale(1., -1.);
            }
            path(&[(5., 11.), (12., 4.), (19., 11.)]);
            path(&[(12., 4.), (12., 20.)]);
        }
        "layer-add" => {
            path(&[(4., 12.), (20., 12.)]);
            path(&[(12., 4.), (12., 20.)]);
        }
        "layer-delete" | "delete" => {
            path(&[(3., 6.), (21., 6.)]);
            path(&[(9., 6.), (9., 3.), (15., 3.), (15., 6.)]);
            path(&[(5., 7.), (6., 21.), (18., 21.), (19., 7.)]);
            path(&[(10., 10.), (10., 17.)]);
            path(&[(14., 10.), (14., 17.)]);
        }
        "quit" | "close" => {
            path(&[(5., 5.), (19., 19.)]);
            path(&[(5., 19.), (19., 5.)]);
        }
        "previous" => path(&[(15., 5.), (8., 12.), (15., 19.)]),
        "next" => path(&[(9., 5.), (16., 12.), (9., 19.)]),
        "up" => path(&[(5., 15.), (12., 8.), (19., 15.)]),
        "down" => path(&[(5., 9.), (12., 16.), (19., 9.)]),
        "theme" | "invert" | "opacity" => {
            circle(12., 12., 9.);
            c.arc(12., 12., 9., PI / 2., 1.5 * PI);
            c.close_path();
            let _ = c.fill();
        }
        "size" => {
            disk(c, 12., 12., 6.);
            let _ = c.fill();
        }
        "grid" => {
            c.rectangle(3., 3., 18., 18.);
            finish();
            for x in [9., 15.] {
                path(&[(x, 3.), (x, 21.)]);
                path(&[(3., x), (21., x)]);
            }
        }
        "rulers" => {
            c.translate(0., 16.);
            c.rotate(-PI / 4.);
            c.rectangle(0., 0., 21., 8.);
            finish();
            for i in 1..7 {
                let x = 3. * i as f64;
                path(&[(x, 0.), (x, if i % 2 == 0 { 4. } else { 2. })]);
            }
        }
        "view-fullscreen" => {
            c.rectangle(2., 4., 20., 16.);
            finish();
            path(&[(7., 14.), (17., 8.), (12., 8.)]);
            path(&[(17., 8.), (17., 12.)]);
        }
        "clear-canvas" => {
            c.rectangle(3., 4., 18., 16.);
            finish();
            path(&[(9., 9.), (15., 15.)]);
            path(&[(9., 15.), (15., 9.)]);
        }
        "toggle-ribbon" => {
            c.rectangle(2., 4., 20., 16.);
            finish();
            path(&[(2., 11.), (22., 11.)]);
            for x in [6., 10., 14.] {
                path(&[(x, 7.), (x, 8.)]);
            }
        }
        "zoom-exact" => {
            path(&[(5., 20.), (19., 4.)]);
            circle(7., 7., 3.);
            circle(17., 17., 3.);
        }
        "zoom-100" => {
            circle(12., 12., 9.);
            path(&[(9., 9.), (12., 6.5), (12., 17.)]);
            path(&[(9., 17.), (15., 17.)]);
        }
        "tolerance" => {
            circle(12., 12., 9.);
            circle(12., 12., 5.);
            disk(c, 12., 12., 1.5);
            let _ = c.fill();
        }
        _ => {
            circle(12., 12., 8.);
            disk(c, 12., 12., 2.);
            let _ = c.fill();
        }
    }
}

fn glyph_key(key: StyleKey, dimension: i32) -> gtk::DrawingArea {
    let w = gtk::DrawingArea::builder()
        .content_width(dimension)
        .content_height(dimension)
        .halign(Align::Center)
        .valign(Align::Center)
        .can_target(false)
        .build();
    w.set_draw_func(move |area, c, width, height| {
        let d = width.min(height) as f64;
        let _ = c.save();
        c.translate((width as f64 - d) / 2., (height as f64 - d) / 2.);
        c.scale(d / 24., d / 24.);
        paint_glyph(c, key.get(), area.style_context().color());
        let _ = c.restore();
    });
    w
}
fn glyph(name: &'static str, size: i32) -> gtk::DrawingArea {
    glyph_key(Rc::new(Cell::new(name)), size)
}

fn button(child: &impl IsA<gtk::Widget>, name: &str, label: &str, class: &str) -> gtk::Button {
    let b = gtk::Button::builder()
        .child(child)
        .has_frame(false)
        .focus_on_click(false)
        .tooltip_text(label)
        .build();
    b.set_widget_name(&format!("rp-{name}"));
    b.add_css_class("rp-command");
    b.add_css_class(class);
    b.update_property(&[gtk::accessible::Property::Label(label)]);
    b
}
fn action_button(on: &On, name: &'static str, label: &str, class: &str, n: i32) -> gtk::Button {
    let b = button(&glyph(name, n), name, label, class);
    let send = on.clone();
    b.connect_clicked(move |_| send(name));
    b
}
fn spacer() -> gtk::Box {
    let b = gtk::Box::new(Horizontal, 0);
    b.set_hexpand(true);
    b
}
fn separator(orientation: gtk::Orientation) -> gtk::Separator {
    let s = gtk::Separator::new(orientation);
    s.add_css_class("rp-separator");
    s
}

/// Arbitrary children on GtkMenuButton arrived in 4.6. On GTK 4.0–4.4
/// small dropdowns use native arrows rather than relying on a newer symbol.
fn menu(
    on: &On,
    name: &str,
    label: &str,
    child: Option<&gtk::Widget>,
    items: &[Action],
    class: &str,
) -> gtk::MenuButton {
    menu_with_items(on, name, label, child, items, class, |_, _, _| {})
}
fn menu_with_items(
    on: &On,
    name: &str,
    label: &str,
    child: Option<&gtk::Widget>,
    items: &[Action],
    class: &str,
    mut register: impl FnMut(&str, &gtk::Button, &gtk::Label),
) -> gtk::MenuButton {
    let m = gtk::MenuButton::builder()
        .has_frame(false)
        .focus_on_click(false)
        .build();
    m.set_widget_name(&format!("rp-{name}"));
    m.add_css_class(class);
    m.update_property(&[gtk::accessible::Property::Label(label)]);
    let popup = gtk::Popover::builder()
        .has_arrow(false)
        .autohide(true)
        .build();
    let list = gtk::Box::new(Vertical, 1);
    list.add_css_class("rp-popup");
    popup.set_child(Some(&list));
    m.set_popover(Some(&popup));
    if let Some(w) = child {
        m.set_tooltip_text(Some(label));
        if m.find_property("child").is_some() {
            m.set_property("child", w);
        } else {
            m.set_direction(gtk::ArrowType::Down);
        }
    } else {
        m.set_direction(gtk::ArrowType::None);
        m.set_label(label);
    }
    for &(key, text, accelerator) in items {
        if key.is_empty() {
            list.append(&separator(Horizontal));
            continue;
        }
        let row = gtk::Box::new(Horizontal, 10);
        row.append(&glyph(key, 18));
        let title = gtk::Label::new(Some(text));
        title.set_xalign(0.);
        title.set_hexpand(true);
        row.append(&title);
        if !accelerator.is_empty() {
            let l = gtk::Label::new(Some(accelerator));
            l.add_css_class("rp-accel");
            l.set_margin_start(18);
            row.append(&l);
        }
        let b = button(&row, &format!("{name}-{key}"), text, "rp-menuitem");
        b.set_tooltip_text(None);
        let popup_weak = popup.downgrade();
        let send = on.clone();
        b.connect_clicked(move |_| {
            if let Some(p) = popup_weak.upgrade() {
                p.popdown();
            }
            send(key);
        });
        register(key, &b, &title);
        list.append(&b);
    }
    m
}
fn mini_menu(on: &On, name: &str, label: &str, items: &[Action]) -> gtk::MenuButton {
    let arrow = glyph("down", 15);
    menu(
        on,
        name,
        label,
        Some(arrow.upcast_ref()),
        items,
        "rp-mini-menu",
    )
}
fn style_menu(on: &On, default: &'static str, label: &str, items: &[Action]) -> gtk::MenuButton {
    let mark = Rc::new(Cell::new(default));
    let icon = glyph_key(mark.clone(), 17);
    let icon_ref = icon.downgrade();
    let row = gtk::Box::new(Horizontal, 1);
    row.append(&icon);
    row.append(&glyph("down", 11));
    let send = on.clone();
    let entries = items.to_owned();
    let dispatch: On = Rc::new(move |id| {
        if let Some(row) = entries.iter().find(|row| row.0 == id) {
            mark.set(row.0);
            if let Some(icon) = icon_ref.upgrade() {
                icon.queue_draw();
            }
        }
        send(id);
    });
    menu(
        &dispatch,
        default,
        label,
        Some(row.upcast_ref()),
        items,
        "rp-style-menu",
    )
}
const SEP: Action = ("", "", "");
fn ribbon_action(open: bool) -> &'static str {
    if open {
        "Свернуть панель инструментов"
    } else {
        "Показать панель инструментов"
    }
}

/// A view-only command: bypass Editor::action, which accepts draft edits.
fn ribbon_toggle(win: &gtk::ApplicationWindow, ribbon: &gtk::Box) -> gtk::Button {
    let open = !crate::view_prefs::ribbon_collapsed();
    ribbon.set_visible(open);
    let direction = Rc::new(Cell::new(if open { "up" } else { "down" }));
    let arrow = glyph_key(direction.clone(), 17);
    let toggle = button(&arrow, "collapse", ribbon_action(open), "rp-quick");
    let sync = move |b: &gtk::Button, open: bool| {
        let label = ribbon_action(open);
        direction.set(if open { "up" } else { "down" });
        arrow.queue_draw();
        set_class(b, "chosen", !open);
        b.set_tooltip_text(Some(&format!("{label} (Ctrl+F1)")));
        b.update_property(&[
            gtk::accessible::Property::Label(label),
            gtk::accessible::Property::KeyShortcuts("Control+F1"),
        ]);
        b.update_state(&[gtk::accessible::State::Expanded(Some(open))]);
    };
    sync(&toggle, open);
    let pane = ribbon.downgrade();
    let window = win.downgrade();
    toggle.connect_clicked(move |b| {
        let (Some(pane), Some(window)) = (pane.upgrade(), window.upgrade()) else {
            return;
        };
        let open = !pane.get_visible();
        if let Some(focus) = gtk::prelude::RootExt::focus(&window) {
            // Close only a menu; a text draft may also use a popover.
            if let Some(menu) = focus
                .ancestor(gtk::MenuButton::static_type())
                .and_downcast::<gtk::MenuButton>()
            {
                menu.popdown();
            }
            if !open && focus.is_ancestor(&pane) {
                b.grab_focus();
            }
        }
        pane.set_visible(open);
        sync(b, open);
        if let Err(e) = crate::view_prefs::set_ribbon_collapsed(!open) {
            eprintln!("Не удалось сохранить вид панели инструментов: {e}");
        }
    });
    let keys = gtk::EventControllerKey::new();
    keys.set_propagation_phase(gtk::PropagationPhase::Capture);
    // Ignore auto-repeat without a timer. A release can be lost on Alt+Tab.
    let held = Rc::new(Cell::new(false));
    let released = held.clone();
    keys.connect_key_released(move |_, key, _, _| {
        if key == gdk::Key::F1 {
            released.set(false);
        }
    });
    let lost_focus = held.clone();
    win.connect_is_active_notify(move |_| lost_focus.set(false));
    let button = toggle.downgrade();
    keys.connect_key_pressed(move |_, key, _, mods| {
        if key != gdk::Key::F1
            || mods & gtk::accelerator_get_default_mod_mask() != gdk::ModifierType::CONTROL_MASK
        {
            return glib::Propagation::Proceed;
        }
        if held.replace(true) {
            return glib::Propagation::Stop;
        }
        // Never move the workspace beneath an in-progress pointer gesture.
        if !mods.intersects(
            gdk::ModifierType::BUTTON1_MASK
                | gdk::ModifierType::BUTTON2_MASK
                | gdk::ModifierType::BUTTON3_MASK,
        ) && let Some(b) = button.upgrade()
        {
            b.emit_clicked();
        }
        glib::Propagation::Stop
    });
    win.add_controller(keys);
    toggle
}

fn top_menus(
    on: &On,
    win: &gtk::ApplicationWindow,
    ribbon: &gtk::Box,
) -> (gtk::Box, HistoryButtons) {
    let mut history = HistoryButtons::default();
    let bar = gtk::Box::new(Horizontal, 3);
    bar.add_css_class("rp-menus");
    bar.append(&menu(
        on,
        "file",
        "Файл",
        None,
        &[
            ("new", "Создать", "Ctrl+N"),
            ("open", "Открыть…", "Ctrl+O"),
            ("recent", "Недавние файлы…", ""),
            ("recover", "Восстановить рисунок…", ""),
            SEP,
            ("save", "Сохранить", "Ctrl+S"),
            ("save-as", "Сохранить как…", "F12"),
            ("save-project", "Сохранить проект…", ""),
            ("export", "Экспортировать…", ""),
            SEP,
            ("print", "Печать…", "Ctrl+P"),
            ("image-properties", "Свойства изображения…", "Ctrl+E"),
            SEP,
            ("quit", "Выход", "Alt+F4"),
        ],
        "rp-menubutton",
    ));
    bar.append(&menu_with_items(
        on,
        "edit",
        "Правка",
        None,
        &[
            ("undo", "Отменить", "Ctrl+Z"),
            ("redo", "Повторить", "Ctrl+Y"),
            SEP,
            ("cut", "Вырезать", "Ctrl+X"),
            ("copy", "Копировать", "Ctrl+C"),
            ("copy-all", "Копировать все слои", "Ctrl+Shift+C"),
            ("paste", "Вставить", "Ctrl+V"),
            ("paste-from", "Вставить из файла…", ""),
            ("delete", "Удалить", "Del"),
            SEP,
            ("select-all", "Выделить всё", "Ctrl+A"),
            ("deselect", "Снять выделение", "Ctrl+D"),
            ("invert", "Обратить цвета", "Ctrl+Shift+I"),
            ("clear-canvas", "Очистить холст", "Ctrl+Shift+N"),
        ],
        "rp-menubutton",
        |id, widget, _| history.register(id, widget),
    ));
    let collapse = ribbon_toggle(win, ribbon);
    let toggle = collapse.downgrade();
    let send = on.clone();
    let view: On = Rc::new(move |id| {
        if id == "toggle-ribbon" {
            if let Some(b) = toggle.upgrade() {
                b.emit_clicked();
            }
        } else {
            send(id);
        }
    });
    bar.append(&menu_with_items(
        &view,
        "view",
        "Вид",
        None,
        &[
            ("zoom-in", "Увеличить", "Ctrl++"),
            ("zoom-out", "Уменьшить", "Ctrl+−"),
            ("zoom-100", "Масштаб 100 %", "Ctrl+0"),
            ("zoom-exact", "Задать масштаб…", ""),
            ("zoom-fit", "По размеру окна", ""),
            SEP,
            ("grid", "Сетка", "Ctrl+G"),
            ("rulers", "Линейки", "Ctrl+R"),
            ("layers", "Слои", ""),
            ("background", "Показывать фон", "Ctrl+Shift+H"),
            ("background-color", "Цвет фона…", "Ctrl+Shift+B"),
            SEP,
            (
                "toggle-ribbon",
                ribbon_action(ribbon.get_visible()),
                "Ctrl+F1",
            ),
            ("view-fullscreen", "Во весь экран", "F11"),
        ],
        "rp-menubutton",
        |id, item, title| {
            if id == "toggle-ribbon" {
                let item = item.downgrade();
                let title = title.downgrade();
                ribbon.connect_visible_notify(move |pane| {
                    if let (Some(b), Some(text)) = (item.upgrade(), title.upgrade()) {
                        let label = ribbon_action(pane.get_visible());
                        text.set_label(label);
                        b.update_property(&[gtk::accessible::Property::Label(label)]);
                    }
                });
            }
        },
    ));
    bar.append(&separator(Vertical));
    for (id, tip) in [
        ("save", "Сохранить (Ctrl+S)"),
        ("undo", "Отменить (Ctrl+Z)"),
        ("redo", "Повторить (Ctrl+Y)"),
    ] {
        let b = action_button(on, id, tip, "rp-quick", 17);
        history.register(id, &b);
        bar.append(&b);
    }
    bar.append(&spacer());
    bar.append(&collapse);
    let theme = button(
        &glyph("theme", 18),
        "theme",
        "Переключить светлую и тёмную темы",
        "rp-quick",
    );
    let w = win.downgrade();
    theme.connect_clicked(move |_| {
        if let Some(w) = w.upgrade() {
            let dark = !w.has_css_class("dark");
            set_scheme(&w, dark);
            let dir = glib::user_config_dir().join("rpaint");
            if std::fs::create_dir_all(&dir).is_ok() {
                let _ = std::fs::write(dir.join("theme"), if dark { "dark\n" } else { "light\n" });
            }
        }
    });
    bar.append(&theme);
    (bar, history)
}

fn set_scheme(w: &gtk::ApplicationWindow, dark: bool) {
    set_class(w, "dark", dark);
    set_class(w, "rpaint-dark", dark);
    if let Some(s) = gtk::Settings::default() {
        s.set_gtk_application_prefer_dark_theme(dark);
    }
}

fn section(ribbon: &gtk::Box, title: &str) -> gtk::Box {
    if ribbon.first_child().is_some() {
        ribbon.append(&separator(Vertical));
    }
    let group = gtk::Box::new(Vertical, 2);
    group.add_css_class("rp-group");
    let body = gtk::Box::new(Horizontal, 3);
    body.set_hexpand(false);
    body.set_halign(Align::Center);
    body.set_vexpand(true);
    body.set_valign(Align::Center);
    let caption = gtk::Label::new(Some(title));
    caption.add_css_class("rp-caption");
    group.append(&body);
    group.append(&caption);
    ribbon.append(&group);
    body
}

fn square(on: &On, id: &'static str, label: &str) -> gtk::Button {
    action_button(on, id, label, "rp-tool", 19)
}

type Chip = (Rc<Cell<Color>>, gtk::DrawingArea);
fn swatch(d: i32, color: impl Fn() -> Option<Color> + 'static) -> gtk::DrawingArea {
    let w = gtk::DrawingArea::builder()
        .content_width(d)
        .content_height(d)
        .halign(Align::Center)
        .valign(Align::Center)
        .can_target(false)
        .build();
    w.set_draw_func(move |area, c, width, height| {
        let r = width.min(height) as f64 / 2. - 0.8;
        let (x, y) = (width as f64 / 2., height as f64 / 2.);
        let col = color();
        if let Some(rgb) = col {
            if rgb[3] < 255 {
                let _ = c.save();
                disk(c, x, y, r);
                c.clip();
                c.set_source_rgb(1., 1., 1.);
                let _ = c.paint();
                c.set_source_rgb(0.69, 0.72, 0.76);
                for i in 0..=(width / 4) {
                    for j in 0..=(height / 4) {
                        if (i + j) % 2 == 0 {
                            c.rectangle(f64::from(i * 4), f64::from(j * 4), 4., 4.);
                        }
                    }
                }
                let _ = c.fill();
                let _ = c.restore();
            }
            disk(c, x, y, r);
            ink(c, rgb);
            let _ = c.fill();
        }
        let fg = area.style_context().color();
        disk(c, x, y, r);
        c.set_line_width(1.);
        c.set_source_rgba(
            fg.red() as f64,
            fg.green() as f64,
            fg.blue() as f64,
            if col.is_some() { 0.23 } else { 0.20 },
        );
        let _ = c.stroke();
    });
    w
}

fn color_chip(col: Color, label: &str, name: &str) -> (gtk::Button, Chip) {
    let state = Rc::new(Cell::new(col));
    let s = state.clone();
    let disc = swatch(22, move || Some(s.get()));
    let b = button(&disc, name, label, "rp-color-chip");
    (b, (state, disc))
}

struct Colors {
    primary: Chip,
    secondary: Chip,
    recent: Recent,
    customs: Rc<Vec<gtk::DrawingArea>>,
}

fn colors(on: &On, body: &gtk::Box) -> Colors {
    let current = gtk::Box::new(Vertical, 2);
    let (a, primary) = color_chip(
        [0, 0, 0, 255],
        "Основной цвет · левая кнопка мыши",
        "primary",
    );
    let (b, secondary) = color_chip(
        [255; 4],
        "Дополнительный цвет · правая кнопка мыши",
        "secondary",
    );
    let target = Rc::new(Cell::new(false));
    a.add_css_class("chosen");
    for (chip, other, second) in [(&a, &b, false), (&b, &a, true)] {
        let t = target.clone();
        let peer = other.downgrade();
        chip.connect_clicked(move |own| {
            t.set(second);
            if let Some(o) = peer.upgrade() {
                o.remove_css_class("chosen");
            }
            own.add_css_class("chosen");
        });
        current.append(chip);
    }
    body.append(&current);
    let recent = Rc::new(RefCell::new(Vec::<Color>::new()));
    let grid = gtk::Grid::builder()
        .column_spacing(1)
        .row_spacing(1)
        .valign(Align::Center)
        .build();
    let mut customs = vec![];
    for (i, entry) in PALETTE.into_iter().map(Some).chain([None; 10]).enumerate() {
        let colors = recent.clone();
        let value = move || {
            if let Some(rgb) = entry {
                Some(unpack(rgb))
            } else {
                colors.borrow().get(i - 20).copied()
            }
        };
        let sw = swatch(18, value.clone());
        if i >= 20 {
            customs.push(sw.clone());
        }
        let name = if let Some(rgb) = entry {
            format!("color-{rgb:06x}")
        } else {
            format!("custom-{}", i - 20)
        };
        let tip = if let Some(rgb) = entry {
            format!("#{rgb:06X} · ПКМ — дополнительный цвет")
        } else {
            "Недавний цвет · нажмите на пустой круг для выбора нового".to_owned()
        };
        let btn = button(&sw, &name, &tip, "rp-swatch");
        let target = target.clone();
        let send = on.clone();
        let pick = move |secondary: bool| {
            if let Some(rgba) = value() {
                let role = if secondary { "secondary" } else { "primary" };
                send(&format!("{role}:{}", color_code(rgba)));
            } else {
                send(if secondary {
                    "edit-color-secondary"
                } else {
                    "edit-color"
                });
            }
        };
        let left = pick.clone();
        btn.connect_clicked(move |_| left(target.get()));
        let right = gtk::GestureClick::builder().button(3).build();
        right.connect_pressed(move |_, _, _, _| pick(true));
        btn.add_controller(right);
        grid.attach(&btn, i as i32 % 10, i as i32 / 10, 1, 1);
    }
    body.append(&grid);
    let tools = gtk::Box::new(Vertical, 1);
    tools.set_valign(Align::Center);
    let editor = button(
        &glyph("edit-color", 23),
        "edit-color",
        "Изменить цвет",
        "rp-tool",
    );
    let send = on.clone();
    editor.connect_clicked(move |_| {
        send(if target.get() {
            "edit-color-secondary"
        } else {
            "edit-color"
        })
    });
    tools.append(&editor);
    tools.append(&action_button(
        on,
        "swap-colors",
        "Поменять цвета местами",
        "rp-tool",
        18,
    ));
    body.append(&tools);
    Colors {
        primary,
        secondary,
        recent,
        customs: Rc::new(customs),
    }
}

type CompactShape = (StyleKey, gtk::DrawingArea, gtk::MenuButton);
fn shape_gallery(on: &On) -> CompactShape {
    let key = Rc::new(Cell::new("ellipse"));
    let icon = glyph_key(key.clone(), 23);
    let box_ = gtk::Box::new(Vertical, 8);
    box_.append(&icon);
    box_.append(&glyph("down", 14));
    let choice = menu(
        on,
        "shape-menu",
        "Выбрать фигуру",
        Some(box_.upcast_ref()),
        &[],
        "rp-gallery",
    );
    if let Some(popup) = choice.popover() {
        let grid = gtk::Grid::builder()
            .row_spacing(2)
            .column_spacing(2)
            .build();
        for (i, &(id, label, _)) in SHAPES.iter().enumerate() {
            let item = button(&glyph(id, 21), &format!("gallery-{id}"), label, "rp-tool");
            let pop = popup.downgrade();
            let send = on.clone();
            item.connect_clicked(move |_| {
                if let Some(p) = pop.upgrade() {
                    p.popdown();
                }
                send(id);
            });
            grid.attach(&item, i as i32 % 6, i as i32 / 6, 1, 1);
        }
        popup.set_child(Some(&grid));
    }
    choice.set_visible(false);
    (key, icon, choice)
}
struct Ribbon {
    pane: gtk::Box,
    icons: Vec<(&'static str, gtk::Button)>,
    brush_icon: gtk::DrawingArea,
    current_brush: StyleKey,
    compact_shape: CompactShape,
    colors: Colors,
}

fn ribbon(on: &On) -> Ribbon {
    let ribbon = gtk::Box::new(Horizontal, 0);
    ribbon.add_css_class("rp-strip");
    let mut icons = vec![];
    let clipboard = section(&ribbon, "Буфер обмена");
    let paste = gtk::Box::new(Vertical, 0);
    paste.append(&action_button(
        on,
        "paste",
        "Вставить (Ctrl+V)",
        "rp-big",
        29,
    ));
    paste.append(&mini_menu(
        on,
        "paste-menu",
        "Параметры вставки",
        &[
            ("paste", "Вставить", "Ctrl+V"),
            ("paste-from", "Вставить из файла…", ""),
        ],
    ));
    clipboard.append(&paste);
    let clips = gtk::Box::new(Vertical, 1);
    clips.append(&square(on, "cut", "Вырезать (Ctrl+X)"));
    clips.append(&square(on, "copy", "Копировать (Ctrl+C)"));
    clipboard.append(&clips);
    let select = section(&ribbon, "Выделение");
    let group = gtk::Box::new(Vertical, 0);
    let rect = action_button(on, "select", "Прямоугольное выделение", "rp-big", 28);
    icons.push(("select", rect.clone()));
    group.append(&rect);
    group.append(&mini_menu(
        on,
        "select-menu",
        "Параметры выделения",
        &[
            ("select", "Прямоугольник", ""),
            ("select-free", "Произвольная область", ""),
            SEP,
            ("select-all", "Выделить всё", "Ctrl+A"),
            ("deselect", "Снять выделение", "Ctrl+D"),
            ("selection-transparent", "Прозрачное выделение", ""),
            ("delete", "Удалить выделение", "Del"),
        ],
    ));
    select.append(&group);
    let image = section(&ribbon, "Изображение");
    let grid = gtk::Grid::builder()
        .column_spacing(1)
        .row_spacing(1)
        .build();
    let items = [
        ("crop", "Обрезать по выделению"),
        ("resize", "Изменить размер (Ctrl+W)"),
        ("rotate-right", "Повернуть вправо на 90°"),
        ("remove-background", "Удалить фон"),
        ("image-skew", "Наклонить изображение"),
        ("flip-horizontal", "Отразить по горизонтали"),
    ];
    for (i, (id, label)) in items.iter().enumerate() {
        let b = square(on, id, label);
        grid.attach(&b, i as i32 % 3, i as i32 / 3, 1, 1);
    }
    let rotate = mini_menu(
        on,
        "rotate-menu",
        "Повернуть",
        &[
            ("rotate-right", "Вправо на 90°", ""),
            ("rotate-left", "Влево на 90°", ""),
            ("rotate-arbitrary", "На произвольный угол…", ""),
        ],
    );
    rotate.remove_css_class("rp-mini-menu");
    rotate.add_css_class("rp-side-menu");
    let flip = mini_menu(
        on,
        "flip-menu",
        "Отразить",
        &[
            ("flip-horizontal", "По горизонтали", ""),
            ("flip-vertical", "По вертикали", ""),
        ],
    );
    flip.remove_css_class("rp-mini-menu");
    flip.add_css_class("rp-side-menu");
    grid.attach(&rotate, 3, 0, 1, 1);
    grid.attach(&flip, 3, 1, 1, 1);
    image.append(&grid);
    let tools = section(&ribbon, "Инструменты");
    let grid = gtk::Grid::builder()
        .column_spacing(1)
        .row_spacing(1)
        .build();
    for (i, (id, tip)) in [
        ("pencil", "Карандаш"),
        ("fill", "Заливка"),
        ("text", "Текст"),
        ("eraser", "Ластик"),
        ("picker", "Пипетка"),
        ("zoom-tool", "Лупа · ПКМ для уменьшения"),
    ]
    .into_iter()
    .enumerate()
    {
        let b = square(on, id, tip);
        grid.attach(&b, i as i32 % 3, i as i32 / 3, 1, 1);
        icons.push((id, b));
    }
    tools.append(&grid);
    let brushes = section(&ribbon, "Кисти");
    let column = gtk::Box::new(Vertical, 0);
    let current_brush = Rc::new(Cell::new("brush"));
    let brush_icon = glyph_key(current_brush.clone(), 31);
    let b = button(&brush_icon, "brush", "Кисть", "rp-big");
    let which = current_brush.clone();
    let send = on.clone();
    b.connect_clicked(move |_| send(which.get()));
    icons.push(("brush", b.clone()));
    column.append(&b);
    column.append(&mini_menu(on, "brush-menu", "Выбрать кисть", BRUSHES));
    brushes.append(&column);
    let shapes = section(&ribbon, "Фигуры");
    let shape_grid = gtk::Grid::builder()
        .column_spacing(1)
        .row_spacing(0)
        .build();
    shape_grid.add_css_class("rp-shape-grid");
    for (i, &(id, label, _)) in SHAPES.iter().enumerate() {
        let b = action_button(on, id, label, "rp-shape", 16);
        shape_grid.attach(&b, i as i32 % 6, i as i32 / 6, 1, 1);
        icons.push((id, b));
    }
    shapes.append(&shape_grid);
    let compact_shape = shape_gallery(on);
    shapes.append(&compact_shape.2);
    let styles = gtk::Box::new(Vertical, 0);
    let poly = action_button(
        on,
        "polygon",
        "Многоугольник · двойной щелчок завершает фигуру",
        "rp-shape",
        17,
    );
    styles.append(&poly);
    icons.push(("polygon", poly));
    styles.append(&style_menu(
        on,
        "outline:solid",
        "Контур фигуры",
        &[
            ("outline:solid", "Сплошной контур", ""),
            ("outline:none", "Без контура", ""),
        ],
    ));
    styles.append(&style_menu(
        on,
        "fill-style:none",
        "Заливка фигуры",
        &[
            ("fill-style:none", "Без заливки", ""),
            ("fill-style:solid", "Сплошная заливка", ""),
        ],
    ));
    shapes.append(&styles);
    let palette = section(&ribbon, "Цвета");
    let colors = colors(on, &palette);
    ribbon.append(&spacer());
    let layers = section(&ribbon, "Слои");
    let b = action_button(on, "layers", "Показать или скрыть слои", "rp-big", 30);
    layers.append(&b);
    icons.push(("layers", b));
    let pane = gtk::ScrolledWindow::builder()
        .hscrollbar_policy(gtk::PolicyType::Automatic)
        .vscrollbar_policy(gtk::PolicyType::Never)
        .hexpand(true)
        .vexpand(false)
        .propagate_natural_height(true)
        .child(&ribbon)
        .build();
    pane.add_css_class("rp-ribbon");
    // Make the ribbon reachable from a regular wheel on narrow screens.
    let wheel = gtk::EventControllerScroll::new(gtk::EventControllerScrollFlags::BOTH_AXES);
    let weak = pane.downgrade();
    wheel.connect_scroll(move |_, x, y| {
        if let Some(pane) = weak.upgrade() {
            let a = pane.hadjustment();
            if a.upper() > a.page_size() + 0.5 && y.abs() > x.abs() {
                a.set_value(a.value() + y * 45.);
                return glib::Propagation::Stop;
            }
        }
        glib::Propagation::Proceed
    });
    pane.add_controller(wheel);
    let strip = gtk::Box::new(Horizontal, 0);
    strip.set_vexpand(false);
    strip.add_css_class("rp-ribbon-row");
    let start = button(
        &glyph("previous", 15),
        "ribbon-back",
        "Прокрутить инструменты влево",
        "rp-scroll-arrow",
    );
    let end = button(
        &glyph("next", 15),
        "ribbon-next",
        "Прокрутить инструменты вправо",
        "rp-scroll-arrow",
    );
    start.set_visible(false);
    end.set_visible(false);
    strip.append(&start);
    strip.append(&pane);
    strip.append(&end);
    let adjustment = pane.hadjustment();
    for (b, direction) in [(&start, -1.), (&end, 1.)] {
        let a = adjustment.downgrade();
        b.connect_clicked(move |_| {
            if let Some(a) = a.upgrade() {
                a.set_value(a.value() + direction * (a.page_size() * 0.72).max(64.));
            }
        });
    }
    let fwd = end.downgrade();
    let back = start.downgrade();
    let viewport = pane.downgrade();
    let expanded = shape_grid.downgrade();
    let gallery = compact_shape.2.downgrade();
    let frame = strip.downgrade();
    // Never change a sibling's visibility inside GTK's measurement. Doing so
    // invalidates its current allocation (notably on Wayland fractional DPI).
    let pending = Rc::new(Cell::new(false));
    let update = move |a: &gtk::Adjustment| {
        if pending.replace(true) {
            return;
        }
        let (fwd, back, viewport, expanded, gallery, frame, pending, a) = (
            fwd.clone(),
            back.clone(),
            viewport.clone(),
            expanded.clone(),
            gallery.clone(),
            frame.clone(),
            pending.clone(),
            a.clone(),
        );
        glib::idle_add_local_once(move || {
            pending.set(false);
            let (Some(next), Some(prev), Some(parent)) =
                (fwd.upgrade(), back.upgrade(), viewport.upgrade())
            else {
                return;
            };
            let Some(container) = frame.upgrade() else {
                return;
            };
            let width = container.width();
            if width <= 0 || !container.is_visible() {
                return;
            }
            let overflow = a.upper() > width as f64 + 0.5;
            let compact = width < 1110;
            if parent.has_css_class("rp-compact") != compact {
                set_class(&parent, "rp-compact", compact);
            }
            if let (Some(full), Some(small)) = (expanded.upgrade(), gallery.upgrade()) {
                full.set_visible(width >= 920);
                small.set_visible(width < 920);
            }
            prev.set_sensitive(a.value() > 0.5);
            next.set_sensitive(a.value() + a.page_size() + 0.5 < a.upper());
            prev.set_visible(overflow);
            next.set_visible(overflow);
        });
    };
    adjustment.connect_changed(update.clone());
    adjustment.connect_value_changed(update);
    Ribbon {
        pane: strip,
        compact_shape,
        icons,
        current_brush,
        brush_icon,
        colors,
    }
}

fn slider(
    id: &'static str,
    label: &str,
    min: f64,
    max: f64,
    initial: f64,
    suffix: &'static str,
) -> (gtk::Box, gtk::Scale) {
    let group = gtk::Box::new(Vertical, 3);
    group.add_css_class("rp-slider");
    group.set_tooltip_text(Some(label));
    group.append(&glyph(id, 17));
    let scale = gtk::Scale::with_range(Vertical, min, max, 1.);
    scale.set_widget_name(&format!("rp-{id}"));
    scale.set_draw_value(false);
    scale.set_inverted(true);
    scale.set_value(initial);
    scale.set_digits(0);
    scale.set_round_digits(0);
    scale.set_height_request(102);
    scale.set_halign(Align::Center);
    scale.set_vexpand(true);
    scale.update_property(&[gtk::accessible::Property::Label(label)]);
    group.append(&scale);
    let value = gtk::Label::new(Some(&format!("{initial:.0}{suffix}")));
    value.add_css_class("rp-parameter");
    group.append(&value);
    scale.connect_value_changed(move |s| value.set_text(&format!("{:.0}{suffix}", s.value())));
    (group, scale)
}
/// Use local vector artwork even on minimal desktops without a complete
/// symbolic icon theme. The button exposes its *action* to assistive software.
pub(crate) fn layer_eye(visible: bool) -> gtk::Button {
    let (name, label) = if visible {
        ("layer-visible", "Скрыть слой")
    } else {
        ("layer-hidden", "Показать слой")
    };
    button(&glyph(name, 18), name, label, "rp-layer-action")
}
pub(crate) fn layer_rename() -> gtk::Button {
    button(
        &glyph("layer-rename", 17),
        "layer-rename",
        "Переименовать слой",
        "rp-layer-action",
    )
}
fn layer_dock(on: &On) -> (gtk::Box, gtk::ListBox) {
    let pane = gtk::Box::new(Vertical, 7);
    pane.set_widget_name("rp-layer-panel");
    pane.add_css_class("rp-layer-dock");
    pane.set_width_request(204);
    pane.set_hexpand(false);
    let top = gtk::Box::new(Horizontal, 6);
    let title = gtk::Label::new(Some("Слои"));
    title.add_css_class("rp-layer-title");
    top.append(&glyph("layers", 18));
    top.append(&title);
    top.append(&spacer());
    let close = button(
        &glyph("close", 16),
        "hide-layers",
        "Закрыть панель слоёв",
        "rp-quick",
    );
    let send = on.clone();
    close.connect_clicked(move |_| send("layers"));
    top.append(&close);
    pane.append(&top);
    let actions = gtk::Box::new(Horizontal, 1);
    actions.set_halign(Align::Center);
    for (id, label) in [
        ("layer-add", "Добавить слой"),
        ("layer-duplicate", "Дублировать слой"),
        ("layer-up", "Переместить выше"),
        ("layer-down", "Переместить ниже"),
        ("layer-merge", "Объединить с нижним"),
        ("layer-delete", "Удалить слой"),
    ] {
        actions.append(&action_button(on, id, label, "rp-quick", 17));
    }
    pane.append(&actions);
    let list = gtk::ListBox::new();
    list.add_css_class("rp-layers");
    list.set_widget_name("rp-layer-list");
    list.set_selection_mode(gtk::SelectionMode::Single);
    let scroller = gtk::ScrolledWindow::builder()
        .hscrollbar_policy(gtk::PolicyType::Never)
        .vscrollbar_policy(gtk::PolicyType::Automatic)
        .vexpand(true)
        .child(&list)
        .build();
    pane.append(&scroller);
    let background = gtk::Box::new(Horizontal, 8);
    background.append(&glyph("background", 18));
    background.append(&gtk::Label::new(Some("Показать / скрыть фон")));
    let btn = button(
        &background,
        "background",
        "Фон (Ctrl+Shift+H)",
        "rp-background",
    );
    let send = on.clone();
    btn.connect_clicked(move |_| send("background"));
    pane.append(&btn);
    pane.set_visible(false);
    (pane, list)
}

fn footer(on: &On) -> (gtk::Box, gtk::Label, gtk::Scale) {
    let bottom = gtk::Box::new(Horizontal, 5);
    bottom.add_css_class("rp-bottom");
    let status = gtk::Label::builder()
        .hexpand(true)
        .xalign(0.)
        .ellipsize(gtk::pango::EllipsizeMode::End)
        .build();
    status.set_widget_name("rp-status");
    bottom.append(&status);
    bottom.append(&action_button(
        on,
        "zoom-fit",
        "По размеру окна",
        "rp-quick",
        18,
    ));
    bottom.append(&separator(Vertical));
    let perc = gtk::Label::new(Some("100 %"));
    perc.set_width_chars(8);
    perc.set_xalign(1.);
    let exact = button(
        &perc,
        "zoom-exact",
        "Задать масштаб… (100 %: Ctrl+0)",
        "rp-percent",
    );
    let send = on.clone();
    exact.connect_clicked(move |_| send("zoom-exact"));
    bottom.append(&exact);
    bottom.append(&action_button(
        on,
        "zoom-out",
        "Уменьшить (Ctrl+−)",
        "rp-quick",
        18,
    ));
    let zoom = gtk::Scale::with_range(Horizontal, 10., 1600., 1.);
    zoom.set_widget_name("rp-zoom");
    zoom.set_draw_value(false);
    zoom.set_value(100.);
    zoom.set_digits(1);
    zoom.set_round_digits(1);
    zoom.set_width_request(135);
    zoom.update_property(&[gtk::accessible::Property::Label("Масштаб в процентах")]);
    zoom.connect_value_changed(move |s| {
        perc.set_text(&format!("{} %", s.value()).replace('.', ","))
    });
    bottom.append(&zoom);
    bottom.append(&action_button(
        on,
        "zoom-in",
        "Увеличить (Ctrl++)",
        "rp-quick",
        18,
    ));
    (bottom, status, zoom)
}

pub fn build(app: &gtk::Application, on: On) -> Ui {
    let win = gtk::ApplicationWindow::builder()
        .application(app)
        .default_width(1180)
        .default_height(770)
        .title("Безымянный — RPaint")
        .build();
    win.add_css_class("rpaint");
    let css = gtk::CssProvider::new();
    css.load_from_data(include_str!("style.css"));
    gtk::style_context_add_provider_for_display(
        &gtk::prelude::WidgetExt::display(&win),
        &css,
        gtk::STYLE_PROVIDER_PRIORITY_APPLICATION,
    );
    let config = std::fs::read_to_string(glib::user_config_dir().join("rpaint/theme")).ok();
    let dark = match config.as_deref().map(str::trim) {
        Some("dark") => true,
        Some("light") => false,
        _ => gtk::Settings::default().is_some_and(|s| {
            s.is_gtk_application_prefer_dark_theme()
                || s.gtk_theme_name()
                    .is_some_and(|n| n.to_lowercase().contains("dark"))
        }),
    };
    set_scheme(&win, dark);
    let header = gtk::HeaderBar::new();
    header.add_css_class("rp-header");
    header.set_decoration_layout(Some(":minimize,maximize,close"));
    let title = gtk::Label::builder()
        .ellipsize(gtk::pango::EllipsizeMode::Middle)
        .max_width_chars(45)
        .xalign(0.)
        .build();
    win.bind_property("title", &title, "label")
        .sync_create()
        .build();
    header.pack_start(&glyph("logo", 22));
    header.pack_start(&title);
    header.set_title_widget(Some(&gtk::Box::new(Horizontal, 0)));
    win.set_titlebar(Some(&header));

    let row = gtk::Box::new(Vertical, 0);
    let ribbon = ribbon(&on);
    let (menus, history_buttons) = top_menus(&on, &win, &ribbon.pane);
    row.append(&menus);
    row.append(&ribbon.pane);

    let work = gtk::Box::new(Horizontal, 0);
    work.add_css_class("rp-workspace");
    work.set_vexpand(true);
    let (size_group, size) = slider("size", "Размер в пикселях", 1., 100., 5., "");
    let (opacity_group, opacity) = slider("opacity", "Непрозрачность", 0., 100., 100., "%");
    let (tolerance_group, tolerance) = slider("tolerance", "Допуск заливки", 0., 255., 0., "");
    let side = gtk::Box::new(Vertical, 0);
    side.set_width_request(55);
    let tray = gtk::Box::new(Vertical, 10);
    tray.set_valign(Align::Center);
    tray.set_vexpand(true);
    tray.set_halign(Align::Center);
    tray.append(&size_group);
    tray.append(&opacity_group);
    tray.append(&tolerance_group);
    side.append(&tray);
    work.append(&side);
    let canvas = gtk::DrawingArea::builder()
        .halign(Align::Center)
        .valign(Align::Center)
        .focusable(true)
        .can_focus(true)
        .build();
    canvas.set_widget_name("rp-canvas");
    canvas.add_css_class("rp-paper");
    canvas.set_cursor_from_name(Some("crosshair"));
    // The editor paints its own 20 px gutter, page shadow, handles and rulers.
    // A second GTK margin would make “Fit” larger than the actual viewport.
    let redraw = canvas.downgrade();
    win.connect_notify_local(Some("css-classes"), move |_, _| {
        if let Some(area) = redraw.upgrade() {
            area.queue_draw();
        }
    });
    let text_overlay = gtk::Overlay::new();
    text_overlay.set_child(Some(&canvas));
    let scroller = gtk::ScrolledWindow::builder()
        .hscrollbar_policy(gtk::PolicyType::Automatic)
        .vscrollbar_policy(gtk::PolicyType::Automatic)
        .hexpand(true)
        .vexpand(true)
        .child(&text_overlay)
        .build();
    scroller.set_widget_name("rp-scroller");
    // A non-interactive preview can extend past the old canvas allocation
    // without measuring a larger canvas and shifting the document mid-drag.
    let workspace_overlay = gtk::Overlay::new();
    workspace_overlay.set_hexpand(true);
    workspace_overlay.set_vexpand(true);
    workspace_overlay.set_child(Some(&scroller));
    let canvas_resize_preview = gtk::DrawingArea::new();
    canvas_resize_preview.set_can_target(false);
    canvas_resize_preview.set_visible(false);
    workspace_overlay.add_overlay(&canvas_resize_preview);
    work.append(&workspace_overlay);
    let (layer_panel, layers) = layer_dock(&on);
    if let Some((_, b)) = ribbon.icons.iter().find(|r| r.0 == "layers") {
        let button = b.downgrade();
        layer_panel.connect_visible_notify(move |pane| {
            if let Some(b) = button.upgrade() {
                set_class(&b, "chosen", pane.is_visible());
            }
        });
    }
    work.append(&layer_panel);
    row.append(&work);
    let (bottom, status, zoom) = footer(&on);
    row.append(&bottom);
    win.set_child(Some(&row));
    let ui = Ui {
        window: win,
        canvas,
        canvas_resize_preview,
        layers,
        layer_panel,
        status,
        zoom,
        scroller,
        size,
        opacity,
        tolerance,
        history_buttons,
        icons: Rc::new(ribbon.icons),
        brush_icon: ribbon.brush_icon,
        current_brush: ribbon.current_brush,
        compact_shape: ribbon.compact_shape,
        main_chip: ribbon.colors.primary,
        second_chip: ribbon.colors.secondary,
        recent: ribbon.colors.recent,
        customs: ribbon.colors.customs,
        size_group,
        opacity_group,
        tolerance_group,
        slider_tray: tray,
        previous_tool: Rc::new(RefCell::new(String::new())),
    };
    ui.history(false, false);
    ui.sync("brush", [0, 0, 0, 255], [255; 4]);
    ui
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn transparent_palette_entries_are_distinct() {
        let mut recent = vec![];
        assert!(!remember(&mut recent, [0, 0, 0, 255]));
        for a in [0, 64, 128, 254] {
            assert!(remember(&mut recent, [0, 0, 0, a]));
            assert!(!remember(&mut recent, [0, 0, 0, a]));
        }
        assert_eq!(color_code([1, 82, 111, 255]), "#01526f");
        assert_eq!(color_code([255, 0, 120, 0]), "#ff007800");
        assert_eq!(color_code([255, 0, 120, 128]), "#ff007880");
        for i in 0..16 {
            remember(&mut recent, [i, 60, 220, 130]);
        }
        assert_eq!(recent.len(), 10);
        assert_eq!(recent[0], [15, 60, 220, 130]);
        assert_eq!(recent[9], [6, 60, 220, 130]);
    }
    #[test]
    fn shape_and_brush_gallery_entries_are_distinct() {
        let mut names = std::collections::BTreeSet::new();
        for &(name, tooltip, _) in SHAPES.iter().chain(BRUSHES) {
            assert!(names.insert(name));
            assert!(!tooltip.is_empty());
        }
        assert_eq!(
            PALETTE
                .iter()
                .collect::<std::collections::BTreeSet<_>>()
                .len(),
            20
        );
    }
}
