//! Checkpoint live document pixels, including freehand strokes in progress.
//! A timer never commits a text/shape/paste draft or saves over the original.
use super::*;
use crate::recovery::{Candidate, RecoveryId, RecoveryStore};
use std::cell::Cell;
use std::sync::mpsc::{self, Receiver, Sender};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant, UNIX_EPOCH};

const INTERVAL: Duration = Duration::from_secs(2);
const RETRY: Duration = Duration::from_secs(30);
const OFFLINE: &str = "Служба восстановления недоступна. Сохраните рисунок вручную.";

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
struct SnapshotVersion {
    generation: u64,
    revision: u64,
}

struct Snapshot {
    version: SnapshotVersion,
    doc: Document,
    original: Option<PathBuf>,
}

impl Snapshot {
    fn capture(state: &State, generation: u64) -> Self {
        Self {
            version: SnapshotVersion {
                generation,
                revision: state.revision,
            },
            // Share immutable layer pixels; neither GTK state, undo history
            // nor the mutable brush-tip cache goes to the worker.
            doc: state.doc.preview_clone(),
            original: state.file.clone(),
        }
    }
}

enum Command {
    Scan,
    Write(Box<Snapshot>),
    Adopt(RecoveryId),
    Remove(RecoveryId),
    Clear,
    Stop,
}
type Scan = Result<Option<Box<Candidate>>, String>;
enum Reply {
    Found(Scan),
    Written(SnapshotVersion, Result<(), String>),
    CleanupFailed(String),
}

// One consumer serializes the whole document lifecycle, not just individual
// file operations. Clear behind a pending Write cannot be undone by that Write.
// Disconnect (abnormal exit) deliberately does NOT imply Clear.
fn worker(mut store: Option<RecoveryStore>, input: Receiver<Command>, output: Sender<Reply>) {
    let mut adopted = None;
    let cleanup = |result: Result<(), String>| {
        if let Err(err) = result {
            eprintln!("RPaint: {err}");
            let _ = output.send(Reply::CleanupFailed(err));
        }
    };
    while let Ok(command) = input.recv() {
        match command {
            Command::Stop => break,
            Command::Adopt(id) => adopted = Some(id),
            Command::Clear => {
                if let Some(s) = &store {
                    cleanup(s.clear());
                    if let Some(id) = adopted.take() {
                        cleanup(s.remove(&id));
                    }
                }
            }
            Command::Remove(id) => {
                // IDs only come from successful scans of this store.
                if let Some(s) = &store {
                    cleanup(s.remove(&id));
                }
            }
            Command::Scan | Command::Write(_) => {
                // Retry a failed initial open, e.g. after a read-only mount
                // becomes writable. Keep the same session once it succeeds.
                let current = match store.as_ref() {
                    Some(s) => Ok(s.clone()),
                    None => RecoveryStore::open().inspect(|s| store = Some(s.clone())),
                };
                let reply = if let Command::Write(snapshot) = command {
                    let Snapshot {
                        version,
                        doc,
                        original,
                    } = *snapshot;
                    let result = current.and_then(|s| {
                        let written = s.write(&doc, original.as_deref());
                        // The document stays immutable during serialization.
                        // Release its pixels before cleanup or response delivery.
                        drop(doc);
                        written?;
                        // Until durable replacement, a second crash must still
                        // leave the original recovery candidate available.
                        if let Some(id) = adopted.take() {
                            cleanup(s.remove(&id));
                        }
                        Ok(())
                    });
                    Reply::Written(version, result)
                } else {
                    Reply::Found(
                        current
                            .and_then(|s| s.latest())
                            .map(|doc| doc.map(Box::new)),
                    )
                };
                if output.send(reply).is_err() {
                    break;
                }
            }
        }
    }
}

pub(crate) struct RecoveryManager {
    commands: Sender<Command>,
    replies: Receiver<Reply>,
    worker: RefCell<Option<JoinHandle<()>>>,
    closed: Cell<bool>,
    requested: Cell<bool>,
    scanning: Cell<bool>,
    manual: Cell<bool>,
    pending: RefCell<Option<Scan>>,
    in_flight: Cell<Option<SnapshotVersion>>,
    last_written: Cell<Option<u64>>,
    generation: Cell<u64>,
    next: Cell<Instant>,
    warned: Cell<bool>,
    write_error: RefCell<Option<String>>,
}

