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

    pub(super) fn zoom_anchored(self: &Rc<Self>, bigger: bool) {
        let (point, old_zoom) = {
            let state = self.state.borrow();
            (state.cursor, state.zoom)
        };
        let Some((x, y)) = point else {
            self.zoom_step(bigger);
            return;
        };
        let u = self.ui();
        let loc = move |zoom: f64| {
            gtk::graphene::Point::new(
                (PAD + (f64::from(x) + 0.5) * zoom) as f32,
                (PAD + (f64::from(y) + 0.5) * zoom) as f32,
            )
        };
        let before = u.canvas.compute_point(&u.scroller, &loc(old_zoom));
        self.zoom_step(bigger);
        let new_zoom = self.state.borrow().zoom;
        if old_zoom == new_zoom {
            return;
        }
        let Some(before) = before else {
            return;
        };
        let weak = Rc::downgrade(self);
        // Wait for the scroll viewport to measure the new canvas extent.
        glib::timeout_add_local_once(Duration::from_millis(35), move || {
            let Some(ed) = weak.upgrade() else {
                return;
            };
            if ed.state.borrow().zoom != new_zoom {
                return;
            }
            let u = ed.ui();
            let Some(after) = u.canvas.compute_point(&u.scroller, &loc(new_zoom)) else {
                return;
            };
            let dx = f64::from(after.x() - before.x());
            let dy = f64::from(after.y() - before.y());
            let h = u.scroller.hadjustment();
            let v = u.scroller.vadjustment();
            h.set_value(h.value() + dx);
            v.set_value(v.value() + dy);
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
