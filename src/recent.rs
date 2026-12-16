//! RPaint's own, local-only MRU. File names are opaque Unix bytes, not
//! strings or URIs. Never stat, thumbnail or open the listed documents here.
use super::*;
use std::cell::Cell;
use std::ffi::OsStr;
use std::fs::{self, OpenOptions};
use std::io::{self, Read, Write};
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::{DirBuilderExt, OpenOptionsExt};
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{SystemTime, UNIX_EPOCH};

const LIMIT: usize = 12;
const FILE: &str = "recent-v1";
const HEADER: &[u8] = b"RPaint MRU 1\0";
const MAX_BYTES: usize = 64 * 1024;
const CLEAR: gtk::ResponseType = gtk::ResponseType::Other(1);

#[derive(Debug, PartialEq)]
struct Entry {
    time: u64,
    path: PathBuf,
}

fn now() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs()
}

fn retention() -> Option<u64> {
    let settings = gtk::Settings::default()?;
    let days = settings.gtk_recent_files_max_age();
    if !settings.is_gtk_recent_files_enabled() || days == 0 {
        return None;
    }
    Some(if days < 0 {
        0
    } else {
        now().saturating_sub(days as u64 * 86_400)
    })
}

fn valid(path: &Path) -> bool {
    let bytes = path.as_os_str().as_bytes();
    path.is_absolute() && path.file_name().is_some() && bytes.len() < 4096 && !bytes.contains(&0)
}

fn parse(data: &[u8], since: u64) -> io::Result<Vec<Entry>> {
    let invalid = || io::Error::from(io::ErrorKind::InvalidData);
    let mut bytes = data.strip_prefix(HEADER).ok_or_else(invalid)?;
    let mut entries = Vec::new();
    while !bytes.is_empty() && entries.len() < LIMIT {
        let (stamp, rest) = bytes.split_first_chunk::<8>().ok_or_else(invalid)?;
        let time = u64::from_le_bytes(*stamp);
        let end = rest.iter().position(|&b| b == 0).ok_or_else(invalid)?;
        let path = Path::new(OsStr::from_bytes(&rest[..end]));
        if time >= since && valid(path) && !entries.iter().any(|e: &Entry| e.path == path) {
            entries.push(Entry {
                time,
                path: path.into(),
            });
        }
        bytes = &rest[end + 1..];
    }
    Ok(entries)
}

fn check_dir(dir: &Path) -> io::Result<()> {
    if !dir.is_absolute() || !fs::symlink_metadata(dir)?.is_dir() {
        return Err(io::ErrorKind::InvalidInput.into());
    }
    Ok(())
}

fn read(dir: &Path, since: u64) -> io::Result<Vec<Entry>> {
    let open = || {
        check_dir(dir)?;
        OpenOptions::new()
            .read(true)
            .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
            .open(dir.join(FILE))
    };
    let file = match open() {
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(Vec::new()),
        other => other?,
    };
    let meta = file.metadata()?;
    if !meta.is_file() || meta.len() > MAX_BYTES as u64 {
        return Err(io::ErrorKind::InvalidData.into());
    }
    let mut data = Vec::new();
    file.take(MAX_BYTES as u64 + 1).read_to_end(&mut data)?;
    if data.len() > MAX_BYTES {
        return Err(io::ErrorKind::InvalidData.into());
    }
    parse(&data, since)
}

fn remember(dir: &Path, path: &Path, time: u64, since: u64) -> io::Result<()> {
    if !valid(path) || !dir.is_absolute() || path == dir.join(FILE) {
        return Ok(());
    }
    let mut entries = read(dir, since)?;
    entries.retain(|e| e.path != path);
    entries.insert(
        0,
        Entry {
            time,
            path: path.into(),
        },
    );
    let mut data = HEADER.to_vec();
    for e in entries.iter().take(LIMIT) {
        data.extend_from_slice(&e.time.to_le_bytes());
        data.extend_from_slice(e.path.as_os_str().as_bytes());
        data.push(0);
    }
    fs::DirBuilder::new()
        .recursive(true)
        .mode(0o700)
        .create(dir)?;
    check_dir(dir)?;
    static NEXT: AtomicU64 = AtomicU64::new(0);
    for _ in 0..32 {
        let n = NEXT.fetch_add(1, Ordering::Relaxed);
        let temp = dir.join(format!(".recent-{}-{n}.tmp", std::process::id()));
        let mut out = match OpenOptions::new()
            .create_new(true)
            .write(true)
            .mode(0o600)
            .open(&temp)
        {
            Err(e) if e.kind() == io::ErrorKind::AlreadyExists => continue,
            other => other?,
        };
        let result = out
            .write_all(&data)
            .and_then(|_| out.sync_all())
            .and_then(|_| fs::rename(&temp, dir.join(FILE)));
        if result.is_err() {
            let _ = fs::remove_file(temp);
        }
        return result;
    }
    Err(io::ErrorKind::AlreadyExists.into())
}

