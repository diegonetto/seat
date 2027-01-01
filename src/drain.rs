use crate::board::{self};
use crate::dstate;
use crate::error::{Result, SeatError};
use crate::msg;
use crate::seat;
use std::collections::BTreeSet;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::time::{Duration, SystemTime};

/// The `--lease` lease: how long leased mail stays leased before it is
/// owed again. One constant, 30 minutes — the Matter bot's longest
/// run waits up to 20 minutes on an approval, so the lease outlives
/// the run instead of being renewed.
pub const LEASE: Duration = Duration::from_secs(30 * 60);

/// A staged file is leased while its mtime — the deadline a `--lease`
/// wrote — is later than now. Nothing else ever sets a future mtime
/// (`rename` keeps the send-time mtime), so a crashed drain's
/// leftovers and the hapi dispatcher's staged items are never leased.
/// Used in exactly two places: `receive` skips a leased file (not
/// printed, not quarantined, not committed) and `present_files`
/// leaves it out.
pub(crate) fn leased(path: &Path) -> bool {
    std::fs::metadata(path)
        .and_then(|m| m.modified())
        .ok()
        .and_then(|at| at.duration_since(SystemTime::now()).ok())
        .is_some()
}

/// The rest of a `leased` line in `dispatch.log` (after `seat=`):
/// the id, the lease deadline, and who took it — this process's pid,
/// its parent's pid, and the parent's name from `/proc/<ppid>/comm`
/// (`unknown` when it cannot be read). No command line, no
/// environment, no message text.
pub(crate) fn lease_trace(id: &str, deadline: SystemTime) -> String {
    let ppid = std::os::unix::process::parent_id();
    let parent = std::fs::read_to_string(format!("/proc/{ppid}/comm"))
        .ok()
        .map(|s| s.trim().replace(char::is_whitespace, "_"))
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| "unknown".to_string());
    format!(
        "id={id} until={} pid={} ppid={ppid} parent={parent}",
        chrono::DateTime::<chrono::Utc>::from(deadline).to_rfc3339(),
        std::process::id()
    )
}

/// Set a file's mtime, leaving its atime alone.
pub(crate) fn set_mtime(path: &Path, at: SystemTime) -> std::io::Result<()> {
    std::fs::OpenOptions::new()
        .write(true)
        .open(path)?
        .set_times(std::fs::FileTimes::new().set_modified(at))
}

/// One verified direct message, staged in `draining/` and awaiting
/// commit. `file_name` (timestamp plus id) is the delivery key the
/// dispatcher will use.
#[derive(Debug, Clone)]
pub struct ReceivedDirect {
    pub file_name: String,
    pub header: msg::Header,
    pub body: String,
    /// The file was already in `draining/` before this receive staged
    /// the inbox (an expired hold, a crashed drain, or mail the hapi
    /// dispatcher staged and pushed), so it may have been shown
    /// before. `check_direct` leaves it false; `receive` sets it.
    pub redelivery: bool,
}

/// What one `receive` found: the verified mail worth delivering and
/// the failures it recorded instead.
///
/// `receive` never archives: a receive with no commit leaves every
/// message recoverable by the next drain (good direct mail stays in
/// `draining/`).
#[derive(Debug, Clone, Default)]
pub struct Received {
    pub directs: Vec<ReceivedDirect>,
    /// Failed verifications, in the order they were met (the first is
    /// the named error; the rest are printed on stderr).
    pub bad_marks: Vec<String>,
    /// Something unreadable was quarantined (no claimed sender to name).
    pub unreadable: bool,
    /// Files left in `draining/` because this pass could not read them
    /// (the message file, or the sender token): the file name, then the
    /// error text. Format and auth failures are not these — they are
    /// quarantined above. `receive` does not archive this list.
    pub stuck: Vec<(String, String)>,
}

/// The `seat read` verb. Lock, receive, print, commit, unlock. Good
/// mail is archived and `last_drained` is stamped even when `receive`
/// recorded failures — then the command exits nonzero, so a bad
/// message never wedges the next read. A format or auth failure is
/// still quarantined and named as before. A file that cannot be read
/// stays in `draining/`; after the rest is printed and committed the
/// command exits 1 with one line per such file.
pub fn drain(root: &Path, seat_name: &str, out: &mut dyn Write) -> Result<()> {
    board::ensure_board(root)?;
    let dir = seat::seat_dir(root, seat_name);
    seat::read_meta(&dir)?; // unknown/corrupt seat is a named error

    // One drain of this seat at a time: a second drain waits (bounded),
    // never interleaves; other seats have their own locks.
    let _lock = seat::Flock::seat(&dir, seat_name)?;

    let received = receive(root, seat_name)?;

    for d in &received.directs {
        if let Err(e) = write_direct(d, out) {
            return Err(unprinted(seat_name, &received, e.into()));
        }
    }

    commit(root, seat_name, &received)?;

    report_failures(seat_name, &received)
}

/// The error of a print that failed, after the mail `receive` refused
/// in the same call is named on stderr: that mail is in `quarantine/`
/// by now, and no later read says its name.
fn unprinted(seat_name: &str, received: &Received, print: SeatError) -> SeatError {
    if let Err(refused) = report_failures(seat_name, received) {
        eprintln!("{refused}"); // its own text begins with `read:`
    }
    print
}

/// Print one delivered message the way `drain` and `hold` do: mail
/// that may have been shown before says so first — the reader checks
/// whether it already did this — then the direct text.
fn write_direct(d: &ReceivedDirect, out: &mut dyn Write) -> std::io::Result<()> {
    if d.redelivery {
        writeln!(
            out,
            "[redelivery] check whether you already did this; if so, only run: seat done {}",
            d.header.id
        )?;
    }
    write!(out, "{}", dstate::direct_text(d))
}

/// One stderr line for a file this pass could not read. `SeatError::Drain`
/// already supplies the leading `read: `; further lines carry their own.
fn stuck_line(seat_name: &str, file: &str, err: &str) -> String {
    format!("{seat_name}/draining/{file} could not be read ({err}); left for the next read")
}

/// Report `receive`'s failures the way every drain verb does: the
/// first bad mark is the named error, an unreadable quarantine is its
/// own, and a file that could not be read is one line per file. Good
/// mail has already been handled.
fn report_failures(seat_name: &str, received: &Received) -> Result<()> {
    let stuck: Vec<String> = received
        .stuck
        .iter()
        .map(|(file, err)| stuck_line(seat_name, file, err))
        .collect();
    if !received.bad_marks.is_empty() {
        // The error names the first sender. Name any further ones here so
        // the process prints each claimed from once.
        for from in &received.bad_marks[1..] {
            eprintln!("read: message from '{from}' failed mark verification; not delivered");
        }
        for line in &stuck {
            eprintln!("read: {line}");
        }
        return Err(SeatError::BadMark(received.bad_marks[0].clone()));
    }
    if received.unreadable {
        for line in &stuck {
            eprintln!("read: {line}");
        }
        return Err(SeatError::Unreadable);
    }
    if !stuck.is_empty() {
        return Err(SeatError::Drain(stuck.join("\nread: ")));
    }
    Ok(())
}

/// The `read --lease` verb: the same lock and the same receive as
/// `read`, then for each good message set the staged file's mtime to
/// the lease deadline (`now + LEASE`), print it exactly as `read`
/// prints it (redelivery line included), and commit nothing — the
/// mail stays in `draining/` until the bot that leased it names its ids
/// done (`done`) or the deadline passes. Order per file: staged,
/// deadline set, logged, printed; a file whose deadline cannot be set
/// is not printed and the command fails naming it. A file whose print
/// fails gets its old mtime back — the reader never got it, so it is
/// not leased and the next read prints it — and the command fails
/// with that error, logging `lease-cleared` and stamping nothing;
/// files printed before it stay leased. Each file leased appends one
/// `leased` line to `dispatch.log` before its print, so that a reader
/// killed in the print is named too (`lease_trace`: who took it); a
/// line that cannot be written never fails the lease. Mail leased by an earlier
/// lease is left alone by `receive` and printed by nobody. A lease
/// stamps `last_drained` on every call that prints without error —
/// after printing, including a call that printed nothing: a reader
/// that only leases still reads.
pub fn hold(root: &Path, seat_name: &str, out: &mut dyn Write) -> Result<()> {
    board::ensure_board(root)?;
    let dir = seat::seat_dir(root, seat_name);
    seat::read_meta(&dir)?; // unknown/corrupt seat is a named error

    // One drain of this seat at a time, exactly as `drain`.
    let _lock = seat::Flock::seat(&dir, seat_name)?;

    let received = receive(root, seat_name)?;

    let deadline = SystemTime::now() + LEASE;
    for d in &received.directs {
        let staged = dir.join("draining").join(&d.file_name);
        let cannot_set = |e: std::io::Error| {
            SeatError::Drain(format!(
                "cannot set the lease deadline on {}: {e}",
                staged.display()
            ))
        };
        // The mtime before the lease, put back if the print fails.
        let before = std::fs::metadata(&staged)
            .and_then(|m| m.modified())
            .map_err(cannot_set)
            .and_then(|m| set_mtime(&staged, deadline).map_err(cannot_set).map(|()| m))
            .map_err(|e| unprinted(seat_name, &received, e))?;
        // Before the print: a reader killed in it leaves its name.
        dstate::log_line(
            root,
            "leased",
            seat_name,
            &lease_trace(&d.header.id, deadline),
        );
        if let Err(e) = write_direct(d, out) {
            // The reader never got it: clear the deadline so the next
            // read prints it.
            set_mtime(&staged, before).map_err(|re| {
                let text = format!(
                    "cannot clear the lease deadline on {}: {re}",
                    staged.display()
                );
                unprinted(seat_name, &received, SeatError::Drain(text))
            })?;
            dstate::log_line(
                root,
                "lease-cleared",
                seat_name,
                &format!("id={}", d.header.id),
            );
            return Err(unprinted(seat_name, &received, e.into()));
        }
    }

    // The hold itself is a read: stamp the reader alive (as `commit`
    // does), even when nothing was printed.
    seat::update_meta(&dir, |meta| {
        meta.last_drained = Some(seat::now_ts());
    })?;

    report_failures(seat_name, &received)
}

/// The `done` verb (`seat done <ID>...`, and `read --seat X --done
/// ID...`): find each id anywhere on the board and settle it on its
/// own — every id that can be archived is archived, and a refused or
/// erroring id (malformed, ambiguous, unread, quarantined, unknown, or
/// an error settling it: a busy seat, failed io) never blocks the
/// others: the error is recorded as that id's refusal and the loop
/// settles the ids that follow. Each id is checked (8 lowercase hex)
/// and its owner
/// seat found by a board-wide scan; the decision and the rename then
/// happen under the owner's lock alone (never two seats' locks at
/// once), where the id's current folder is re-resolved: a read or
/// lease that moved the file between the scan and the lock is
/// accounted for, and an id that reached `draining/` by then is
/// archived from there. Decision order per id: two or more
/// `*-<id>.msg` files in any seat's `draining/` is refused, naming
/// both as `<seat>/draining/<file>`; exactly one is the pick, leased
/// or not; else two or more in `inbox/` is refused, naming every
/// `<seat>/inbox/<file>` (`id {id} matches multiple inbox files`);
/// exactly one in `inbox/` names the owner — archived only for a
/// `webhook.payload` seat whose `webhook-delivered.json` records the
/// id (payload mode's delivered mail), else refused (`read it
/// first`); else a file already in some `archive/` is success
/// (already done, nothing moves), and only when `draining/` and
/// `inbox/` are both empty; else one in `quarantine/` is refused
/// (never delivered). An `archive/` match still outranks
/// `quarantine/`, so a dead-letter collision stays a successful
/// retry. Otherwise the id is not on this board.
/// Each archived id appends one line to `dispatch.log` (`done
/// seat=<owner> id=<id> by=<--seat if given, else "unknown">`), and
/// when the caller's `--seat` is a different seat, one line to `err`
/// names both. Refused ids come back as one error for `main` to
/// print — each reason exactly once — so the command exits nonzero
/// when any id was refused. A `last_drained` stamp that fails after
/// the rename never hides the archive: the trace line stands and the
/// stamp's failure is that id's refusal. Prints nothing on stdout.
pub fn done(root: &Path, caller: Option<&str>, ids: &[String], err: &mut dyn Write) -> Result<()> {
    board::ensure_board(root)?;

    let seats = crate::verbs::sorted_seat_names(root)?;
    // Every seat's `*-<id>.msg` in one directory, as (seat, file)
    // pairs.
    let find = |id: &str, sub: &str| -> Result<Vec<(String, String)>> {
        let mut found = Vec::new();
        for seat_name in &seats {
            for name in matching(&seat::seat_dir(root, seat_name), id, sub)? {
                found.push((seat_name.clone(), name));
            }
        }
        Ok(found)
    };

    // Each id settles on its own: a refusal records its reason and
    // never blocks the other ids.
    let mut refusals: Vec<String> = Vec::new();
    for id in ids {
        if !msg::valid_msg_id(id) {
            refusals.push(format!("id {id:?} is not 8 lowercase hex characters"));
            continue;
        }
        // The owner: the seat whose `draining/` (a hold to retire) or
        // `inbox/` (payload mode's delivered mail) holds the id right
        // now, before any lock. The listings run in lifecycle order
        // (a file only moves forward: inbox, draining, archive), so
        // one that moves between two listings is still caught by one
        // of them instead of slipping past the draining and inbox
        // scans and refusing as unknown. Which folder it is in — and
        // whether it may be archived — is decided under the owner's
        // lock.
        // The four listings; an io error in one is that id's
        // refusal, never the end of the whole command.
        let listings = |id: &str| -> Result<_> {
            Ok((
                find(id, "inbox")?,
                find(id, "draining")?,
                !find(id, "archive")?.is_empty(),
                find(id, "quarantine")?,
            ))
        };
        let (inbox, staged, archived, quarantined) = match listings(id) {
            Ok(found) => found,
            Err(e) => {
                refusals.push(format!("id {id}: {e}"));
                continue;
            }
        };
        let owner = if staged.len() > 1 {
            let pairs = staged.iter().map(|(s, f)| (s.as_str(), f.as_str()));
            refusals.push(ambiguous_refusal(id, "draining", pairs));
            continue;
        } else if let Some((seat_name, _)) = staged.into_iter().next() {
            seat_name
        } else if inbox.len() > 1 {
            let pairs = inbox.iter().map(|(s, f)| (s.as_str(), f.as_str()));
            refusals.push(ambiguous_refusal(id, "inbox", pairs));
            continue;
        } else if let Some((seat_name, _)) = inbox.into_iter().next() {
            seat_name
        } else if archived {
            // Archive still outranks quarantine below.
            continue;
        } else if let Some((seat_name, _)) = quarantined.into_iter().next() {
            refusals.push(quarantine_refusal(id, &seat_name));
            continue;
        } else {
            refusals.push(format!("id {id} is not on this board"));
            continue;
        };
        match settle(root, &owner, id) {
            Ok(Settled::Archived(stamp)) => {
                dstate::log_line(
                    root,
                    "done",
                    &owner,
                    &format!("id={id} by={}", caller.unwrap_or("unknown")),
                );
                if let Some(by) = caller.filter(|c| *c != owner) {
                    writeln!(
                        err,
                        "done: id {id} archived from seat {owner}, acked by seat {by}"
                    )?;
                }
                if let Some(failure) = stamp {
                    refusals.push(format!(
                        "id {id} was archived, but stamping last_drained failed: {failure}"
                    ));
                }
            }
            Ok(Settled::AlreadyDone) => {}
            Ok(Settled::Refused(reason)) => refusals.push(reason),
            // A settle error (a busy seat, failed io) is that id's
            // refusal too: the ids that follow still settle.
            Err(e) => refusals.push(format!("id {id}: {e}")),
        }
    }
    if refusals.is_empty() {
        Ok(())
    } else {
        Err(SeatError::Done(refusals.join("; ")))
    }
}

