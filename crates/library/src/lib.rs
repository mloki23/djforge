//! Read-only access to Mixed In Key's library, `MIKStore.db` (its key and energy for each song
//! it analysed).
//!
//! djforge only ever reads it, never takes a write lock, and keeps out of MIK's way: MIK may hold
//! the database open, so it is read from a copy ([`mik_songs`]). The database, its `-wal` and
//! `-journal` (when there are) are copied to a temporary folder as any reader opens them (sharing
//! reading, writing and deleting, taking no lock), read and deleted. The `-shm` index is left
//! behind: SQLite rebuilds it from the log, while a copied one could disagree with the copied log.
//! A copy taken while the files changed is taken again.
//!
//! The database is the caller's to name; [`default_mik_db`] is where MIK keeps it, for the app's
//! entry points only (tests build their own in a temporary folder).
//!
//! Paths are matched as [`path_key`] spells them. The same file reached two ways (a mapped drive
//! and its `\\server\share` path, a link) has two spellings.
#![deny(clippy::unwrap_used, clippy::expect_used, clippy::panic, clippy::unimplemented, clippy::todo, clippy::unreachable)]

use rusqlite::types::ValueRef;
use rusqlite::{Connection, ErrorCode, OpenFlags};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, SystemTime};

/// How long a read waits for a commit in progress before it reads a copy instead.
pub const BUSY_TIMEOUT: Duration = Duration::from_millis(750);
/// Copies taken before giving up when the files keep changing under it.
const COPY_TRIES: usize = 3;

/// Why the library couldn't be read.
#[derive(Debug, thiserror::Error, PartialEq, Eq)]
pub enum LibraryError {
    /// There is no database file at the path.
    #[error("no database at {0}")]
    Missing(String),
    /// It is there but couldn't be read (not a database, damaged, no access).
    #[error("the database at {path} couldn't be read: {why}")]
    Unreadable { path: String, why: String },
}

/// A song Mixed In Key analysed: its file, energy (1–10) and key (Camelot), when it has them.
#[derive(Debug, Clone, PartialEq)]
pub struct MikSong {
    pub file: String,
    pub energy: Option<i64>,
    pub camelot: Option<String>,
}

/// What a read gave, and whether it came from a copy of the database (it was busy).
#[derive(Debug, Clone, PartialEq)]
pub struct Read<T> {
    pub value: T,
    pub from_copy: bool,
}

/// What a database's files look like now: when this changes, what was read may be out of date.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Stamp {
    db: (u64, Option<SystemTime>),
    wal: Option<(u64, Option<SystemTime>)>,
    journal: Option<(u64, Option<SystemTime>)>,
}

/// The stamp of the database at `db`, `None` without one.
pub fn stamp_of(db: &Path) -> Option<Stamp> {
    let of = |p: &Path| std::fs::metadata(p).ok().filter(|m| m.is_file()).map(|m| (m.len(), m.modified().ok()));
    Some(Stamp { db: of(db)?, wal: of(&sidecar(db, "-wal")), journal: of(&sidecar(db, "-journal")) })
}

/// The songs Mixed In Key analysed, from its database `db` (`MIKStore.db`), read from a copy: MIK
/// may hold the file open. A key that isn't Camelot is left out.
pub fn mik_songs(db: &Path) -> Result<Read<Vec<MikSong>>, LibraryError> {
    let shown = db.display().to_string();
    if !std::fs::metadata(db).is_ok_and(|m| m.is_file()) {
        return Err(LibraryError::Missing(shown));
    }
    let query = |c: &Connection| -> rusqlite::Result<Vec<MikSong>> {
        let mut q = c.prepare("SELECT File, OverallEnergy, MainKey FROM Song WHERE IsAnalyzed = 1")?;
        let rows = q.query_map([], |r| {
            let camelot = text(r, 2).filter(|k| k.strip_suffix(['A', 'B']).is_some_and(|n| !n.is_empty() && n.bytes().all(|b| b.is_ascii_digit())));
            let energy = r.get_ref(1).ok().and_then(|v| match v {
                ValueRef::Integer(i) => Some(i),
                ValueRef::Real(x) if x.is_finite() => Some(x as i64),
                _ => None,
            });
            Ok(text(r, 0).map(|file| MikSong { file, energy: energy.filter(|e| *e > 0), camelot }))
        })?;
        rows.filter_map(|r| r.transpose()).collect()
    };
    read_copy(db, BUSY_TIMEOUT, false, &query).map_err(|why| LibraryError::Unreadable { path: shown, why })
}

