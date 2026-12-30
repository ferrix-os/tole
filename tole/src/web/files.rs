//! A program's `FileDialog` as the browser's own chooser. The viewer's
//! files are on the viewer's machine: one to open is sent here and the
//! program is given where it was put; one to save is written here by the
//! program and sent there.
//!
//! What was sent is kept, for a program may remember the path (the lode
//! viewer does, of a machine's key), readable by its user alone, in
//! `~/.local/state/tole-web/PROGRAM/`; the same file sent again is the
//! same file there. What was saved is kept while the program runs.

use std::hash::Hasher as _;
use std::io::{Read, Write as _};
use std::os::unix::fs::{DirBuilderExt as _, OpenOptionsExt as _};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Weak};
use std::time::Duration;

use super::{Input, Shared, lock};
use crate::files::{Pattern, classify};

/// The largest file taken.
pub(super) const FILE_MAX: u64 = 256 << 20;

/// A file asked for, as the server's threads know it.
#[derive(Clone, Debug)]
pub(super) struct Asking {
    /// Which question it is.
    pub(super) number: u64,
    /// The pattern it must match.
    pub(super) accept: String,
}

/// A file the program saves, for a viewer to fetch.
#[derive(Clone, Debug)]
pub(super) struct Saved {
    /// Where it is.
    pub(super) path: PathBuf,
    /// What it is called.
    pub(super) name: String,
}

/// Where files are put.
#[derive(Debug)]
pub(super) struct Places {
    /// What was sent.
    pub(super) sent: PathBuf,
    /// What is saved: gone with the program.
    pub(super) saved: PathBuf,
}

impl Places {
    /// The places of the program `app_id`; `run` is this run's own word.
    pub(super) fn of(app_id: &str, run: &str) -> Self {
        let app: String = app_id
            .chars()
            .filter(|c| c.is_ascii_alphanumeric() || matches!(c, '-' | '_' | '.'))
            .collect();
        let app = match app.trim_matches('.') {
            "" => "program",
            app => app,
        };
        let state = std::env::var_os("XDG_STATE_HOME")
            .map(PathBuf::from)
            .filter(|at| at.is_absolute())
            .unwrap_or_else(|| crate::files::home().join(".local/state"));
        Places {
            sent: state.join("tole-web").join(app),
            saved: std::env::temp_dir().join(format!("tole-web-{run}")),
        }
    }
}

/// Make the folder `at`, its user's alone.
fn folder(at: &Path) -> std::io::Result<()> {
    std::fs::DirBuilder::new()
        .recursive(true)
        .mode(0o700)
        .create(at)
}

/// `name` as one plain file name.
fn plain_name(name: &str) -> String {
    let last = name.rsplit(['/', '\\']).next().unwrap_or("");
    let mut plain: String = last.chars().filter(|c| !c.is_control()).collect();
    while plain.len() > 200 {
        let _ = plain.pop();
    }
    match plain.trim() {
        "" | "." | ".." => "file".to_owned(),
        plain => plain.to_owned(),
    }
}

/// What a file browser's `accept` is for `pattern`: empty, for any file,
/// where a browser could not tell. The program's own rule is held to what
/// comes either way.
pub(super) fn browser_accept(pattern: &str) -> String {
    let mut out = Vec::new();
    for part in pattern.split(['|', ',']).map(str::trim) {
        out.push(match part {
            "[image]" => "image/*".to_owned(),
            "[video]" => "video/*".to_owned(),
            "[audio]" => "audio/*".to_owned(),
            _ => match part.strip_prefix("*.") {
                Some(ext) if !ext.is_empty() && ext.chars().all(char::is_alphanumeric) => {
                    format!(".{ext}")
                }
                _ => return String::new(),
            },
        });
    }
    out.join(",")
}

/// Take a file called `name`, `length` long, from `body`, into `sent`:
/// where it is, or why it is not taken, for whoever sent it.
pub(super) fn receive(
    sent: &Path,
    name: &str,
    accept: &str,
    length: u64,
    body: impl Read,
) -> std::io::Result<Result<PathBuf, String>> {
    let name = plain_name(name);
    folder(sent)?;
    // By its own name from the start: its kind is told by that and by what
    // is in it.
    let coming = sent.join(format!(".coming-{}", super::random_word()?));
    folder(&coming)?;
    let taken = (|| {
        let part = coming.join(&name);
        let mut file = std::fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .mode(0o600)
            .open(&part)?;
        let mut hash = std::hash::DefaultHasher::new();
        let mut body = body.take(length);
        let mut bytes = vec![0_u8; 64 << 10];
        let mut got = 0_u64;
        loop {
            let read = body.read(&mut bytes)?;
            let Some(read) = bytes.get(..read).filter(|read| !read.is_empty()) else {
                break;
            };
            file.write_all(read)?;
            hash.write(read);
            got += read.len() as u64;
        }
        if got != length {
            return Err(std::io::ErrorKind::UnexpectedEof.into());
        }
        drop(file);
        let kind = classify(&part, &name, false, length);
        match Pattern::parse(accept) {
            Ok(pattern) if !pattern.matches(&name, kind) => {
                return Ok(Err(format!("{name} is not an accepted file type.")));
            }
            _ => {}
        }
        // The same content has the same place, however often it is sent.
        let place = sent.join(format!("{:016x}-{length:x}", hash.finish()));
        folder(&place)?;
        let path = place.join(&name);
        std::fs::rename(&part, &path)?;
        Ok(Ok(path))
    })();
    let _ = std::fs::remove_dir_all(&coming);
    taken
}

