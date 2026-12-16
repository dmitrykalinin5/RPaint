//! Only committed pixels are checkpointed. Never commit a user's in-progress
//! text/shape/paste just because a timer fired, or save over the original file.
use super::*;
use crate::recovery::{Candidate, RecoveryId, RecoveryStore};
use std::cell::Cell;
use std::sync::mpsc::{self, Receiver, Sender};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant, UNIX_EPOCH};

const INTERVAL: Duration = Duration::from_secs(2);
const RETRY: Duration = Duration::from_secs(30);
const OFFLINE: &str = "Служба восстановления недоступна. Сохраните рисунок вручную.";

enum Command {
    Scan,
    Write(Box<Document>, Option<PathBuf>),
    Adopt(RecoveryId),
    Remove(RecoveryId),
    Clear,
    Stop,
}
type Scan = Result<Option<Box<Candidate>>, String>;
enum Reply {
    Found(Scan),
    Written(Result<(), String>),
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
            Command::Scan | Command::Write(..) => {
                // Retry a failed initial open, e.g. after a read-only mount
                // becomes writable. Keep the same session once it succeeds.
                let current = match store.as_ref() {
                    Some(s) => Ok(s.clone()),
                    None => RecoveryStore::open().inspect(|s| store = Some(s.clone())),
                };
                let reply = if let Command::Write(doc, path) = command {
                    let result = current.and_then(|s| {
                        s.write(&doc, path.as_deref())?;
                        // Until durable replacement, a second crash must still
                        // leave the original recovery candidate available.
                        if let Some(id) = adopted.take() {
                            cleanup(s.remove(&id));
                        }
                        Ok(())
                    });
                    Reply::Written(result)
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
    writing: Cell<bool>,
    revision: Cell<Option<u64>>,
    next: Cell<Instant>,
    warned: Cell<bool>,
}

impl RecoveryManager {
    pub(crate) fn new() -> Self {
        Self::start(None)
    }

    fn start(store: Option<RecoveryStore>) -> Self {
        let (commands, input) = mpsc::channel();
        let (output, replies) = mpsc::channel();
        let worker = thread::Builder::new()
            .name("rpaint-recovery".into())
            .spawn(move || worker(store, input, output))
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
            writing: Cell::new(false),
            revision: Cell::new(None),
            next: Cell::new(Instant::now() + INTERVAL),
            warned: Cell::new(false),
        }
    }

    fn checkpoint(&self, s: &State, now: Instant) {
        if self.closed.get()
            || !s.dirty
            || self.writing.get()
            || self.revision.get() == Some(s.revision)
            || now < self.next.get()
        {
            return;
        }
        // Never queue a second full canvas, even when compression is slower
        // than the timer. Undo/redo history is not copied.
        self.next.set(now + INTERVAL);
        self.revision.set(Some(s.revision));
        self.writing.set(true);
        let doc = Box::new(s.doc.preview_clone());
        let _ = self.commands.send(Command::Write(doc, s.file.clone()));
    }

    fn written(&self, result: Result<(), String>, now: Instant) -> Option<String> {
        self.writing.set(false);
        // A successful Save/New/Open may already have queued Clear.
        self.revision.get()?;
        if let Err(err) = result {
            self.revision.set(None);
            self.next.set(now + RETRY);
            return (!self.warned.replace(true)).then_some(err);
        }
        self.warned.set(false);
        None
    }

    fn clear(&self) {
        self.revision.set(None);
        self.next.set(Instant::now() + INTERVAL);
        // Leave writing set until the existing operation is acknowledged.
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
                    Ok(Reply::Written(result)) => {
                        if let Some(err) = r.written(result, now) {
                            problem = Some(("Не удалось создать аварийную копию", err));
                        }
                    }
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
            if (problem.is_some() || pending) && ed.can_offer_recovery() {
                if let Some((heading, detail)) = problem.take() {
                    ed.recovery_notice(gtk::MessageType::Error, heading, &detail);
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
        assert!(!r.writing.get());
        s.changed();
        r.checkpoint(&s, start - Duration::from_millis(1));
        assert!(!r.writing.get());
        r.checkpoint(&s, start);
        assert!(r.writing.get());
        let first = s.revision;
        s.doc.layers[0].pixels[0] = 71;
        s.changed();
        r.checkpoint(&s, start + INTERVAL);
        assert_eq!(r.revision.get(), Some(first));
        assert!(matches!(next(&r), Reply::Written(Ok(()))));
        r.written(Ok(()), start + INTERVAL);
        r.checkpoint(&s, start + INTERVAL);
        assert_eq!(r.revision.get(), Some(s.revision));
        assert!(matches!(next(&r), Reply::Written(Ok(()))));
        r.written(Ok(()), start + INTERVAL);
        r.checkpoint(&s, start + 5 * INTERVAL);
        assert!(!r.writing.get(), "unchanged revision should not write");
        disconnect(r);
        let copy = dir.store().latest().unwrap().unwrap();
        assert_eq!(copy.doc.layers[0].pixels[0], 71);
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
        r.commands
            .send(Command::Write(Box::new(copy.doc), None))
            .unwrap();
        assert!(matches!(next(&r), Reply::Written(Err(_))));
        disconnect(r);
        let r = dir.manager();
        let mut copy = scan(&r);
        assert_eq!(copy.doc.width, 23);
        assert_eq!(copy.original, Some(PathBuf::from("/test/Дети.png")));
        r.commands.send(Command::Adopt(copy.id)).unwrap();
        copy.doc.layers[0].pixels[1] = 58;
        r.commands
            .send(Command::Write(Box::new(copy.doc), None))
            .unwrap();
        assert!(matches!(next(&r), Reply::Written(Ok(()))));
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
        let r = dir.manager();
        let mut s = State {
            doc: Document::new(5, 6),
            ..State::default()
        };
        s.changed();
        let t = r.next.get();
        r.checkpoint(&s, t);
        r.clear();
        assert!(matches!(next(&r), Reply::Written(Ok(()))));
        assert_eq!(r.written(Err("late".into()), t), None);
        s.loaded(Document::new(7, 8), None);
        s.changed();
        r.checkpoint(&s, r.next.get());
        assert!(matches!(next(&r), Reply::Written(Ok(()))));
        disconnect(r);
        let latest = dir.store().latest().unwrap().unwrap();
        assert_eq!(latest.doc.width, 7);
        assert!(dir.store().latest().unwrap().is_none());
    }
}
