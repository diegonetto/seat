//! `seat dispatch`: the one service delivering the board's mail.
//! Routing is by configuration alone, at the seam in `run`: a seat in
//! `hapi-sessions.json` is `hapi` (its pass body below, client in
//! `hub`), else a seat directory holding `webhook.url` is `webhook`
//! (`webhook` — no hub needed), else pull — no push, the seat reads
//! when it chooses. The alarm hooks live in the hapi pass
//! where it is.
use crate::alarm;
pub(crate) use crate::backoff::Waits;
use crate::backoff::SLICE;
use crate::board;
use crate::drain::{self, Received};
use crate::dstate::{
    direct_key, direct_text, key_base, load_state, log_line, next_delivery_key, probe_state,
    store_state, DispatchState, ItemState, LastDelivery, Phase, StateProbe, StuckLogged,
};
use crate::error::{Result, SeatError};
use crate::hub::{Hub, HubConfig};
use crate::identity::{bound_session, Bindings};
use crate::msg;
use crate::seat::{self, Flock};
use crate::sleep;
use crate::verbs::sorted_seat_names;
use crate::webhook;
use std::collections::btree_map::Entry;
use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::Duration;

const SCAN_EVERY: Duration = Duration::from_secs(2);
/// The dispatcher's heartbeat at the board root: one timestamp per
/// pass, the mail watchdog's liveness fact.
const HEARTBEAT_FILE: &str = "dispatch-heartbeat";
/// Latched while a present `dispatch.json` cannot be read or will not
/// parse. A missing file is not this cause.
const DISPATCH_STATE_CAUSE: &str = "dispatch-state";
/// The one `failure` rest when `dispatch.json` does not parse. The
/// alarm detail is the same string, so the log line and the alarm
/// text match.
const DISPATCH_JSON_UNPARSED: &str =
    "dispatch.json does not parse; mail stays in the inbox until the file is repaired or removed";
/// The `failure` rest when a present `dispatch.json` cannot be read
/// (`NotFound` stays the missing-file pass). The alarm detail is the
/// same string, so the log line and the alarm text match.
const DISPATCH_JSON_UNREADABLE: &str =
    "dispatch.json cannot be read; mail stays in the inbox until the file is repaired or removed";

/// localIds per queued-state call (hub limit).
pub(crate) const QUEUED_CHUNK: usize = 1000;

/// The worker's queued-state poll backoff (5 s doubling to 5 min in
/// production; tests pass something tiny).
pub(crate) const PROD_WAITS: Waits = Waits {
    first: Duration::from_secs(5),
    max: Duration::from_secs(5 * 60),
};

/// What one worker pass ended with.
#[derive(Debug, PartialEq, Eq)]
pub(crate) enum Pass {
    Idle,
    Delivered,
    Waiting,
    Blocked,
}