/// The local date and time now, `YYYY-MM-DD HH:MM:SS`, as the system's time zone has it (read
/// through SQLite's own clock, so no time-zone code of ours); `None` if it can't be had.
pub fn local_now() -> Option<String> {
    let c = Connection::open_in_memory().ok()?;
    c.query_row("SELECT strftime('%Y-%m-%d %H:%M:%S', 'now', 'localtime')", [], |r| r.get::<_, String>(0)).ok()
}

/// Where Mixed In Key 10 keeps its library: `%LOCALAPPDATA%\Mixed In Key\Mixed In Key\10.0\
/// MIKStore.db`. Only the app's entry points call this.
pub fn default_mik_db() -> Result<PathBuf, String> {
    let base = std::env::var_os("LOCALAPPDATA").filter(|v| !v.is_empty()).map(PathBuf::from).ok_or("LOCALAPPDATA is not set")?;
    Ok(base.join("Mixed In Key").join("Mixed In Key").join("10.0").join("MIKStore.db"))
}

/// The key two spellings of one path share: on Windows separators become `\`, the `\\?\`
/// prefix goes and case is ignored, as the file system does;
/// elsewhere the path itself.
pub fn path_key(path: &str) -> String {
    if cfg!(windows) { plain_path(path).to_lowercase() } else { path.to_string() }
}