impl RecoveryManager {
    pub(crate) fn new() -> Self {
        Self::start(None)
    }

    fn start(store: Option<RecoveryStore>) -> Self {
        Self::spawn(move |input, output| worker(store, input, output))
    }

    fn spawn(run: impl FnOnce(Receiver<Command>, Sender<Reply>) + Send + 'static) -> Self {
        let (commands, input) = mpsc::channel();
        let (output, replies) = mpsc::channel();
        let worker = thread::Builder::new()
            .name("rpaint-recovery".into())
            .spawn(move || run(input, output))
            .ok();
        Self {
            commands,
            replies,
            worker: RefCell::new(worker),
            closed: Cell::new(false),
            requested: Cell::new(false),
            scanning: Cell::new(false),
            manual: Cell::new(false),
            pending: RefCell::new(None),
            in_flight: Cell::new(None),
            last_written: Cell::new(None),
            generation: Cell::new(0),
            next: Cell::new(Instant::now() + INTERVAL),
            warned: Cell::new(false),
            write_error: RefCell::new(None),
        }
    }

    fn checkpoint(&self, s: &State, now: Instant) {
        if self.closed.get()
            || !s.dirty
            || self.in_flight.get().is_some()
            || self.last_written.get() == Some(s.revision)
            || now < self.next.get()
        {
            return;
        }
        // Never queue a second snapshot, even when compression is slower
        // than the timer. A long brush gesture must not defer recovery.
        let snapshot = Snapshot::capture(s, self.generation.get());
        let version = snapshot.version;
        if self
            .commands
            .send(Command::Write(Box::new(snapshot)))
            .is_ok()
        {
            self.next.set(now + INTERVAL);
            self.in_flight.set(Some(version));
        }
    }

    fn written(&self, version: SnapshotVersion, result: Result<(), String>, now: Instant) {
        if self.in_flight.get() != Some(version) {
            return;
        }
        self.in_flight.set(None);
        // Save/New/Open may have queued Clear while this write was in flight.
        // Release the slot, but never schedule a retry for an older document.
        if version.generation != self.generation.get() {
            return;
        }
        match result {
            Ok(()) => {
                self.last_written.set(Some(version.revision));
                self.warned.set(false);
                self.write_error.take();
            }
            Err(err) => {
                self.next.set(now + RETRY);
                if !self.warned.get() {
                    *self.write_error.borrow_mut() = Some(err);
                }
            }
        }
    }

    fn clear(&self) {
        self.generation.set(self.generation.get().wrapping_add(1));
        self.last_written.set(None);
        self.warned.set(false);
        self.write_error.take();
        self.next.set(Instant::now() + INTERVAL);
        // Keep the reservation until the existing operation is acknowledged.
        let _ = self.commands.send(Command::Clear);
    }

    fn close(&self) {
        if !self.closed.replace(true) {
            self.clear();
            let _ = self.commands.send(Command::Stop);
            if let Some(handle) = self.worker.take() {
                let _ = handle.join();
            }
        }
    }
}

