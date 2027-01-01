use crate::board;
use crate::error::{Result, SeatError};
use serde::{Deserialize, Serialize};
use std::fs::{File, OpenOptions};
use std::io::Write;
use std::os::unix::fs::OpenOptionsExt;
use std::os::unix::io::AsRawFd;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, Instant};

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct Meta {
    pub harness: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub model: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub last_seen: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub last_drained: Option<String>,
    /// The absolute working directory `up` starts the command in.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cwd: Option<String>,
    /// The argv `up` starts. Omitted or empty means the seat is mail-only.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cmd: Option<Vec<String>>,
    /// How long the dispatcher lets this seat's pane stand with nothing
    /// to do before sleeping it (`--idle-after`). Omitted means never.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub idle_after: Option<String>,
    /// How long mail may sit owed to this seat before the mail
    /// watchdog reports it (`--mail-limit`, the same grammar as
    /// `--idle-after`). Omitted means the watchdog's default.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub mail_limit: Option<String>,
}

/// Parse an `--idle-after` duration: one integer followed by exactly
/// one unit — `s`, `m`, or `h` (e.g. `30m`, `2h`). Anything else,
/// including a value whose seconds do not fit, is refused by
/// `register` and means "never sleep" wherever it is read.
pub fn parse_idle_after(raw: &str) -> Option<Duration> {
    let unit = raw.chars().last()?;
    let per_sec: u64 = match unit {
        's' => 1,
        'm' => 60,
        'h' => 60 * 60,
        _ => return None,
    };
    let n: u64 = raw[..raw.len() - 1].parse().ok()?;
    Some(Duration::from_secs(n.checked_mul(per_sec)?))
}

pub const SUBDIRS: [&str; 3] = ["inbox", "draining", "archive"];

pub fn seat_dir(root: &Path, name: &str) -> PathBuf {
    board::seats_dir(root).join(name)
}

pub fn meta_path(dir: &Path) -> PathBuf {
    dir.join("meta.json")
}

pub fn token_path(dir: &Path) -> PathBuf {
    dir.join("token")
}

/// The drain lock file: `<seat>/lock`. One exclusive holder per seat for
/// the whole of a drain or a dispatcher's message batch.
pub fn lock_path(dir: &Path) -> PathBuf {
    dir.join("lock")
}

/// The metadata lock file: `<seat>/meta.lock`, held around each
/// read-modify-write of meta.json. A holder of the drain lock may take
/// the metadata lock, never the reverse, so `send` and `register` never
/// wait on a drain.
pub fn meta_lock_path(dir: &Path) -> PathBuf {
    dir.join("meta.lock")
}

/// The dispatcher's board lock file: `<root>/dispatch.lock`, held for
/// the whole life of `seat dispatch`, so two scanners never interleave
/// over one board.
pub fn dispatch_lock_path(root: &Path) -> PathBuf {
    root.join("dispatch.lock")
}

/// How long a second drain waits for the seat lock before giving up
/// with the named SeatBusy error.
pub const LOCK_WAIT: Duration = Duration::from_secs(30);
/// Poll cadence between non-blocking flock attempts.
const LOCK_POLL: Duration = Duration::from_millis(20);

/// How long `Flock::take` waits for another holder.
enum Wait {
    Never,
    For(Duration),
    Forever,
}

/// An exclusive `flock`, held for the guard's lifetime. Closing the
/// file releases it, and the file is opened close-on-exec, so spawned
/// children never hold it.
#[derive(Debug)]
pub struct Flock {
    _file: File,
}

impl Flock {
    /// `None` when another holder kept the lock past `wait`.
    fn take(path: &Path, wait: Wait) -> Result<Option<Self>> {
        let file = OpenOptions::new()
            .write(true)
            .create(true)
            .truncate(false)
            .mode(0o600)
            .open(path)?;
        let op = match wait {
            Wait::Forever => libc::LOCK_EX,
            _ => libc::LOCK_EX | libc::LOCK_NB,
        };
        let deadline = match wait {
            Wait::For(d) => Some(Instant::now() + d),
            _ => None,
        };
        loop {
            if unsafe { libc::flock(file.as_raw_fd(), op) } == 0 {
                return Ok(Some(Flock { _file: file }));
            }
            let e = std::io::Error::last_os_error();
            match e.raw_os_error() {
                Some(libc::EINTR) => continue,
                // On Linux EWOULDBLOCK == EAGAIN.
                Some(libc::EWOULDBLOCK) => {}
                _ => return Err(SeatError::Io(e)),
            }
            match deadline {
                Some(at) if Instant::now() < at => std::thread::sleep(LOCK_POLL),
                _ => return Ok(None),
            }
        }
    }