/// One pass of the hapi adapter for one seat. A `dispatch.json` that
/// exists and does not parse, or that is present but cannot be read,
/// returns `Pass::Blocked` before anything else. Otherwise an asleep
/// seat wakes first (`sleep::asleep_preamble`,
/// its worker's first act), then receive under the lock, update the
/// state, gate on the session, POST the staged items, then one
/// queued-state round. An idle seat sleeps here too — never in
/// `fresh_work`.
pub(crate) fn pass_seat(root: &Path, seat: &str, hub: &mut Hub) -> Result<Pass> {
    let dir = seat::seat_dir(root, seat);
    // `load_state` maps a read or parse error to the default state, and
    // a pass on that default can archive the mail, so the pass reads
    // the file once here and keeps what it parsed. A missing file, and
    // a file that parses, clears the latch so the next breakage alarms
    // again.
    let mut state = match probe_state(&dir) {
        StateProbe::Missing => {
            alarm::clear(root, Some(seat), DISPATCH_STATE_CAUSE)?;
            DispatchState::default()
        }
        StateProbe::Parsed(state) => {
            alarm::clear(root, Some(seat), DISPATCH_STATE_CAUSE)?;
            *state
        }
        StateProbe::Unparsed => {
            log_line(root, "failure", seat, DISPATCH_JSON_UNPARSED);
            alarm::fire(
                root,
                Some(seat),
                DISPATCH_STATE_CAUSE,
                DISPATCH_JSON_UNPARSED,
            )?;
            return Ok(Pass::Blocked);
        }
        StateProbe::Unreadable => {
            log_line(root, "failure", seat, DISPATCH_JSON_UNREADABLE);
            alarm::fire(
                root,
                Some(seat),
                DISPATCH_STATE_CAUSE,
                DISPATCH_JSON_UNREADABLE,
            )?;
            return Ok(Pass::Blocked);
        }
    };
    // Everything an asleep seat does before the pass's awake work —
    // settle, complete, hold, or wake — lives in sleep.rs with the
    // state it moves.
    if let Some(pass) = sleep::asleep_preamble(root, seat, &mut state, hub)? {
        return Ok(pass);
    }
    // Pull seats read themselves: never `receive` for them. The
    // binding is re-read here, after any wake rewrote it.
    let Some(session) = bound_session(root, seat) else {
        log_line(
            root,
            "failure",
            seat,
            "no binding in hapi-sessions.json; mail stays staged",
        );
        return Ok(Pass::Blocked);
    };
    // The `undelivered` cause, by message age (hapi has no
    // payload-delivered record; committed mail is archived away): mail
    // sitting in `inbox/` or `draining/` — the seat's own files —
    // older than 15 minutes by its verified header `ts`. The bound
    // session is read before the decision: a posted item on
    // a session that is thinking is `working` — the record gets the
    // phase with the time of the read, and the next pass re-reads —
    // and an item the hub reports invoked on an active session is
    // delivered, not undelivered (this decision runs before the
    // pass's poll commits and archives that mark). Every other old
    // file still pages and a hub error pages with the error named
    // (alarm.rs).
    let owed = webhook::present_files(&dir);
    alarm::undelivered_hapi(root, seat, &dir, &mut state, &owed, hub, &session)?;
    // The idle clock's pane fact: the first pass a pane is seen starts
    // the clock on that pane's own id, a gone pane clears it, and a
    // live pane the clock was not timing — `seat up`, the gallery, or
    // a down-and-up that landed inside one 2 s scan — starts the
    // clock over, so a pane that just started is never killed on the
    // previous pane's old timestamp. A multiplexer that cannot be
    // asked changes nothing (unknown is never permission to sleep).
    let mut pane_fact_changed = false;
    match crate::session::live_pane_id(seat) {
        Some(Some(id)) if state.pane_id.as_deref() != Some(id.as_str()) => {
            state.pane_seen_at = Some(seat::now_ts());
            state.pane_id = Some(id);
            pane_fact_changed = true;
        }
        Some(None) if state.pane_seen_at.is_some() => {
            state.pane_seen_at = None;
            state.pane_id = None;
            pane_fact_changed = true;
        }
        _ => {}
    }
    // The lock covers receive only; a manual read can run between
    // receive and commit.
    let received = {
        let _lock = Flock::seat(&dir, seat)?;
        drain::receive(root, seat)?
    };
    if !received.bad_marks.is_empty() || received.unreadable {
        log_line(
            root,
            "failure",
            seat,
            "unreadable or badly marked mail was rejected",
        );
    }
    // Once per pass, before either early return (no items, or an
    // inactive session). A stuck file with no key is not inserted, so
    // that pass is still Idle after this line. The next scan reloads
    // `dispatch.json` after the worker exits, so a changed set has to
    // be stored on the idle return below — `try_sleep` does not store
    // while the file is still in `draining/`.
    let stuck_changed = reconcile_stuck(root, seat, &mut state, &received.stuck);
    let mut texts: BTreeMap<String, String> = BTreeMap::new();
    for d in &received.directs {
        texts.insert(direct_key(seat, &d.file_name), direct_text(d));
    }
    // A key whose file is gone (a manual read took it) is pruned; a
    // rotated key (a generation suffix) is its file's key too, so
    // exactly one key per present file stays in flight. A stuck file
    // has no `texts` entry; a key it already has stays, and a stuck
    // file with no key is not inserted below. Item identity is the
    // file; the delivery key is the hub `localId` and may be rotated
    // (`next_delivery_key`).
    let stuck_bases: BTreeSet<String> = received
        .stuck
        .iter()
        .map(|(file, _)| direct_key(seat, file))
        .collect();
    let before_prune = state.items.len();
    state.items.retain(|k, _| {
        let base = key_base(k);
        texts.contains_key(base) || stuck_bases.contains(base)
    });
    for t in texts.keys() {
        if !state.items.keys().any(|k| key_base(k) == t.as_str()) {
            state.items.insert(t.clone(), ItemState::default());
        }
    }
    if state.items.is_empty() {
        if before_prune > 0 || pane_fact_changed || stuck_changed {
            store_state(&dir, &state)?; // persist the prune / the pane fact / the stuck set
        }
        // Sleep, decided here: a seat past its threshold with no mail,
        // a quiet session, and a record in the docket seat map.
        sleep::try_sleep(root, seat, &session, &mut state, hub)?;
        return Ok(Pass::Idle);
    }
    // A changed binding re-POSTs in-flight items to the new session.
    if state.session.as_deref() != Some(session.as_str()) {
        for item in state.items.values_mut() {
            if item.phase != Phase::Done {
                item.phase = Phase::Staged;
            }
        }
        state.session = Some(session.clone());
    }
    store_state(&dir, &state)?; // before any POST
                                // An inactive or missing session is never POSTed; the mail stays
                                // staged, recovered by the next pass. Any successful hub
                                // response — this one, active or not — clears the transport
                                // causes (`no-answer`, `hub-auth`).
    let active = hub.session_active(&session)?;
    // Items in flight must not commit on an invoked mark the ending
    // session made (see `rotate_in_flight`); one recorded Staged may be
    // mail the hub accepted before a POST loop failed or crashed
    // partway, so every in-flight item rotates. The rotation reaches
    // disk before any alarm write: an alarms file that cannot be
    // written fails the pass below, and must not leave the old key in
    // place for a same-id resume to commit.
    if !active && rotate_in_flight(&mut state) {
        store_state(&dir, &state)?;
    }
    alarm::clear(root, Some(seat), alarm::NO_ANSWER)?;
    alarm::clear(root, None, alarm::HUB_AUTH)?;
    if active {
        alarm::clear(root, Some(seat), alarm::SESSION_INACTIVE)?;
    } else {
        alarm::fire(
            root,
            Some(seat),
            alarm::SESSION_INACTIVE,
            &format!("session {session} is not active"),
        )?;
        log_line(
            root,
            "failure",
            seat,
            &format!("session {session} is not active; mail stays staged"),
        );
        return Ok(Pass::Blocked);
    }
    for (key, item) in state.items.iter_mut() {
        if item.phase == Phase::Staged {
            // A stuck key has no text this pass: do not index `texts`.
            let Some(text) = texts.get(key_base(key)) else {
                continue;
            };
            hub.post_message(&session, key, text)?;
            item.phase = Phase::Posted;
            item.accepted_at = Some(seat::now_ts());
        }
    }
    store_state(&dir, &state)?;
    poll_round(root, seat, hub, &session, &mut state, &received, &texts)
}