fn clear(dir: &Path) -> io::Result<()> {
    let remove = || {
        check_dir(dir)?;
        let target = dir.join(FILE);
        if !fs::symlink_metadata(&target)?.is_file() {
            return Err(io::ErrorKind::InvalidInput.into());
        }
        fs::remove_file(target)
    };
    match remove() {
        Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(()),
        result => result,
    }
}

pub(super) fn record(path: &Path) {
    if let Some(since) = retention() {
        // A read-only profile must never block a successful Save or Open.
        let _ = remember(&glib::user_data_dir().join("rpaint"), path, now(), since);
    }
}

fn display(name: &OsStr) -> String {
    name.to_string_lossy().replace(char::is_control, "�")
}

fn file_row(path: &Path) -> gtk::Box {
    let row = gtk::Box::new(gtk::Orientation::Vertical, 2);
    row.set_margin_top(5);
    row.set_margin_bottom(5);
    row.set_margin_start(10);
    row.set_margin_end(10);
    row.set_tooltip_text(Some(&display(path.as_os_str())));
    let name = gtk::Label::new(Some(&display(path.file_name().unwrap_or_default())));
    let folder = gtk::Label::new(Some(&display(path.parent().unwrap_or(path).as_os_str())));
    folder.add_css_class("dim-label");
    for label in [name, folder] {
        label.set_xalign(0.);
        label.set_ellipsize(gtk::pango::EllipsizeMode::Middle);
        row.append(&label);
    }
    row
}

impl Editor {
    pub(super) fn recent_dialog(self: &Rc<Self>) {
        let dir = glib::user_data_dir().join("rpaint");
        let d = gtk::MessageDialog::builder()
            .transient_for(&self.ui().window)
            .modal(true)
            .message_type(gtk::MessageType::Other)
            .title("Недавние файлы")
            .use_markup(true)
            .text("<b>Открыть рисунок</b>")
            .build();
        let entries = match retention().map(|since| read(&dir, since)) {
            Some(Ok(entries)) => entries,
            error => {
                d.set_secondary_text(Some(if error.is_none() {
                    "История файлов отключена в настройках системы."
                } else {
                    "Не удалось прочитать список. Его можно очистить, не удаляя рисунки."
                }));
                d.add_buttons(&[
                    ("Очистить список", CLEAR),
                    ("Закрыть", gtk::ResponseType::Close),
                ]);
                d.set_default_response(gtk::ResponseType::Close);
                self.ask(d, move |ed, response| {
                    if response == CLEAR {
                        ed.clear_recent(&dir);
                    }
                });
                return;
            }
        };
        if entries.is_empty() {
            d.set_secondary_text(Some("Здесь появятся открытые и сохранённые рисунки."));
            d.add_button("Закрыть", gtk::ResponseType::Close);
            d.set_default_response(gtk::ResponseType::Close);
            self.ask(d, |_, _| {});
            return;
        }

        d.set_default_width(480);
        let list = gtk::ListBox::new();
        list.set_selection_mode(gtk::SelectionMode::Browse);
        list.set_activate_on_single_click(false);
        for entry in &entries {
            list.append(&file_row(&entry.path));
        }
        let scroll = gtk::ScrolledWindow::builder()
            .hscrollbar_policy(gtk::PolicyType::Never)
            .min_content_height(60 * entries.len().min(5) as i32)
            .has_frame(true)
            .margin_start(12)
            .margin_end(12)
            .margin_bottom(12)
            .child(&list)
            .build();
        d.content_area().append(&scroll);
        d.add_button("Очистить список", CLEAR)
            .set_tooltip_text(Some("Сами файлы останутся на диске"));
        d.add_buttons(&[
            ("Отмена", gtk::ResponseType::Cancel),
            ("Открыть", gtk::ResponseType::Accept),
        ]);
        d.set_default_response(gtk::ResponseType::Accept);
        // ask() destroys the GTK widgets before invoking its completion. Hold
        // the index, not a row reference, across that boundary.
        let index = Rc::new(Cell::new(0usize));
        let current = index.clone();
        list.connect_row_selected(move |_, row| {
            if let Some(row) = row {
                current.set(row.index() as usize);
            }
        });
        let dialog = d.downgrade();
        let current = index.clone();
        list.connect_row_activated(move |_, row| {
            current.set(row.index() as usize);
            if let Some(d) = dialog.upgrade() {
                d.response(gtk::ResponseType::Accept);
            }
        });
        if let Some(first) = list.row_at_index(0) {
            list.select_row(Some(&first));
            gtk::prelude::GtkWindowExt::set_focus(&d, Some(&first));
        }
        self.ask(d, move |ed, response| match response {
            CLEAR => ed.clear_recent(&dir),
            gtk::ResponseType::Accept => {
                if let Some(entry) = entries.get(index.get()) {
                    let path = entry.path.clone();
                    ed.guard(Box::new(move |ed| ed.open_path(path)));
                }
            }
            _ => {}
        });
    }

