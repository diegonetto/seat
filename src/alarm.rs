//! Alarms: one line to
//! `<root>/dispatch.log` and one direct message from seat `sb-watch`
//! to the seat named in `<root>/alarm-seat`, **once per cause** (not
//! per retry). When that file is absent or empty the alarm is the log
//! line only. Causes are latched per seat (`<cause>:<seat>`) — except
//! `hub-auth`, which is board-wide — and the fired set persists
//! durably at `<root>/dispatch-alarms.json`, so a retry, a respawned
//! worker and the next scan stay silent until the condition clears
//! and returns. No deduplication beyond the listed causes. The mail of
//! a new cause goes through `incident`: alarms that come close together
//! are one mail at once and one that closes them.
use crate::dispatch::QUEUED_CHUNK;
use crate::dstate::{direct_key, key_base, log_line, store_state, DispatchState, Phase};
use crate::error::Result;
use crate::hub::Hub;
use crate::seat;
use serde::{Deserialize, Serialize};
use std::collections::BTreeSet;
use std::path::Path;
use std::sync::Mutex;

/// The seat alarms are sent as (it must be registered, with a token).
pub(crate) const SEAT: &str = "sb-watch";
/// The seat whose mail is Diego's, read and written through hq.
const DIEGO: &str = "inbox";
/// `<root>/alarm-seat`: the seat alarms are mailed to (one line).
const ALARM_SEAT_FILE: &str = "alarm-seat";
const STATE_FILE: &str = "dispatch-alarms.json";
/// A message this old still undelivered is the `undelivered` cause.
pub(crate) const UNDELIVERED_AFTER_MIN: i64 = 15;
/// A `working` message older than this tells its sender, once.
pub(crate) const WORKING_NOTICE_AFTER_MIN: i64 = 20;

pub(crate) const UNDELIVERED: &str = "undelivered";
pub(crate) const SESSION_INACTIVE: &str = "session-inactive";
pub(crate) const NO_ANSWER: &str = "no-answer";
/// Board-wide (no seat): the hub's settings are the board's.
pub(crate) const HUB_AUTH: &str = "hub-auth";
pub(crate) const WEBHOOK_FAILING: &str = "webhook-failing";

/// One process-wide lock: workers fire and clear concurrently, and a
/// respawned worker must see the fired set its predecessor left (the
/// file is the record across restarts; the lock is for this process).
static LOCK: Mutex<()> = Mutex::new(());

#[derive(Serialize, Deserialize, Default, Debug, Clone)]
pub(crate) struct Fired {
    #[serde(default)]
    causes: BTreeSet<String>,
}

fn key(seat: Option<&str>, cause: &str) -> String {
    format!("{cause}:{}", seat.unwrap_or("board"))
}

fn load(root: &Path) -> Fired {
    seat::read_json(&root.join(STATE_FILE)).unwrap_or_default()
}

fn store(root: &Path, fired: &Fired) -> Result<()> {
    seat::atomic_write_json(&root.join(STATE_FILE), serde_json::to_string(fired)?)
}

/// The seat alarms are mailed to: the first line of
/// `<root>/alarm-seat`, trimmed. An absent or empty file means the
/// alarm is the log line only; one that cannot be read is an error, for
/// it may well name a seat.
pub(crate) fn alarm_seat(root: &Path) -> Result<Option<String>> {
    crate::webhook::private_line(&root.join(ALARM_SEAT_FILE))
}

/// Fire once per cause: the first occurrence writes one `alarm` log
/// line and reports `seat <seat|board>: <cause>: <detail>` to the
/// incident, which mails it from `sb-watch` to the seat named in
/// `<root>/alarm-seat`; an absent or empty file leaves the log line as
/// the whole alarm. Later occurrences are
/// silent until `clear`. A failed send (the file names a seat that is
/// not on the board) is logged and does not unlatch; a persistence
/// failure is returned.
pub(crate) fn fire(root: &Path, seat: Option<&str>, cause: &str, detail: &str) -> Result<()> {
    let _guard = LOCK.lock().unwrap();
    let mut fired = load(root);
    if !fired.causes.insert(key(seat, cause)) {
        return Ok(()); // already fired: once per cause, not per retry
    }
    store(root, &fired)?;
    let who = seat.unwrap_or("board");
    log_line(root, "alarm", who, &format!("cause={cause} {detail}"));
    if let Err(e) = crate::incident::report(
        root,
        &format!("seat {who}: {cause}: {detail}"),
        Some(key(seat, cause)),
    ) {
        log_line(
            root,
            "alarm-post-failed",
            who,
            &format!("cause={cause} error={e}"),
        );
    }
    Ok(())
}