/// Log `stuck` for each `(file, error)` not already remembered, and
/// one `unstuck` line for each remembered file this pass did not see.
/// Replace the remembered set with this pass's pairs. Returns whether
/// the set changed.
fn reconcile_stuck(
    root: &Path,
    seat: &str,
    state: &mut DispatchState,
    stuck: &[(String, String)],
) -> bool {
    let this_pass: BTreeSet<StuckLogged> = stuck
        .iter()
        .map(|(file, error)| StuckLogged {
            file: file.clone(),
            error: error.clone(),
        })
        .collect();
    let previously = std::mem::take(&mut state.stuck_logged);
    for (file, err) in stuck {
        if !previously
            .iter()
            .any(|prior| prior.file == *file && prior.error == *err)
        {
            log_line(root, "stuck", seat, &format!("file={file} {err}"));
        }
    }
    // One line per file, not per old error text: the file cleared.
    let still: BTreeSet<&str> = this_pass.iter().map(|s| s.file.as_str()).collect();
    let mut announced: BTreeSet<&str> = BTreeSet::new();
    for prior in &previously {
        if still.contains(prior.file.as_str()) {
            continue;
        }
        if announced.insert(prior.file.as_str()) {
            log_line(root, "unstuck", seat, &format!("file={}", prior.file));
        }
    }
    let changed = previously != this_pass;
    state.stuck_logged = this_pass;
    changed
}

/// The seat's inbox mail, oldest first; an unreadable inbox reads
/// as empty. Its callers, the scan's asleep check and the fresh-work
/// check, ask only whether any mail is present.
fn inbox_mail(dir: &Path) -> Vec<PathBuf> {
    msg::list_msg_dir(&dir.join("inbox")).unwrap_or_default()
}