/// The `*-<id>.msg` file names in one seat's `sub` folder — a
/// missing directory is an empty list.
fn matching(dir: &Path, id: &str, sub: &str) -> Result<Vec<String>> {
    let suffix = format!("-{id}.msg");
    let mut found = Vec::new();
    for p in msg::list_msg_dir(&dir.join(sub))? {
        if let Some(name) = p.file_name().and_then(|n| n.to_str()) {
            if name.ends_with(&suffix) {
                found.push(name.to_string());
            }
        }
    }
    Ok(found)
}

/// How one id settled under its owner seat's lock.
#[derive(Debug)]
enum Settled {
    /// The file was renamed to `archive/` by this command. The string,
    /// when present, is the `last_drained` stamp failing after the
    /// rename: the archive stands and is traced, and the failure is
    /// reported as that id's refusal.
    Archived(Option<String>),
    /// Nothing moved: already in `archive/`, or a racing done took it.
    AlreadyDone,
    /// Refused, with the reason.
    Refused(String),
}

/// Settle one id under its owner seat's lock: re-resolve the id's
/// folder there (a read or lease may have moved the file between the
/// board scan and this lock — an id that reached `draining/` by then
/// is archived from there), archive what can be archived, and stamp
/// `last_drained` on a rename — a stamp that fails after the rename
/// never fails the settle: the archive stands and the failure rides
/// `Archived`. The caller holds no other seat's lock.
fn settle(root: &Path, owner: &str, id: &str) -> Result<Settled> {
    let dir = seat::seat_dir(root, owner);
    let _lock = seat::Flock::seat(&dir, owner)?;
    let staged = matching(&dir, id, "draining")?;
    if staged.len() > 1 {
        let pairs = staged.iter().map(|f| (owner, f.as_str()));
        return Ok(Settled::Refused(ambiguous_refusal(id, "draining", pairs)));
    }
    if let Some(file) = staged.into_iter().next() {
        let src = dir.join("draining").join(&file);
        let to = dir.join("archive").join(&file);
        // `NotFound` is already archived only when the source is
        // gone (a racing done, like an already-archived id). A
        // missing `archive/` is that same error while the file is
        // still in `draining/`, so the directory is created first
        // and a `NotFound` with the source still present returns.
        std::fs::create_dir_all(dir.join("archive"))?;
        return match std::fs::rename(&src, &to) {
            Ok(()) => Ok(Settled::Archived(stamp_last_drained(&dir))),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound && !src.exists() => {
                Ok(Settled::AlreadyDone)
            }
            Err(e) => Err(e.into()),
        };
    }
    // A live inbox file is settled even when this seat already holds
    // an archived copy of the id. Archive still outranks quarantine.
    let inbox = matching(&dir, id, "inbox")?;
    if inbox.len() > 1 {
        let pairs = inbox.iter().map(|f| (owner, f.as_str()));
        return Ok(Settled::Refused(ambiguous_refusal(id, "inbox", pairs)));
    }
    if let Some(file) = inbox.into_iter().next() {
        // Payload retirement, and only that: a seat with the
        // `webhook.payload` marker may retire an id its webhook
        // recorded as delivered in the body (`webhook-delivered.json`
        // — verified mail from the `inbox` seat). Any other inbox id
        // is unread: peer mail, or mail not yet POSTed.
        let delivered = crate::webhook::id_list(&dir.join(crate::webhook::DELIVERED_FILE));
        if !dir.join("webhook.payload").exists() || !delivered.iter().any(|d| d == id) {
            return Ok(Settled::Refused(format!(
                "id {id} is unread in {owner}/inbox; read it first"
            )));
        }
        let src = dir.join("inbox").join(&file);
        let to = dir.join("archive").join(&file);
        std::fs::create_dir_all(dir.join("archive"))?;
        std::fs::rename(&src, &to)?;
        return Ok(Settled::Archived(stamp_last_drained(&dir)));
    }
    if !matching(&dir, id, "archive")?.is_empty() {
        return Ok(Settled::AlreadyDone); // already done: success, nothing moves
    }
    if !matching(&dir, id, "quarantine")?.is_empty() {
        return Ok(Settled::Refused(quarantine_refusal(id, owner)));
    }
    // Nowhere under the lock: a racing done took it. Success.
    Ok(Settled::AlreadyDone)
}

/// The refusal for an id with two or more `*-<id>.msg` files in
/// `folder` (`draining` or `inbox`), naming each `(seat, file)` as
/// `<seat>/<folder>/<file>`.
fn ambiguous_refusal<'a>(
    id: &str,
    folder: &str,
    files: impl Iterator<Item = (&'a str, &'a str)>,
) -> String {
    let names = files
        .map(|(seat, file)| format!("{seat}/{folder}/{file}"))
        .collect::<Vec<_>>()
        .join(" and ");
    if folder == "draining" {
        format!("id {id} matches two files: {names}")
    } else {
        format!("id {id} matches multiple inbox files: {names}")
    }
}

/// The refusal for an id whose only file is in `seat`'s `quarantine/`.
fn quarantine_refusal(id: &str, seat: &str) -> String {
    format!("id {id} is in {seat}/quarantine; it was never delivered")
}

/// Stamp `last_drained`, reporting a failure instead of returning it:
/// the rename already happened, so the archive stands and is traced —
/// the failure rides `Settled::Archived` as that id's reported reason.
fn stamp_last_drained(dir: &Path) -> Option<String> {
    seat::update_meta(dir, |meta| {
        meta.last_drained = Some(seat::now_ts());
    })
    .err()
    .map(|e| e.to_string())
}

/// Stage and verify everything the seat owes one delivery pass. The
/// caller holds the seat's drain lock (this function takes no lock
/// itself). Inbox mail moves to `draining/` first (leftovers from a
/// crashed drain ride along), then each staged message is checked:
/// the sender name, the sender's token, the HMAC, the destination. A
/// format or auth failure is quarantined — never delivered. A file or
/// sender token that cannot be read (`SeatError::Io`, other than a
/// non-UTF-8 token) stays in `draining/`, is named on `stuck`, and
/// does not end the pass. A leased file (`read --lease` still inside
/// its lease) is skipped whole, before that check: not printed, not
/// quarantined, not committed, and not stuck.
pub fn receive(root: &Path, seat_name: &str) -> Result<Received> {
    board::ensure_board(root)?;
    let dir = seat::seat_dir(root, seat_name);
    seat::read_meta(&dir)?; // unknown/corrupt seat is a named error

    let draining = dir.join("draining");
    std::fs::create_dir_all(&draining)?;
    // What was already staged before this receive: a leftover from a
    // crashed drain, an expired hold, or mail the hapi dispatcher
    // staged and pushed — any of it may have been shown before, so
    // its file name is remembered for the redelivery line.
    let redeliveries: BTreeSet<String> = msg::list_msg_dir(&draining)?
        .iter()
        .map(|p| file_name_of(p))
        .collect();
    for p in msg::list_msg_dir(&dir.join("inbox"))? {
        let dest = draining.join(p.file_name().unwrap_or_default());
        std::fs::rename(&p, dest)?;
    }
    // Leftovers from a crashed drain ride this one too.
    let staged = msg::list_msg_dir(&draining)?;

    let mut received = Received::default();
    for p in staged {
        // Held mail is the holding bot's until its deadline passes.
        if leased(&p) {
            continue;
        }
        match check_direct(root, seat_name, &p) {
            Ok(Ok(mut item)) => {
                item.redelivery = redeliveries.contains(&item.file_name);
                received.directs.push(item);
            }
            Ok(Err(failure)) => {
                quarantine(root, seat_name, &p)?;
                match failure {
                    DirectFailure::BadMark(from) => received.bad_marks.push(from),
                    DirectFailure::Unreadable => received.unreadable = true,
                }
            }
            // One unreadable file does not end the pass, and it is not
            // quarantined: it stays in `draining/` for the next read.
            Err(e) => received.stuck.push((file_name_of(&p), e.to_string())),
        }
    }

    Ok(received)
}

/// Archive the delivered direct messages, stamp `last_drained`. The
/// caller holds the seat's drain lock. Runs even when `receive`
/// recorded failures, so good mail is archived exactly as it always
/// did.
pub fn commit(root: &Path, seat_name: &str, received: &Received) -> Result<()> {
    let dir = seat::seat_dir(root, seat_name);
    for d in &received.directs {
        std::fs::create_dir_all(dir.join("archive"))?;
        let archive = dir.join("archive").join(&d.file_name);
        std::fs::rename(dir.join("draining").join(&d.file_name), archive)?;
    }
    seat::update_meta(&dir, |meta| {
        meta.last_drained = Some(seat::now_ts());
    })?;
    Ok(())
}

enum DirectFailure {
    /// Mark (or envelope) does not verify; the claimed sender.
    BadMark(String),
    /// The header did not parse, so there is no claimed sender to name.
    Unreadable,
}

/// Verify one staged direct message against its claimed sender, the
/// same checks `drain` has always run. Nothing is printed and nothing
/// is archived here.
///
/// The outer `Err` is `SeatError::Io` from reading the message file or
/// the sender token: the caller leaves that file in `draining/`. A
/// token that is not UTF-8 (`ErrorKind::InvalidData`) and a missing
/// token stay bad marks. Format and auth failures are the inner `Err`.
fn check_direct(
    root: &Path,
    seat_name: &str,
    path: &Path,
) -> Result<std::result::Result<ReceivedDirect, DirectFailure>> {
    let (header, body) = match msg::read_msg(path) {
        Ok(x) => x,
        Err(SeatError::Io(e)) => return Err(SeatError::Io(e)),
        Err(_) => {
            // A body byte that is not UTF-8 fails before the mark is
            // checked. The header still names who claimed to send it.
            return Ok(Err(match claimed_from(path) {
                Some(from) => DirectFailure::BadMark(from),
                None => DirectFailure::Unreadable,
            }));
        }
    };
    // header.from is untrusted input that becomes a path component
    // (seats/<from>/token): reject anything that is not a valid name
    // before touching the filesystem with it.
    if board::valid_name(&header.from).is_err() {
        return Ok(Err(DirectFailure::BadMark(header.from.clone())));
    }
    let token = match crate::verbs::sender_token(root, &header.from) {
        Ok(token) => token,
        // `read_to_string` reports a non-UTF-8 token as InvalidData.
        // A missing token is `GhostSeat`, not `Io`. Both stay bad marks.
        Err(SeatError::Io(io)) if io.kind() == std::io::ErrorKind::InvalidData => {
            return Ok(Err(DirectFailure::BadMark(header.from.clone())));
        }
        Err(SeatError::Io(io)) => return Err(SeatError::Io(io)),
        Err(_) => return Ok(Err(DirectFailure::BadMark(header.from.clone()))),
    };
    // The bytes already read. A second file read would turn a file
    // that became unreadable between the two into a different failure.
    let verified = msg::verify_hmac(&token, &header, body.as_bytes(), header.session.as_deref())
        .unwrap_or(false);
    if header.dest != seat_name || !verified {
        return Ok(Err(DirectFailure::BadMark(header.from.clone())));
    }
    Ok(Ok(ReceivedDirect {
        file_name: file_name_of(path),
        header,
        body,
        // Set by `receive` when the file was staged before this pass.
        redelivery: false,
    }))
}

/// The header of one staged message, when the file reads and passes
/// `check_direct`; `None` otherwise. Nothing is moved.
pub(crate) fn verified_header(root: &Path, seat_name: &str, path: &Path) -> Option<msg::Header> {
    match check_direct(root, seat_name, path) {
        Ok(Ok(item)) => Some(item.header),
        _ => None,
    }
}

fn file_name_of(path: &Path) -> String {
    path.file_name()
        .and_then(|n| n.to_str())
        .unwrap_or_default()
        .to_string()
}