    /// The seat's drain lock, waiting up to LOCK_WAIT (30s).
    pub fn seat(dir: &Path, seat_name: &str) -> Result<Self> {
        Self::seat_within(dir, seat_name, LOCK_WAIT)
    }

    /// The drain lock with a caller-supplied bound (tests use a short
    /// one; the error wording always names the production 30s).
    pub fn seat_within(dir: &Path, seat_name: &str, timeout: Duration) -> Result<Self> {
        Self::take(&lock_path(dir), Wait::For(timeout))?
            .ok_or_else(|| SeatError::SeatBusy(seat_name.to_string()))
    }

    /// The board's dispatch lock, never waiting: any other holder means
    /// another dispatcher is running this board.
    pub fn dispatch(root: &Path) -> Result<Self> {
        Self::take(&dispatch_lock_path(root), Wait::Never)?
            .ok_or_else(|| SeatError::DispatchBusy(dispatch_lock_path(root)))
    }

    /// The metadata lock, blocking until acquired.
    fn meta(dir: &Path) -> Result<Self> {
        Self::take(&meta_lock_path(dir), Wait::Forever)?
            .ok_or_else(|| SeatError::Io(std::io::ErrorKind::WouldBlock.into()))
    }

    /// Does some other holder hold the seat's drain lock right now?
    #[cfg(test)]
    pub fn seat_is_held(dir: &Path) -> bool {
        matches!(Self::take(&lock_path(dir), Wait::Never), Ok(None))
    }
}

/// The file in a seat's directory that closes its mailbox: what it says
/// is printed to whoever mails the seat (`mail NAME instead`).
pub(crate) const CLOSED_FILE: &str = "closed";

/// Refuse a send to a seat whose mailbox is closed: nobody reads it, so
/// "sent" would be false.
pub(crate) fn refuse_closed(root: &Path, name: &str) -> Result<()> {
    match std::fs::read_to_string(seat_dir(root, name).join(CLOSED_FILE)) {
        Ok(says) => Err(SeatError::Closed {
            seat: name.to_string(),
            instead: says.split_whitespace().collect::<Vec<_>>().join(" "),
        }),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(()),
        Err(e) => Err(e.into()),
    }
}

/// rfc3339 "now" for meta timestamps (last_seen, last_drained).
pub fn now_ts() -> String {
    chrono::Utc::now().to_rfc3339()
}

/// Create the seat layout:
/// `seats/<name>/{meta.json, token, inbox/, draining/, archive/}`.
/// (meta.json and token are created by register; directories here.)
pub fn create(root: &Path, name: &str) -> Result<PathBuf> {
    let dir = seat_dir(root, name);
    for sub in SUBDIRS {
        std::fs::create_dir_all(dir.join(sub))?;
    }
    Ok(dir)
}

static TMP_COUNTER: AtomicU64 = AtomicU64::new(0);

/// Atomic private write, the board's one shape: a fresh temp file (mode
/// 0600, O_CREAT|O_EXCL) in the same directory, fsync, rename over the
/// target, then fsync the directory so the rename itself is durable. A
/// reader never sees a half-written file and no scratch file is left.
pub(crate) fn atomic_write_private(path: &Path, bytes: &[u8]) -> Result<()> {
    let dir = path.parent().unwrap_or(Path::new("."));
    let n = TMP_COUNTER.fetch_add(1, Ordering::Relaxed);
    let tmp = dir.join(format!(
        ".{}.{}-{n}.tmp",
        path.file_name().unwrap_or_default().to_string_lossy(),
        std::process::id()
    ));
    let write = (|| -> Result<()> {
        let mut f = OpenOptions::new()
            .write(true)
            .create_new(true)
            .mode(0o600)
            .open(&tmp)?;
        f.write_all(bytes)?;
        f.sync_all()?;
        Ok(())
    })();
    if let Err(e) = write {
        let _ = std::fs::remove_file(&tmp);
        return Err(e);
    }
    if let Err(e) = std::fs::rename(&tmp, path) {
        let _ = std::fs::remove_file(&tmp);
        return Err(e.into());
    }
    File::open(dir)?.sync_all()?;
    Ok(())
}

/// Atomic private write of serialized JSON (see
/// `atomic_write_private`): the caller's serialization — pretty or
/// compact, each file's own choice — plus exactly one trailing
/// newline. Every JSON state file on the board goes through here:
/// `write_meta` and `dstate::store_state` pretty, `alarm::store` and
/// `webhook::save_id_list` compact.
pub(crate) fn atomic_write_json(path: &Path, mut json: String) -> Result<()> {
    json.push('\n');
    atomic_write_private(path, json.as_bytes())
}