/// A pass found the bound session inactive while items were in
/// flight: move every in-flight item — any phase but Done, Posted
/// included — to a fresh delivery key (`next_delivery_key` — a
/// `localId` the hub has never seen) as Staged, so it is re-POSTed
/// once the session is active again. Posted is not the whole story:
/// the POST loop persists only after it succeeds, so a loop that
/// failed partway (or a crash between POST and store) leaves mail the
/// hub accepted recorded Staged — its key must move too, or the
/// invoked mark the ending session left on it would archive unread
/// mail after a resume. The hub dedupes on `(session, localId)`
/// forever, so the old mark can never commit the new key, and only an
/// invocation observed while the session was active ever does.
/// Returns whether anything moved.
fn rotate_in_flight(state: &mut DispatchState) -> bool {
    let mut moved = false;
    let old = std::mem::take(&mut state.items);
    for (key, item) in old {
        if item.phase != Phase::Done {
            // The sender's one notice belongs to the message, not to the
            // key: a fresh key must not send a second one.
            let fresh = ItemState {
                working_notice_at: item.working_notice_at,
                ..Default::default()
            };
            state.items.insert(next_delivery_key(&key), fresh);
            moved = true;
        } else {
            state.items.insert(key, item);
        }
    }
    moved
}

/// One queued-state round: re-POST ids the hub lost, commit exactly
/// the invoked items — either only while the session is still active
/// (a retry is a POST too). `queued`/`indeterminate` mean wait; absent
/// means re-POST with the same key.
fn poll_round(
    root: &Path,
    seat: &str,
    hub: &mut Hub,
    session: &str,
    state: &mut DispatchState,
    received: &Received,
    texts: &BTreeMap<String, String>,
) -> Result<Pass> {
    let dir = seat::seat_dir(root, seat);
    let keys: Vec<String> = state
        .items
        .iter()
        .filter(|(_, i)| i.phase != Phase::Done)
        .map(|(k, _)| k.clone())
        .collect();
    let mut invoked: BTreeSet<String> = BTreeSet::new();
    let mut absent: Vec<String> = Vec::new();
    for chunk in keys.chunks(QUEUED_CHUNK) {
        let qs = hub.queued_state(session, chunk)?;
        invoked.extend(qs.invoked.iter().filter(|k| chunk.contains(k)).cloned());
        for k in chunk {
            if !qs.queued.contains(k) && !qs.indeterminate.contains(k) && !qs.invoked.contains(k) {
                absent.push(k.clone());
            }
        }
    }
    // The never-archive-unread rule: the session is gone while items
    // are in flight. The hub marks queued messages invoked when a
    // session ends, and a resume can keep the same session id, so an
    // invoked mark observed around an inactive session was made by the
    // ending session — nobody read that mail. Nothing commits on it
    // and nothing re-POSTs on the old keys: every in-flight item gets
    // a fresh delivery key and is re-sent once the session is active
    // again; only an invocation observed while the session was active
    // commits.
    if !keys.is_empty() && !hub.session_active(session)? {
        if rotate_in_flight(state) {
            store_state(&dir, state)?;
        }
        log_line(
            root,
            "failure",
            seat,
            &format!(
                "session {session} is no longer active; in-flight mail moves to a fresh delivery key"
            ),
        );
        return Ok(Pass::Blocked);
    }
    for key in &absent {
        // A stuck key is not re-posted when the hub reports it absent.
        let Some(text) = texts.get(key_base(key)) else {
            continue;
        };
        hub.post_message(session, key, text)?;
        if let Some(item) = state.items.get_mut(key) {
            item.accepted_at = Some(seat::now_ts());
        }
    }
    if invoked.is_empty() {
        store_state(&dir, state)?;
        return Ok(Pass::Waiting);
    }
    let invoked_at = seat::now_ts();
    commit_invoked(root, seat, received, state, &invoked)?;
    // Only a key this pass marks Done. A stuck key left at its phase
    // is not delivered, and it does not stamp `last_delivery` on its own.
    let delivered: Vec<&String> = invoked
        .iter()
        .filter(|key| {
            state
                .items
                .get(key.as_str())
                .is_some_and(|i| i.phase == Phase::Done)
        })
        .collect();
    if !delivered.is_empty() {
        state.last_delivery = Some(LastDelivery {
            session: session.to_string(),
            invoked_at: invoked_at.clone(),
        });
    }
    for key in &delivered {
        let accepted = state
            .items
            .get(key.as_str())
            .and_then(|i| i.accepted_at.clone())
            .unwrap_or_default();
        log_line(
            root,
            "delivered",
            seat,
            &format!("key={key} accepted-at={accepted} invoked-at={invoked_at}"),
        );
    }
    store_state(&dir, state)?;
    Ok(if state.items.values().all(|i| i.phase == Phase::Done) {
        Pass::Delivered
    } else {
        Pass::Waiting
    })
}

/// True when `key` is the delivery key (any generation) of a file this
/// pass could not read.
fn stuck_key(seat: &str, received: &Received, key: &str) -> bool {
    let base = key_base(key);
    received
        .stuck
        .iter()
        .any(|(file, _)| direct_key(seat, file) == base)
}

