use super::*;
use std::io;
use std::time::Duration;

const URIS: &str = "text/uri-list";
const LIMIT: usize = 32768;

fn local_file(uri_list: &[u8]) -> Option<PathBuf> {
    if uri_list.len() > LIMIT || uri_list.contains(&0) {
        return None;
    }
    let input = std::str::from_utf8(uri_list).ok()?;
    let uri = input
        .lines()
        .map(str::trim)
        .find(|u| !u.is_empty() && !u.starts_with('#'))?;
    if !uri.starts_with("file://") {
        return None;
    }
    let (path, host) = glib::filename_from_uri(uri).ok()?;
    if host
        .as_ref()
        .is_some_and(|host| !host.is_empty() && !host.eq_ignore_ascii_case("localhost"))
    {
        return None;
    }
    path.is_absolute().then_some(path)
}

async fn drop_file(drop: &gdk::Drop) -> Result<Option<PathBuf>, Box<dyn std::error::Error>> {
    let (stream, _) = drop.read_future(&[URIS], glib::Priority::DEFAULT).await?;
    let mut list = Vec::new();
    loop {
        let bytes = stream
            .read_bytes_future(4096, glib::Priority::DEFAULT)
            .await?;
        if bytes.is_empty() {
            return Ok(local_file(&list));
        }
        if list.len() + bytes.len() > LIMIT {
            return Err(
                io::Error::new(io::ErrorKind::InvalidData, "file drop is too large").into(),
            );
        }
        list.extend_from_slice(&bytes);
    }
}

// Accept the same precision as the slider. Do not silently clamp a typo,
// accept scientific notation or parse a valid prefix of a pasted string.
fn parse_zoom_percent(input: &str) -> Option<f64> {
    let input = input.trim();
    let number = input.strip_suffix('%').unwrap_or(input).trim_end();
    if number.len() > 32 {
        return None;
    }
    let number = number.replace(',', ".");
    if !number.bytes().all(|b| b.is_ascii_digit() || b == b'.')
        || number
            .split_once('.')
            .is_some_and(|(_, tail)| tail.len() != 1)
    {
        return None;
    }
    let percent = number.parse::<f64>().ok()?;
    (10.0..=1600.0).contains(&percent).then_some(percent)
}

fn viewport_center(scroller: &gtk::ScrolledWindow) -> (f64, f64) {
    (
        scroller.hadjustment().page_size() / 2.0,
        scroller.vadjustment().page_size() / 2.0,
    )
}

// The document point and its viewport position are measured together, before
// the first step of a burst. Later steps only replace the requested scale.
#[derive(Clone, Copy)]
pub(super) struct ZoomAnchor {
    document: (f64, f64),
    // None follows the viewport centre even if scrollbars appear during layout.
    viewport: Option<(f64, f64)>,
    target: f64,
    revision: u64,
    frames_left: u8,
}

impl ZoomAnchor {
    fn at(s: &State, (x, y): (f64, f64), viewport: Option<(f64, f64)>) -> Self {
        Self {
            document: ((x - PAD) / s.zoom, (y - PAD) / s.zoom),
            viewport,
            target: s.zoom,
            revision: s.revision,
            frames_left: 0,
        }
    }

    fn canvas_point(&self) -> gtk::graphene::Point {
        gtk::graphene::Point::new(
            (PAD + self.document.0 * self.target) as f32,
            (PAD + self.document.1 * self.target) as f32,
        )
    }

    fn matches(&self, state: &State) -> bool {
        self.target == state.zoom && self.revision == state.revision
    }
}

impl Editor {
    pub(super) fn wire_file_drop(self: &Rc<Self>) {
        let target = gtk::DropTargetAsync::new(
            Some(gdk::ContentFormats::new(&[URIS])),
            gdk::DragAction::COPY,
        );
        let weak = Rc::downgrade(self);
        target.connect_drop(move |_, drop, _, _| {
            let drop = drop.clone();
            let ed = weak.clone();
            // The drop source is an OS/file manager, not a requester of arbitrary network access.
            glib::MainContext::default().spawn_local(async move {
                let task = glib::timeout_future(Duration::from_secs(3));
                let mut task = std::pin::pin!(task);
                let mut read = std::pin::pin!(drop_file(&drop));
                let result = std::future::poll_fn(|context| {
                    use std::future::Future;
                    use std::task::Poll;
                    let read = read.as_mut().poll(context);
                    if let Poll::Ready(result) = read {
                        return Poll::Ready(result.ok().flatten());
                    }
                    if task.as_mut().poll(context).is_ready() {
                        return Poll::Ready(None);
                    }
                    Poll::Pending
                })
                .await;
                if let (Some(ed), Some(path)) = (ed.upgrade(), result) {
                    drop.finish(gdk::DragAction::COPY);
                    ed.guard(Box::new(move |ed| ed.open_path(path)));
                } else {
                    drop.finish(gdk::DragAction::empty());
                }
            });
            true
        });
        self.ui().window.add_controller(target);
    }