impl Editor {
    pub(crate) fn wire_recovery(self: &Rc<Self>) {
        let weak = Rc::downgrade(self);
        let mut problem: Option<(&'static str, String)> = None;
        let mut disconnected = false;
        glib::timeout_add_local(Duration::from_millis(500), move || {
            let Some(ed) = weak.upgrade() else {
                return glib::ControlFlow::Break;
            };
            let r = &ed.recovery;
            if r.closed.get() {
                return glib::ControlFlow::Break;
            }
            let now = Instant::now();
            while !disconnected {
                match r.replies.try_recv() {
                    Ok(Reply::Found(scan)) => *r.pending.borrow_mut() = Some(scan),
                    Ok(Reply::Written(version, result)) => r.written(version, result, now),
                    Ok(Reply::CleanupFailed(err)) => problem = Some(("Копия не удалена", err)),
                    Err(mpsc::TryRecvError::Empty) => break,
                    Err(mpsc::TryRecvError::Disconnected) => {
                        r.scanning.set(false);
                        disconnected = true;
                        problem = Some(("Восстановление недоступно", OFFLINE.into()));
                    }
                }
            }
            // A slow scan or filesystem error can arrive after the user opened
            // another dialog. Never steal the file chooser or its continuation.
            let pending = r.pending.borrow().is_some();
            let write_error = r.write_error.borrow().is_some();
            if (problem.is_some() || pending || write_error) && ed.can_offer_recovery() {
                if let Some((heading, detail)) = problem.take() {
                    ed.recovery_notice(gtk::MessageType::Error, heading, &detail);
                } else if let Some(err) = r.write_error.take() {
                    r.warned.set(true);
                    ed.recovery_notice(
                        gtk::MessageType::Error,
                        "Не удалось создать аварийную копию",
                        &err,
                    );
                } else if let Some(scan) = r.pending.take() {
                    r.scanning.set(false);
                    let manual = r.manual.replace(false);
                    match scan {
                        Ok(Some(copy)) => ed.show_recovery(*copy, manual),
                        Ok(None) if manual => ed.recovery_notice(
                            gtk::MessageType::Info,
                            "Нет рисунков для восстановления",
                            "Здесь появятся аварийные копии после неожиданного закрытия RPaint.",
                        ),
                        Err(err) if manual => ed.recovery_notice(
                            gtk::MessageType::Error,
                            "Не удалось найти аварийную копию",
                            &err,
                        ),
                        _ => {}
                    }
                }
            }
            if disconnected && problem.is_none() {
                return glib::ControlFlow::Break;
            }
            if !disconnected && let Ok(state) = ed.state.try_borrow() {
                r.checkpoint(&state, now);
            }
            glib::ControlFlow::Continue
        });
    }

    pub(crate) fn recovery_mark_clean(&self) {
        self.recovery.clear();
    }

    pub(crate) fn recovery_before_close(&self) {
        self.recovery.close();
    }

    pub(crate) fn offer_recovery(self: &Rc<Self>, manual: bool) {
        let r = &self.recovery;
        if r.closed.get() || (r.requested.replace(true) && !manual) {
            return;
        }
        if manual {
            r.manual.set(true);
        }
        if !r.scanning.replace(true) && r.commands.send(Command::Scan).is_err() {
            r.scanning.set(false);
            if manual {
                self.recovery_notice(
                    gtk::MessageType::Error,
                    "Восстановление недоступно",
                    OFFLINE,
                );
            }
        }
    }

    fn can_offer_recovery(&self) -> bool {
        self.file_dialog.borrow().is_none()
            && self.state.try_borrow().is_ok_and(|s| s.drag.is_none())
            && !gtk::Window::list_toplevels().into_iter().any(|w| {
                w.downcast::<gtk::Window>()
                    .is_ok_and(|w| w.is_visible() && w.is_modal())
            })
    }

    fn recovery_notice(self: &Rc<Self>, kind: gtk::MessageType, title: &str, detail: &str) {
        let d = gtk::MessageDialog::builder()
            .transient_for(&self.ui().window)
            .modal(true)
            .message_type(kind)
            .text(title)
            .secondary_text(detail)
            .build();
        d.add_button("Закрыть", gtk::ResponseType::Close);
        d.set_default_response(gtk::ResponseType::Close);
        self.ask(d, |_, _| {});
    }

    fn show_recovery(self: &Rc<Self>, copy: Candidate, manual: bool) {
        let description = describe(&copy);
        let d = gtk::MessageDialog::builder()
            .transient_for(&self.ui().window)
            .modal(true)
            .message_type(gtk::MessageType::Question)
            .title("Восстановление RPaint")
            .text("Восстановить рисунок?")
            .secondary_text(format!(
                "{description}\n\nРисунок откроется как новая копия. Исходный файл не изменится."
            ))
            .build();
        if manual {
            d.add_button("Удалить копию…", gtk::ResponseType::Reject);
        }
        d.add_buttons(&[
            ("Позже", gtk::ResponseType::Cancel),
            ("Восстановить", gtk::ResponseType::Accept),
        ]);
        d.set_default_response(gtk::ResponseType::Accept);
        self.ask(d, move |ed, response| match response {
            gtk::ResponseType::Accept => ed.guard(Box::new(move |ed| {
                // The old document was just saved or explicitly discarded.
                ed.recovery_mark_clean();
                let _ = ed.recovery.commands.send(Command::Adopt(copy.id));
                let mut s = ed.state.borrow_mut();
                s.loaded(copy.doc, None);
                s.changed();
                drop(s);
                ed.refresh();
            })),
            gtk::ResponseType::Reject if manual => ed.delete_recovery(copy.id, description),
            _ => {} // Later, Esc, window close and a cancelled guard preserve the candidate.
        });
    }

    fn delete_recovery(self: &Rc<Self>, id: RecoveryId, description: String) {
        let d = gtk::MessageDialog::builder()
            .transient_for(&self.ui().window)
            .modal(true)
            .message_type(gtk::MessageType::Warning)
            .text("Удалить аварийную копию?")
            .secondary_text(format!(
                "{description}\n\nЭто действие нельзя отменить. Исходный файл не изменится."
            ))
            .build();
        d.add_buttons(&[
            ("Отмена", gtk::ResponseType::Cancel),
            ("Удалить копию", gtk::ResponseType::Accept),
        ]);
        d.set_default_response(gtk::ResponseType::Cancel);
        self.ask(d, move |ed, response| {
            if response == gtk::ResponseType::Accept
                && ed.recovery.commands.send(Command::Remove(id)).is_err()
            {
                ed.recovery_notice(gtk::MessageType::Error, "Копия не удалена", OFFLINE);
            }
        });
    }
}

fn describe(copy: &Candidate) -> String {
    let name = copy
        .original
        .as_deref()
        .and_then(Path::file_name)
        .map(|n| n.to_string_lossy().replace(char::is_control, "�"))
        .unwrap_or_else(|| "Без имени".into());
    let modified = copy
        .modified
        .duration_since(UNIX_EPOCH)
        .ok()
        .and_then(|d| i64::try_from(d.as_secs()).ok())
        .and_then(|t| glib::DateTime::from_unix_local(t).ok())
        .and_then(|d| d.format("%d.%m.%Y, %H:%M").ok())
        .map(|s| format!(" · {s}"))
        .unwrap_or_default();
    format!(
        "{name}\n{} × {} пкс{modified}",
        copy.doc.width, copy.doc.height
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;
    use std::os::unix::fs::DirBuilderExt;
    use std::sync::atomic::{AtomicU64, Ordering};

    struct Scratch(PathBuf);

    impl Scratch {
        fn new() -> Self {
            static N: AtomicU64 = AtomicU64::new(0);
            let dir = std::env::temp_dir().join(format!(
                "rpaint-worker-{}-{}",
                std::process::id(),
                N.fetch_add(1, Ordering::Relaxed)
            ));
            fs::DirBuilder::new().mode(0o700).create(&dir).unwrap();
            Self(dir)
        }
        fn store(&self) -> RecoveryStore {
            RecoveryStore::at(&self.0).unwrap()
        }
        fn manager(&self) -> RecoveryManager {
            RecoveryManager::start(Some(self.store()))
        }
        fn paused_manager(&self) -> (RecoveryManager, Sender<()>) {
            let (resume, gate) = mpsc::channel();
            let store = self.store();
            let r = RecoveryManager::spawn(move |input, output| {
                if gate.recv_timeout(Duration::from_secs(5)).is_ok() {
                    worker(Some(store), input, output);
                }
            });
            (r, resume)
        }
        fn seed(&self, width: u32) {
            self.store()
                .write(&Document::new(width, 10), Some(Path::new("/test/Дети.png")))
                .unwrap();
        }
    }

    impl Drop for Scratch {
        fn drop(&mut self) {
            fs::remove_dir_all(&self.0).unwrap();
        }
    }

    fn next(manager: &RecoveryManager) -> Reply {
        manager
            .replies
            .recv_timeout(Duration::from_secs(5))
            .unwrap()
    }

    fn scan(manager: &RecoveryManager) -> Candidate {
        manager.commands.send(Command::Scan).unwrap();
        let Reply::Found(Ok(Some(copy))) = next(manager) else {
            panic!("missing candidate");
        };
        *copy
    }

    fn write_reply(manager: &RecoveryManager) -> (SnapshotVersion, Result<(), String>) {
        let Reply::Written(version, result) = next(manager) else {
            panic!("missing write result");
        };
        (version, result)
    }

    fn disconnect(manager: RecoveryManager) {
        let handle = manager.worker.take().unwrap();
        drop(manager); // no orderly close
        handle.join().unwrap();
    }

    #[test]
    fn one_write_at_a_time_even_under_continuous_drawing() {
        let dir = Scratch::new();
        let r = dir.manager();
        let mut s = State {
            doc: Document::new(12, 12),
            ..State::default()
        };
        let start = r.next.get();
        r.checkpoint(&s, start);
        assert!(r.in_flight.get().is_none());
        s.changed();
        r.checkpoint(&s, start - Duration::from_millis(1));
        assert!(r.in_flight.get().is_none());
        r.checkpoint(&s, start);
        let first = r.in_flight.get().unwrap();
        assert_eq!(first.revision, s.revision);
        s.doc.layers[0].pixels[0] = 71;
        s.changed();
        r.checkpoint(&s, start + INTERVAL);
        assert_eq!(r.in_flight.get(), Some(first));
        let (version, result) = write_reply(&r);
        assert_eq!(version, first);
        assert!(result.is_ok());
        r.written(version, result, start + INTERVAL);
        assert_eq!(r.last_written.get(), Some(first.revision));
        r.checkpoint(&s, start + INTERVAL);
        assert_eq!(r.in_flight.get().unwrap().revision, s.revision);
        let (version, result) = write_reply(&r);
        assert!(result.is_ok());
        r.written(version, result, start + INTERVAL);
        r.checkpoint(&s, start + 5 * INTERVAL);
        assert!(
            r.in_flight.get().is_none(),
            "unchanged revision should not write"
        );
        disconnect(r);
        let copy = dir.store().latest().unwrap().unwrap();
        assert_eq!(copy.doc.layers[0].pixels[0], 71);
    }

    fn start_stroke(state: &mut State, point: Point, ink: Color) {
        let brush = Brush::Pencil;
        state.doc.checkpoint();
        state.doc.stroke(brush, point, point, 1, ink);
        state.stroke_changed(point, point, 1);
        state.drag = Some(Drag::Stroke {
            point,
            brush,
            color: ink,
        });
    }

    fn continue_stroke(state: &mut State, to: Point) {
        let Some(Drag::Stroke {
            point,
            brush,
            color,
        }) = state.drag.take()
        else {
            panic!("no active stroke");
        };
        state.doc.stroke(brush, point, to, 1, color);
        state.stroke_changed(point, to, 1);
        state.drag = Some(Drag::Stroke {
            point: to,
            brush,
            color,
        });
    }

    #[test]
    fn snapshot_shares_all_buffers_without_retaining_undo_history() {
        let mut state = State {
            doc: Document::new(32, 24),
            ..State::default()
        };
        state.doc.add_layer();
        state.doc.add_layer();
        state.doc.layers[2].visible = false;
        state.doc.active = 1;
        start_stroke(&mut state, (3, 5), BLACK);
        let snap = Snapshot::capture(&state, 8);
        assert!(state.doc.can_undo());
        assert!(!snap.doc.can_undo());
        assert!(!snap.doc.can_redo());
        assert_eq!(
            snap.version,
            SnapshotVersion {
                generation: 8,
                revision: state.revision
            }
        );
        for (src, saved) in state.doc.layers.iter().zip(&snap.doc.layers) {
            assert_eq!(
                src.pixels.as_ptr(),
                saved.pixels.as_ptr(),
                "must not clone layer pixels"
            );
        }
        assert_eq!(state.doc.active, snap.doc.active);
        assert!(!snap.doc.layers[2].visible);

        continue_stroke(&mut state, (22, 5));
        assert_ne!(
            state.doc.layers[1].pixels.as_ptr(),
            snap.doc.layers[1].pixels.as_ptr()
        );
        for i in [0, 2] {
            assert_eq!(
                state.doc.layers[i].pixels.as_ptr(),
                snap.doc.layers[i].pixels.as_ptr()
            );
        }
        assert_eq!(snap.doc.pixel(3, 5), BLACK);
        assert_eq!(snap.doc.pixel(22, 5), WHITE);
        assert_eq!(state.doc.pixel(22, 5), BLACK);
    }

    #[test]
    fn queued_mid_stroke_snapshot_survives_abnormal_exit_without_later_edits() {
        let dir = Scratch::new();
        let original = dir.0.join("original.rpaint");
        let mut s = State {
            doc: Document::new(20, 20),
            file: Some(original.clone()),
            ..State::default()
        };
        s.doc.add_layer();
        s.doc.add_layer();
        s.doc.active = 1;
        s.doc.layers[2].name = "Скрытый".into();
        s.doc.layers[2].visible = false;
        // A completely transparent pixel can still hold RGB information.
        let hidden = [27, 119, 93, 0, 212, 43, 251, 127];
        s.doc.layers[2].pixels[..hidden.len()].copy_from_slice(&hidden);
        files::save(&original, &s.doc).unwrap();
        let before = fs::read(&original).unwrap();
        let (r, resume) = dir.paused_manager();
        start_stroke(&mut s, (1, 3), BLACK);
        r.checkpoint(&s, r.next.get());
        let version = r.in_flight.get().unwrap();
        // The worker has not read its first command yet, so the COW layer
        // belongs to both documents for the entirety of this edit.
        continue_stroke(&mut s, (15, 3));
        s.doc.layers[2].name = "Новое имя".into();
        s.doc.layers[2].visible = true;
        s.doc.layers[2].pixels[..hidden.len()].fill(0);
        s.changed();
        assert_ne!(version.revision, s.revision);
        resume.send(()).unwrap();
        let (wrote, result) = write_reply(&r);
        assert_eq!(wrote, version);
        assert!(result.is_ok());
        disconnect(r);
        let r = dir.manager();
        let copy = scan(&r);
        assert_eq!(copy.original, Some(original.clone()));
        assert_eq!(copy.doc.active, 1);
        assert_eq!(copy.doc.pixel(1, 3), BLACK);
        assert_eq!(copy.doc.pixel(15, 3), WHITE);
        assert_eq!(copy.doc.layers[2].name, "Скрытый");
        assert!(!copy.doc.layers[2].visible);
        assert_eq!(&copy.doc.layers[2].pixels[..hidden.len()], &hidden);
        drop(copy);
        r.close(); // Merely opening and closing does not discard an old copy.
        assert!(dir.store().latest().unwrap().is_some());
        assert_eq!(before, fs::read(original).unwrap());
    }

    #[test]
    fn successful_save_and_normal_exit_clear_a_still_queued_snapshot() {
        let dir = Scratch::new();
        let mut s = State {
            doc: Document::new(20, 20),
            ..State::default()
        };
        let (r, resume) = dir.paused_manager();
        start_stroke(&mut s, (1, 3), BLACK);
        r.checkpoint(&s, r.next.get());
        let first = r.in_flight.get().unwrap();
        continue_stroke(&mut s, (15, 3));
        s.drag = None;
        let saved = dir.0.join("saved.rpaint");
        files::save(&saved, &s.doc).unwrap();
        s.file = Some(saved.clone());
        s.dirty = false;
        r.clear();
        assert_eq!(r.in_flight.get(), Some(first));
        resume.send(()).unwrap();
        r.close();
        assert!(dir.store().latest().unwrap().is_none());
        assert_eq!(files::open(&saved).unwrap().pixel(15, 3), BLACK);
    }

    #[test]
    fn close_drains_queued_write_then_clears_only_the_current_session() {
        let dir = Scratch::new();
        dir.seed(17);
        let r = dir.manager();
        drop(scan(&r)); // Later or cancel
        let mut s = State {
            doc: Document::new(10, 10),
            ..State::default()
        };
        s.changed();
        r.checkpoint(&s, r.next.get());
        r.close();
        r.close();
        let remaining = dir.store().latest().unwrap().unwrap();
        assert_eq!(remaining.doc.width, 17);
        assert!(dir.store().latest().unwrap().is_none());
    }

    #[test]
    fn old_candidate_survives_failed_replacement_and_a_second_crash() {
        let dir = Scratch::new();
        dir.seed(23);
        let r = dir.manager();
        let mut copy = scan(&r);
        assert!(describe(&copy).starts_with("Дети.png\n23 × 10"));
        r.commands.send(Command::Adopt(copy.id)).unwrap();
        copy.doc.layers.clear(); // force the real project encoder to reject this write
        let mut s = State {
            doc: copy.doc,
            ..State::default()
        };
        s.changed();
        r.checkpoint(&s, r.next.get());
        assert!(write_reply(&r).1.is_err());
        disconnect(r);
        let r = dir.manager();
        let mut copy = scan(&r);
        assert_eq!(copy.doc.width, 23);
        assert_eq!(copy.original, Some(PathBuf::from("/test/Дети.png")));
        r.commands.send(Command::Adopt(copy.id)).unwrap();
        copy.doc.layers[0].pixels[1] = 58;
        s.loaded(copy.doc, None);
        s.changed();
        r.checkpoint(&s, r.next.get());
        assert!(write_reply(&r).1.is_ok());
        disconnect(r);
        let copy = dir.store().latest().unwrap().unwrap();
        assert!(copy.original.is_none());
        assert_eq!(copy.doc.layers[0].pixels[1], 58);
        assert!(
            dir.store().latest().unwrap().is_none(),
            "old copy must not be offered twice"
        );
    }

    #[test]
    fn explicit_discard_of_restored_work_does_not_remove_other_candidates() {
        let dir = Scratch::new();
        dir.seed(19);
        dir.seed(31);
        let r = dir.manager();
        let selected = scan(&r);
        r.commands.send(Command::Adopt(selected.id)).unwrap();
        r.close(); // intentional discard before the first new checkpoint
        let remaining = dir.store().latest().unwrap().unwrap();
        assert_ne!(remaining.doc.width, selected.doc.width);
        drop(remaining);
        let r = dir.manager();
        let selected = scan(&r);
        r.commands.send(Command::Remove(selected.id)).unwrap();
        r.close();
        assert!(dir.store().latest().unwrap().is_none());
    }

    #[test]
    fn clear_and_late_errors_do_not_block_the_next_document() {
        let dir = Scratch::new();
        let (r, resume) = dir.paused_manager();
        let mut s = State {
            doc: Document::new(5, 6),
            ..State::default()
        };
        s.doc.layers.clear(); // actual worker-side serialization error
        s.changed();
        let t = r.next.get();
        r.checkpoint(&s, t);
        let old = r.in_flight.get().unwrap();
        r.clear();
        s.loaded(Document::new(7, 8), None);
        s.changed();
        let due = r.next.get();
        r.checkpoint(&s, due);
        assert_eq!(r.in_flight.get(), Some(old));
        resume.send(()).unwrap();
        let (version, result) = write_reply(&r);
        assert_eq!(version, old);
        assert!(result.is_err());
        r.written(version, result, due);
        assert_eq!(r.next.get(), due);
        assert!(r.write_error.borrow().is_none());
        r.checkpoint(&s, due);
        let new = r.in_flight.get().unwrap();
        assert_eq!(new.revision, s.revision);
        assert_ne!(new.generation, old.generation);
        r.written(old, Err("out of order".into()), due);
        assert_eq!(r.in_flight.get(), Some(new));
        let (version, result) = write_reply(&r);
        assert_eq!(version, new);
        assert!(result.is_ok());
        disconnect(r);
        let latest = dir.store().latest().unwrap().unwrap();
        assert_eq!(latest.doc.width, 7);
        assert!(dir.store().latest().unwrap().is_none());
    }
}