/// The same rename the directs loop uses: it does not read the file.
/// `archive/` is created first. `NotFound` counts as already archived
/// only when the source path does not exist; when the source is still
/// there, that error returns.
fn archive_staged(dir: &Path, file: &str) -> Result<()> {
    let src = dir.join("draining").join(file);
    let archive = dir.join("archive");
    std::fs::create_dir_all(&archive)?;
    if let Err(e) = std::fs::rename(&src, archive.join(file)) {
        if e.kind() != std::io::ErrorKind::NotFound || src.exists() {
            return Err(e.into());
        }
    }
    Ok(())
}

/// Commit exactly the invoked items under the seat lock: archive the
/// invoked directs (a file already taken by a manual read counts as
/// done). A stuck file is archived unread only when its key's phase
/// at entry is `Posted` or `Working` and the hub reports that key
/// invoked; any other stuck key keeps the phase it has here (a key
/// `rotate_in_flight` or a binding change left `Staged` is not
/// archived). A rotated key (a generation suffix) is its file's key.
pub(crate) fn commit_invoked(
    root: &Path,
    seat: &str,
    received: &Received,
    state: &mut DispatchState,
    invoked: &BTreeSet<String>,
) -> Result<()> {
    let dir = seat::seat_dir(root, seat);
    let _lock = Flock::seat(&dir, seat)?;
    // Phase at entry, before any rename. A stuck key is marked Done
    // only in the Posted/Working exception; every other invoked key
    // that is in flight is marked Done, including a direct a manual
    // read already removed.
    let mark_done: Vec<String> = invoked
        .iter()
        .filter(|key| match state.items.get(key.as_str()) {
            Some(item) => {
                !stuck_key(seat, received, key)
                    || matches!(item.phase, Phase::Posted | Phase::Working)
            }
            None => false,
        })
        .map(|key| (*key).clone())
        .collect();
    for d in &received.directs {
        let base = direct_key(seat, &d.file_name);
        if !invoked.iter().any(|k| key_base(k) == base) {
            continue;
        }
        archive_staged(&dir, &d.file_name)?;
    }
    for (file, _) in &received.stuck {
        let base = direct_key(seat, file);
        if !mark_done.iter().any(|k| key_base(k) == base) {
            continue;
        }
        archive_staged(&dir, file)?;
    }
    seat::update_meta(&dir, |meta| meta.last_drained = Some(seat::now_ts()))?;
    for key in &mark_done {
        if let Some(item) = state.items.get_mut(key) {
            item.phase = Phase::Done;
        }
    }
    Ok(())
}

/// Where one seat's mail goes.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Route {
    Hapi,
    Webhook,
    Pull,
}

/// Where a seat's mail goes, by configuration alone: a seat in
/// `hapi-sessions.json` is hapi (even with `webhook.url`), else a seat
/// directory holding `webhook.url` is webhook, else pull. The one
/// spelling of the rule: the scan sorts by it (`route_seats`) and the
/// webhook worker rechecks it (`webhook::still_webhook`).
pub(crate) fn route_of(root: &Path, bindings: &Bindings, seat: &str) -> Route {
    if bindings.contains(seat) {
        Route::Hapi
    } else if seat::seat_dir(root, seat).join(webhook::URL_FILE).is_file() {
        Route::Webhook
    } else {
        Route::Pull
    }
}

/// The scan's sort by `route_of`: the hapi seats, then the webhook
/// seats; a pull seat is in neither.
pub(crate) fn route_seats(
    root: &Path,
    bindings: &Bindings,
    names: &[String],
) -> (Vec<String>, Vec<String>) {
    let mut hapi = Vec::new();
    let mut hook = Vec::new();
    for seat in names {
        match route_of(root, bindings, seat) {
            Route::Hapi => hapi.push(seat.clone()),
            Route::Webhook => hook.push(seat.clone()),
            Route::Pull => {}
        }
    }
    (hapi, hook)
}

static SHUTDOWN: OnceLock<Arc<AtomicBool>> = OnceLock::new();

extern "C" fn on_term(_sig: libc::c_int) {
    if let Some(flag) = SHUTDOWN.get() {
        flag.store(true, Ordering::SeqCst);
    }
}