    pub(super) fn wire_zoom(self: &Rc<Self>) {
        // GDK scroll events need not carry pointer coordinates. Track the
        // pointer in fixed viewport space, not in document pixels: a pan may
        // not emit another motion event before the next wheel step.
        let pointer = Rc::new(std::cell::Cell::new(None));
        let motion = gtk::EventControllerMotion::new();
        motion.set_propagation_phase(gtk::PropagationPhase::Capture);
        let at = pointer.clone();
        motion.connect_enter(move |_, x, y| at.set(Some((x, y))));
        let at = pointer.clone();
        motion.connect_motion(move |_, x, y| at.set(Some((x, y))));
        let at = pointer.clone();
        motion.connect_leave(move |_| at.set(None));
        self.ui().scroller.add_controller(motion);

        let scroll = gtk::EventControllerScroll::new(gtk::EventControllerScrollFlags::VERTICAL);
        scroll.set_propagation_phase(gtk::PropagationPhase::Capture);
        let weak = Rc::downgrade(self);
        scroll.connect_scroll(move |c, _, dy| {
            if !c
                .current_event_state()
                .contains(gdk::ModifierType::CONTROL_MASK)
            {
                return glib::Propagation::Proceed;
            }
            if dy != 0.0
                && let Some(ed) = weak.upgrade()
            {
                let u = ed.ui();
                let at = pointer.get().and_then(|(x, y)| {
                    u.scroller
                        .compute_point(&u.canvas, &gtk::graphene::Point::new(x as f32, y as f32))
                });
                if let Some(p) = at {
                    ed.zoom_at(dy < 0., f64::from(p.x()), f64::from(p.y()));
                } else {
                    ed.zoom_step(dy < 0.);
                }
            }
            glib::Propagation::Stop
        });
        self.ui().scroller.add_controller(scroll);
    }

    pub(super) fn zoom_dialog(self: &Rc<Self>) {
        let u = self.ui();
        let dialog = gtk::MessageDialog::builder()
            .transient_for(&u.window)
            .modal(true)
            .message_type(gtk::MessageType::Other)
            .title("Масштаб")
            .text("Масштаб")
            .build();
        // The text overlay uses a fixed on-screen box. Don't route a zoom
        // through the slider (which commits text) until the user finishes it.
        if u.canvas.has_css_class("rp-text-editing") {
            dialog.set_secondary_text(Some("Сначала примените или отмените текст."));
            dialog.add_button("Закрыть", gtk::ResponseType::Close);
            dialog.set_default_response(gtk::ResponseType::Close);
            self.ask(dialog, |_, _| {});
            return;
        }

        const HINT: &str = "От 10 до 1600 %, например 125,5";
        dialog.set_secondary_text(Some(HINT));
        let entry = gtk::Entry::builder()
            .activates_default(true)
            .halign(gtk::Align::Center)
            .width_chars(12)
            .margin_bottom(12)
            .build();
        entry.set_widget_name("rp-zoom-entry");
        entry.update_property(&[
            gtk::accessible::Property::Label("Масштаб в процентах"),
            gtk::accessible::Property::Description(HINT),
        ]);
        entry.set_text(&u.zoom.value().to_string().replace('.', ","));
        dialog.content_area().append(&entry);
        dialog.add_buttons(&[
            ("Отмена", gtk::ResponseType::Cancel),
            ("Применить", gtk::ResponseType::Accept),
        ]);
        dialog.set_default_response(gtk::ResponseType::Accept);
        let weak = dialog.downgrade();
        entry.connect_changed(move |field| {
            let valid = parse_zoom_percent(&field.text()).is_some();
            if let Some(dialog) = weak.upgrade() {
                dialog.set_response_sensitive(gtk::ResponseType::Accept, valid);
            }
            let invalid = if valid {
                field.remove_css_class("error");
                gtk::AccessibleInvalidState::False
            } else {
                field.add_css_class("error");
                gtk::AccessibleInvalidState::True
            };
            field.update_state(&[gtk::accessible::State::Invalid(invalid)]);
        });
        gtk::prelude::GtkWindowExt::set_focus(&dialog, Some(&entry));
        entry.select_region(0, -1);
        self.ask(dialog, move |ed, response| {
            if response == gtk::ResponseType::Accept
                && let Some(percent) = parse_zoom_percent(&entry.text())
            {
                ed.zoom_centered(percent);
            }
        });
    }

    fn zoom_centered(self: &Rc<Self>, percent: f64) {
        let u = self.ui();
        let (x, y) = viewport_center(&u.scroller);
        let center = gtk::graphene::Point::new(x as f32, y as f32);
        let anchor = u.scroller.compute_point(&u.canvas, &center).map(|p| {
            ZoomAnchor::at(
                &self.state.borrow(),
                (f64::from(p.x()), f64::from(p.y())),
                None,
            )
        });
        self.apply_zoom(anchor, || u.zoom.set_value(percent));
    }

