//! Crash checkpoints live separately from ordinary documents. Each session
//! locks its current inode for its whole lifetime, including across atomic
//! replacement. Closing a descriptor (even after a crash) releases the lock;
//! no PID probing, cleanup of other sessions or writes to the original path.
use crate::{engine::Document, files};
use std::ffi::OsStr;
use std::fs::{self, File, Metadata, OpenOptions};
use std::io::{self, BufReader, BufWriter, Read, Write};
use std::os::fd::AsRawFd;
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::{DirBuilderExt, MetadataExt, OpenOptionsExt};
use std::path::{Component, Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::SystemTime;

const MAGIC: &[u8; 8] = b"RPAUTO\x01\n";
const MAX_PATH: usize = 4095;
const DAMAGED: &str = "Не удалось прочитать аварийную копию RPaint. Файл оставлен без изменений.";

#[derive(Clone)]
pub(crate) struct RecoveryStore(Arc<Session>);

struct Session {
    dir: File,
    name: String,
    active: Mutex<Option<File>>,
}

/// The lock stays held for the lifetime of the last clone. An id is not a
/// user-supplied path and cannot authorize removing a replacement inode.
#[derive(Clone)]
pub(crate) struct RecoveryId {
    name: String,
    file: Arc<File>,
}

pub(crate) struct Candidate {
    pub doc: Document,
    /// For display only. Recovery must start with an untitled, dirty copy.
    pub original: Option<PathBuf>,
    pub modified: SystemTime,
    pub id: RecoveryId,
}

fn problem(e: impl std::fmt::Display) -> String {
    format!("Не удалось обновить аварийную копию RPaint: {e}")
}

fn denied() -> io::Error {
    io::ErrorKind::PermissionDenied.into()
}

fn owned(m: &Metadata) -> bool {
    // SAFETY: geteuid takes no arguments and cannot fail.
    m.uid() == unsafe { libc::geteuid() }
}

fn private_file(m: &Metadata) -> bool {
    m.is_file() && m.nlink() == 1 && m.mode() & 0o077 == 0 && owned(m)
}

// Anchor filesystem operations to an open directory on Linux. An application
// directory renamed/replaced by a symlink afterwards cannot redirect writes.
fn anchored(dir: &File) -> PathBuf {
    format!("/proc/self/fd/{}", dir.as_raw_fd()).into()
}

fn child_dir(parent: &File, name: &OsStr) -> io::Result<File> {
    let next = anchored(parent).join(name);
    let open = || {
        OpenOptions::new()
            .read(true)
            .custom_flags(libc::O_NOFOLLOW | libc::O_DIRECTORY)
            .open(&next)
    };
    match open() {
        Err(e) if e.kind() == io::ErrorKind::NotFound => {
            match fs::DirBuilder::new().mode(0o700).create(&next) {
                Ok(()) => parent.sync_all()?,
                Err(e) if e.kind() == io::ErrorKind::AlreadyExists => {}
                Err(e) => return Err(e),
            }
            open()
        }
        result => result,
    }
}

fn recovery_dir(data: &Path) -> io::Result<File> {
    if !data.is_absolute() || data.components().any(|c| c == Component::ParentDir) {
        return Err(denied());
    }
    let mut base = File::open("/")?;
    for part in data.components() {
        if let Component::Normal(name) = part {
            base = child_dir(&base, name)?;
        }
    }
    // Existing MRU directories may be readable, but other users must not
    // have the ability to replace our recovery directory.
    let app = child_dir(&base, OsStr::new("rpaint"))?;
    let meta = app.metadata()?;
    if !owned(&meta) || meta.mode() & 0o022 != 0 {
        return Err(denied());
    }
    let private = child_dir(&app, OsStr::new("recovery"))?;
    let meta = private.metadata()?;
    if !owned(&meta) || meta.mode() & 0o777 != 0o700 {
        return Err(denied());
    }
    Ok(private)
}

fn session_name() -> io::Result<String> {
    let mut nonce = [0; 16];
    File::open("/dev/urandom")?.read_exact(&mut nonce)?;
    Ok(format!(
        "session-{}-{:032x}.rpr",
        std::process::id(),
        u128::from_le_bytes(nonce)
    ))
}

fn recognized(name: &str) -> bool {
    let Some((pid, nonce)) = name
        .strip_prefix("session-")
        .and_then(|s| s.strip_suffix(".rpr"))
        .and_then(|s| s.split_once('-'))
    else {
        return false;
    };
    (1..=10).contains(&pid.len())
        && pid.bytes().all(|b| b.is_ascii_digit())
        && nonce.len() == 32
        && nonce.bytes().all(|b| b.is_ascii_hexdigit())
}

fn same_inode(path: &Path, file: &File) -> io::Result<bool> {
    let meta = match fs::symlink_metadata(path) {
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(false),
        result => result?,
    };
    let locked = file.metadata()?;
    if !private_file(&meta) || (meta.dev(), meta.ino()) != (locked.dev(), locked.ino()) {
        return Err(denied());
    }
    Ok(true)
}

fn unlink(dir: &File, name: &str, file: &File) -> io::Result<()> {
    let path = anchored(dir).join(name);
    if same_inode(&path, file)? {
        fs::remove_file(path)?;
        dir.sync_all()?;
    }
    Ok(())
}

fn good_path(path: &Path) -> bool {
    let bytes = path.as_os_str().as_bytes();
    path.is_absolute()
        && path.file_name().is_some()
        && bytes.len() <= MAX_PATH
        && !bytes.contains(&0)
        && !bytes.ends_with(b"/")
        && !path.components().any(|c| c == Component::ParentDir)
}

fn checksum(bytes: &[u8]) -> u32 {
    let mut crc = flate2::Crc::new();
    crc.update(bytes);
    crc.sum()
}

// V1: MAGIC, u16 LE number of original pathname bytes (zero for untitled),
// u32 LE CRC32 of the raw Unix bytes, pathname, then a standard .rpaint file.
// No image buffer is re-encoded as a flat/quantized bitmap.
fn encode(file: &File, doc: &Document, original: Option<&Path>) -> Result<(), String> {
    // A nonstandard original name must not prevent recovery of a drawing.
    let bytes = original
        .filter(|p| good_path(p))
        .map_or(&[][..], |p| p.as_os_str().as_bytes());
    let mut out = BufWriter::with_capacity(64 * 1024, file);
    out.write_all(MAGIC)
        .and_then(|_| out.write_all(&(bytes.len() as u16).to_le_bytes()))
        .and_then(|_| out.write_all(&checksum(bytes).to_le_bytes()))
        .and_then(|_| out.write_all(bytes))
        .map_err(problem)?;
    files::write_project(&mut out, doc)?;
    out.flush().map_err(problem)?;
    if file.metadata().map_err(problem)?.len() > files::MAX_FILE {
        return Err("Аварийная копия превышает допустимый размер файла.".into());
    }
    file.sync_all().map_err(problem)
}

fn decode(file: &File) -> Option<(Document, Option<PathBuf>)> {
    let mut reader = BufReader::new(file.take(files::MAX_FILE + 1));
    let mut header = [0u8; 14];
    reader.read_exact(&mut header).ok()?;
    let len = usize::from(u16::from_le_bytes(header[8..10].try_into().ok()?));
    if &header[..8] != MAGIC || len > MAX_PATH {
        return None;
    }
    let mut bytes = vec![0; len];
    reader.read_exact(&mut bytes).ok()?;
    if checksum(&bytes).to_le_bytes() != header[10..14] {
        return None;
    }
    let original = (!bytes.is_empty()).then(|| PathBuf::from(OsStr::from_bytes(&bytes)));
    if original.as_deref().is_some_and(|p| !good_path(p)) {
        return None;
    }
    Some((files::read_project(reader).ok()?, original))
}

impl RecoveryStore {
    pub(crate) fn open() -> Result<Self, String> {
        let data = std::env::var_os("XDG_DATA_HOME")
            .map(PathBuf::from)
            .filter(|p| p.is_absolute())
            .or_else(|| {
                std::env::var_os("HOME").map(|home| PathBuf::from(home).join(".local/share"))
            })
            .ok_or("Не найдена личная папка для аварийных копий RPaint.")?;
        Self::at(&data).map_err(problem)
    }

    pub(crate) fn at(data: &Path) -> io::Result<Self> {
        Ok(Self(Arc::new(Session {
            dir: recovery_dir(data)?,
            name: session_name()?,
            active: Mutex::new(None),
        })))
    }

    pub(crate) fn latest(&self) -> Result<Option<Candidate>, String> {
        let mut entries = Vec::new();
        for entry in fs::read_dir(anchored(&self.0.dir)).map_err(problem)? {
            let entry = entry.map_err(problem)?;
            let Ok(name) = entry.file_name().into_string() else {
                continue;
            };
            if !recognized(&name) || name == self.0.name {
                continue;
            }
            let Ok(meta) = entry.metadata() else { continue };
            if private_file(&meta) {
                entries.push((meta.modified().unwrap_or(SystemTime::UNIX_EPOCH), name));
            }
        }
        entries.sort_unstable_by(|a, b| b.cmp(a));
        let mut damaged = false;
        for (modified, name) in entries {
            let path = anchored(&self.0.dir).join(&name);
            let Ok(file) = OpenOptions::new()
                .read(true)
                .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
                .open(&path)
            else {
                continue;
            };
            if file.try_lock().is_err() || !same_inode(&path, &file).unwrap_or(false) {
                continue;
            }
            if file.metadata().map_err(problem)?.len() <= files::MAX_FILE
                && let Some((doc, original)) = decode(&file)
            {
                return Ok(Some(Candidate {
                    doc,
                    original,
                    modified,
                    id: RecoveryId {
                        name,
                        file: Arc::new(file),
                    },
                }));
            }
            damaged = true;
        }
        if damaged {
            Err(DAMAGED.into())
        } else {
            Ok(None)
        }
    }

    pub(crate) fn write(&self, doc: &Document, original: Option<&Path>) -> Result<(), String> {
        let mut active = self.0.active.lock().map_err(|_| problem(denied()))?;
        let root = anchored(&self.0.dir);
        let dest = root.join(&self.0.name);
        let temp_name = format!(".{}.tmp", self.0.name);
        let temp = root.join(&temp_name);
        let file = OpenOptions::new()
            .write(true)
            .create_new(true)
            .mode(0o600)
            .open(&temp)
            .map_err(problem)?;
        let result = (|| {
            file.try_lock().map_err(problem)?;
            encode(&file, doc, original)?;
            // Never clobber an unrelated file even on a name collision.
            let expected = match active.as_ref() {
                Some(previous) => same_inode(&dest, previous).map_err(problem)?,
                None => {
                    matches!(fs::symlink_metadata(&dest), Err(e) if e.kind() == io::ErrorKind::NotFound)
                }
            };
            if !expected || !same_inode(&temp, &file).map_err(problem)? {
                return Err(problem(denied()));
            }
            fs::rename(&temp, &dest).map_err(problem)
        })();
        if let Err(e) = result {
            let _ = unlink(&self.0.dir, &temp_name, &file);
            return Err(e);
        }
        *active = Some(file);
        self.0.dir.sync_all().map_err(problem)
    }

    pub(crate) fn clear(&self) -> Result<(), String> {
        let mut active = self.0.active.lock().map_err(|_| problem(denied()))?;
        if let Some(file) = active.as_ref() {
            unlink(&self.0.dir, &self.0.name, file).map_err(problem)?;
            *active = None;
        }
        Ok(())
    }

    pub(crate) fn remove(&self, id: &RecoveryId) -> Result<(), String> {
        unlink(&self.0.dir, &id.name, &id.file).map_err(problem)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::engine::Layer;
    use std::os::unix::fs::{PermissionsExt, symlink};
    use std::time::Duration;

    struct Scratch(PathBuf);
    impl Scratch {
        fn new() -> Self {
            let path =
                std::env::temp_dir().join(format!("rpaint-test-{}", session_name().unwrap()));
            fs::DirBuilder::new().mode(0o700).create(&path).unwrap();
            Self(path)
        }

        fn store(&self) -> RecoveryStore {
            RecoveryStore::at(&self.0).unwrap()
        }

        fn dir(&self) -> PathBuf {
            self.0.join("rpaint/recovery")
        }

        fn path(&self, store: &RecoveryStore) -> PathBuf {
            self.dir().join(&store.0.name)
        }

        fn crash(&self, w: u32) -> PathBuf {
            let store = self.store();
            store.write(&Document::new(w, 1), None).unwrap();
            self.path(&store)
        }
    }

    impl Drop for Scratch {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    #[test]
    fn restart_preserves_all_rgba_hidden_layer_and_non_utf8_display_path() {
        let home = Scratch::new();
        let original = home.0.join(OsStr::from_bytes(b"background-\xff.png"));
        fs::write(&original, b"unchanged").unwrap();
        let mut doc = Document::new(2, 1);
        doc.layers.push(Layer {
            name: "Тень 🍂".into(),
            visible: false,
            pixels: vec![6, 109, 255, 0, 4, 9, 64, 117].into(),
        });
        doc.active = 1;
        let old = home.store();
        old.write(&doc, Some(&original)).unwrap();
        let file = home.path(&old);
        assert_eq!(fs::metadata(home.dir()).unwrap().mode() & 0o777, 0o700);
        assert_eq!(fs::metadata(&file).unwrap().mode() & 0o777, 0o600);
        let next = home.store();
        assert!(next.latest().unwrap().is_none());
        let background = old.clone();
        drop(old);
        assert!(next.latest().unwrap().is_none());
        drop(background);
        let candidate = next.latest().unwrap().unwrap();
        assert_eq!(candidate.doc.layers, doc.layers);
        assert_eq!(
            (
                candidate.doc.width,
                candidate.doc.height,
                candidate.doc.active
            ),
            (2, 1, 1)
        );
        assert_eq!(candidate.original.as_ref(), Some(&original));
        assert_eq!(
            candidate.modified,
            fs::metadata(&file).unwrap().modified().unwrap()
        );
        let id = candidate.id.clone();
        drop(candidate);
        assert!(home.store().latest().unwrap().is_none());
        next.remove(&id).unwrap();
        next.remove(&id).unwrap();
        assert!(!file.exists());
        assert_eq!(fs::read(original).unwrap(), b"unchanged");
    }

    #[test]
    fn replacing_checkpoint_is_atomic_and_failed_encoder_leaves_old_bytes() {
        let home = Scratch::new();
        let session = home.store();
        let dest = home.path(&session);
        session.write(&Document::new(1, 1), None).unwrap();
        let mut old = File::open(&dest).unwrap();
        let bytes = fs::read(&dest).unwrap();
        let mut invalid = Document::new(4, 4);
        invalid.layers[0].name.push('\0');
        assert!(session.write(&invalid, None).is_err());
        assert_eq!(fs::read(&dest).unwrap(), bytes);
        invalid.layers[0].name.clear();
        invalid.layers[0].pixels.pop();
        assert!(session.write(&invalid, None).is_err());
        assert_eq!(fs::read(&dest).unwrap(), bytes);
        session.write(&Document::new(7, 2), None).unwrap();
        let mut seen = Vec::new();
        old.read_to_end(&mut seen).unwrap();
        assert_eq!(seen, bytes);
        assert_ne!(fs::read(&dest).unwrap(), bytes);
        assert_eq!(fs::read_dir(home.dir()).unwrap().count(), 1);
        assert!(home.store().latest().unwrap().is_none());
        session.clear().unwrap();
        session.clear().unwrap();
        assert!(!dest.exists());
        session.write(&Document::new(8, 3), None).unwrap();
        drop(session);
        let recovered = home.store().latest().unwrap().unwrap();
        assert!(recovered.original.is_none());
        assert_eq!(recovered.doc.width, 8);
    }

    #[test]
    fn reject_truncation_oversize_crc_errors_and_suspicious_paths() {
        let home = Scratch::new();
        let writer = home.store();
        writer
            .write(&Document::new(2, 3), Some(Path::new("/x.png")))
            .unwrap();
        let path = home.path(&writer);
        drop(writer);
        let store = home.store();
        let data = fs::read(&path).unwrap();
        for cut in 0..data.len() {
            fs::write(&path, &data[..cut]).unwrap();
            assert!(store.latest().is_err(), "cut {cut}");
        }
        let mut corrupt = data.clone();
        corrupt[15] ^= 1;
        fs::write(&path, &corrupt).unwrap();
        assert!(store.latest().is_err());
        for name in [b"../bad", b"/../xx", b"/a\0bcd", b"/a/bc/"] {
            let mut bad = data.clone();
            bad[10..14].copy_from_slice(&checksum(name).to_le_bytes());
            bad[14..20].copy_from_slice(name);
            fs::write(&path, &bad).unwrap();
            assert!(store.latest().is_err());
        }
        let mut huge = data.clone();
        huge[8..10].copy_from_slice(&u16::MAX.to_le_bytes());
        fs::write(&path, &huge).unwrap();
        assert!(store.latest().is_err());
        let mut trailing = data.clone();
        trailing.push(0);
        fs::write(&path, &trailing).unwrap();
        assert!(store.latest().is_err());
        fs::write(&path, data).unwrap();
        File::options()
            .write(true)
            .open(&path)
            .unwrap()
            .set_len(files::MAX_FILE + 1)
            .unwrap();
        assert!(store.latest().is_err());
        assert!(path.exists());
    }

    #[test]
    fn recover_newest_valid_snapshot_without_changing_other_sessions() {
        let home = Scratch::new();
        let older = home.crash(3);
        let newer = home.crash(4);
        let broken = home.crash(5);
        for (i, p) in [&older, &newer].into_iter().enumerate() {
            File::options()
                .write(true)
                .open(p)
                .unwrap()
                .set_modified(SystemTime::UNIX_EPOCH + Duration::from_secs(i as u64 + 1))
                .unwrap();
        }
        fs::write(&broken, b"corrupt").unwrap();
        let store = home.store();
        store.write(&Document::new(1, 2), None).unwrap();
        let latest = store.latest().unwrap().unwrap();
        assert_eq!(latest.doc.width, 4);
        assert_eq!(home.store().latest().unwrap().unwrap().doc.width, 3);
        store.clear().unwrap();
        assert!(newer.exists());
        store.remove(&latest.id).unwrap();
        assert!(!newer.exists());
        assert!(older.exists());
        assert_eq!(fs::read(&broken).unwrap(), b"corrupt");
        assert_eq!(store.latest().unwrap().unwrap().doc.width, 3);
    }

    #[test]
    fn never_follow_links_replace_external_files_or_unlink_changed_ids() {
        let home = Scratch::new();
        let store = home.store();
        let original = home.0.join("original.png");
        fs::write(&original, b"not ours").unwrap();
        fs::set_permissions(&original, fs::Permissions::from_mode(0o600)).unwrap();
        symlink(&original, home.dir().join(session_name().unwrap())).unwrap();
        fs::hard_link(&original, home.dir().join(session_name().unwrap())).unwrap();
        fs::write(home.dir().join("notes.rpr"), b"unrelated").unwrap();
        assert!(store.latest().unwrap().is_none());
        let dest = home.path(&store);
        symlink(&original, &dest).unwrap();
        assert!(store.write(&Document::new(3, 5), None).is_err());
        assert!(dest.is_symlink());
        let stale = home.crash(1);
        let candidate = store.latest().unwrap().unwrap();
        fs::rename(&stale, home.0.join("moved")).unwrap();
        symlink(&original, &stale).unwrap();
        assert!(store.remove(&candidate.id).is_err());
        assert!(stale.is_symlink());
        fs::remove_file(&stale).unwrap();
        fs::write(&stale, b"replacement").unwrap();
        fs::set_permissions(&stale, fs::Permissions::from_mode(0o600)).unwrap();
        assert!(store.remove(&candidate.id).is_err());
        assert_eq!(fs::read(&stale).unwrap(), b"replacement");
        assert_eq!(fs::read(&original).unwrap(), b"not ours");
    }

    #[test]
    fn reject_symlinked_or_nonprivate_folders_and_pin_open_directory() {
        let home = Scratch::new();
        let other = Scratch::new();
        assert!(RecoveryStore::at(Path::new("relative/path")).is_err());
        assert!(RecoveryStore::at(&home.0.join("../parent")).is_err());
        symlink(&other.0, home.0.join("rpaint")).unwrap();
        assert!(RecoveryStore::at(&home.0).is_err());
        assert_eq!(fs::read_dir(&other.0).unwrap().count(), 0);
        let app = home.0.join("rpaint");
        fs::remove_file(&app).unwrap();
        fs::create_dir(&app).unwrap();
        fs::set_permissions(&app, fs::Permissions::from_mode(0o777)).unwrap();
        assert!(RecoveryStore::at(&home.0).is_err());
        assert!(!home.dir().exists());
        fs::set_permissions(&app, fs::Permissions::from_mode(0o755)).unwrap();
        let store = home.store();
        let moved = home.0.join("renamed");
        fs::rename(home.dir(), &moved).unwrap();
        symlink(&other.0, home.dir()).unwrap();
        assert!(RecoveryStore::at(&home.0).is_err());
        store.write(&Document::new(1, 1), None).unwrap();
        assert!(moved.join(&store.0.name).exists());
        assert_eq!(fs::read_dir(&other.0).unwrap().count(), 0);
        store.clear().unwrap();
        fs::remove_file(home.dir()).unwrap();
        fs::rename(&moved, home.dir()).unwrap();
        fs::set_permissions(home.dir(), fs::Permissions::from_mode(0o755)).unwrap();
        assert!(RecoveryStore::at(&home.0).is_err());
    }
}