/// `seat dispatch [--once]`: scan every 2 s, one worker per routed
/// seat with work; `--once` runs one scan and waits for its workers.
/// SIGTERM (long-running mode only) sets the stop flag the workers
/// observe after every pass and inside every sleep. The whole life of
/// the command — `--once` included — holds an exclusive, non-blocking
/// lock on `<root>/dispatch.lock`: one dispatcher per board, a second
/// exits nonzero with the lock named.
pub fn cmd_dispatch(root: &Path, once: bool) -> Result<()> {
    board::ensure_board(root)?;
    let _guard = seat::Flock::dispatch(root)?;
    let stop = SHUTDOWN
        .get_or_init(|| Arc::new(AtomicBool::new(false)))
        .clone();
    run(root, once, &stop, PROD_WAITS)
}

pub(crate) fn run(root: &Path, once: bool, stop: &Arc<AtomicBool>, waits: Waits) -> Result<()> {
    if !once {
        unsafe { libc::signal(libc::SIGTERM, on_term as *const () as libc::sighandler_t) };
    }
    let live: Arc<Mutex<BTreeMap<String, std::thread::JoinHandle<()>>>> =
        Arc::new(Mutex::new(BTreeMap::new()));
    let mut settling: Option<std::thread::JoinHandle<()>> = None;
    loop {
        // Reap finished workers; a seat whose worker still runs is
        // never spawned twice (the worker itself stays responsive).
        live.lock().unwrap().retain(|_, h| !h.is_finished());
        let names = sorted_seat_names(root)?;
        let (mut hapi_seats, mut webhook_seats) = route_seats(root, &Bindings::load(root), &names);
        // An asleep seat with inbox mail gets a worker even when
        // hapi-sessions.json no longer names it: seat-role's
        // `start_down` pops the binding before `seat up`, so a wake
        // that fails after that point is retried from the asleep
        // record plus the inbox, not from the binding file. The retry
        // outranks a `webhook.url` the seat also holds too — it slept
        // as a hapi seat (hapi wins while bound), so it wakes as one,
        // never through the hook.
        // An asleep seat whose mark sits beside a pane fact — a kill
        // that never landed — is scheduled with no binding and no
        // mail too: the pass settles the pending sleep either way.
        for name in &names {
            if !hapi_seats.contains(name)
                && crate::dstate::is_asleep(root, name)
                && (crate::dstate::pending_sleep(root, name)
                    || !inbox_mail(&seat::seat_dir(root, name)).is_empty())
            {
                hapi_seats.push(name.clone());
                webhook_seats.retain(|s| s != name);
            }
        }
        // The hub is a hapi concern only: webhook seats spawn with no
        // hub configured at all.
        if !hapi_seats.is_empty() {
            match HubConfig::discover() {
                Ok(cfg) => {
                    let mut live = live.lock().unwrap();
                    for seat in hapi_seats {
                        if let Entry::Vacant(e) = live.entry(seat) {
                            let (r, name, s) =
                                (root.to_path_buf(), e.key().clone(), Arc::clone(stop));
                            let c = cfg.clone();
                            let h = std::thread::spawn(move || worker_loop(r, name, c, s, waits));
                            e.insert(h);
                        }
                    }
                }
                Err(e) => {
                    for seat in hapi_seats {
                        log_line(root, "failure", &seat, &e.to_string());
                    }
                }
            }
        }
        for seat in webhook_seats {
            if !live.lock().unwrap().contains_key(&seat)
                && !webhook::present_files(&seat::seat_dir(root, &seat)).is_empty()
            {
                let (r, name, s) = (root.to_path_buf(), seat.clone(), Arc::clone(stop));
                let h = std::thread::spawn(move || {
                    webhook::worker_loop(r, name, s, webhook::PROD_RING_WAITS, None)
                });
                live.lock().unwrap().insert(seat, h);
            }
        }
        if crate::incident::is_open(root) && settling.as_ref().is_none_or(|h| h.is_finished()) {
            let r = root.to_path_buf();
            settling = Some(std::thread::spawn(move || {
                if let Err(e) = crate::incident::settle(&r) {
                    log_line(&r, "failure", "board", &format!("incident: {e}"));
                }
            }));
        }
        // The heartbeat: every pass, `--once` included. A failed
        // write never stops the loop and is not logged — the stale
        // heartbeat is the report.
        let _ = seat::atomic_write_private(
            &root.join(HEARTBEAT_FILE),
            format!("{}\n", seat::now_ts()).as_bytes(),
        );
        if once {
            stop.store(true, Ordering::SeqCst); // workers finish this pass, then stop
            if let Some(h) = settling.take() {
                let _ = h.join();
            }
            break;
        }
        if stop.load(Ordering::SeqCst) {
            break;
        }
        for _ in 0..(SCAN_EVERY.as_millis() / SLICE.as_millis()) {
            if stop.load(Ordering::SeqCst) {
                break;
            }
            std::thread::sleep(SLICE);
        }
    }
    for (_, h) in std::mem::take(&mut *live.lock().unwrap()) {
        let _ = h.join();
    }
    Ok(())
}