/// `path` without Windows' `\\?\` prefix and with `\` separators (on Windows).
fn plain_path(path: &str) -> String {
    if !cfg!(windows) {
        return path.to_string();
    }
    let p = path.replace('/', "\\");
    match p.strip_prefix(r"\\?\UNC\") {
        Some(rest) => format!(r"\\{rest}"),
        None => p.strip_prefix(r"\\?\").map_or(p.clone(), str::to_string),
    }
}

fn sidecar(db: &Path, suffix: &str) -> PathBuf {
    let mut s = db.as_os_str().to_os_string();
    s.push(suffix);
    PathBuf::from(s)
}

fn text(r: &rusqlite::Row, i: usize) -> Option<String> {
    match r.get_ref(i).ok()? {
        ValueRef::Text(t) => std::str::from_utf8(t).ok().map(str::trim).filter(|t| !t.is_empty()).map(str::to_string),
        _ => None,
    }
}

/// `f` inside one read transaction when `snapshot` (its queries see one state of the database),
/// else statement by statement.
fn run<T>(c: &Connection, snapshot: bool, f: &impl Fn(&Connection) -> rusqlite::Result<T>) -> rusqlite::Result<T> {
    if !snapshot {
        return f(c);
    }
    let tx = c.unchecked_transaction()?;
    let out = f(c);
    // Ends the read (nothing was written).
    drop(tx);
    out
}

/// Runs `f` on a copy of the database `db`: read-only, else (a log the copy must recover)
/// read-write, the copy being djforge's own.
fn read_copy<T>(db: &Path, busy: Duration, snapshot: bool, f: &impl Fn(&Connection) -> rusqlite::Result<T>) -> Result<Read<T>, String> {
    let mut last = String::from("the database kept changing while it was copied");
    for _ in 0..COPY_TRIES {
        let copy = Copy::of(db)?;
        if !copy.steady {
            continue;
        }
        let attempt = |c: rusqlite::Result<Connection>| {
            c.and_then(|c| {
                c.busy_timeout(busy)?;
                run(&c, snapshot, f)
            })
        };
        let result = match attempt(open_read_only(&copy.file, busy)) {
            Err(e) if wants_copy(&e) => attempt(Connection::open(&copy.file)),
            other => other,
        };
        match result {
            Ok(value) => return Ok(Read { value, from_copy: true }),
            Err(e) => last = format!("{e} (reading a copy, as the database was busy)"),
        }
    }
    Err(last)
}

/// A read-only connection: `file:<path>?mode=ro`.
fn open_read_only(db: &Path, busy: Duration) -> rusqlite::Result<Connection> {
    let flags = OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_NO_MUTEX;
    let c = match uri_of(db) {
        Some(uri) => Connection::open_with_flags(uri, flags | OpenFlags::SQLITE_OPEN_URI)?,
        // A network path (\\server\share) has no plain `file:` form: read-only by the flag.
        None => Connection::open_with_flags(db, flags)?,
    };
    c.busy_timeout(busy)?;
    Ok(c)
}

/// `file:` URI of `db` opening it read-only; `None` for a network path.
fn uri_of(db: &Path) -> Option<String> {
    let s = plain_path(&db.to_string_lossy());
    if s.starts_with(r"\\") || s.starts_with("//") {
        return None;
    }
    let s = s.replace('\\', "/");
    let mut out: Vec<u8> = if s.starts_with('/') { b"file://".to_vec() } else { b"file:///".to_vec() };
    for b in s.bytes() {
        match b {
            b'%' | b'?' | b'#' | b' ' | 0..=0x1F | 0x7F => out.extend(format!("%{b:02X}").bytes()),
            _ => out.push(b),
        }
    }
    out.extend(b"?mode=ro");
    String::from_utf8(out).ok()
}

/// Whether a read that failed so may work on a copy: the database is busy or locked, or its
/// log or journal needs a recovery a read-only connection can't do.
fn wants_copy(e: &rusqlite::Error) -> bool {
    matches!(e.sqlite_error_code(), Some(ErrorCode::DatabaseBusy | ErrorCode::DatabaseLocked | ErrorCode::CannotOpen | ErrorCode::ReadOnly))
}

static COPIES: AtomicU64 = AtomicU64::new(0);

/// A copy of a database and its log in a temporary folder, deleted on drop.
struct Copy {
    dir: PathBuf,
    file: PathBuf,
    /// The files didn't change while they were copied.
    steady: bool,
}

/// Copies `from` to `to`, opening `from` as any reader does (`File::open` shares reading,
/// writing and deleting on Windows and takes no lock), so its owner can go on writing.
fn copy_file(from: &Path, to: &Path) -> Result<(), String> {
    let err = |e: std::io::Error| format!("copying {}: {e}", from.display());
    let mut src = std::fs::File::open(from).map_err(err)?;
    let mut dst = std::fs::File::create(to).map_err(|e| format!("{}: {e}", to.display()))?;
    std::io::copy(&mut src, &mut dst).map_err(err)?;
    Ok(())
}

/// SQLite's file change counter (header bytes 24..28, big-endian): every commit in rollback
/// mode bumps it. `None` for a file too short to have a header (an empty database).
fn change_counter(db: &Path) -> Option<u32> {
    use std::io::{Read as _, Seek as _};
    let mut f = std::fs::File::open(db).ok()?;
    f.seek(std::io::SeekFrom::Start(24)).ok()?;
    let mut b = [0u8; 4];
    f.read_exact(&mut b).ok()?;
    Some(u32::from_be_bytes(b))
}

impl Copy {
    fn of(db: &Path) -> Result<Copy, String> {
        let n = COPIES.fetch_add(1, Ordering::Relaxed);
        let dir = std::env::temp_dir().join(format!("djforge-dbcopy-{}-{n}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).map_err(|e| format!("{}: {e}", dir.display()))?;
        let file = dir.join(db.file_name().unwrap_or(std::ffi::OsStr::new("copy.db")));
        let mut copy = Copy { dir, file, steady: false };
        let (before, counter) = (stamp_of(db), change_counter(db));
        copy_file(db, &copy.file)?;
        for suffix in ["-wal", "-journal"] {
            let from = sidecar(db, suffix);
            if std::fs::metadata(&from).is_ok_and(|m| m.is_file()) {
                copy_file(&from, &sidecar(&copy.file, suffix))?;
            }
        }
        // Steady: the files' sizes and times, and the change counter of the live file before and
        // after, all the copy's (a commit within one timestamp tick still shows).
        copy.steady = before.is_some() && stamp_of(db) == before && change_counter(db) == counter && change_counter(&copy.file) == counter;
        Ok(copy)
    }
}

impl Drop for Copy {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.dir);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A temporary folder, removed on drop.
    struct Scratch(PathBuf);

    impl Scratch {
        fn new(name: &str) -> Scratch {
            let dir = std::env::temp_dir().join(format!("djforge-library-{name}-{}", std::process::id()));
            let _ = std::fs::remove_dir_all(&dir);
            std::fs::create_dir_all(&dir).unwrap();
            Scratch(dir)
        }
    }

    impl Drop for Scratch {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    /// A database with a table and a row, as any SQLite writer leaves it.
    fn fixture(dir: &Path) -> PathBuf {
        let db = dir.join("store.db");
        let c = Connection::open(&db).unwrap();
        c.execute_batch("CREATE TABLE t (x INTEGER); INSERT INTO t VALUES (1);").unwrap();
        db
    }

    fn snapshot(db: &Path) -> (Vec<u8>, Option<SystemTime>) {
        (std::fs::read(db).unwrap(), std::fs::metadata(db).unwrap().modified().ok())
    }

    #[test]
    fn a_read_only_connection_cannot_write() {
        let dir = Scratch::new("ro");
        let db = fixture(&dir.0);
        let c = open_read_only(&db, BUSY_TIMEOUT).unwrap();
        let e = c.execute("DELETE FROM t", []).unwrap_err();
        assert_eq!(e.sqlite_error_code(), Some(ErrorCode::ReadOnly), "{e}");
    }

    #[test]
    fn a_copy_is_steady_only_when_the_change_counter_stood_still() {
        let dir = Scratch::new("counter");
        let db = fixture(&dir.0);
        let before = change_counter(&db).unwrap();
        let copy = Copy::of(&db).unwrap();
        assert!(copy.steady);
        assert_eq!(change_counter(&copy.file), Some(before));
        Connection::open(&db).unwrap().execute("DELETE FROM t", []).unwrap();
        assert_ne!(change_counter(&db), Some(before), "a commit bumps it");
        assert_eq!(change_counter(&dir.0.join("none.db")), None);
    }

    #[test]
    fn the_stamp_sees_a_journal_come_and_go() {
        let dir = Scratch::new("stamp");
        let db = fixture(&dir.0);
        let before = stamp_of(&db).unwrap();
        std::fs::write(sidecar(&db, "-journal"), b"x").unwrap();
        assert_ne!(stamp_of(&db), Some(before));
        std::fs::remove_file(sidecar(&db, "-journal")).unwrap();
        assert_eq!(stamp_of(&db), Some(before));
    }

    /// Mixed In Key's `Song` table.
    #[test]
    fn mixed_in_keys_songs_are_read_from_a_copy() {
        let dir = Scratch::new("mik");
        let db = dir.0.join("MIK.db");
        let c = Connection::open(&db).unwrap();
        c.execute_batch(
            "CREATE TABLE Song (File TEXT, OverallEnergy INTEGER, MainKey TEXT, MainKeyConfidence REAL, Tempo REAL, IsAnalyzed INTEGER);
             INSERT INTO Song VALUES ('C:\\Music\\One.mp3', 6, '8A', 0.9, 138.0, 1);
             INSERT INTO Song VALUES ('C:\\Music\\Two.mp3', 0, 'Am', 0.5, 140.0, 1);
             INSERT INTO Song VALUES ('C:\\Music\\Three.mp3', 7, '3B', 0.9, 140.0, 0);
             INSERT INTO Song VALUES (NULL, 7, '3B', 0.9, 140.0, 1);",
        )
        .unwrap();
        // MIK holds it open (a write transaction under way): the copy is read regardless.
        c.execute_batch("BEGIN IMMEDIATE; UPDATE Song SET OverallEnergy = 1;").unwrap();
        let before = snapshot(&db);
        let songs = mik_songs(&db).unwrap();
        assert!(songs.from_copy);
        assert_eq!(
            songs.value,
            [
                MikSong { file: r"C:\Music\One.mp3".into(), energy: Some(6), camelot: Some("8A".into()) },
                MikSong { file: r"C:\Music\Two.mp3".into(), energy: None, camelot: None },
            ]
        );
        assert_eq!(snapshot(&db), before);
        c.execute_batch("ROLLBACK").unwrap();
        assert!(matches!(mik_songs(&dir.0.join("none.db")), Err(LibraryError::Missing(_))));
    }

    #[test]
    fn the_uri_escapes_what_sqlite_would_read_as_its_own() {
        if cfg!(windows) {
            assert_eq!(uri_of(Path::new(r"C:\A b\x#1?%\é.db")).unwrap(), "file:///C:/A%20b/x%231%3F%25/é.db?mode=ro");
            assert_eq!(uri_of(Path::new(r"\\server\share\library.db")), None);
        } else {
            assert_eq!(uri_of(Path::new("/a b/x.db")).unwrap(), "file:///a%20b/x.db?mode=ro");
        }
        let dir = Scratch::new("odd name #1");
        let sub = dir.0.join("a b%20?");
        if std::fs::create_dir_all(&sub).is_ok() {
            let db = fixture(&sub);
            let c = open_read_only(&db, BUSY_TIMEOUT).unwrap();
            assert_eq!(c.query_row("SELECT x FROM t", [], |r| r.get::<_, i64>(0)).unwrap(), 1);
        }
    }

    #[test]
    fn paths_compare_as_the_file_system_does() {
        if cfg!(windows) {
            assert_eq!(path_key(r"\\?\C:\Music\A.mp3"), path_key("c:/music/a.MP3"));
            assert_eq!(plain_path(r"\\?\UNC\srv\s\a.mp3"), r"\\srv\s\a.mp3");
        } else {
            assert_ne!(path_key("/m/A.mp3"), path_key("/m/a.mp3"));
        }
    }
}
