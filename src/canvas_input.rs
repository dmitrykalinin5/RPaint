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

// The document point and its viewport position are measured together, before
// the first step of a burst. Later steps only replace the requested scale.
#[derive(Clone, Copy)]
pub(super) struct ZoomAnchor {
    document: (f64, f64),
    viewport: (f64, f64),
    target: f64,
    revision: u64,
    frames_left: u8,
}

impl ZoomAnchor {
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

    pub(super) fn zoom_at(self: &Rc<Self>, bigger: bool, x: f64, y: f64) {
        let u = self.ui();
        let pending = self.zoom_anchor.get();
        let (old_zoom, anchor) = {
            let s = self.state.borrow();
            let anchor = pending.filter(|a| a.matches(&s)).or_else(|| {
                let here = gtk::graphene::Point::new(x as f32, y as f32);
                if !u.canvas.contains(x, y) {
                    return None;
                }
                let pos = u.canvas.compute_point(&u.scroller, &here)?;
                Some(ZoomAnchor {
                    document: ((x - PAD) / s.zoom, (y - PAD) / s.zoom),
                    viewport: (f64::from(pos.x()), f64::from(pos.y())),
                    target: s.zoom,
                    revision: s.revision,
                    frames_left: 0,
                })
            });
            (s.zoom, anchor)
        };
        self.zoom_step(bigger);
        let s = self.state.borrow();
        if old_zoom == s.zoom {
            return;
        }
        let Some(mut anchor) = anchor else { return };
        anchor.target = s.zoom;
        anchor.revision = s.revision;
        anchor.frames_left = 3;
        self.zoom_anchor.set(Some(anchor));
        if pending.is_some() {
            return; // the existing tick will apply the newest target
        }
        let weak = Rc::downgrade(self);
        u.canvas.add_tick_callback(move |canvas, _| {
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
                // GtkAdjustment clamps to [lower, upper - page_size].
                h.set_value((h.value() + f64::from(p.x()) - a.viewport.0).round_ties_even());
                v.set_value((v.value() + f64::from(p.y()) - a.viewport.1).round_ties_even());
            }
            glib::ControlFlow::Break
        });
    }
}
#[cfg(test)]
mod tests {
    use super::*;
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