/// Fresh work a waiting worker must not sit behind its backoff for:
/// mail in `inbox/`, or a binding that moved while items are in
/// flight.
fn fresh_work(root: &Path, seat: &str) -> bool {
    let dir = seat::seat_dir(root, seat);
    if !inbox_mail(&dir).is_empty() {
        return true;
    }
    let state = load_state(&dir);
    if bound_session(root, seat) != state.session {
        return true;
    }
    false
}

/// The worker body: pass after pass until idle, blocked, or stopped.
/// A Waiting pass backs off (doubling to waits.max) but is woken by
/// fresh work, so new mail and binding changes are received and
/// POSTed at once — the 2-second scan's promise, held mid-backoff.
/// Every 2 s of backoff the bound session is read too
/// (`session_ended`): an ended session moves the in-flight keys and
/// ends the wait. A failure is logged, classified into the no-answer /
/// hub-auth alarms (once per cause), and ends the worker; the scan
/// retries in 2 s.
pub(crate) fn worker_loop(
    root: PathBuf,
    seat: String,
    cfg: HubConfig,
    stop: Arc<AtomicBool>,
    waits: Waits,
) {
    worker_loop_with_sleep(root, seat, cfg, stop, waits, &std::thread::sleep);
}

/// The same worker with an injectable sleep, so tests can observe
/// the exact backoff without waiting on the wall clock.
pub(crate) fn worker_loop_with_sleep(
    root: PathBuf,
    seat: String,
    cfg: HubConfig,
    stop: Arc<AtomicBool>,
    waits: Waits,
    sleeper: &dyn Fn(Duration),
) {
    let mut hub = Hub::new(cfg);
    let mut backoff = waits.first;
    loop {
        let (wait, again) = match pass_seat(&root, &seat, &mut hub) {
            Ok(Pass::Delivered) => (false, true), // look again at once
            Ok(Pass::Waiting) => (true, true),    // back off, then refresh
            Ok(_) => (false, false),
            Err(e) => {
                log_failure(&root, &seat, &e);
                (false, false)
            }
        };
        if !again || stop.load(Ordering::SeqCst) {
            break;
        }
        if wait {
            let mut left = backoff;
            // Time slept in this wait: the session is read at each
            // `SCAN_EVERY` it reaches with time still left (the slice
            // that finishes the wait leaves that read to the pass).
            let mut slept = Duration::ZERO;
            let mut next_sample = SCAN_EVERY;
            while left > Duration::ZERO && !stop.load(Ordering::SeqCst) && !fresh_work(&root, &seat)
            {
                if slept >= next_sample {
                    next_sample += SCAN_EVERY;
                    match session_ended(&root, &seat, &mut hub) {
                        Ok(false) => {}
                        Ok(true) => break, // time left: the backoff does not grow
                        Err(e) => {
                            log_failure(&root, &seat, &e);
                            return;
                        }
                    }
                }
                let step = left.min(SLICE);
                sleeper(step);
                left -= step;
                slept += step;
            }
            // The full backoff elapsed (not a fresh-work wake): grow it.
            if left == Duration::ZERO {
                backoff = backoff.saturating_mul(2).min(waits.max);
            }
        } else {
            backoff = waits.first;
        }
    }
}

/// The mid-backoff session read: true when the bound session read
/// inactive and the in-flight keys moved on disk. A session that ends
/// and resumes under the same id inside one queued-state backoff
/// leaves the ending session's invoked mark on the in-flight keys, and
/// a pass that sees only the resumed session would commit that unread
/// mail. Read inactive, every in-flight item moves to a fresh delivery
/// key (`rotate_in_flight`) before the next pass. No binding, an
/// active session, or a hub error is false, with no log line and the
/// stored keys left as they are: the next pass reads the session
/// itself. Only a store failure is an error.
fn session_ended(root: &Path, seat: &str, hub: &mut Hub) -> Result<bool> {
    let Some(session) = bound_session(root, seat) else {
        return Ok(false);
    };
    if !matches!(hub.session_active(&session), Ok(false)) {
        return Ok(false);
    }
    let dir = seat::seat_dir(root, seat);
    let mut state = load_state(&dir);
    if rotate_in_flight(&mut state) {
        store_state(&dir, &state)?;
    }
    Ok(true)
}