/// `from` when the header parsed, including when the body is not UTF-8.
fn claimed_from(path: &Path) -> Option<String> {
    let raw = std::fs::read(path).ok()?;
    let split = raw.windows(2).position(|w| w == b"\n\n")?;
    let value: serde_json::Value = serde_json::from_slice(&raw[..split]).ok()?;
    let from = value.get("from")?.as_str()?.to_string();
    if from.is_empty() {
        None
    } else {
        Some(from)
    }
}

/// Quarantine a direct message: move it out of the receive path.
fn quarantine(root: &Path, seat_name: &str, path: &Path) -> Result<PathBuf> {
    let qdir = seat::seat_dir(root, seat_name).join("quarantine");
    std::fs::create_dir_all(&qdir)?;
    let dest = qdir.join(path.file_name().unwrap_or_default());
    std::fs::rename(path, &dest)?;
    Ok(dest)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::testutil::temp_board;
    use crate::verbs;

    fn setup() -> std::path::PathBuf {
        let root = temp_board("drain");
        verbs::cmd_register(&root, "alpha", "sb", None, None, Vec::new(), None, None).unwrap();
        verbs::cmd_register(&root, "beta", "sb", None, None, Vec::new(), None, None).unwrap();
        root
    }

    fn drain_str(root: &std::path::Path, seat: &str) -> (Result<()>, String) {
        let mut buf = Vec::new();
        let r = drain(root, seat, &mut buf);
        (r, String::from_utf8(buf).unwrap())
    }

    fn hold_str(root: &std::path::Path, seat: &str) -> (Result<()>, String) {
        let mut buf = Vec::new();
        let r = hold(root, seat, &mut buf);
        (r, String::from_utf8(buf).unwrap())
    }

    /// Run `done` with a caller seat (or none), capturing its stderr
    /// sink (the cross-seat notice); refusals ride the returned error.
    fn done_run(
        root: &std::path::Path,
        caller: Option<&str>,
        ids: &[String],
    ) -> (Result<()>, String) {
        let mut err = Vec::new();
        let r = done(root, caller, ids, &mut err);
        (r, String::from_utf8(err).unwrap())
    }

    /// The 8-hex id a staged file's name carries.
    fn id_of(p: &Path) -> String {
        let name = p.file_name().unwrap().to_str().unwrap();
        name.strip_suffix(".msg")
            .unwrap()
            .rsplit_once('-')
            .unwrap()
            .1
            .to_string()
    }

    #[test]
    fn drain_delivers_archives_and_empties() {
        let root = setup();
        verbs::cmd_send(&root, Some("alpha"), "beta", "hello board", None).unwrap();

        let inbox = seat::seat_dir(&root, "beta").join("inbox");
        assert_eq!(msg::list_msg_dir(&inbox).unwrap().len(), 1);

        let (r, text) = drain_str(&root, "beta");
        r.unwrap();
        assert!(text.contains("hello board"));
        assert!(text.contains("[direct]"));
        assert!(msg::list_msg_dir(&inbox).unwrap().is_empty());
        assert_eq!(
            msg::list_msg_dir(&seat::seat_dir(&root, "beta").join("archive"))
                .unwrap()
                .len(),
            1
        );

        // A second, empty drain prints NOTHING and exits 0.
        let (r2, text2) = drain_str(&root, "beta");
        r2.unwrap();
        assert_eq!(text2, "", "empty drain prints nothing");
        let meta = seat::read_meta(&seat::seat_dir(&root, "beta")).unwrap();
        assert!(meta.last_drained.is_some());
    }

    /// drain's output for a delivered direct message is exactly the
    /// header line, the body, a blank line — pinned byte for byte
    /// against the archived message's own header fields, built here
    /// independently of the printing code under test.
    #[test]
    fn drain_prints_the_full_direct_text() {
        let root = setup();
        verbs::cmd_send(&root, Some("alpha"), "beta", "full body line", None).unwrap();

        let (r, text) = drain_str(&root, "beta");
        r.unwrap();

        let archived = msg::list_msg_dir(&seat::seat_dir(&root, "beta").join("archive"))
            .unwrap()
            .into_iter()
            .next()
            .unwrap();
        let (header, body) = msg::read_msg(&archived).unwrap();
        let expected = format!(
            "[direct] id={} from={} dest={} ts={}\n{}\n\n",
            header.id, header.from, header.dest, header.ts, body
        );
        assert_eq!(text, expected, "drain's output is the direct text");
    }

    #[test]
    fn tampered_message_names_from_and_exits_nonzero() {
        let root = setup();
        verbs::cmd_send(&root, Some("alpha"), "beta", "original body", None).unwrap();
        let inbox = seat::seat_dir(&root, "beta").join("inbox");
        let p = msg::list_msg_dir(&inbox)
            .unwrap()
            .into_iter()
            .next()
            .unwrap();
        let raw = std::fs::read_to_string(&p).unwrap();
        std::fs::write(&p, raw.replace("original body", "tampered body")).unwrap();

        let (r, text) = drain_str(&root, "beta");
        let err = r.unwrap_err();
        assert!(
            matches!(err, SeatError::BadMark(ref f) if f == "alpha"),
            "{err}"
        );
        assert!(err.to_string().contains("from 'alpha'"), "{err}");
        assert!(!text.contains("tampered body"), "no body printed: {text}");
        let qdir = seat::seat_dir(&root, "beta").join("quarantine");
        assert_eq!(msg::list_msg_dir(&qdir).unwrap().len(), 1);
        assert!(msg::list_msg_dir(&inbox).unwrap().is_empty());
        // Board not wedged: the next drain is clean.
        let (r2, text2) = drain_str(&root, "beta");
        assert!(r2.is_ok());
        assert_eq!(text2, "");
    }

    #[test]
    fn invalid_utf8_body_names_from_and_exits_nonzero() {
        let root = setup();
        verbs::cmd_send(&root, Some("alpha"), "beta", "byte flip", None).unwrap();
        let inbox = seat::seat_dir(&root, "beta").join("inbox");
        let p = msg::list_msg_dir(&inbox)
            .unwrap()
            .into_iter()
            .next()
            .unwrap();
        let mut raw = std::fs::read(&p).unwrap();
        let i = raw.windows(9).position(|w| w == b"byte flip").unwrap();
        raw[i] = 0xff;
        std::fs::write(&p, &raw).unwrap();

        let (r, text) = drain_str(&root, "beta");
        let err = r.unwrap_err();
        assert!(
            matches!(err, SeatError::BadMark(ref f) if f == "alpha"),
            "{err}"
        );
        assert!(err.to_string().contains("from 'alpha'"), "{err}");
        assert!(!text.contains("byte"), "no body printed: {text}");
        assert!(msg::list_msg_dir(&inbox).unwrap().is_empty());
    }

    #[test]
    fn drain_ignores_tmp_scratch_files_in_inbox() {
        let root = setup();
        verbs::cmd_send(&root, Some("alpha"), "beta", "real mail", None).unwrap();
        let inbox = seat::seat_dir(&root, "beta").join("inbox");
        // A concurrent writer's in-flight scratch file: same directory,
        // dot-prefixed, NOT a *.msg name.
        let tmp = inbox.join(".20260923T000000.000000-deadbeef.msg.tmp");
        std::fs::write(&tmp, "half-\n\nwritten").unwrap();

        let (r, text) = drain_str(&root, "beta");
        r.unwrap();
        assert!(text.contains("real mail"));
        assert!(!text.contains("half-"));
        // Not delivered, not quarantined, not touched: the writer owns it.
        assert!(tmp.exists());
        assert!(msg::list_msg_dir(&inbox).unwrap().is_empty());
    }

    #[test]
    fn forged_from_traversal_is_a_bad_mark() {
        let root = setup();
        // A token planted where a "../evil" from would resolve if used
        // naively as a path (seats/../evil/token). Without valid_name the
        // MAC would verify against it and the message would deliver.
        let evil = root.join("evil");
        std::fs::create_dir_all(&evil).unwrap();
        let token = msg::mint_token(&evil.join("token")).unwrap();
        let (path, _) =
            msg::write_msg(&root, "beta", "../evil", &token, "forged body", None).unwrap();
        let inbox = seat::seat_dir(&root, "beta").join("inbox");
        std::fs::rename(&path, inbox.join(path.file_name().unwrap())).unwrap();

        let (r, text) = drain_str(&root, "beta");
        let err = r.unwrap_err();
        assert!(matches!(err, SeatError::BadMark(_)), "{err}");
        assert!(!text.contains("forged body"));
    }

    #[test]
    fn drain_of_unknown_or_corrupt_seat_refuses() {
        let root = setup();
        let (r, _) = drain_str(&root, "ghost");
        // Drain reads meta at the storage level, so it keeps the
        // GhostSeat wording; read_meta_named callers get UnknownSeat.
        assert_eq!(
            r.unwrap_err().to_string(),
            "seat ghost has no token on this board"
        );
        std::fs::create_dir_all(root.join("seats").join("broken")).unwrap();
        std::fs::write(
            root.join("seats").join("broken").join("meta.json"),
            "{ nope",
        )
        .unwrap();
        let (r2, _) = drain_str(&root, "broken");
        assert!(matches!(r2, Err(SeatError::CorruptMeta { .. })));
    }

    /// Two concurrent drains of one seat never deliver a message twice
    /// and never error on a rename race: the seat lock serializes them.
    #[test]
    fn concurrent_drains_deliver_each_message_exactly_once() {
        let root = setup();
        const N: usize = 12;
        for i in 0..N {
            verbs::cmd_send(&root, Some("alpha"), "beta", &format!("mail {i}"), None).unwrap();
        }
        let mut handles = Vec::new();
        for t in 0..2u8 {
            let root2 = root.clone();
            handles.push(std::thread::spawn(move || {
                let mut buf = Vec::new();
                let r = drain(&root2, "beta", &mut buf);
                (r.is_ok(), String::from_utf8(buf).unwrap(), t)
            }));
        }
        let mut bodies: Vec<String> = Vec::new();
        for h in handles {
            let (ok, text, _t) = h.join().unwrap();
            assert!(ok, "a concurrent drain failed");
            for line in text.lines() {
                if !line.starts_with('[') && !line.is_empty() && line.starts_with("mail ") {
                    bodies.push(line.to_string());
                }
            }
        }
        bodies.sort();
        bodies.dedup();
        assert_eq!(
            bodies.len(),
            N,
            "each message delivered exactly once: {bodies:?}"
        );
        // Nothing stranded mid-flight, everything archived exactly once.
        let dir = seat::seat_dir(&root, "beta");
        assert!(msg::list_msg_dir(&dir.join("inbox")).unwrap().is_empty());
        assert!(msg::list_msg_dir(&dir.join("draining")).unwrap().is_empty());
        assert_eq!(msg::list_msg_dir(&dir.join("archive")).unwrap().len(), N);
    }

    /// A drain waits for a held lock (it does not error and does not
    /// interleave), then proceeds once the holder releases.
    #[test]
    fn drain_waits_for_a_held_lock_then_proceeds() {
        let root = setup();
        verbs::cmd_send(&root, Some("alpha"), "beta", "held seat", None).unwrap();
        let dir = seat::seat_dir(&root, "beta");
        let held = seat::Flock::seat(&dir, "beta").unwrap();
        let (tx, rx) = std::sync::mpsc::channel::<(Result<()>, String)>();
        let root2 = root.clone();
        let waiter = std::thread::spawn(move || {
            let mut buf = Vec::new();
            let r = drain(&root2, "beta", &mut buf);
            let _ = tx.send((r, String::from_utf8(buf).unwrap()));
        });
        std::thread::sleep(std::time::Duration::from_millis(300));
        // Still blocked on the lock, nothing delivered yet.
        assert!(rx.try_recv().is_err(), "drain ran while the lock was held");
        drop(held);
        let (r, text) = rx.recv_timeout(std::time::Duration::from_secs(5)).unwrap();
        waiter.join().unwrap();
        r.unwrap();
        assert!(text.contains("held seat"));
    }

    /// receive with no commit leaves every message recoverable by the
    /// next drain: good direct mail stays in draining/, and
    /// last_drained is not stamped.
    #[test]
    fn receive_without_commit_is_recoverable() {
        let root = setup();
        verbs::cmd_send(&root, Some("alpha"), "beta", "direct recover", None).unwrap();

        let received = receive(&root, "beta").unwrap();
        assert_eq!(received.directs.len(), 1);
        assert!(received.bad_marks.is_empty() && !received.unreadable);

        // The delivered item carries its file name: timestamp plus id.
        for name in received.directs.iter().map(|d| d.file_name.as_str()) {
            assert!(
                name.ends_with(".msg")
                    && name.split_once('-').is_some_and(|(ts, _)| {
                        ts.len() == 22
                            && ts.as_bytes().get(8).copied() == Some(b'T')
                            && ts
                                .bytes()
                                .all(|b| b.is_ascii_digit() || b == b'T' || b == b'.')
                    }),
                "file name is timestamp plus id: {name}"
            );
        }

        // Nothing archived, no last_drained stamped.
        let dir = seat::seat_dir(&root, "beta");
        assert!(msg::list_msg_dir(&dir.join("archive")).unwrap().is_empty());
        let meta = seat::read_meta(&dir).unwrap();
        assert!(meta.last_drained.is_none());

        // The next drain recovers everything exactly once.
        let (r, text) = drain_str(&root, "beta");
        r.unwrap();
        assert!(text.contains("direct recover"));
        assert_eq!(msg::list_msg_dir(&dir.join("draining")).unwrap().len(), 0);
        assert_eq!(msg::list_msg_dir(&dir.join("archive")).unwrap().len(), 1);
    }

    /// One quarantined message does not stop the good mail: commit
    /// runs, the good messages are archived, and drain still exits
    /// nonzero with today's stderr.
    #[test]
    fn quarantined_message_still_archives_the_good_ones() {
        let root = setup();
        verbs::cmd_send(&root, Some("alpha"), "beta", "good one", None).unwrap();
        verbs::cmd_send(&root, Some("alpha"), "beta", "bad one", None).unwrap();
        verbs::cmd_send(&root, Some("alpha"), "beta", "good two", None).unwrap();
        let inbox = seat::seat_dir(&root, "beta").join("inbox");
        let files = msg::list_msg_dir(&inbox).unwrap();
        assert_eq!(files.len(), 3);
        // Tamper the middle message.
        let raw = std::fs::read_to_string(&files[1]).unwrap();
        std::fs::write(&files[1], raw.replace("bad one", "tampered one")).unwrap();

        let (r, text) = drain_str(&root, "beta");
        let err = r.unwrap_err();
        assert!(
            matches!(err, SeatError::BadMark(ref f) if f == "alpha"),
            "{err}"
        );
        assert!(err.to_string().contains("from 'alpha'"), "{err}");
        // The good ones were delivered and archived.
        assert!(
            text.contains("good one") && text.contains("good two"),
            "{text}"
        );
        assert!(!text.contains("tampered one"), "{text}");
        let dir = seat::seat_dir(&root, "beta");
        assert_eq!(msg::list_msg_dir(&dir.join("archive")).unwrap().len(), 2);
        assert_eq!(msg::list_msg_dir(&dir.join("quarantine")).unwrap().len(), 1);
        // last_drained stamped exactly as today, board not wedged.
        assert!(seat::read_meta(&dir).unwrap().last_drained.is_some());
        let (r2, text2) = drain_str(&root, "beta");
        assert!(r2.is_ok());
        assert_eq!(text2, "");
    }

    /// A drain holding another seat's lock is never blocked: locks are
    /// per seat directory.
    #[test]
    fn drain_of_one_seat_is_not_blocked_by_anothers_lock() {
        let root = setup();
        verbs::cmd_register(&root, "gamma", "sb", None, None, Vec::new(), None, None).unwrap();
        verbs::cmd_send(&root, Some("alpha"), "beta", "other seat", None).unwrap();
        let _gamma_lock = seat::Flock::seat(&seat::seat_dir(&root, "gamma"), "gamma").unwrap();
        let started = std::time::Instant::now();
        let (r, text) = drain_str(&root, "beta");
        r.unwrap();
        assert!(text.contains("other seat"));
        assert!(
            started.elapsed() < std::time::Duration::from_secs(5),
            "a foreign seat's lock blocked this drain"
        );
    }

    /// `--lease` prints the mail exactly as `read` prints it, sets
    /// each staged file's mtime to the lease deadline (a future
    /// mtime), archives nothing, and stamps `last_drained` (the
    /// reader is alive). Inside the lease a second `--lease` and a
    /// plain `read` print nothing and move nothing.
    #[test]
    fn hold_prints_leases_and_moves_nothing() {
        let root = setup();
        verbs::cmd_send(&root, Some("alpha"), "beta", "held body", None).unwrap();
        let dir = seat::seat_dir(&root, "beta");

        let (r, text) = hold_str(&root, "beta");
        r.unwrap();
        assert!(text.contains("held body"));
        assert!(text.contains("[direct]"));

        // Leased: one file in draining/ with a future mtime, an empty
        // archive — and last_drained stamped: the reader is alive.
        let staged = msg::list_msg_dir(&dir.join("draining")).unwrap();
        assert_eq!(staged.len(), 1);
        assert!(leased(&staged[0]), "the deadline is the file's mtime");
        assert!(msg::list_msg_dir(&dir.join("archive")).unwrap().is_empty());
        assert!(seat::read_meta(&dir).unwrap().last_drained.is_some());

        // Inside the lease nobody takes it: not a second hold...
        let (r2, text2) = hold_str(&root, "beta");
        r2.unwrap();
        assert_eq!(
            text2, "",
            "a second --lease inside the lease prints nothing"
        );
        // ...and not a plain read.
        let (r3, text3) = drain_str(&root, "beta");
        r3.unwrap();
        assert_eq!(text3, "", "a plain read inside the lease prints nothing");
        assert_eq!(msg::list_msg_dir(&dir.join("draining")).unwrap().len(), 1);
        assert!(msg::list_msg_dir(&dir.join("archive")).unwrap().is_empty());
    }

    /// The deadline is set at the hold, not inherited from the send:
    /// mail that sat in `inbox/` longer than the lease before the hold
    /// is still leased for the whole 30 minutes after it.
    #[test]
    fn a_hold_leases_even_mail_older_than_the_lease() {
        let root = setup();
        verbs::cmd_send(&root, Some("alpha"), "beta", "old mail", None).unwrap();
        let dir = seat::seat_dir(&root, "beta");
        // The send-time mtime, a full lease plus a minute ago.
        let sent = SystemTime::now() - LEASE - Duration::from_secs(60);
        let inbox = msg::list_msg_dir(&dir.join("inbox")).unwrap();
        assert_eq!(inbox.len(), 1);
        set_mtime(&inbox[0], sent).unwrap();
        assert!(!leased(&inbox[0]));

        let (r, text) = hold_str(&root, "beta");
        r.unwrap();
        assert!(text.contains("old mail"));
        let staged = msg::list_msg_dir(&dir.join("draining")).unwrap();
        assert_eq!(staged.len(), 1);
        assert!(leased(&staged[0]), "the deadline was set at the lease");
    }

    /// The tails (minus the stamp) of every `leased` line in the log.
    fn leased_lines(root: &Path) -> Vec<String> {
        std::fs::read_to_string(root.join("dispatch.log"))
            .unwrap_or_default()
            .lines()
            .filter_map(|l| l.split_once(' ').map(|(_, t)| t.to_string()))
            .filter(|t| t.starts_with("leased "))
            .collect()
    }

    /// Each mail a `--lease` leases appends exactly one `leased` line
    /// naming the seat, the id, a deadline 30 minutes out, and who
    /// took it (this process's pid, its parent); a second `--lease`
    /// over still-leased mail writes none.
    #[test]
    fn a_lease_is_logged_with_who_took_it() {
        let root = setup();
        verbs::cmd_send(&root, Some("alpha"), "beta", "one", None).unwrap();
        verbs::cmd_send(&root, Some("alpha"), "beta", "two", None).unwrap();
        let dir = seat::seat_dir(&root, "beta");
        let mut ids: Vec<String> = msg::list_msg_dir(&dir.join("inbox"))
            .unwrap()
            .iter()
            .map(|p| id_of(p))
            .collect();
        ids.sort();

        let before = chrono::Utc::now();
        let (r, _) = hold_str(&root, "beta");
        r.unwrap();
        let after = chrono::Utc::now();

        let lines = leased_lines(&root);
        assert_eq!(lines.len(), 2, "one line per id: {lines:?}");
        let mut seen = Vec::new();
        let ppid = std::os::unix::process::parent_id();
        for line in &lines {
            let f: Vec<&str> = line.split(' ').collect();
            assert_eq!(f.len(), 7, "the complete line: {line}");
            assert_eq!(f[0], "leased");
            assert_eq!(f[1], "seat=beta");
            seen.push(f[2].strip_prefix("id=").unwrap().to_string());
            let until =
                chrono::DateTime::parse_from_rfc3339(f[3].strip_prefix("until=").unwrap()).unwrap();
            let lease = chrono::Duration::from_std(LEASE).unwrap();
            assert!(until >= before + lease && until <= after + lease, "{line}");
            assert_eq!(f[4], format!("pid={}", std::process::id()));
            assert_eq!(f[5], format!("ppid={ppid}"));
            let parent = f[6].strip_prefix("parent=").unwrap();
            assert!(!parent.is_empty(), "{line}");
        }
        seen.sort();
        assert_eq!(seen, ids);

        // Still leased: a second --lease takes nothing and logs nothing.
        let (r2, text2) = hold_str(&root, "beta");
        r2.unwrap();
        assert_eq!(text2, "");
        assert_eq!(leased_lines(&root).len(), 2);
    }

    /// A `leased` line that cannot be written never fails the lease:
    /// with `dispatch.log` a directory the mail is still leased and
    /// printed.
    #[test]
    fn an_unwritable_log_does_not_fail_the_lease() {
        let root = setup();
        verbs::cmd_send(&root, Some("alpha"), "beta", "still leased", None).unwrap();
        std::fs::create_dir(root.join("dispatch.log")).unwrap();
        let (r, text) = hold_str(&root, "beta");
        r.unwrap();
        assert!(text.contains("still leased"));
        let dir = seat::seat_dir(&root, "beta");
        let staged = msg::list_msg_dir(&dir.join("draining")).unwrap();
        assert_eq!(staged.len(), 1);
        assert!(leased(&staged[0]));
    }

    /// A reader's stdout that takes bytes until `refuse` says the
    /// bytes it already took are enough, then fails every write.
    struct BrokenOut {
        took: Vec<u8>,
        refuse: fn(&[u8]) -> bool,
    }

    impl Write for BrokenOut {
        fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
            if (self.refuse)(&self.took) {
                return Err(std::io::Error::other("the reader went away"));
            }
            self.took.extend_from_slice(buf);
            Ok(buf.len())
        }

        fn flush(&mut self) -> std::io::Result<()> {
            Ok(())
        }
    }

    /// A `--lease` whose print fails hands the reader nothing, so it
    /// leases nothing: the error comes back, the staged file gets its
    /// old mtime back, a `lease-cleared` line follows the `leased` one,
    /// `last_drained` is not stamped — and the next `--lease` prints the message, under
    /// the redelivery line (it was already in `draining/`).
    #[test]
    fn hold_print_failure_leaves_the_message_readable() {
        let root = setup();
        verbs::cmd_send(&root, Some("alpha"), "beta", "never got it", None).unwrap();
        let dir = seat::seat_dir(&root, "beta");

        let mut out = BrokenOut {
            took: Vec::new(),
            refuse: |_| true,
        };
        let r = hold(&root, "beta", &mut out);
        assert!(matches!(r, Err(SeatError::Io(_))), "{r:?}");

        let staged = msg::list_msg_dir(&dir.join("draining")).unwrap();
        assert_eq!(staged.len(), 1);
        assert!(!leased(&staged[0]), "the deadline was cleared");
        assert_eq!(leased_lines(&root).len(), 1, "who tried is named");
        let log = std::fs::read_to_string(root.join("dispatch.log")).unwrap();
        let cleared = format!("lease-cleared seat=beta id={}", id_of(&staged[0]));
        assert!(log.contains(&cleared), "{log}");
        assert!(seat::read_meta(&dir).unwrap().last_drained.is_none());

        let (r2, text) = hold_str(&root, "beta");
        r2.unwrap();
        let line = format!(
            "[redelivery] check whether you already did this; if so, only run: seat done {}\n",
            id_of(&staged[0])
        );
        assert!(text.starts_with(&line), "the line comes first: {text}");
        assert!(text.contains("never got it"), "{text}");
        assert!(text.contains("[direct]"));
        assert!(leased(&staged[0]), "the retry leased it");
    }

    /// Mail a failing `--lease` printed before the failure stays
    /// leased, with its one `leased` line; the message whose print
    /// failed does not, and only it comes back on the next `--lease`.
    #[test]
    fn hold_print_failure_keeps_earlier_printed_leases() {
        let root = setup();
        verbs::cmd_send(&root, Some("alpha"), "beta", "one", None).unwrap();
        // Distinct send timestamps: `one` is staged, and printed, first.
        std::thread::sleep(Duration::from_millis(2));
        verbs::cmd_send(&root, Some("alpha"), "beta", "two", None).unwrap();
        let dir = seat::seat_dir(&root, "beta");
        let inbox = msg::list_msg_dir(&dir.join("inbox")).unwrap();
        assert_eq!(inbox.len(), 2);
        let (one, two) = (
            dir.join("draining").join(inbox[0].file_name().unwrap()),
            dir.join("draining").join(inbox[1].file_name().unwrap()),
        );
        let (one_id, two_id) = (id_of(&one), id_of(&two));

        // Takes `one`'s print, then fails `two`'s.
        let mut out = BrokenOut {
            took: Vec::new(),
            refuse: |took| String::from_utf8_lossy(took).contains("\none\n"),
        };
        let r = hold(&root, "beta", &mut out);
        assert!(matches!(r, Err(SeatError::Io(_))), "{r:?}");
        assert!(String::from_utf8_lossy(&out.took).contains(&one_id));

        assert!(leased(&one), "the printed message stays leased");
        assert!(!leased(&two), "the failed print is not leased");
        let lines = leased_lines(&root);
        assert_eq!(
            lines.len(),
            2,
            "both are named, the second then cleared: {lines:?}"
        );
        assert!(
            lines[0].starts_with(&format!("leased seat=beta id={one_id} ")),
            "{lines:?}"
        );
        assert!(seat::read_meta(&dir).unwrap().last_drained.is_none());

        let (r2, text) = hold_str(&root, "beta");
        r2.unwrap();
        assert!(
            text.contains(&two_id) && text.lines().any(|l| l == "two"),
            "{text}"
        );
        assert!(
            !text.contains(&one_id) && !text.lines().any(|l| l == "one"),
            "{text}"
        );
    }

    /// The `leased` line stands before the print, so that a reader killed
    /// in it is named; a print that fails adds `lease-cleared`, and a
    /// successful lease (here another seat's mail) only its one line. A log that
    /// cannot be written is `an_unwritable_log_does_not_fail_the_lease`.
    #[test]
    fn hold_logs_the_lease_before_the_print() {
        let root = setup();
        verbs::cmd_send(&root, Some("alpha"), "beta", "first", None).unwrap();
        /// Reads the log when the print reaches it, then fails.
        struct Looks<'a>(&'a Path, usize);
        impl Write for Looks<'_> {
            fn write(&mut self, _: &[u8]) -> std::io::Result<usize> {
                self.1 = leased_lines(self.0).len();
                Err(std::io::Error::other("the reader went away"))
            }
            fn flush(&mut self) -> std::io::Result<()> {
                Ok(())
            }
        }
        let mut out = Looks(&root, 0);
        assert!(hold(&root, "beta", &mut out).is_err());
        assert_eq!(out.1, 1, "the line stands while it prints");
        std::fs::remove_file(root.join("dispatch.log")).unwrap();

        verbs::cmd_send(&root, Some("beta"), "alpha", "second", None).unwrap();
        let (r, text) = hold_str(&root, "alpha");
        r.unwrap();
        assert!(text.contains("second"));
        let staged = msg::list_msg_dir(&seat::seat_dir(&root, "alpha").join("draining")).unwrap();
        assert_eq!(staged.len(), 1);
        assert!(leased(&staged[0]));
        let lines = leased_lines(&root);
        assert_eq!(lines.len(), 1, "{lines:?}");
        assert!(
            lines[0].starts_with(&format!("leased seat=alpha id={} ", id_of(&staged[0]))),
            "{lines:?}"
        );
    }

    /// A leftover from a receive without commit (no lease) is not
    /// leased — nothing ever set its mtime — so the next plain
    /// `read` prints and archives it exactly as before the lease
    /// existed, under the redelivery line first: it may have been
    /// shown before.
    #[test]
    fn a_receive_leftover_is_not_leased() {
        let root = setup();
        verbs::cmd_send(&root, Some("alpha"), "beta", "leftover", None).unwrap();
        let dir = seat::seat_dir(&root, "beta");
        let received = receive(&root, "beta").unwrap();
        assert_eq!(received.directs.len(), 1);

        let staged = msg::list_msg_dir(&dir.join("draining")).unwrap();
        assert_eq!(staged.len(), 1);
        assert!(
            !leased(&staged[0]),
            "a crashed read's leftover is not leased"
        );

        let (r, text) = drain_str(&root, "beta");
        r.unwrap();
        // The leftover was in draining/ before this drain's receive:
        // the redelivery line precedes its direct text.
        let line = format!(
            "[redelivery] check whether you already did this; if so, only run: seat done {}\n",
            id_of(&staged[0])
        );
        assert!(text.starts_with(&line), "the line comes first: {text}");
        assert!(text.contains("leftover"));
        assert_eq!(msg::list_msg_dir(&dir.join("archive")).unwrap().len(), 1);
        assert!(msg::list_msg_dir(&dir.join("draining")).unwrap().is_empty());
    }

    /// `done` archives exactly the named ids (leased or not), never
    /// touches `inbox/`, stamps `last_drained`, and prints nothing on
    /// stdout. A repeat exits 0 and moves nothing; an id found only in
    /// `inbox/` is refused (`read it first`) and nothing moves; a
    /// malformed id is refused on its own while the well-formed id
    /// beside it still archives.
    /// The three held files are leased, and `done` takes them: the
    /// lease holds a `read` off leased mail, never the bot's own done.
    #[test]
    fn done_archives_exactly_the_named_ids() {
        let root = setup();
        verbs::cmd_send(&root, Some("alpha"), "beta", "one", None).unwrap();
        verbs::cmd_send(&root, Some("alpha"), "beta", "two", None).unwrap();
        verbs::cmd_send(&root, Some("alpha"), "beta", "three", None).unwrap();
        let dir = seat::seat_dir(&root, "beta");

        let (r, text) = hold_str(&root, "beta");
        r.unwrap();
        assert!(text.contains("one") && text.contains("two") && text.contains("three"));
        let staged = msg::list_msg_dir(&dir.join("draining")).unwrap();
        assert_eq!(staged.len(), 3);
        assert!(staged.iter().all(|p| leased(p)));
        let ids: Vec<String> = staged.iter().map(|p| id_of(p)).collect();

        // Mail that is only in inbox/ names an id `done` must not
        // touch, even when its id matches.
        verbs::cmd_send(&root, Some("alpha"), "beta", "still inbox", None).unwrap();
        let inbox = msg::list_msg_dir(&dir.join("inbox")).unwrap();
        assert_eq!(inbox.len(), 1);

        done_run(&root, None, &ids[0..2]).0.unwrap();
        assert_eq!(msg::list_msg_dir(&dir.join("archive")).unwrap().len(), 2);
        assert_eq!(msg::list_msg_dir(&dir.join("draining")).unwrap().len(), 1);
        assert_eq!(msg::list_msg_dir(&dir.join("inbox")).unwrap().len(), 1);
        assert!(seat::read_meta(&dir).unwrap().last_drained.is_some());

        // A repeat of the same command exits 0 and moves nothing.
        done_run(&root, None, &ids[0..2]).0.unwrap();
        assert_eq!(msg::list_msg_dir(&dir.join("archive")).unwrap().len(), 2);
        assert_eq!(msg::list_msg_dir(&dir.join("draining")).unwrap().len(), 1);
        assert_eq!(msg::list_msg_dir(&dir.join("inbox")).unwrap().len(), 1);

        // An id only in inbox/ is refused — and inbox/ is left alone.
        let (r, notice) = done_run(&root, None, &[id_of(&inbox[0])]);
        let msg = r.unwrap_err().to_string();
        assert!(msg.contains("unread in beta/inbox"), "{msg}");
        assert!(msg.contains("read it first"), "{msg}");
        assert_eq!(notice, "", "a refusal rides the error alone");
        assert_eq!(msg::list_msg_dir(&dir.join("inbox")).unwrap().len(), 1);
        assert_eq!(msg::list_msg_dir(&dir.join("archive")).unwrap().len(), 2);
        assert_eq!(msg::list_msg_dir(&dir.join("draining")).unwrap().len(), 1);

        // A malformed id is refused on its own: the well-formed id
        // beside it still archives.
        let (r, _) = done_run(&root, None, &[ids[2].clone(), "NOPE".into()]);
        let err = r.unwrap_err();
        assert!(err.to_string().contains("8 lowercase hex"), "{err}");
        assert_eq!(msg::list_msg_dir(&dir.join("archive")).unwrap().len(), 3);
        assert_eq!(msg::list_msg_dir(&dir.join("draining")).unwrap().len(), 0);
    }

    /// Two staged files matching one id is refused naming both, and
    /// each id settles on its own: a command naming one clean id and
    /// the ambiguous one archives the clean id and refuses the other.
    #[test]
    fn two_files_matching_one_done_id_is_refused_naming_both() {
        let root = setup();
        verbs::cmd_send(&root, Some("alpha"), "beta", "first", None).unwrap();
        verbs::cmd_send(&root, Some("alpha"), "beta", "second", None).unwrap();
        let dir = seat::seat_dir(&root, "beta");
        let (r, _) = hold_str(&root, "beta");
        r.unwrap();

        // A second staged file with the same id, a different
        // timestamp: two files now match that id.
        let staged = msg::list_msg_dir(&dir.join("draining")).unwrap();
        let dupe_name = format!("20200101T000000.000000-{}.msg", id_of(&staged[0]));
        std::fs::copy(&staged[0], dir.join("draining").join(&dupe_name)).unwrap();

        let (r, _) = done_run(&root, None, &[id_of(&staged[1]), id_of(&staged[0])]);
        let msg = r.unwrap_err().to_string();
        assert!(msg.contains("matches two files"), "{msg}");
        assert!(
            msg.contains(&dupe_name)
                && msg.contains(staged[0].file_name().unwrap().to_str().unwrap()),
            "the refusal names both files: {msg}"
        );
        // The clean id archived; the ambiguous pair stayed.
        assert_eq!(msg::list_msg_dir(&dir.join("archive")).unwrap().len(), 1);
        assert_eq!(msg::list_msg_dir(&dir.join("draining")).unwrap().len(), 2);
    }

    /// An id repeated in one `--done` is success, like an id with no
    /// file: the file archives once and the command still stamps
    /// `last_drained` and exits 0.
    #[test]
    fn done_with_a_repeated_id_archives_once_and_succeeds() {
        let root = setup();
        verbs::cmd_send(&root, Some("alpha"), "beta", "repeat me", None).unwrap();
        let dir = seat::seat_dir(&root, "beta");
        let (r, _) = hold_str(&root, "beta");
        r.unwrap();
        let staged = msg::list_msg_dir(&dir.join("draining")).unwrap();
        assert_eq!(staged.len(), 1);
        let id = id_of(&staged[0]);

        done_run(&root, None, &[id.clone(), id.clone()]).0.unwrap();
        assert!(msg::list_msg_dir(&dir.join("draining")).unwrap().is_empty());
        assert_eq!(msg::list_msg_dir(&dir.join("archive")).unwrap().len(), 1);
        assert!(seat::read_meta(&dir).unwrap().last_drained.is_some());
    }

    /// An unknown id, an inbox id and a quarantined id are each
    /// refused with their words, and nothing moves.
    #[test]
    fn done_refuses_unknown_inbox_and_quarantined_ids() {
        let root = setup();
        verbs::cmd_send(&root, Some("alpha"), "beta", "unread one", None).unwrap();
        let dir = seat::seat_dir(&root, "beta");
        let inbox = msg::list_msg_dir(&dir.join("inbox")).unwrap();
        assert_eq!(inbox.len(), 1);

        // Unknown: not on this board.
        let (r, _) = done_run(&root, None, &["0000000f".into()]);
        let err = r.unwrap_err();
        assert!(
            err.to_string().contains("0000000f is not on this board"),
            "{err}"
        );

        // Unread: read it first.
        let (r, _) = done_run(&root, None, &[id_of(&inbox[0])]);
        let text = r.unwrap_err().to_string();
        assert!(text.contains("unread in beta/inbox"), "{text}");
        assert!(text.contains("read it first"), "{text}");
        assert_eq!(msg::list_msg_dir(&dir.join("inbox")).unwrap().len(), 1);

        // Quarantined: it was never delivered.
        verbs::cmd_send(&root, Some("alpha"), "beta", "quarantine me", None).unwrap();
        let files = msg::list_msg_dir(&dir.join("inbox")).unwrap();
        let raw = std::fs::read_to_string(&files[1]).unwrap();
        std::fs::write(&files[1], raw.replace("quarantine me", "tampered me")).unwrap();
        let (r, _) = drain_str(&root, "beta");
        r.unwrap_err(); // the bad mark is the named error
        let qdir = dir.join("quarantine");
        let quarantined = msg::list_msg_dir(&qdir).unwrap();
        assert_eq!(quarantined.len(), 1);
        let (r, _) = done_run(&root, None, &[id_of(&quarantined[0])]);
        let text = r.unwrap_err().to_string();
        assert!(
            text.contains("is in beta/quarantine; it was never delivered"),
            "{text}"
        );
        assert_eq!(msg::list_msg_dir(&qdir).unwrap().len(), 1);
    }

    /// Two `draining/` matches in two seats are refused naming both
    /// as `<seat>/draining/<file>`; one `draining/` match beside an
    /// archived one (an id collision) archives the `draining/` file.
    #[test]
    fn done_two_seats_matches_refuse_and_collisions_archive_the_draining_one() {
        let root = setup();
        verbs::cmd_send(&root, Some("alpha"), "beta", "first", None).unwrap();
        verbs::cmd_send(&root, Some("alpha"), "beta", "second", None).unwrap();
        let beta_dir = seat::seat_dir(&root, "beta");
        let (r, _) = hold_str(&root, "beta");
        r.unwrap();
        let staged = msg::list_msg_dir(&beta_dir.join("draining")).unwrap();
        assert_eq!(staged.len(), 2);
        let name0 = staged[0].file_name().unwrap().to_str().unwrap().to_string();
        let name1 = staged[1].file_name().unwrap().to_str().unwrap().to_string();

        // The same file staged in another seat: two matches on the
        // board.
        let alpha_dir = seat::seat_dir(&root, "alpha");
        std::fs::copy(&staged[0], alpha_dir.join("draining").join(&name0)).unwrap();
        let (r, _) = done_run(&root, None, &[id_of(&staged[0])]);
        let text = r.unwrap_err().to_string();
        assert!(text.contains("matches two files"), "{text}");
        assert!(
            text.contains(&format!("alpha/draining/{name0}"))
                && text.contains(&format!("beta/draining/{name0}")),
            "the refusal names both seats' files: {text}"
        );
        // Nothing moved.
        assert_eq!(
            msg::list_msg_dir(&beta_dir.join("draining")).unwrap().len(),
            2
        );
        assert_eq!(
            msg::list_msg_dir(&alpha_dir.join("draining"))
                .unwrap()
                .len(),
            1
        );

        // An id collision — the other staged file also exists,
        // archived, under alpha — archives the draining one and
        // leaves the archived file alone.
        std::fs::copy(&staged[1], alpha_dir.join("archive").join(&name1)).unwrap();
        done_run(&root, None, &[id_of(&staged[1])]).0.unwrap();
        assert_eq!(
            msg::list_msg_dir(&beta_dir.join("draining")).unwrap().len(),
            1
        );
        assert_eq!(
            msg::list_msg_dir(&beta_dir.join("archive")).unwrap().len(),
            1
        );
        assert_eq!(
            msg::list_msg_dir(&alpha_dir.join("archive")).unwrap().len(),
            1
        );
    }

    /// An unread inbox file is refused even when some seat already
    /// holds an `archive/` copy of the same id. The copy used to be
    /// silent success, in `done` (any seat's archive) and again in
    /// `settle` (the owner's own archive), and the inbox file never
    /// moved.
    #[test]
    fn done_refuses_unread_inbox_even_when_archived_copy_exists() {
        let root = setup();
        verbs::cmd_send(&root, Some("alpha"), "beta", "still unread", None).unwrap();
        let beta = seat::seat_dir(&root, "beta");
        let alpha = seat::seat_dir(&root, "alpha");
        let inbox = msg::list_msg_dir(&beta.join("inbox")).unwrap();
        assert_eq!(inbox.len(), 1);
        let name = inbox[0].file_name().unwrap().to_str().unwrap().to_string();
        let id = id_of(&inbox[0]);
        let planted = format!("20200101T000000.000000-{id}.msg");
        let unread = format!("done: id {id} is unread in beta/inbox; read it first");

        // Another seat's archive: `done` used to return before inbox.
        std::fs::copy(&inbox[0], alpha.join("archive").join(&planted)).unwrap();
        let (r, notice) = done_run(&root, None, std::slice::from_ref(&id));
        assert_eq!(r.unwrap_err().to_string(), unread);
        assert_eq!(notice, "");
        assert!(beta.join("inbox").join(&name).is_file());
        assert!(msg::list_msg_dir(&beta.join("archive")).unwrap().is_empty());
        assert!(alpha.join("archive").join(&planted).is_file());

        // The owner's own archive: `settle` used to return AlreadyDone
        // before it looked at inbox.
        std::fs::remove_file(alpha.join("archive").join(&planted)).unwrap();
        std::fs::copy(&inbox[0], beta.join("archive").join(&planted)).unwrap();
        let (r, _) = done_run(&root, None, &[id]);
        assert_eq!(r.unwrap_err().to_string(), unread);
        assert!(beta.join("inbox").join(&name).is_file());
        assert!(beta.join("archive").join(&planted).is_file());
        assert!(!beta.join("archive").join(&name).is_file());
    }

    /// A payload seat retires delivered inbox mail even when an
    /// archived copy of the same id already exists, on that seat or
    /// on another. The inbox file moves to `archive/`; the planted
    /// copy stays, and a retry of the now-archived id succeeds.
    #[test]
    fn done_retires_payload_inbox_even_when_archived_copy_exists_same_or_other_seat() {
        let root = setup();
        verbs::cmd_send(&root, Some("alpha"), "beta", "same seat collision", None).unwrap();
        verbs::cmd_send(&root, Some("alpha"), "beta", "other seat collision", None).unwrap();
        let beta = seat::seat_dir(&root, "beta");
        let alpha = seat::seat_dir(&root, "alpha");
        std::fs::write(beta.join("webhook.payload"), "").unwrap();
        let inbox = msg::list_msg_dir(&beta.join("inbox")).unwrap();
        assert_eq!(inbox.len(), 2);
        let same_name = inbox[0].file_name().unwrap().to_str().unwrap().to_string();
        let other_name = inbox[1].file_name().unwrap().to_str().unwrap().to_string();
        let same_id = id_of(&inbox[0]);
        let other_id = id_of(&inbox[1]);
        seat::atomic_write_json(
            &beta.join(crate::webhook::DELIVERED_FILE),
            format!("[\"{same_id}\", \"{other_id}\"]"),
        )
        .unwrap();

        let planted = format!("20200101T000000.000000-{same_id}.msg");
        std::fs::copy(&inbox[0], beta.join("archive").join(&planted)).unwrap();
        let (r, _) = done_run(&root, None, std::slice::from_ref(&same_id));
        r.unwrap();
        assert!(!beta.join("inbox").join(&same_name).exists());
        assert!(beta.join("archive").join(&same_name).is_file());
        assert!(beta.join("archive").join(&planted).is_file());
        assert!(beta.join("inbox").join(&other_name).is_file());
        assert!(seat::read_meta(&beta).unwrap().last_drained.is_some());
        let log = std::fs::read_to_string(root.join("dispatch.log")).unwrap();
        let line = log
            .strip_suffix('\n')
            .unwrap()
            .split('\n')
            .next_back()
            .unwrap();
        assert_eq!(
            line.split_once(' ').unwrap().1,
            format!("done seat=beta id={same_id} by=unknown")
        );
        // The id is archived now: a retry succeeds and moves nothing.
        done_run(&root, None, &[same_id]).0.unwrap();
        assert!(beta.join("archive").join(&same_name).is_file());
        assert!(beta.join("archive").join(&planted).is_file());
        assert!(beta.join("inbox").join(&other_name).is_file());

        let planted_other = format!("20200101T000000.000000-{other_id}.msg");
        std::fs::copy(&inbox[1], alpha.join("archive").join(&planted_other)).unwrap();
        done_run(&root, None, std::slice::from_ref(&other_id))
            .0
            .unwrap();
        assert!(!beta.join("inbox").join(&other_name).exists());
        assert!(beta.join("archive").join(&other_name).is_file());
        assert!(alpha.join("archive").join(&planted_other).is_file());
        assert!(msg::list_msg_dir(&beta.join("inbox")).unwrap().is_empty());
        let log = std::fs::read_to_string(root.join("dispatch.log")).unwrap();
        let line = log
            .strip_suffix('\n')
            .unwrap()
            .split('\n')
            .next_back()
            .unwrap();
        assert_eq!(
            line.split_once(' ').unwrap().1,
            format!("done seat=beta id={other_id} by=unknown")
        );
    }

    /// Two or more inbox matches for one id are refused naming every
    /// `<seat>/inbox/<file>`, whether they sit on two seats or twice
    /// in one inbox, and an archived copy does not turn that into
    /// success. Nothing moves. `settle` names the same way when the
    /// owner's inbox holds both files under the lock.
    #[test]
    fn done_refuses_ambiguous_inbox_matches() {
        let root = setup();
        verbs::cmd_send(&root, Some("alpha"), "beta", "one inbox", None).unwrap();
        let beta = seat::seat_dir(&root, "beta");
        let alpha = seat::seat_dir(&root, "alpha");
        let inbox = msg::list_msg_dir(&beta.join("inbox")).unwrap();
        assert_eq!(inbox.len(), 1);
        let name = inbox[0].file_name().unwrap().to_str().unwrap().to_string();
        let id = id_of(&inbox[0]);
        let planted = format!("20200101T000000.000000-{id}.msg");

        std::fs::copy(&inbox[0], alpha.join("inbox").join(&name)).unwrap();
        std::fs::copy(&inbox[0], alpha.join("archive").join(&planted)).unwrap();
        let (r, _) = done_run(&root, None, std::slice::from_ref(&id));
        assert_eq!(
            r.unwrap_err().to_string(),
            format!(
                "done: id {id} matches multiple inbox files: alpha/inbox/{name} and beta/inbox/{name}"
            )
        );
        assert!(beta.join("inbox").join(&name).is_file());
        assert!(alpha.join("inbox").join(&name).is_file());
        assert!(alpha.join("archive").join(&planted).is_file());
        assert!(msg::list_msg_dir(&beta.join("archive")).unwrap().is_empty());

        // Both files in the owner's inbox, plus that seat's archive
        // copy: `done` refuses before the lock, and `settle` refuses
        // under it, naming both inbox files.
        std::fs::remove_file(alpha.join("inbox").join(&name)).unwrap();
        let dupe = format!("20200101T000000.000000-{id}.msg");
        std::fs::copy(&inbox[0], beta.join("inbox").join(&dupe)).unwrap();
        std::fs::copy(&inbox[0], beta.join("archive").join(&planted)).unwrap();
        // `matching` lists names in filename order, the same order
        // `list_msg_dir` sorts.
        let mut names = [dupe.clone(), name.clone()];
        names.sort();
        let both = format!("beta/inbox/{} and beta/inbox/{}", names[0], names[1]);
        let (r, _) = done_run(&root, None, std::slice::from_ref(&id));
        assert_eq!(
            r.unwrap_err().to_string(),
            format!("done: id {id} matches multiple inbox files: {both}")
        );
        match settle(&root, "beta", &id).unwrap() {
            Settled::Refused(reason) => {
                assert_eq!(
                    reason,
                    format!("id {id} matches multiple inbox files: {both}")
                );
            }
            Settled::Archived(_) => panic!("ambiguous inbox was archived"),
            Settled::AlreadyDone => panic!("ambiguous inbox was treated as already done"),
        }
        assert!(beta.join("inbox").join(&name).is_file());
        assert!(beta.join("inbox").join(&dupe).is_file());
        assert!(beta.join("archive").join(&planted).is_file());
        assert!(!beta.join("archive").join(&name).is_file());
        assert!(!alpha.join("inbox").join(&name).exists());
    }

    /// One good id and one unknown id in one command: each id settles
    /// on its own, so the good id archives while the unknown one is
    /// refused — the held mail never rides back as a redelivery for
    /// the unknown id's sake.
    #[test]
    fn done_with_one_good_and_one_unknown_id_archives_the_good_one() {
        let root = setup();
        verbs::cmd_send(&root, Some("alpha"), "beta", "the good id", None).unwrap();
        let dir = seat::seat_dir(&root, "beta");
        let (r, _) = hold_str(&root, "beta");
        r.unwrap();
        let staged = msg::list_msg_dir(&dir.join("draining")).unwrap();
        assert_eq!(staged.len(), 1);

        let (r, _) = done_run(&root, None, &[id_of(&staged[0]), "0000000f".into()]);
        let err = r.unwrap_err();
        assert!(
            err.to_string().contains("0000000f is not on this board"),
            "{err}"
        );
        assert_eq!(msg::list_msg_dir(&dir.join("archive")).unwrap().len(), 1);
        assert_eq!(msg::list_msg_dir(&dir.join("draining")).unwrap().len(), 0);
    }

    /// `last_drained` is stamped on the seat whose file was archived,
    /// only there; and a hold of an empty seat stamps it too — the
    /// reader is alive even when it printed nothing.
    #[test]
    fn done_stamps_last_drained_on_the_archived_seat_and_a_hold_stamps_too() {
        let root = setup();
        verbs::cmd_send(&root, Some("alpha"), "beta", "stamp me", None).unwrap();
        let beta_dir = seat::seat_dir(&root, "beta");
        let alpha_dir = seat::seat_dir(&root, "alpha");
        let received = receive(&root, "beta").unwrap();
        assert_eq!(received.directs.len(), 1);
        // receive alone stamps nothing.
        assert!(seat::read_meta(&beta_dir).unwrap().last_drained.is_none());
        let staged = msg::list_msg_dir(&beta_dir.join("draining")).unwrap();
        assert_eq!(staged.len(), 1);

        done_run(&root, None, &[id_of(&staged[0])]).0.unwrap();
        assert!(seat::read_meta(&beta_dir).unwrap().last_drained.is_some());
        assert!(seat::read_meta(&alpha_dir).unwrap().last_drained.is_none());

        // A hold of an empty seat prints nothing and still stamps.
        let (r, text) = hold_str(&root, "alpha");
        r.unwrap();
        assert_eq!(text, "");
        assert!(seat::read_meta(&alpha_dir).unwrap().last_drained.is_some());
    }

    /// Each archived id leaves one trace line in `dispatch.log` —
    /// `done seat=<owner> id=<id> by=<--seat or unknown>` — and a
    /// cross-seat ack adds exactly one stderr line naming both seats;
    /// an ack without `--seat` traces `by=unknown` and prints no
    /// stderr line.
    #[test]
    fn done_leaves_one_trace_line_and_names_a_cross_seat_ack() {
        let root = setup();
        verbs::cmd_send(&root, Some("alpha"), "beta", "trace me", None).unwrap();
        let dir = seat::seat_dir(&root, "beta");
        let (r, _) = hold_str(&root, "beta");
        r.unwrap();
        let staged = msg::list_msg_dir(&dir.join("draining")).unwrap();
        assert_eq!(staged.len(), 1);
        let id = id_of(&staged[0]);

        // `read --seat alpha --done`: the file is beta's, so the
        // trace names beta and the ack names alpha — plus one stderr
        // line naming both.
        let (r, notice) = done_run(&root, Some("alpha"), std::slice::from_ref(&id));
        r.unwrap();
        let log = std::fs::read_to_string(root.join("dispatch.log")).unwrap();
        let line = log
            .strip_suffix('\n')
            .unwrap()
            .split('\n')
            .next_back()
            .unwrap();
        assert_eq!(
            line.split_once(' ').unwrap().1,
            format!("done seat=beta id={id} by=alpha"),
            "the trace line's content"
        );
        assert_eq!(
            notice,
            format!("done: id {id} archived from seat beta, acked by seat alpha\n"),
            "one stderr line naming both seats"
        );

        // `seat done` with no --seat traces `by=unknown` and says
        // nothing on stderr.
        verbs::cmd_send(&root, Some("alpha"), "beta", "trace two", None).unwrap();
        let (r, _) = hold_str(&root, "beta");
        r.unwrap();
        let staged2 = msg::list_msg_dir(&dir.join("draining")).unwrap();
        let id2 = id_of(&staged2[0]);
        let (r2, notice2) = done_run(&root, None, std::slice::from_ref(&id2));
        r2.unwrap();
        let log2 = std::fs::read_to_string(root.join("dispatch.log")).unwrap();
        let line2 = log2
            .strip_suffix('\n')
            .unwrap()
            .split('\n')
            .next_back()
            .unwrap();
        assert_eq!(
            line2.split_once(' ').unwrap().1,
            format!("done seat=beta id={id2} by=unknown")
        );
        assert_eq!(notice2, "");
    }

    /// The id moves from `inbox/` to `draining/` between the caller's
    /// request and the archive (a read or lease staged it while done
    /// waited on the seat lock): done re-resolves the folder under the
    /// lock, archives it from `draining/` with its trace line, and
    /// never exits 0 with the mail still leased.
    #[test]
    fn done_archives_from_draining_when_the_file_moves_before_the_lock() {
        let root = setup();
        verbs::cmd_send(&root, Some("alpha"), "beta", "moved mid-flight", None).unwrap();
        let dir = seat::seat_dir(&root, "beta");
        // Payload mode with the id delivered, so the file may retire
        // straight out of inbox/.
        std::fs::write(dir.join("webhook.payload"), "").unwrap();
        let inbox = msg::list_msg_dir(&dir.join("inbox")).unwrap();
        assert_eq!(inbox.len(), 1);
        let id = id_of(&inbox[0]);
        seat::atomic_write_json(
            &dir.join(crate::webhook::DELIVERED_FILE),
            format!("[\"{id}\"]"),
        )
        .unwrap();

        // Hold the seat lock so done's board scan finishes and it
        // blocks before the settle; then a receive stages the file,
        // exactly as a read or lease would.
        let held = seat::Flock::seat(&dir, "beta").unwrap();
        let name = inbox[0].file_name().unwrap().to_str().unwrap().to_string();
        let (tx, rx) = std::sync::mpsc::channel::<(Result<()>, String)>();
        let root2 = root.clone();
        let id2 = id.clone();
        let waiter = std::thread::spawn(move || {
            let mut err = Vec::new();
            let r = done(&root2, None, &[id2], &mut err);
            let _ = tx.send((r, String::from_utf8(err).unwrap()));
        });
        std::thread::sleep(Duration::from_millis(300));
        std::fs::rename(
            dir.join("inbox").join(&name),
            dir.join("draining").join(&name),
        )
        .unwrap();
        drop(held);
        let (r, notice) = rx.recv_timeout(Duration::from_secs(5)).unwrap();
        waiter.join().unwrap();
        r.unwrap();
        assert_eq!(notice, "");
        // Archived from draining/ — never left leased — and traced.
        assert!(msg::list_msg_dir(&dir.join("inbox")).unwrap().is_empty());
        assert!(msg::list_msg_dir(&dir.join("draining")).unwrap().is_empty());
        assert_eq!(msg::list_msg_dir(&dir.join("archive")).unwrap().len(), 1);
        let log = std::fs::read_to_string(root.join("dispatch.log")).unwrap();
        let line = log
            .strip_suffix('\n')
            .unwrap()
            .split('\n')
            .next_back()
            .unwrap();
        assert_eq!(
            line.split_once(' ').unwrap().1,
            format!("done seat=beta id={id} by=unknown")
        );
    }

    /// A `webhook.payload` seat retires inbox mail its webhook
    /// recorded as delivered: one rename under the seat lock, with the
    /// trace line. Any other inbox id on that seat stays refused —
    /// peer mail, mail not yet POSTed — and a seat without the marker
    /// is refused outright.
    #[test]
    fn payload_seats_retire_delivered_inbox_mail() {
        let root = setup();
        verbs::cmd_send(&root, Some("alpha"), "beta", "payload shown", None).unwrap();
        verbs::cmd_send(&root, Some("alpha"), "beta", "never POSTed", None).unwrap();
        verbs::cmd_send(&root, Some("beta"), "alpha", "no marker here", None).unwrap();
        let beta_dir = seat::seat_dir(&root, "beta");
        let alpha_dir = seat::seat_dir(&root, "alpha");
        std::fs::write(beta_dir.join("webhook.payload"), "").unwrap();
        let delivered_id = id_of(&msg::list_msg_dir(&beta_dir.join("inbox")).unwrap()[0]);
        seat::atomic_write_json(
            &beta_dir.join(crate::webhook::DELIVERED_FILE),
            format!("[\"{delivered_id}\"]"),
        )
        .unwrap();

        // The delivered id retires from inbox/ with a trace line.
        let (r, _) = done_run(&root, None, std::slice::from_ref(&delivered_id));
        r.unwrap();
        assert_eq!(
            msg::list_msg_dir(&beta_dir.join("archive")).unwrap().len(),
            1
        );
        assert_eq!(msg::list_msg_dir(&beta_dir.join("inbox")).unwrap().len(), 1);
        let log = std::fs::read_to_string(root.join("dispatch.log")).unwrap();
        let line = log
            .strip_suffix('\n')
            .unwrap()
            .split('\n')
            .next_back()
            .unwrap();
        assert_eq!(
            line.split_once(' ').unwrap().1,
            format!("done seat=beta id={delivered_id} by=unknown")
        );

        // An inbox id NOT in webhook-delivered.json stays unread.
        let undelivered_id = id_of(&msg::list_msg_dir(&beta_dir.join("inbox")).unwrap()[0]);
        let (r, _) = done_run(&root, None, std::slice::from_ref(&undelivered_id));
        let text = r.unwrap_err().to_string();
        assert!(
            text.contains(&format!(
                "id {undelivered_id} is unread in beta/inbox; read it first"
            )),
            "{text}"
        );
        assert_eq!(msg::list_msg_dir(&beta_dir.join("inbox")).unwrap().len(), 1);

        // A seat without the marker is refused even with a delivered
        // record staged: the marker gates the whole path.
        let no_marker_id = id_of(&msg::list_msg_dir(&alpha_dir.join("inbox")).unwrap()[0]);
        seat::atomic_write_json(
            &alpha_dir.join(crate::webhook::DELIVERED_FILE),
            format!("[\"{no_marker_id}\"]"),
        )
        .unwrap();
        let (r, _) = done_run(&root, None, std::slice::from_ref(&no_marker_id));
        let text = r.unwrap_err().to_string();
        assert!(
            text.contains(&format!(
                "id {no_marker_id} is unread in alpha/inbox; read it first"
            )),
            "{text}"
        );
        assert_eq!(
            msg::list_msg_dir(&alpha_dir.join("inbox")).unwrap().len(),
            1
        );
    }

    /// A mixed command settles each id: the valid ones archive, every
    /// refused id is reported exactly once — in one error `main`
    /// prints — and the command exits nonzero.
    #[test]
    fn a_mixed_command_archives_the_valid_ids_and_exits_nonzero() {
        let root = setup();
        verbs::cmd_send(&root, Some("alpha"), "beta", "held good", None).unwrap();
        let dir = seat::seat_dir(&root, "beta");
        let (r, _) = hold_str(&root, "beta");
        r.unwrap();
        let staged = msg::list_msg_dir(&dir.join("draining")).unwrap();
        assert_eq!(staged.len(), 1);
        let good = id_of(&staged[0]);
        verbs::cmd_send(&root, Some("alpha"), "beta", "still unread", None).unwrap();
        let unread = id_of(&msg::list_msg_dir(&dir.join("inbox")).unwrap()[0]);

        let (r, notice) = done_run(
            &root,
            None,
            &[good.clone(), "0000000f".into(), unread.clone()],
        );
        let text = r.unwrap_err().to_string();
        // The good id archived, in command order.
        assert_eq!(msg::list_msg_dir(&dir.join("archive")).unwrap().len(), 1);
        assert!(msg::list_msg_dir(&dir.join("draining")).unwrap().is_empty());
        // Each refusal named exactly once, in command order, and
        // nowhere else: the notice sink stayed empty.
        assert_eq!(
            text.matches("0000000f is not on this board").count(),
            1,
            "{text}"
        );
        assert_eq!(
            text.matches(&format!(
                "id {unread} is unread in beta/inbox; read it first"
            ))
            .count(),
            1,
            "{text}"
        );
        assert!(
            text.find("0000000f").unwrap() < text.find(&unread).unwrap(),
            "refusals keep command order: {text}"
        );
        assert_eq!(notice, "", "refusals ride the error alone");
    }

    /// A `last_drained` stamp that fails after a successful rename
    /// never hides the archive: the id is archived WITH its trace
    /// line, the stamp's failure is that id's refusal — reported
    /// exactly once — and the ids after it still settle.
    #[test]
    fn a_stamp_failure_after_the_rename_still_traces_and_settles_the_rest() {
        let root = setup();
        verbs::cmd_send(&root, Some("alpha"), "beta", "stamp fails", None).unwrap();
        verbs::cmd_send(&root, Some("beta"), "alpha", "settles after", None).unwrap();
        let beta_dir = seat::seat_dir(&root, "beta");
        let alpha_dir = seat::seat_dir(&root, "alpha");
        let (r, _) = hold_str(&root, "beta");
        r.unwrap();
        let (r, _) = hold_str(&root, "alpha");
        r.unwrap();
        let beta_id = id_of(&msg::list_msg_dir(&beta_dir.join("draining")).unwrap()[0]);
        let alpha_id = id_of(&msg::list_msg_dir(&alpha_dir.join("draining")).unwrap()[0]);

        // The rename will succeed, the stamp cannot: corrupt meta.
        std::fs::write(beta_dir.join("meta.json"), "{ nope").unwrap();

        let (r, _) = done_run(&root, None, &[beta_id.clone(), alpha_id.clone()]);
        let text = r.unwrap_err().to_string();
        // Both ids archived — the failure never ended the loop.
        assert_eq!(
            msg::list_msg_dir(&beta_dir.join("archive")).unwrap().len(),
            1
        );
        assert_eq!(
            msg::list_msg_dir(&alpha_dir.join("archive")).unwrap().len(),
            1
        );
        // The archived id still has its trace line, failure or not.
        let log = std::fs::read_to_string(root.join("dispatch.log")).unwrap();
        assert!(
            log.contains(&format!("done seat=beta id={beta_id} by=unknown")),
            "{log}"
        );
        assert!(
            log.contains(&format!("done seat=alpha id={alpha_id} by=unknown")),
            "{log}"
        );
        // The stamp's failure is that id's refusal, exactly once.
        assert_eq!(text.matches(&beta_id).count(), 1, "{text}");
        assert!(text.contains("corrupt seat meta"), "{text}");
    }

    /// An error settling one id — here the rename lands on a
    /// directory, so it fails with an io error — is that id's refusal
    /// alone: the file stays where it is, the reason is reported
    /// exactly once, and the ids after it still settle. (A busy owner
    /// seat reaches the same branch after its 30s wait.)
    #[test]
    fn an_error_settling_one_id_never_blocks_the_later_ones() {
        let root = setup();
        verbs::cmd_send(&root, Some("alpha"), "beta", "cannot archive", None).unwrap();
        verbs::cmd_send(&root, Some("beta"), "alpha", "archives fine", None).unwrap();
        let beta_dir = seat::seat_dir(&root, "beta");
        let alpha_dir = seat::seat_dir(&root, "alpha");
        let (r, _) = hold_str(&root, "beta");
        r.unwrap();
        let (r, _) = hold_str(&root, "alpha");
        r.unwrap();
        let staged = msg::list_msg_dir(&beta_dir.join("draining")).unwrap();
        assert_eq!(staged.len(), 1);
        let beta_id = id_of(&staged[0]);
        let alpha_id = id_of(&msg::list_msg_dir(&alpha_dir.join("draining")).unwrap()[0]);

        // The rename's destination already exists as a directory: the
        // rename fails with an io error, not NotFound.
        let name = staged[0].file_name().unwrap().to_str().unwrap().to_string();
        std::fs::create_dir_all(beta_dir.join("archive").join(&name)).unwrap();

        let (r, _) = done_run(&root, None, &[beta_id.clone(), alpha_id.clone()]);
        let text = r.unwrap_err().to_string();
        // The blocked id's file stayed in draining/, refused exactly
        // once.
        assert_eq!(
            msg::list_msg_dir(&beta_dir.join("draining")).unwrap().len(),
            1
        );
        assert_eq!(text.matches(&beta_id).count(), 1, "{text}");
        assert!(text.contains("io error"), "{text}");
        // The later id settled: archived with its trace line, and the
        // blocked id never got one.
        assert_eq!(
            msg::list_msg_dir(&alpha_dir.join("archive")).unwrap().len(),
            1
        );
        let log = std::fs::read_to_string(root.join("dispatch.log")).unwrap();
        assert!(
            log.contains(&format!("done seat=alpha id={alpha_id} by=unknown")),
            "{log}"
        );
        assert!(
            !log.contains(&format!("done seat=beta id={beta_id}")),
            "{log}"
        );
    }

    /// A redelivery is exactly the redelivery line plus the direct
    /// text: hold, expire the lease, hold again — byte for byte.
    #[test]
    fn an_expired_hold_reprints_under_the_redelivery_line() {
        let root = setup();
        verbs::cmd_send(&root, Some("alpha"), "beta", "expired body", None).unwrap();
        let dir = seat::seat_dir(&root, "beta");
        let (r, text) = hold_str(&root, "beta");
        r.unwrap();
        assert!(text.contains("expired body"));
        assert!(!text.contains("[redelivery]"), "fresh mail: {text}");

        let staged = msg::list_msg_dir(&dir.join("draining")).unwrap();
        assert_eq!(staged.len(), 1);
        let id = id_of(&staged[0]);
        set_mtime(&staged[0], SystemTime::now() - Duration::from_secs(1)).unwrap();

        let (r2, text2) = hold_str(&root, "beta");
        r2.unwrap();
        // The first hold's output was exactly the direct text (pinned
        // byte for byte by drain_prints_the_full_direct_text), so the
        // reprint is the line plus that, byte for byte.
        assert_eq!(
            text2,
            format!(
                "[redelivery] check whether you already did this; if so, only run: seat done {id}\n{text}"
            ),
            "the reprint is the line plus the direct text"
        );
    }

    /// A hold printing one fresh and one expired message marks only
    /// the expired one: exactly one redelivery line, naming its id.
    #[test]
    fn a_hold_marks_only_the_expired_message_redelivery() {
        let root = setup();
        verbs::cmd_send(&root, Some("alpha"), "beta", "old news", None).unwrap();
        let dir = seat::seat_dir(&root, "beta");
        let (r, _) = hold_str(&root, "beta");
        r.unwrap();
        let staged = msg::list_msg_dir(&dir.join("draining")).unwrap();
        assert_eq!(staged.len(), 1);
        let old_id = id_of(&staged[0]);
        set_mtime(&staged[0], SystemTime::now() - Duration::from_secs(1)).unwrap();

        verbs::cmd_send(&root, Some("alpha"), "beta", "fresh news", None).unwrap();
        let (r2, text) = hold_str(&root, "beta");
        r2.unwrap();
        assert!(text.contains("old news") && text.contains("fresh news"));
        let lines: Vec<&str> = text.lines().collect();
        let redeliveries: Vec<&&str> = lines
            .iter()
            .filter(|l| l.starts_with("[redelivery]"))
            .collect();
        assert_eq!(redeliveries.len(), 1, "one line only: {text}");
        assert_eq!(
            *redeliveries[0],
            format!("[redelivery] check whether you already did this; if so, only run: seat done {old_id}"),
            "the line names the expired message's id: {text}"
        );
    }

    /// Root reads through mode 000, so a chmod test cannot fail the read.
    fn skip_mode_000() -> bool {
        if unsafe { libc::geteuid() } == 0 {
            eprintln!("skipped: root reads a mode 000 file");
            true
        } else {
            false
        }
    }

    fn register_gamma(root: &Path) {
        verbs::cmd_register(root, "gamma", "sb", None, None, Vec::new(), None, None).unwrap();
    }

    /// chmod 000 on alpha's token: gamma's mail is delivered, alpha's
    /// stays in `draining/`, nothing is quarantined, and `stuck` names
    /// alpha's file. After chmod 600 the next receive delivers it.
    #[test]
    fn unreadable_sender_token_skips_that_mail_and_delivers_the_rest() {
        use std::os::unix::fs::PermissionsExt;
        if skip_mode_000() {
            return;
        }
        let root = setup();
        register_gamma(&root);
        verbs::cmd_send(&root, Some("alpha"), "beta", "from alpha", None).unwrap();
        verbs::cmd_send(&root, Some("gamma"), "beta", "from gamma", None).unwrap();
        let token = seat::token_path(&seat::seat_dir(&root, "alpha"));
        std::fs::set_permissions(&token, std::fs::Permissions::from_mode(0o000)).unwrap();

        let received = receive(&root, "beta").unwrap();
        assert_eq!(received.directs.len(), 1, "gamma is delivered");
        assert_eq!(received.directs[0].body, "from gamma");
        assert!(received.bad_marks.is_empty());
        assert!(!received.unreadable);
        assert_eq!(received.stuck.len(), 1);
        let (file, err) = &received.stuck[0];
        assert!(err.contains("io error:"), "{err}");
        let beta = seat::seat_dir(&root, "beta");
        let stuck_path = beta.join("draining").join(file);
        assert!(stuck_path.is_file(), "alpha's file stays in draining/");
        assert!(!leased(&stuck_path), "a stuck file is not leased");
        let (header, body) = msg::read_msg(&stuck_path).unwrap();
        assert_eq!(header.from, "alpha");
        assert_eq!(body, "from alpha");
        assert!(msg::list_msg_dir(&beta.join("quarantine"))
            .unwrap()
            .is_empty());
        assert_eq!(msg::list_msg_dir(&beta.join("draining")).unwrap().len(), 2);

        std::fs::set_permissions(&token, std::fs::Permissions::from_mode(0o600)).unwrap();
        let again = receive(&root, "beta").unwrap();
        assert!(again.stuck.is_empty(), "{:?}", again.stuck);
        assert!(again.bad_marks.is_empty());
        assert!(
            again.directs.iter().any(|d| d.body == "from alpha"),
            "the next receive delivers alpha's mail"
        );
        assert!(msg::list_msg_dir(&beta.join("quarantine"))
            .unwrap()
            .is_empty());
    }

    /// The same shape with chmod 000 on one staged `.msg`. It fails if
    /// that file is quarantined.
    #[test]
    fn unreadable_msg_file_skips_that_file_and_delivers_the_rest() {
        use std::os::unix::fs::PermissionsExt;
        if skip_mode_000() {
            return;
        }
        let root = setup();
        register_gamma(&root);
        verbs::cmd_send(&root, Some("alpha"), "beta", "from alpha", None).unwrap();
        verbs::cmd_send(&root, Some("gamma"), "beta", "from gamma", None).unwrap();
        let beta = seat::seat_dir(&root, "beta");
        let draining = beta.join("draining");
        std::fs::create_dir_all(&draining).unwrap();
        for p in msg::list_msg_dir(&beta.join("inbox")).unwrap() {
            std::fs::rename(&p, draining.join(p.file_name().unwrap())).unwrap();
        }
        let mut alpha_name = String::new();
        for p in msg::list_msg_dir(&draining).unwrap() {
            let (header, _) = msg::read_msg(&p).unwrap();
            if header.from == "alpha" {
                alpha_name = file_name_of(&p);
                std::fs::set_permissions(&p, std::fs::Permissions::from_mode(0o000)).unwrap();
            }
        }
        assert!(!alpha_name.is_empty(), "alpha's staged file");

        let received = receive(&root, "beta").unwrap();
        assert_eq!(received.directs.len(), 1);
        assert_eq!(received.directs[0].body, "from gamma");
        assert!(received.bad_marks.is_empty());
        assert!(!received.unreadable);
        assert_eq!(received.stuck.len(), 1);
        assert_eq!(received.stuck[0].0, alpha_name);
        assert!(
            received.stuck[0].1.contains("io error:"),
            "{}",
            received.stuck[0].1
        );
        let stuck_path = draining.join(&alpha_name);
        assert!(
            stuck_path.is_file(),
            "the unreadable file stays in draining/"
        );
        assert!(!leased(&stuck_path));
        assert!(msg::list_msg_dir(&beta.join("quarantine"))
            .unwrap()
            .is_empty());

        std::fs::set_permissions(&stuck_path, std::fs::Permissions::from_mode(0o600)).unwrap();
        let again = receive(&root, "beta").unwrap();
        assert!(again.stuck.is_empty(), "{:?}", again.stuck);
        assert!(
            again.directs.iter().any(|d| d.body == "from alpha"),
            "the next receive delivers the file"
        );
        assert!(msg::list_msg_dir(&beta.join("quarantine"))
            .unwrap()
            .is_empty());
    }

    /// A dangling symlink and a directory whose name ends in `.msg`,
    /// planted in `draining/` beside one valid message, do not block
    /// the seat. It fails if either is quarantined.
    #[test]
    fn a_dangling_symlink_and_a_directory_named_like_mail_do_not_block_the_seat() {
        let root = setup();
        verbs::cmd_send(&root, Some("alpha"), "beta", "valid body", None).unwrap();
        let beta = seat::seat_dir(&root, "beta");
        let draining = beta.join("draining");
        std::fs::create_dir_all(&draining).unwrap();
        let link = "20260101T000000.000000-dangling.msg";
        let dirname = "20260101T000000.000001-notmail1.msg";
        std::os::unix::fs::symlink("missing-target", draining.join(link)).unwrap();
        std::fs::create_dir(draining.join(dirname)).unwrap();

        // The field, before the delivering pass commits.
        let received = receive(&root, "beta").unwrap();
        assert_eq!(received.directs.len(), 1);
        assert_eq!(received.directs[0].body, "valid body");
        assert!(received.bad_marks.is_empty());
        assert!(!received.unreadable);
        let stuck_names: Vec<&str> = received.stuck.iter().map(|(f, _)| f.as_str()).collect();
        assert!(stuck_names.contains(&link), "{stuck_names:?}");
        assert!(stuck_names.contains(&dirname), "{stuck_names:?}");
        assert_eq!(received.stuck.len(), 2);
        assert!(msg::list_msg_dir(&beta.join("quarantine"))
            .unwrap()
            .is_empty());

        // The same classification, driven through `drain` so the commit
        // runs: the valid message is archived and both planted entries
        // are named and left in `draining/`.
        let (r, text) = drain_str(&root, "beta");
        assert!(text.contains("valid body"), "{text}");
        let err = r.unwrap_err().to_string();
        assert!(err.contains(&format!("beta/draining/{link}")), "{err}");
        assert!(err.contains(&format!("beta/draining/{dirname}")), "{err}");
        assert_eq!(err.matches("could not be read").count(), 2, "{err}");
        assert!(draining.join(link).symlink_metadata().is_ok());
        assert!(draining.join(dirname).is_dir());
        assert!(msg::list_msg_dir(&beta.join("quarantine"))
            .unwrap()
            .is_empty());
        assert_eq!(msg::list_msg_dir(&beta.join("archive")).unwrap().len(), 1);
        assert_eq!(msg::list_msg_dir(&draining).unwrap().len(), 2);
    }

    /// A non-UTF-8 token is a bad mark, not a stuck file.
    #[test]
    fn non_utf8_sender_token_is_quarantined_as_bad_mark() {
        let root = setup();
        verbs::cmd_send(&root, Some("alpha"), "beta", "from alpha", None).unwrap();
        let token = seat::token_path(&seat::seat_dir(&root, "alpha"));
        std::fs::write(&token, b"\xff\xfe not utf8").unwrap();

        let (r, text) = drain_str(&root, "beta");
        let err = r.unwrap_err();
        assert!(
            matches!(err, SeatError::BadMark(ref f) if f == "alpha"),
            "{err}"
        );
        assert!(!text.contains("from alpha"), "{text}");
        assert!(!err.to_string().contains("could not be read"), "{err}");
        let beta = seat::seat_dir(&root, "beta");
        assert_eq!(
            msg::list_msg_dir(&beta.join("quarantine")).unwrap().len(),
            1
        );
        assert!(msg::list_msg_dir(&beta.join("draining"))
            .unwrap()
            .is_empty());
        assert!(msg::list_msg_dir(&beta.join("archive")).unwrap().is_empty());
    }

    /// A missing `archive/` is created and the file moves into it.
    /// `done` on a `draining/` id succeeds with the file archived; the
    /// same for a delivered payload id still in `inbox/`. When
    /// `archive` is a regular file, `done` returns an error for that
    /// id and the source stays where it is.
    #[test]
    fn done_recreates_missing_archive_and_errors_if_archive_is_a_file() {
        use std::os::unix::fs::PermissionsExt;
        let root = setup();
        verbs::cmd_send(&root, Some("alpha"), "beta", "still draining", None).unwrap();
        let dir = seat::seat_dir(&root, "beta");
        hold_str(&root, "beta").0.unwrap();
        let staged = msg::list_msg_dir(&dir.join("draining")).unwrap();
        assert_eq!(staged.len(), 1);
        let name = staged[0].file_name().unwrap().to_str().unwrap().to_string();
        let id = id_of(&staged[0]);
        std::fs::remove_dir_all(dir.join("archive")).unwrap();

        done_run(&root, None, &[id]).0.unwrap();
        assert!(dir.join("archive").join(&name).is_file());
        assert!(!dir.join("draining").join(&name).exists());

        verbs::cmd_send(&root, Some("alpha"), "beta", "payload inbox", None).unwrap();
        std::fs::write(dir.join("webhook.payload"), "").unwrap();
        let inbox = msg::list_msg_dir(&dir.join("inbox")).unwrap();
        assert_eq!(inbox.len(), 1);
        let inbox_name = inbox[0].file_name().unwrap().to_str().unwrap().to_string();
        let inbox_id = id_of(&inbox[0]);
        seat::atomic_write_json(
            &dir.join(crate::webhook::DELIVERED_FILE),
            format!("[\"{inbox_id}\"]"),
        )
        .unwrap();
        std::fs::remove_dir_all(dir.join("archive")).unwrap();

        done_run(&root, None, &[inbox_id]).0.unwrap();
        assert!(dir.join("archive").join(&inbox_name).is_file());
        assert!(!dir.join("inbox").join(&inbox_name).exists());

        verbs::cmd_send(&root, Some("alpha"), "beta", "blocked archive", None).unwrap();
        hold_str(&root, "beta").0.unwrap();
        let staged = msg::list_msg_dir(&dir.join("draining")).unwrap();
        assert_eq!(staged.len(), 1);
        let blocked_name = staged[0].file_name().unwrap().to_str().unwrap().to_string();
        let blocked_id = id_of(&staged[0]);
        std::fs::remove_dir_all(dir.join("archive")).unwrap();
        std::fs::write(dir.join("archive"), "not a directory").unwrap();

        let (r, _) = done_run(&root, None, std::slice::from_ref(&blocked_id));
        let err = r.unwrap_err();
        assert!(err.to_string().contains(&blocked_id), "{err}");
        assert!(dir.join("draining").join(&blocked_name).is_file());
        assert!(dir.join("archive").is_file());

        // A regular file at `archive/` never reaches `settle`: `done`'s
        // pre-lock listings call `read_dir` and refuse on ENOTDIR.
        // Remove it and make the seat directory unwritable so the
        // refusal is `settle`'s `create_dir_all` (EACCES). The lock
        // file already exists from `hold`, so `Flock::seat` still
        // opens it.
        std::fs::remove_file(dir.join("archive")).unwrap();
        if skip_mode_000() {
            return;
        }
        let prior = std::fs::metadata(&dir).unwrap().permissions();
        std::fs::set_permissions(&dir, std::fs::Permissions::from_mode(0o555)).unwrap();
        let settled = settle(&root, "beta", &blocked_id);
        let (done_res, _) = done_run(&root, None, std::slice::from_ref(&blocked_id));
        std::fs::set_permissions(&dir, prior).unwrap();
        let settle_err = settled.unwrap_err();
        assert!(
            matches!(
                settle_err,
                SeatError::Io(ref io) if io.kind() == std::io::ErrorKind::PermissionDenied
            ),
            "{settle_err}"
        );
        let done_err = done_res.unwrap_err().to_string();
        assert!(
            done_err.contains(&blocked_id) && done_err.contains("Permission denied"),
            "{done_err}"
        );
        assert!(dir.join("draining").join(&blocked_name).is_file());
        assert!(!dir.join("archive").exists());
    }

    /// A file left in `draining/` with `archive/` removed is a
    /// redelivery: `drain` recreates `archive/`, prints the
    /// `[redelivery]` line, and commits the file there.
    #[test]
    fn drain_recreates_missing_archive_before_commit() {
        let root = setup();
        verbs::cmd_send(&root, Some("alpha"), "beta", "left draining", None).unwrap();
        let dir = seat::seat_dir(&root, "beta");
        let inbox = msg::list_msg_dir(&dir.join("inbox")).unwrap();
        assert_eq!(inbox.len(), 1);
        let name = inbox[0].file_name().unwrap().to_str().unwrap().to_string();
        let id = id_of(&inbox[0]);
        std::fs::rename(&inbox[0], dir.join("draining").join(&name)).unwrap();
        std::fs::remove_dir_all(dir.join("archive")).unwrap();

        let (r, text) = drain_str(&root, "beta");
        r.unwrap();
        assert!(
            text.contains(&format!(
                "[redelivery] check whether you already did this; if so, only run: seat done {id}\n"
            )),
            "{text}"
        );
        assert!(dir.join("archive").join(&name).is_file());
        assert!(!dir.join("draining").join(&name).exists());
    }
}