/// The causes that stand now, or None when the record does not read.
pub(crate) fn standing(root: &Path) -> Option<BTreeSet<String>> {
    let bytes = std::fs::read(root.join(STATE_FILE)).ok()?;
    let fired: Fired = serde_json::from_slice(&bytes).ok()?;
    Some(fired.causes)
}

/// The condition cleared: a future occurrence may alarm again.
pub(crate) fn clear(root: &Path, seat: Option<&str>, cause: &str) -> Result<()> {
    let _guard = LOCK.lock().unwrap();
    let mut fired = load(root);
    if fired.causes.remove(&key(seat, cause)) {
        store(root, &fired)?;
    }
    Ok(())
}

/// The cutoff `minutes` back from now.
fn cutoff(minutes: i64) -> chrono::NaiveDateTime {
    chrono::Utc::now().naive_utc() - chrono::TimeDelta::try_minutes(minutes).unwrap_or_default()
}

/// The timestamp prefix before a mail file name's first `-`.
fn file_ts(name: &str) -> Option<chrono::NaiveDateTime> {
    name.split_once('-')
        .and_then(|(ts, _)| chrono::NaiveDateTime::parse_from_str(ts, "%Y%m%dT%H%M%S%.6f").ok())
}

/// The present mail older than the cutoff and not in the delivered
/// record, oldest first (the name's `ts` prefix is fixed width, so the
/// set's order is the age order).
fn old_files<'a>(
    present: &'a BTreeSet<String>,
    delivered: &BTreeSet<String>,
    cutoff: chrono::NaiveDateTime,
) -> Vec<&'a String> {
    present
        .iter()
        .filter(|name| {
            let Some((_, rest)) = name.split_once('-') else {
                return false;
            };
            let id = rest.strip_suffix(".msg").unwrap_or(rest);
            !delivered.contains(id) && file_ts(name).is_some_and(|t| t < cutoff)
        })
        .collect()
}

/// An old file's age in whole minutes, from its file-name `ts`.
fn age_minutes(name: &str) -> i64 {
    file_ts(name)
        .map(|t| (chrono::Utc::now().naive_utc() - t).num_minutes().max(0))
        .unwrap_or(UNDELIVERED_AFTER_MIN)
}

/// The `undelivered` cause, by message age (the header `ts`, which is
/// also the file-name prefix): fire while the seat has an item older
/// than 15 minutes still undelivered — a mail file in `inbox/` or
/// `draining/` whose id is not in the payload-delivered record — and
/// clear once it has none. Only seats this dispatcher delivers (hapi
/// or webhook) call this; pull seats stay silent.
pub(crate) fn undelivered(
    root: &Path,
    seat: &str,
    delivered: &BTreeSet<String>,
    present: &BTreeSet<String>,
) -> Result<()> {
    if old_files(present, delivered, cutoff(UNDELIVERED_AFTER_MIN)).is_empty() {
        return clear(root, Some(seat), UNDELIVERED);
    }
    fire(
        root,
        Some(seat),
        UNDELIVERED,
        &format!("an item has waited over {UNDELIVERED_AFTER_MIN} minutes undelivered"),
    )
}

/// The old file's in-flight item, when the record holds one: its
/// current delivery key (a rotated generation included) and phase.
fn item_state(seat: &str, state: &DispatchState, file: &str) -> Option<(String, Phase)> {
    let base = direct_key(seat, file);
    state
        .items
        .iter()
        .find(|(key, _)| key_base(key) == base)
        .map(|(key, item)| (key.clone(), item.phase))
}

/// One mail owed to the sender of a message that waits on a long turn.
struct WorkingNotice {
    to: String,
    id: String,
    age: i64,
}

/// The notices this pass owes, each recorded in `state` as sent: one
/// per `working` item whose message is older than
/// `WORKING_NOTICE_AFTER_MIN` and whose sender was not told yet. Mail
/// from `sb-watch` gets none (an alarm about an alarm), nor does
/// Diego's own (`inbox`: hq shows him that the seat works, and a mail
/// of ids would stand there as a chat), nor a file that does not read
/// and verify. The caller stores `state` before it
/// sends, so a failed send or a crash never repeats one.
fn take_working_notices(
    root: &Path,
    seat: &str,
    dir: &Path,
    state: &mut DispatchState,
    present: &BTreeSet<String>,
) -> Vec<WorkingNotice> {
    let mut notices = Vec::new();
    for name in old_files(present, &BTreeSet::new(), cutoff(WORKING_NOTICE_AFTER_MIN)) {
        let Some((key, Phase::Working)) = item_state(seat, state, name) else {
            continue;
        };
        let Some(item) = state.items.get_mut(&key) else {
            continue;
        };
        if item.working_notice_at.is_some() {
            continue;
        }
        let path = dir.join("draining").join(name);
        let Some(header) = crate::drain::verified_header(root, seat, &path) else {
            continue;
        };
        if header.from == SEAT || header.from == DIEGO {
            continue;
        }
        item.working_notice_at = Some(seat::now_ts());
        notices.push(WorkingNotice {
            to: header.from,
            id: header.id,
            age: age_minutes(name),
        });
    }
    notices
}