/// One failure line plus its alarm classification: a hub refusing auth
/// is one board-wide cause; any other hub error means that seat's
/// session got no answer. Both once per cause (alarm.rs).
pub(crate) fn log_failure(root: &Path, seat: &str, e: &SeatError) {
    let detail = e.to_string();
    log_line(root, "failure", seat, &detail);
    let fired = match e {
        SeatError::Hub(msg) if msg.contains("auth") => {
            alarm::fire(root, None, alarm::HUB_AUTH, &detail)
        }
        SeatError::Hub(_) => alarm::fire(
            root,
            Some(seat),
            alarm::NO_ANSWER,
            &format!("the hub does not answer for this seat's session: {detail}"),
        ),
        _ => Ok(()),
    };
    if let Err(pe) = fired {
        log_line(root, "failure", seat, &format!("alarm not persisted: {pe}"));
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn backoff_characterization_production_waits() {
        assert_eq!(
            (PROD_WAITS.first, PROD_WAITS.max),
            (Duration::from_secs(5), Duration::from_secs(300))
        );
    }

    /// `wake_key`'s full outputs, pinned: the oldest inbox mail's
    /// key, else the first in-flight key, else the empty string, and
    /// an unreadable inbox reading as empty (the in-flight key).
    #[test]
    fn wake_key_outputs_are_pinned() {
        use crate::sleep::wake_key;
        use crate::testutil::temp_root;
        use std::os::unix::fs::PermissionsExt;
        let root = temp_root("dispatch-wake-key");
        let dir = seat::seat_dir(&root, "opus");
        std::fs::create_dir_all(dir.join("inbox")).unwrap();
        let mut state = DispatchState::default();
        // Nothing owed, nothing in flight: the empty string.
        assert_eq!(wake_key(&dir, "opus", &state), "");
        // An empty inbox: the first key whose phase is not Done.
        state
            .items
            .insert("seat:opus:late.msg".into(), ItemState::default());
        state.items.insert(
            "seat:opus:done.msg".into(),
            ItemState {
                phase: Phase::Done,
                ..Default::default()
            },
        );
        assert_eq!(wake_key(&dir, "opus", &state), "seat:opus:late.msg");
        // Inbox mail outranks in-flight: the oldest file name wins.
        std::fs::write(dir.join("inbox/20260101T000000.000000-old.msg"), "x").unwrap();
        std::fs::write(dir.join("inbox/20260102T000000.000000-new.msg"), "x").unwrap();
        assert_eq!(
            wake_key(&dir, "opus", &state),
            direct_key("opus", "20260101T000000.000000-old.msg")
        );
        // An unreadable inbox reads as empty: the in-flight key again.
        let inbox = dir.join("inbox");
        std::fs::set_permissions(&inbox, std::fs::Permissions::from_mode(0o000)).unwrap();
        if std::fs::read_dir(&inbox).is_err() {
            assert_eq!(wake_key(&dir, "opus", &state), "seat:opus:late.msg");
        }
        std::fs::set_permissions(&inbox, std::fs::Permissions::from_mode(0o755)).unwrap();
    }

    /// `fresh_work`'s full outputs, pinned: inbox presence first,
    /// then the fresh binding read against the recorded session,
    /// every comparison outcome.
    #[test]
    fn fresh_work_outputs_are_pinned() {
        use crate::testutil::{temp_root, write_bindings};
        let root = temp_root("dispatch-fresh-work");
        let dir = seat::seat_dir(&root, "opus");
        std::fs::create_dir_all(dir.join("inbox")).unwrap();
        // No mail, no binding, no recorded session: not fresh.
        assert!(!fresh_work(&root, "opus"));
        // Inbox mail alone is fresh work.
        std::fs::write(dir.join("inbox/20260101T000000.000000-old.msg"), "x").unwrap();
        assert!(fresh_work(&root, "opus"));
        std::fs::remove_file(dir.join("inbox/20260101T000000.000000-old.msg")).unwrap();
        // A binding with no recorded session is fresh.
        write_bindings(&root, &[("opus", "s1")]);
        assert!(fresh_work(&root, "opus"));
        // The recorded session matching the binding is not.
        store_state(
            &dir,
            &DispatchState {
                session: Some("s1".into()),
                ..Default::default()
            },
        )
        .unwrap();
        assert!(!fresh_work(&root, "opus"));
        // A moved binding is fresh.
        write_bindings(&root, &[("opus", "s2")]);
        assert!(fresh_work(&root, "opus"));
        // A recorded session with no binding at all is fresh too.
        std::fs::remove_file(root.join(crate::identity::BINDINGS_FILE)).unwrap();
        assert!(fresh_work(&root, "opus"));
    }
}