/// The read side of `atomic_write_json`: the file parsed as `T`, or
/// None when it is missing, unreadable or does not parse. Each caller
/// keeps its own ending — a default, an `Option`, or its own check of
/// what parsed (`webhook::id_list`'s ids, `Bindings::load`'s schema).
pub(crate) fn read_json<T: serde::de::DeserializeOwned>(path: &Path) -> Option<T> {
    let raw = std::fs::read_to_string(path).ok()?;
    serde_json::from_str(&raw).ok()
}

/// Write meta.json atomically. This takes no lock; the locked
/// read-modify-write is `update_meta`.
pub fn write_meta(dir: &Path, meta: &Meta) -> Result<()> {
    atomic_write_json(&meta_path(dir), serde_json::to_string_pretty(meta)?)
}

/// Read-modify-write meta.json under the per-seat metadata lock. Every
/// verb that changes an existing meta.json goes through here, so
/// overlapping changes to different fields both survive.
pub fn update_meta<F>(dir: &Path, change: F) -> Result<Meta>
where
    F: FnOnce(&mut Meta),
{
    let _guard = Flock::meta(dir)?;
    let mut meta = read_meta(dir)?;
    change(&mut meta);
    write_meta(dir, &meta)?;
    Ok(meta)
}

/// Read meta.json. Corrupt JSON is the named CorruptMeta error — never
/// a panic, never a ghost seat.
pub fn read_meta(dir: &Path) -> Result<Meta> {
    let raw = std::fs::read_to_string(meta_path(dir)).map_err(|e| {
        if e.kind() == std::io::ErrorKind::NotFound {
            SeatError::GhostSeat(
                dir.file_name()
                    .map(|s| s.to_string_lossy().to_string())
                    .unwrap_or_default(),
            )
        } else {
            SeatError::Io(e)
        }
    })?;
    serde_json::from_str(&raw).map_err(|source| SeatError::CorruptMeta {
        path: meta_path(dir),
        source,
    })
}