/// Where the program is to write the file it saves as `name`, and tell
/// `viewer` each time it has.
pub(super) fn save(shared: &Arc<Shared>, viewer: u64, name: &str) -> std::io::Result<PathBuf> {
    let name = plain_name(name);
    let word = super::random_word()?;
    let place = shared.places.saved.join(&word);
    folder(&place)?;
    let path = place.join(&name);
    let id = u64::from_str_radix(word.get(..16).unwrap_or("0"), 16).unwrap_or(0);
    let _ = lock(&shared.saved).insert(
        id,
        Saved {
            path: path.clone(),
            name: name.clone(),
        },
    );
    let (at, weak) = (path.clone(), Arc::downgrade(shared));
    let _ = std::thread::Builder::new()
        .name("tole-save".to_owned())
        .spawn(move || watch(&at, &weak, &|| Input::Saved(viewer, id, name.clone())))?;
    Ok(path)
}

/// Say `written` each time the file at `path` was written and left alone
/// for a moment, for as long as the window is there. A program is not
/// asked when it is done, and may write the same file again.
fn watch(path: &Path, shared: &Weak<Shared>, written: &dyn Fn() -> Input) {
    let state = || {
        let meta = std::fs::metadata(path).ok()?;
        Some((meta.len(), meta.modified().ok()?))
    };
    let (mut told, mut before) = (None, None);
    loop {
        std::thread::sleep(Duration::from_millis(400));
        let now = state();
        if now.is_some() && now == before && now != told {
            told = now;
            let Some(shared) = shared.upgrade() else {
                return;
            };
            let _ = shared.tell(written());
        }
        before = now;
        if shared.strong_count() == 0 {
            return;
        }
    }
}

/// `text` with every `%XX` read.
pub(super) fn unescape(text: &str) -> String {
    let mut out = Vec::new();
    let mut bytes = text.bytes();
    while let Some(byte) = bytes.next() {
        if byte != b'%' {
            out.push(byte);
            continue;
        }
        let digits =
            [bytes.next(), bytes.next()].map(|b| b.and_then(|b| char::from(b).to_digit(16)));
        if let [Some(high), Some(low)] = digits {
            out.push((high * 16 + low) as u8);
        }
    }
    String::from_utf8_lossy(&out).into_owned()
}

/// `text` with everything but letters, digits, `.`, `-` and `_` as `%XX`.
pub(super) fn escape(text: &str) -> String {
    use std::fmt::Write as _;
    text.bytes().fold(String::new(), |mut out, byte| {
        if byte.is_ascii_alphanumeric() || matches!(byte, b'.' | b'-' | b'_') {
            out.push(char::from(byte));
        } else {
            let _ = write!(out, "%{byte:02X}");
        }
        out
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_name_stays_in_its_folder() {
        assert_eq!(plain_name("../../etc/passwd"), "passwd");
        assert_eq!(plain_name("C:\\keys\\id_ed25519"), "id_ed25519");
        assert_eq!(plain_name("a\n\0b"), "ab");
        for empty in ["", "..", ".", "a/", " "] {
            assert_eq!(plain_name(empty), "file");
        }
        assert!(plain_name(&"é".repeat(300)).len() <= 200);
        assert_eq!(unescape(&escape("né w%2F.txt")), "né w%2F.txt");
        assert_eq!(unescape("a%2"), "a");
        assert_eq!(
            Places::of("../..", "x").sent.file_name().unwrap(),
            "program"
        );
    }

    #[test]
    fn a_browser_is_told_what_it_can_tell() {
        assert_eq!(browser_accept("*.png | *.jpg"), ".png,.jpg");
        assert_eq!(browser_accept("[image]"), "image/*");
        assert_eq!(browser_accept("[private]"), "");
        assert_eq!(browser_accept("*.png | my*.g"), "");
        assert_eq!(browser_accept(""), "");
    }

    #[test]
    fn a_file_is_held_to_what_was_asked_for_and_kept_to_its_user() {
        use std::os::unix::fs::PermissionsExt as _;
        let at = std::env::temp_dir().join(format!("tole-web-test-{}", std::process::id()));
        let key: &[u8] = b"-----BEGIN OPENSSH PRIVATE KEY-----\nnot one\n";
        let send = |name: &str, bytes: &[u8], accept: &str, length: usize| {
            receive(&at, name, accept, length as u64, bytes)
        };
        let path = send("id", key, "[private]", key.len()).unwrap().unwrap();
        assert_eq!(std::fs::read(&path).unwrap(), key);
        let mode = |at: &Path| std::fs::metadata(at).unwrap().permissions().mode() & 0o777;
        assert_eq!((mode(&path), mode(path.parent().unwrap())), (0o600, 0o700));
        let again = send("id", key, "[private]", key.len()).unwrap().unwrap();
        assert_eq!(again, path);
        assert!(send("notes.txt", b"hi", "[private]", 2).unwrap().is_err());
        // Cut off on its way: nothing is left of it.
        assert!(send("id", key, "", key.len() + 1).is_err());
        assert_eq!(std::fs::read_dir(&at).unwrap().count(), 1);
        std::fs::remove_dir_all(&at).unwrap();
    }
}
