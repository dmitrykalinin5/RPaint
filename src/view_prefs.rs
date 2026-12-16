//! Optional view preferences. They do not affect a drawing, its history or data.
use gtk::glib;
use std::fs::{self, OpenOptions};
use std::io::{self, Read, Write};
use std::os::unix::fs::OpenOptionsExt;
use std::path::Path;
use std::sync::atomic::{AtomicU64, Ordering};

const RIBBON: &str = "ribbon-view";

pub(super) fn ribbon_collapsed() -> bool {
    load(&glib::user_config_dir().join("rpaint")).unwrap_or(false)
}

pub(super) fn set_ribbon_collapsed(collapsed: bool) -> io::Result<()> {
    save(&glib::user_config_dir().join("rpaint"), collapsed)
}

fn load(dir: &Path) -> io::Result<bool> {
    let file = OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
        .open(dir.join(RIBBON))?;
    if !file.metadata()?.is_file() {
        return Err(io::ErrorKind::InvalidData.into());
    }
    let mut value = String::new();
    file.take(32).read_to_string(&mut value)?;
    match value.as_str() {
        "collapsed\n" => Ok(true),
        "expanded\n" => Ok(false),
        _ => Err(io::ErrorKind::InvalidData.into()),
    }
}

fn save(dir: &Path, collapsed: bool) -> io::Result<()> {
    static SERIAL: AtomicU64 = AtomicU64::new(0);
    fs::create_dir_all(dir)?;
    if !fs::symlink_metadata(dir)?.is_dir() {
        return Err(io::ErrorKind::PermissionDenied.into());
    }
    let out = dir.join(RIBBON);
    match fs::symlink_metadata(&out) {
        Ok(meta) if !meta.is_file() => return Err(io::ErrorKind::PermissionDenied.into()),
        Ok(_) => {}
        Err(e) if e.kind() == io::ErrorKind::NotFound => {}
        Err(e) => return Err(e),
    }
    let (temp, mut file) = loop {
        let n = SERIAL.fetch_add(1, Ordering::Relaxed);
        let temp = dir.join(format!(".ribbon-{}-{n}.tmp", std::process::id()));
        match OpenOptions::new()
            .write(true)
            .create_new(true)
            .mode(0o600)
            .open(&temp)
        {
            Ok(f) => break (temp, f),
            Err(e) if e.kind() == io::ErrorKind::AlreadyExists => continue,
            Err(e) => return Err(e),
        }
    };
    let result = file
        .write_all(if collapsed {
            b"collapsed\n"
        } else {
            b"expanded\n"
        })
        .and_then(|_| fs::rename(&temp, &out));
    if result.is_err() {
        let _ = fs::remove_file(temp);
    }
    result
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::fs::{PermissionsExt, symlink};
    use std::time::{SystemTime, UNIX_EPOCH};

    #[test]
    fn ribbon_choice_round_trips_without_overwriting_other_settings() {
        let base = std::env::temp_dir().join(format!(
            "rpaint-view-{}-{}",
            std::process::id(),
            SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        let dir = base.join("rpaint");
        assert!(load(&dir).is_err());
        save(&dir, true).unwrap();
        assert!(load(&dir).unwrap());
        assert_eq!(
            fs::metadata(dir.join(RIBBON)).unwrap().permissions().mode() & 0o777,
            0o600
        );
        let other = dir.join("theme");
        fs::write(&other, "dark\n").unwrap();
        save(&dir, false).unwrap();
        assert!(!load(&dir).unwrap());
        assert_eq!(fs::read(&other).unwrap(), b"dark\n");
        fs::write(dir.join(RIBBON), b"wrong\n").unwrap();
        assert!(load(&dir).is_err());
        fs::remove_file(dir.join(RIBBON)).unwrap();
        symlink(&other, dir.join(RIBBON)).unwrap();
        assert!(load(&dir).is_err() && save(&dir, true).is_err());
        assert_eq!(fs::read(&other).unwrap(), b"dark\n");
        fs::remove_dir_all(&base).unwrap();
    }
}