    pub(super) fn zoom_at(self: &Rc<Self>, bigger: bool, x: f64, y: f64) {
        let u = self.ui();
        let anchor = {
            let s = self.state.borrow();
            self.zoom_anchor
                .get()
                .filter(|a| a.matches(&s) && a.viewport.is_some())
                .or_else(|| {
                    let here = gtk::graphene::Point::new(x as f32, y as f32);
                    if !u.canvas.contains(x, y) {
                        return None;
                    }
                    let pos = u.canvas.compute_point(&u.scroller, &here)?;
                    Some(ZoomAnchor::at(
                        &s,
                        (x, y),
                        Some((f64::from(pos.x()), f64::from(pos.y()))),
                    ))
                })
        };
        self.apply_zoom(anchor, || self.zoom_step(bigger));
    }

    fn apply_zoom(self: &Rc<Self>, anchor: Option<ZoomAnchor>, change: impl FnOnce()) {
        let old_zoom = self.state.borrow().zoom;
        change();
        let s = self.state.borrow();
        if old_zoom == s.zoom {
            return;
        }
        let Some(mut anchor) = anchor else { return };
        anchor.target = s.zoom;
        anchor.revision = s.revision;
        anchor.frames_left = 3;
        if self.zoom_anchor.replace(Some(anchor)).is_some() {
            return; // the existing tick will apply the newest target
        }
        let weak = Rc::downgrade(self);
        self.ui().canvas.add_tick_callback(move |canvas, _| {
            let Some(ed) = weak.upgrade() else {
                return glib::ControlFlow::Break;
            };
            let Some(mut a) = ed
                .zoom_anchor
                .take()
                .filter(|a| a.matches(&ed.state.borrow()))
            else {
                return glib::ControlFlow::Break;
            };
            // Ticks precede layout. Don't apply against the old adjustment
            // ranges; stop after a bounded number of frames even when unmapped.
            if canvas.width() != canvas.content_width()
                || canvas.height() != canvas.content_height()
            {
                if a.frames_left == 0 {
                    return glib::ControlFlow::Break;
                }
                a.frames_left -= 1;
                ed.zoom_anchor.set(Some(a));
                return glib::ControlFlow::Continue;
            }
            let scroller = &ed.ui().scroller;
            if let Some(p) = canvas.compute_point(scroller, &a.canvas_point()) {
                let h = scroller.hadjustment();
                let v = scroller.vadjustment();
                let viewport = a.viewport.unwrap_or_else(|| viewport_center(scroller));
                // GtkAdjustment clamps to [lower, upper - page_size].
                h.set_value((h.value() + f64::from(p.x()) - viewport.0).round_ties_even());
                v.set_value((v.value() + f64::from(p.y()) - viewport.1).round_ties_even());
            }
            glib::ControlFlow::Break
        });
    }
}
#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn exact_zoom_accepts_localized_percent_and_boundaries() {
        for (text, expected) in [
            ("10", 10.0),
            ("1600,0 %", 1600.0),
            (" 125,5 % ", 125.5),
            ("125.5%", 125.5),
            ("100\u{a0}%", 100.0),
            ("1599.9", 1599.9),
        ] {
            assert_eq!(parse_zoom_percent(text), Some(expected), "{text}");
        }
    }

    #[test]
    fn exact_zoom_rejects_bad_input_without_rounding_or_clamping() {
        for text in [
            "",
            "  %",
            ".",
            "0",
            "9.9",
            "1600.1",
            "1601",
            "NaN",
            "inf",
            "-10",
            "+100",
            "1e2",
            "100.",
            "100,5.1",
            "100,,5",
            "125.55",
            "125%%",
            "12 5",
            "125 %x",
            "9999999999999999999999999999999999999999999999",
        ] {
            assert_eq!(parse_zoom_percent(text), None, "{text}");
        }
    }

    #[test]
    fn exact_zoom_preserves_scrolled_document_position_and_rejects_stale_frames() {
        let mut s = State {
            zoom: 2.,
            ..State::default()
        };
        let (cx, cy) = (400., 300.);
        let (dx, dy) = (550., 350.);
        let mut a = ZoomAnchor::at(&s, (cx + dx, cy + dy), None);
        assert_eq!(a.document, (465., 315.));
        s.zoom = 1.255;
        a.target = s.zoom;
        assert!(a.matches(&s));
        let p = a.canvas_point();
        let scroll = (
            (f64::from(p.x()) - cx).round_ties_even(),
            (f64::from(p.y()) - cy).round_ties_even(),
        );
        assert_eq!(scroll, (204., 115.));
        s.revision += 1;
        assert!(!a.matches(&s));
    }

    #[test]
    fn only_dropped_local_paths() {
        assert_eq!(
            local_file(b"# Nautilus\r\nfile:///tmp/one%20two.png\r\n"),
            Some(PathBuf::from("/tmp/one two.png"))
        );
        assert_eq!(
            local_file(b"file://localhost/tmp/a.png"),
            Some(PathBuf::from("/tmp/a.png"))
        );
        assert!(local_file(b"file://remote.invalid/tmp/a.png").is_none());
        assert!(local_file(b"https://example.org/a.png").is_none());
        assert!(local_file(b"file:///tmp/bad%00name.png").is_none());
        assert!(local_file(&vec![b'a'; LIMIT + 1]).is_none());
    }
}