/// Mail one notice from `sb-watch` to the message's sender: one
/// `working-notice` log line, or `alarm-post-failed` when the send
/// fails. Never retried.
fn send_working_notice(root: &Path, seat: &str, notice: &WorkingNotice) {
    let WorkingNotice { to, id, age } = notice;
    let body = format!(
        "seat {seat}: your message {id} has waited {age} min while {seat}'s session is on one \
         turn; it lands when that turn ends"
    );
    match crate::verbs::send(root, Some(SEAT), to, &body, None) {
        Ok(_) => log_line(root, "working-notice", seat, &format!("id={id} to={to}")),
        Err(e) => log_line(
            root,
            "alarm-post-failed",
            seat,
            &format!("cause=working-notice id={id} to={to} error={e}"),
        ),
    }
}

/// The hapi pass's `undelivered`: the same file-age rule, with the
/// exceptions the bound session decides, per old file. The session is
/// read only when something is old or an item is stored `working`.
///
/// Invariant: only an explicit signal skips a page. A `posted` item on
/// an active session reporting `thinking` exactly `true` becomes
/// `working`; a `posted` item the hub reports invoked on an active
/// session is delivered (the hub marks invoked only when the turn
/// ends, and this runs before the pass's poll commits that mark).
/// Anything else old pages: a missing or non-boolean flag, an inactive
/// session, a hub error, never-posted mail. Any read that does not say
/// thinking returns a `working` item to `posted`, so a stale fact never
/// silences a page. The page text names the read (`session idle for N
/// min`, `thinking unknown`, `session not active`). When every old file
/// is skipped the latch clears, so the page fires when the turn ends.
///
/// A `working` item never pages, but once its message is older than
/// `WORKING_NOTICE_AFTER_MIN` its sender gets one mail saying so.
pub(crate) fn undelivered_hapi(
    root: &Path,
    seat: &str,
    dir: &Path,
    state: &mut DispatchState,
    present: &BTreeSet<String>,
    hub: &mut Hub,
    session: &str,
) -> Result<()> {
    let old = old_files(present, &BTreeSet::new(), cutoff(UNDELIVERED_AFTER_MIN));
    // A stored `working` item is reconciled even when nothing is old
    // yet: a turn that ended must not leave the phase stale until the
    // item's own file crosses the threshold.
    if old.is_empty() && !state.items.values().any(|i| i.phase == Phase::Working) {
        return clear(root, Some(seat), UNDELIVERED); // nothing old is owed
    }
    // Asked only when something is old or something is stored
    // `working`: a clean pass never pays for this read.
    let session_read = hub.session_state(session).map_err(|e| e.to_string());
    let thinking = matches!(&session_read, Ok(s) if s.active && s.thinking == Some(true));
    // The stored `working` phase: set for every in-flight posted item
    // while the read says the session thinks (the session is on the
    // turn, all its queued mail included), ended by the first read
    // that does not — which is the phase the alarm below fires on.
    let now = seat::now_ts();
    let mut moved = false;
    for item in state.items.values_mut() {
        match (thinking, item.phase) {
            (true, Phase::Posted) => {
                item.phase = Phase::Working;
                item.working_at = Some(now.clone());
                moved = true;
            }
            (false, Phase::Working) => {
                item.phase = Phase::Posted;
                item.working_at = None;
                moved = true;
            }
            _ => {}
        }
    }
    let notices = take_working_notices(root, seat, dir, state, present);
    if moved || !notices.is_empty() {
        store_state(dir, state)?; // before any send: at most one each
    }
    for notice in &notices {
        send_working_notice(root, seat, notice);
    }
    // The turn may have ended since the POST: the invoked mark is read
    // here too, for the old posted items of an active session only.
    // A queued read that fails never skips — its error is kept for the
    // page below (the pass's own poll fails with it moments later, but
    // that cannot amend the message already latched here).
    let active = matches!(&session_read, Ok(s) if s.active);
    let mut invoked: BTreeSet<String> = BTreeSet::new();
    let mut queued_err: Option<String> = None;
    if active && !thinking {
        let keys: Vec<String> = old
            .iter()
            .filter_map(|name| item_state(seat, state, name))
            .filter(|(_, phase)| *phase == Phase::Posted)
            .map(|(key, _)| key)
            .collect();
        for chunk in keys.chunks(QUEUED_CHUNK) {
            match hub.queued_state(session, chunk) {
                Ok(qs) => {
                    invoked.extend(qs.invoked.iter().filter(|k| chunk.contains(k)).cloned());
                }
                Err(e) => {
                    queued_err.get_or_insert(e.to_string());
                }
            }
        }
    }
    let skipped = |name: &str| match item_state(seat, state, name) {
        Some((_, Phase::Working)) => true, // the session is on it
        Some((key, Phase::Posted)) => active && invoked.contains(&key), // delivered this pass
        _ => false,                        // never-posted mail, or no record
    };
    let Some(name) = old.iter().copied().find(|name| !skipped(name)) else {
        return clear(root, Some(seat), UNDELIVERED); // every old file is worked or delivered
    };
    let base = format!("an item has waited over {UNDELIVERED_AFTER_MIN} minutes undelivered");
    let posted = item_state(seat, state, name).is_some_and(|(_, p)| p == Phase::Posted);
    let age = age_minutes(name);
    let detail = match &session_read {
        Err(e) if posted => format!("{base} (posted, hub session read failed: {e})"),
        Err(e) => format!("{base} (hub session read failed: {e})"),
        Ok(s) if posted => {
            if !s.active {
                format!("{base} (posted, waited {age} min, session not active)")
            } else if let Some(e) = &queued_err {
                format!("{base} (posted, waited {age} min, hub queued read failed: {e})")
            } else if s.thinking == Some(false) {
                format!("{base} (posted, session idle for {age} min)")
            } else {
                format!("{base} (posted, waited {age} min, session thinking unknown)")
            }
        }
        Ok(_) => base,
    };
    fire(root, Some(seat), UNDELIVERED, &detail)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Selection preserves the whole ordered result, including the
    /// strict microsecond boundary and the exact delivered-id rule.
    #[test]
    fn old_files_complete_selection() {
        let present = [
            "20251231T235959.999999-first.msg",
            "20260101T000000.000000-id-with-dash.msg",
            "20260101T000000.000000-keep.msg.msg",
            "20260101T000000.000000-without-extension",
            "20260101T000000.000000-delivered.msg",
            "20260101T000000.000000-delivered",
            "20260101T000000.000000-delivered-with-dash.msg",
            "20260101T000000.000000-",
            "20260101T000000.000000-.msg",
            "20260101T000000.000001-exact.msg",
            "20260101T000000.000002-newer.msg",
            "20250230T000000.000000-invalid-date.msg",
            "20251231T235959.999999",
            "invalid-id.msg",
        ]
        .map(str::to_string)
        .into_iter()
        .collect();
        let delivered = ["delivered", "delivered-with-dash", "", "keep"]
            .map(str::to_string)
            .into_iter()
            .collect();
        let cutoff = chrono::NaiveDate::from_ymd_opt(2026, 1, 1)
            .unwrap()
            .and_hms_micro_opt(0, 0, 0, 1)
            .unwrap();
        assert_eq!(
            old_files(&present, &delivered, cutoff)
                .into_iter()
                .map(String::as_str)
                .collect::<Vec<_>>(),
            [
                "20251231T235959.999999-first.msg",
                "20260101T000000.000000-id-with-dash.msg",
                "20260101T000000.000000-keep.msg.msg",
                "20260101T000000.000000-without-extension",
            ]
        );
    }

    /// Mid-minute fixtures leave thirty seconds for the call while
    /// pinning the complete integer result, fallback and zero clamp.
    #[test]
    fn age_minutes_complete_values() {
        let now = chrono::Utc::now();
        for (offset, expected) in [(-2550, 42), (-30, 0), (3600, 0)] {
            let ts = now + chrono::TimeDelta::seconds(offset);
            let name = format!("{}-id-with-dash.msg", ts.format("%Y%m%dT%H%M%S%.6f"));
            assert_eq!(age_minutes(&name), expected, "{name}");
        }
        for name in [
            "",
            "20260101T000000.000000",
            "invalid-id.msg",
            "20250230T000000.000000-id.msg",
        ] {
            assert_eq!(age_minutes(name), 15, "{name}");
        }
        assert!(chrono::Utc::now() - now < chrono::TimeDelta::seconds(30));
    }
}