/// Read the meta.json of the seat named `name` under `root`. A missing
/// meta.json becomes the named UnknownSeat error — the name a caller
/// handed in, not the storage-level GhostSeat — while corrupt meta and
/// io errors pass through unchanged.
pub fn read_meta_named(root: &Path, name: &str) -> Result<Meta> {
    read_meta(&seat_dir(root, name)).map_err(|e| match e {
        SeatError::GhostSeat(_) => SeatError::UnknownSeat(name.to_string()),
        other => other,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::board;
    use crate::testutil::{temp_board, temp_root};
    use std::os::unix::fs::PermissionsExt;

    #[test]
    fn create_builds_layout() {
        let root = temp_board("seat-create");
        let dir = create(&root, "alpha").unwrap();
        assert_eq!(dir, root.join("seats").join("alpha"));
        for sub in SUBDIRS {
            assert!(dir.join(sub).is_dir(), "missing {sub}");
        }
    }

    /// The seat paths never carry a second spelling of the layout:
    /// `seats/` comes from `board::seats_dir`, and the inbox token
    /// from the seat helpers.
    #[test]
    fn seat_paths_route_through_the_board_spelling() {
        let root = temp_root("seat-paths");
        assert_eq!(
            seat_dir(&root, "alpha"),
            board::seats_dir(&root).join("alpha")
        );
        assert_eq!(
            token_path(&seat_dir(&root, "inbox")),
            root.join("seats").join("inbox").join("token")
        );
    }

    /// `read_json` is the file parsed, or None: a missing file, a
    /// directory in its place, and bytes that do not parse as `T` all
    /// read as None, never an error.
    #[test]
    fn read_json_is_the_parsed_file_or_none() {
        let root = temp_root("seat-read-json");
        let path = root.join("ids.json");
        assert_eq!(read_json::<Vec<String>>(&path), None);
        atomic_write_json(&path, r#"["a","b"]"#.into()).unwrap();
        assert_eq!(
            read_json::<Vec<String>>(&path),
            Some(vec!["a".to_string(), "b".to_string()])
        );
        std::fs::write(&path, "{not json").unwrap();
        assert_eq!(read_json::<Vec<String>>(&path), None);
        std::fs::write(&path, r#"{"a":1}"#).unwrap();
        assert_eq!(read_json::<Vec<String>>(&path), None);
        assert_eq!(read_json::<Vec<String>>(&root), None);
    }

    #[test]
    fn old_keys_are_ignored_on_read_and_never_written() {
        let root = temp_board("seat-meta");
        let dir = create(&root, "alpha").unwrap();
        // Keys this struct no longer has, such as the retired
        // `lifecycle` and `session`, parse and are dropped on the next
        // write.
        std::fs::write(
            meta_path(&dir),
            "{\"harness\":\"h\",\"lifecycle\":\"poller\",\"session\":\"s\"}",
        )
        .unwrap();
        let meta = read_meta(&dir).unwrap();
        assert_eq!(meta.harness, "h");
        write_meta(&dir, &meta).unwrap();
        let mode = std::fs::metadata(meta_path(&dir))
            .unwrap()
            .permissions()
            .mode();
        assert_eq!(mode & 0o777, 0o600);
        let raw = std::fs::read_to_string(meta_path(&dir)).unwrap();
        assert!(!raw.contains("lifecycle"), "raw meta: {raw}");
        assert!(!raw.contains("session"), "raw meta: {raw}");
    }

    #[test]
    fn write_meta_pins_the_full_file_bytes() {
        let root = temp_board("seat-meta-bytes");
        let dir = create(&root, "alpha").unwrap();
        write_meta(
            &dir,
            &Meta {
                harness: "h".into(),
                model: Some("m".into()),
                last_seen: Some("t0".into()),
                last_drained: Some("t1".into()),
                cwd: Some("/w".into()),
                cmd: Some(vec!["/bin/sleep".into(), "9".into()]),
                idle_after: Some("30m".into()),
                mail_limit: Some("90m".into()),
            },
        )
        .unwrap();
        assert_eq!(
            std::fs::read_to_string(meta_path(&dir)).unwrap(),
            concat!(
                "{\n",
                "  \"harness\": \"h\",\n",
                "  \"model\": \"m\",\n",
                "  \"last_seen\": \"t0\",\n",
                "  \"last_drained\": \"t1\",\n",
                "  \"cwd\": \"/w\",\n",
                "  \"cmd\": [\n",
                "    \"/bin/sleep\",\n",
                "    \"9\"\n",
                "  ],\n",
                "  \"idle_after\": \"30m\",\n",
                "  \"mail_limit\": \"90m\"\n",
                "}\n",
            ),
            "pretty JSON, every field in order, exactly one trailing newline"
        );
    }

    /// A meta written before `mail_limit` existed keeps its bytes: a
    /// meta without the field neither gains it on read nor needs it
    /// to parse, and a rewrite that still omits it changes nothing.
    #[test]
    fn meta_without_mail_limit_keeps_its_bytes() {
        let root = temp_board("seat-meta-no-limit");
        let dir = create(&root, "alpha").unwrap();
        let old = concat!(
            "{\n",
            "  \"harness\": \"h\",\n",
            "  \"idle_after\": \"30m\"\n",
            "}\n",
        );
        std::fs::write(meta_path(&dir), old).unwrap();
        let meta = read_meta(&dir).unwrap();
        assert_eq!(meta.mail_limit, None);
        assert_eq!(meta.idle_after.as_deref(), Some("30m"));
        write_meta(&dir, &meta).unwrap();
        assert_eq!(std::fs::read_to_string(meta_path(&dir)).unwrap(), old);
    }

    #[test]
    fn meta_launch_fields_round_trip_and_stay_absent() {
        let root = temp_board("seat-launch-meta");
        let dir = create(&root, "alpha").unwrap();
        // Absent launch fields are omitted from the file, and a meta
        // written without them parses unchanged.
        let old = Meta {
            harness: "h".into(),
            ..Default::default()
        };
        write_meta(&dir, &old).unwrap();
        let raw = std::fs::read_to_string(meta_path(&dir)).unwrap();
        assert!(!raw.contains("\"cwd\""), "cwd omitted: {raw}");
        assert!(!raw.contains("\"cmd\""), "cmd omitted: {raw}");
        let back = read_meta(&dir).unwrap();
        assert_eq!(back.cwd, None);
        assert_eq!(back.cmd, None);

        let launched = Meta {
            cwd: Some(root.display().to_string()),
            cmd: Some(vec!["/bin/sh".into(), "-c".into(), "sleep 30".into()]),
            ..old
        };
        write_meta(&dir, &launched).unwrap();
        let back = read_meta(&dir).unwrap();
        assert_eq!(
            back.cwd.as_deref(),
            Some(root.display().to_string().as_str())
        );
        assert_eq!(
            back.cmd.as_deref(),
            Some(
                &[
                    "/bin/sh".to_string(),
                    "-c".to_string(),
                    "sleep 30".to_string()
                ][..]
            )
        );
    }

    #[test]
    fn corrupt_meta_is_named_error_no_ghost() {
        let root = temp_board("seat-corrupt");
        let dir = create(&root, "alpha").unwrap();
        std::fs::write(meta_path(&dir), "{ nope").unwrap();
        assert!(matches!(
            read_meta(&dir),
            Err(SeatError::CorruptMeta { .. })
        ));
        // A wrong type for a known field is corrupt too.
        std::fs::write(meta_path(&dir), "{\"harness\":7}").unwrap();
        assert!(matches!(
            read_meta(&dir),
            Err(SeatError::CorruptMeta { .. })
        ));
        // Missing meta → ghost seat.
        let dir2 = create(&root, "beta").unwrap();
        assert!(matches!(read_meta(&dir2), Err(SeatError::GhostSeat(_))));
    }

    fn locked_root(tag: &str) -> (std::path::PathBuf, std::path::PathBuf) {
        let root = temp_board(tag);
        let dir = create(&root, "alpha").unwrap();
        write_meta(
            &dir,
            &Meta {
                harness: "sb".into(),
                ..Default::default()
            },
        )
        .unwrap();
        (root, dir)
    }

    #[test]
    fn second_lock_holder_gives_up_with_the_named_error() {
        let (_root, dir) = locked_root("seat-lock-busy");
        let _held = Flock::seat(&dir, "alpha").unwrap();
        assert!(Flock::seat_is_held(&dir));
        let started = std::time::Instant::now();
        let err =
            Flock::seat_within(&dir, "alpha", std::time::Duration::from_millis(120)).unwrap_err();
        assert!(started.elapsed() >= std::time::Duration::from_millis(100));
        assert_eq!(
            err.to_string(),
            "seat 'alpha' is busy: another read holds its lock (gave up after 30s)",
            "{err}"
        );
        assert!(matches!(err, SeatError::SeatBusy(_)));
    }

    #[test]
    fn update_meta_applies_changes_and_survives_overlap() {
        let (_root, dir) = locked_root("seat-update-meta");
        let dir2 = dir.clone();
        let dir3 = dir.clone();
        let a = std::thread::spawn(move || {
            for i in 0..100usize {
                update_meta(&dir2, |m| m.model = Some(format!("m{i}"))).unwrap();
            }
        });
        let b = std::thread::spawn(move || {
            for _ in 0..100usize {
                update_meta(&dir3, |m| m.last_seen = Some(now_ts())).unwrap();
            }
        });
        a.join().unwrap();
        b.join().unwrap();
        let meta = read_meta(&dir).unwrap();
        assert!(meta.model.is_some(), "model updates survived");
        assert!(meta.last_seen.is_some(), "last_seen updates survived");
    }

    /// Concurrent readers never see a truncated or partial meta.json
    /// while update_meta writes; and the lock order holds — a metadata
    /// update never waits on the drain lock.
    #[test]
    fn readers_never_see_partial_meta_and_meta_never_waits_on_drain_lock() {
        let (_root, dir) = locked_root("seat-meta-readers");
        let stop = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
        let mut handles = Vec::new();
        for _ in 0..2u8 {
            let dir2 = dir.clone();
            let stop2 = std::sync::Arc::clone(&stop);
            handles.push(std::thread::spawn(move || {
                let mut reads = 0usize;
                while !stop2.load(std::sync::atomic::Ordering::SeqCst) {
                    let meta = read_meta(&dir2).expect("parse");
                    assert_eq!(meta.harness, "sb");
                    reads += 1;
                }
                assert!(reads > 0, "reader made no reads");
            }));
        }
        // A held drain lock must not block metadata updates: send and
        // register never wait on a drain. The bound only guards against
        // a deadlock (each update fsyncs; slow is fine, stuck is not).
        let _drain_lock = Flock::seat(&dir, "alpha").unwrap();
        let started = std::time::Instant::now();
        for i in 0..50usize {
            update_meta(&dir, |m| m.last_seen = Some(format!("ts{i}"))).unwrap();
            update_meta(&dir, |m| m.model = Some(format!("m{i}"))).unwrap();
        }
        assert!(
            started.elapsed() < std::time::Duration::from_secs(30),
            "update_meta blocked on the drain lock"
        );
        stop.store(true, std::sync::atomic::Ordering::SeqCst);
        for h in handles {
            h.join().unwrap();
        }
        // No tmp scratch lingers in the seat directory.
        let leftovers: Vec<String> = std::fs::read_dir(&dir)
            .unwrap()
            .filter_map(|e| e.ok())
            .map(|e| e.file_name().to_string_lossy().to_string())
            .filter(|n| n.starts_with(".meta.json"))
            .collect();
        assert!(leftovers.is_empty(), "tmp leftovers: {leftovers:?}");
    }
}