    fn clear_recent(&self, dir: &Path) {
        if clear(dir).is_err() {
            self.error(
                "Список не очищен",
                "Проверьте права на папку данных RPaint.",
            );
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::fs::{MetadataExt, symlink};

    struct Scratch(PathBuf);
    impl Scratch {
        fn new() -> Self {
            static N: AtomicU64 = AtomicU64::new(0);
            let dir = std::env::temp_dir().join(format!(
                "rpaint-mru-{}-{}-{}",
                std::process::id(),
                now(),
                N.fetch_add(1, Ordering::Relaxed)
            ));
            fs::DirBuilder::new().mode(0o700).create(&dir).unwrap();
            Self(dir)
        }
    }
    impl Drop for Scratch {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    #[test]
    fn mru_is_bounded_deduplicated_and_private() {
        let temp = Scratch::new();
        let dir = temp.0.join("rpaint");
        assert!(read(&dir, 0).unwrap().is_empty());
        assert!(!dir.exists());
        for i in 1..=16 {
            remember(&dir, &temp.0.join(format!("Макет {i}.png")), i, 0).unwrap();
        }
        let path = temp.0.join("Макет 8.png");
        remember(&dir, &path, 17, 0).unwrap();
        let entries = read(&dir, 0).unwrap();
        assert_eq!(entries.len(), LIMIT);
        assert_eq!(entries[0].path, path);
        assert_eq!(entries[1].time, 16);
        assert_eq!(entries.last().unwrap().time, 5);
        assert_eq!(entries.iter().filter(|e| e.path == path).count(), 1);
        assert_eq!(fs::metadata(dir.join(FILE)).unwrap().mode() & 0o777, 0o600);
        assert_eq!(fs::metadata(&dir).unwrap().mode() & 0o777, 0o700);
        assert_eq!(fs::read_dir(dir).unwrap().count(), 1);
        assert!(!path.exists());
    }

    #[test]
    fn preserves_non_utf8_and_newlines_without_accessing_documents() {
        let temp = Scratch::new();
        let path = temp.0.join(OsStr::from_bytes(b"one \xff\n</span>.png"));
        let doc = temp.0.join("Два файла.rpaint");
        fs::write(&doc, b"saved drawing").unwrap();
        let dir = temp.0.join("rpaint");
        remember(&dir, &doc, 4, 0).unwrap();
        remember(&dir, &path, 8, 0).unwrap();
        assert_eq!(
            read(&dir, 5).unwrap(),
            [Entry {
                time: 8,
                path: path.clone()
            }]
        );
        assert!(!display(path.as_os_str()).contains('\n'));
        clear(&dir).unwrap();
        clear(&dir).unwrap();
        assert!(read(&dir, 0).unwrap().is_empty());
        assert_eq!(fs::read(doc).unwrap(), b"saved drawing");
    }

    #[test]
    fn ignores_invalid_paths_and_rejects_malformed_or_oversized_history() {
        let temp = Scratch::new();
        let dir = &temp.0;
        for path in ["relative", "/bad\0path", "/", "/x/.."] {
            remember(dir, Path::new(path), 8, 0).unwrap();
        }
        assert!(!dir.join(FILE).exists());
        for raw in [
            b"unknown".to_vec(),
            [HEADER, &[0; 7]].concat(),
            [HEADER, &[0; 8], b"/truncated"].concat(),
            vec![b'x'; MAX_BYTES + 1],
        ] {
            fs::write(dir.join(FILE), raw).unwrap();
            assert!(read(dir, 0).is_err());
        }
    }

    #[test]
    fn neither_reads_nor_modifies_symlink_targets() {
        let temp = Scratch::new();
        let dir = temp.0.join("rpaint");
        fs::create_dir(&dir).unwrap();
        let target = temp.0.join("original");
        fs::write(&target, HEADER).unwrap();
        symlink(&target, dir.join(FILE)).unwrap();
        let link = temp.0.join("rpaint-link");
        symlink(&dir, &link).unwrap();
        for suspect in [dir, link] {
            assert!(read(&suspect, 0).is_err());
            assert!(remember(&suspect, Path::new("/a.png"), 4, 0).is_err());
            assert!(clear(&suspect).is_err());
            assert!(suspect.join(FILE).is_symlink());
        }
        assert_eq!(fs::read(target).unwrap(), HEADER);
    }
}
