//! The dispatcher check cases against the one small fake hub on
//! 127.0.0.1 (never the live hub): the brief's hapi contract plus the
//! local-state cases (`awake`, the fresh-work wake), the alarm matrix
//! and the reload, the undelivered-versus-thinking cases, and
//! the sleep/wake cases.
use crate::alarm;
use crate::dispatch::{self, Pass, Waits};
use crate::error::SeatError;
use crate::hub::Hub;
use crate::testutil::dispatchkit::{
    board_with, kit, log_text, mark, n_files, n_posts, only_key, send,
};
use crate::testutil::fakehub::FakeHub;
use crate::testutil::fakewebhook::FakeWebhook;
use crate::testutil::{fake_tmux, lock_env, wait_for, write_bindings};
use crate::webhook::{self, RingWaits, WebhookConfig};
use crate::{drain, dstate, msg, seat, verbs};
use std::ffi::OsString;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::Duration;

/// Auth happens once; after the hub retires that JWT, the next pass
/// meets a 401, re-authenticates, and still delivers.
#[test]
fn auth_and_reauth_on_401() {
    let (root, hub, mut client) = kit(&[("opus", "s1")], &["s1"]);
    send(&root, "opus", "re-auth me");
    mark(&hub, &only_key(&root, "opus"), "invoked");
    assert_eq!(
        dispatch::pass_seat(&root, "opus", &mut client).unwrap(),
        Pass::Delivered
    );
    hub.ctl.lock().unwrap().banned_jwts.insert("jwt-1".into());
    send(&root, "opus", "second mail");
    mark(&hub, &only_key(&root, "opus"), "invoked");
    assert_eq!(
        dispatch::pass_seat(&root, "opus", &mut client).unwrap(),
        Pass::Delivered
    );
    assert_eq!(hub.auth_count(), 2, "a 401 must not stop delivery");
    assert_eq!(n_files(&root, "opus", "archive"), 2);
}

/// An inactive or missing session is never POSTed: the mail stays
/// staged in draining/, one failure line per seat, nothing archived.
#[test]
fn inactive_or_404_session_is_never_posted() {
    let (root, hub, mut client) = kit(&[("opus", "s1"), ("bll", "s2")], &[]);
    hub.ctl.lock().unwrap().sessions.insert("s1".into(), false); // s2: 404
    send(&root, "opus", "held for opus");
    send(&root, "bll", "held for bll");
    for seat in ["opus", "bll"] {
        assert_eq!(
            dispatch::pass_seat(&root, seat, &mut client).unwrap(),
            Pass::Blocked
        );
        assert_eq!(
            (
                n_files(&root, seat, "draining"),
                n_files(&root, seat, "archive")
            ),
            (1, 0),
            "{seat}'s mail stays staged"
        );
    }
    let journal = hub.journal();
    assert_eq!(
        n_posts(&journal),
        0,
        "no POST to an inactive or missing session"
    );
    assert!(journal.contains(&"GET /api/sessions/s1".to_string()));
    let log = log_text(&root);
    assert!(
        log.contains("failure seat=opus") && log.contains("failure seat=bll"),
        "{log}"
    );
}

/// Queued then invoked commits exactly the invoked item; the next
/// pass delivers the queued one.
#[test]
fn queued_then_invoked_commits_exactly_that_item() {
    let (root, hub, mut client) = kit(&[("opus", "s1")], &["s1"]);
    send(&root, "opus", "first");
    send(&root, "opus", "second");
    let keys: Vec<String> = msg::list_msg_dir(&seat::seat_dir(&root, "opus").join("inbox"))
        .unwrap()
        .iter()
        .map(|p| dstate::direct_key("opus", p.file_name().unwrap().to_str().unwrap()))
        .collect();
    mark(&hub, &keys[0], "invoked");
    mark(&hub, &keys[1], "queued");
    assert_eq!(
        dispatch::pass_seat(&root, "opus", &mut client).unwrap(),
        Pass::Waiting
    );
    assert_eq!(
        (
            n_files(&root, "opus", "archive"),
            n_files(&root, "opus", "draining")
        ),
        (1, 1),
        "exactly the invoked item; the queued one stays staged"
    );
    let log = log_text(&root);
    assert!(log.contains(&keys[0]) && !log.contains(&keys[1]), "{log}");
    mark(&hub, &keys[1], "invoked");
    assert_eq!(
        dispatch::pass_seat(&root, "opus", &mut client).unwrap(),
        Pass::Delivered
    );
    assert_eq!(n_files(&root, "opus", "archive"), 2);
}

/// Invoked while the session is inactive does not commit.
#[test]
fn invoked_while_inactive_does_not_commit() {
    let (root, hub, mut client) = kit(&[("opus", "s1")], &["s1"]);
    hub.ctl.lock().unwrap().flip_inactive.insert("s1".into()); // flips when polled
    send(&root, "opus", "invoked then gone");
    mark(&hub, &only_key(&root, "opus"), "invoked");
    assert_eq!(
        dispatch::pass_seat(&root, "opus", &mut client).unwrap(),
        Pass::Blocked
    );
    assert_eq!(
        (n_posts(&hub.journal()), n_files(&root, "opus", "archive")),
        (1, 0)
    );
    assert_eq!(n_files(&root, "opus", "draining"), 1, "still in flight");
    let log = log_text(&root);
    assert!(
        !log.contains("delivered") && log.contains("failure seat=opus"),
        "{log}"
    );
}

/// The resume case of the same rule: the invoked mark the ending
/// session left must not commit even once the session is active again
/// (a resume can keep the same session id) — the item is re-sent under
/// a new delivery key, and only the new key's invocation archives it.
#[test]
fn invoked_while_inactive_rotates_the_key_and_resends_once_active() {
    let (root, hub, mut client) = kit(&[("opus", "s1")], &["s1"]);
    hub.ctl.lock().unwrap().flip_inactive.insert("s1".into()); // flips when polled
    send(&root, "opus", "invoked then gone");
    let key = only_key(&root, "opus");
    mark(&hub, &key, "invoked"); // the ending session's mark
    assert_eq!(
        dispatch::pass_seat(&root, "opus", &mut client).unwrap(),
        Pass::Blocked
    );
    assert_eq!(n_files(&root, "opus", "archive"), 0, "nothing archived");
    assert_eq!(n_files(&root, "opus", "draining"), 1, "still in flight");
    // The in-flight item rotated to a fresh key, Staged.
    let fresh = format!("{key}#2");
    let state = dstate::load_state(&seat::seat_dir(&root, "opus"));
    assert_eq!(
        state.items.keys().collect::<Vec<_>>(),
        vec![&fresh],
        "the old key is gone from the state"
    );
    assert_eq!(
        state.items.get(&fresh).unwrap().phase,
        dstate::Phase::Staged
    );
    // The session is active again under the same id; the old invoked
    // mark is never answered, the mail is re-sent under the new key,
    // and only that invocation commits.
    {
        let mut ctl = hub.ctl.lock().unwrap();
        ctl.flip_inactive.clear();
        ctl.sessions.insert("s1".into(), true);
    }
    mark(&hub, &fresh, "invoked");
    assert_eq!(
        dispatch::pass_seat(&root, "opus", &mut client).unwrap(),
        Pass::Delivered
    );
    assert_eq!(
        n_files(&root, "opus", "archive"),
        1,
        "archived on the new key"
    );
    let journal = hub.journal();
    assert!(
        journal.contains(&format!("POST-MSG s1 {key}"))
            && journal.contains(&format!("POST-MSG s1 {fresh}")),
        "{journal:?}"
    );
    let log = log_text(&root);
    assert!(log.contains(&format!("key={fresh}")), "{log}");
}

/// The inactive pass moves the in-flight keys before it writes any
/// alarm: an alarms file that cannot be written still fails the pass,
/// but the old key no longer stays behind for a same-id resume to
/// commit on the ending session's invoked mark.
#[test]
fn alarm_store_failure_on_inactive_session_still_rotates() {
    let (root, hub, mut client) = kit(&[("opus", "s1")], &["s1"]);
    let _env = lock_env(&[
        ("SEAT_TMUX", OsString::from(fake_tmux())),
        ("SEAT_FAKE_STATE", root.join("tmux.state").into_os_string()),
    ]);
    send(&root, "opus", "posted, then the session ends");
    let key = only_key(&root, "opus");
    mark(&hub, &key, "queued");
    assert_eq!(
        dispatch::pass_seat(&root, "opus", &mut client).unwrap(),
        Pass::Waiting
    );
    // The session ends with its mark on the posted key, and the alarms
    // file is a directory `alarm::store` cannot replace.
    hub.ctl.lock().unwrap().sessions.insert("s1".into(), false);
    mark(&hub, &key, "invoked");
    let alarms = root.join("dispatch-alarms.json");
    let _ = std::fs::remove_file(&alarms);
    std::fs::create_dir(&alarms).unwrap();
    assert!(dispatch::pass_seat(&root, "opus", &mut client).is_err());
    let dir = seat::seat_dir(&root, "opus");
    let fresh = format!("{key}#2");
    let state = dstate::load_state(&dir);
    assert_eq!(state.items.keys().collect::<Vec<_>>(), vec![&fresh]);
    assert_eq!(state.items[&fresh].phase, dstate::Phase::Staged);
    let log = log_text(&root);
    assert!(
        !log.contains("alarm") && !log.contains("mail stays staged"),
        "{log}"
    );
    // The same id resumes: the mail is re-sent under the new key and
    // the ending session's mark archives nothing.
    std::fs::remove_dir(&alarms).unwrap();
    hub.ctl.lock().unwrap().sessions.insert("s1".into(), true);
    assert_eq!(
        dispatch::pass_seat(&root, "opus", &mut client).unwrap(),
        Pass::Waiting
    );
    assert_eq!(n_files(&root, "opus", "archive"), 0, "nothing archived");
    assert_eq!(n_files(&root, "opus", "draining"), 1, "still in flight");
    let state = dstate::load_state(&dir);
    assert_eq!(state.items.keys().collect::<Vec<_>>(), vec![&fresh]);
    assert_eq!(state.items[&fresh].phase, dstate::Phase::Posted);
    let journal = hub.journal();
    assert!(
        journal.contains(&format!("POST-MSG s1 {fresh}")),
        "{journal:?}"
    );
    let log = log_text(&root);
    assert!(!log.contains("delivered"), "{log}");
}

/// The partial-POST-failure case of the same rule: the POST loop
/// persists only after it succeeds, so a loop whose second POST fails
/// leaves the first message accepted by the hub but recorded Staged
/// on disk. The ending session marks that key invoked anyway, so the
/// inactive pass must rotate every in-flight item — Staged on disk
/// included — and a resume that keeps the session id must not commit
/// on the old mark; only the fresh keys' invocation archives.
#[test]
fn a_partly_failed_post_loop_still_rotates_the_accepted_item() {
    let (root, hub, mut client) = kit(&[("opus", "s1")], &["s1"]);
    send(&root, "opus", "accepted by the hub");
    send(&root, "opus", "never accepted");
    let keys: Vec<String> = msg::list_msg_dir(&seat::seat_dir(&root, "opus").join("inbox"))
        .unwrap()
        .iter()
        .map(|p| dstate::direct_key("opus", p.file_name().unwrap().to_str().unwrap()))
        .collect();
    // The loop POSTs in key order; the second POST fails, so the
    // first item is accepted while dispatch.json still says Staged.
    hub.ctl.lock().unwrap().fail_keys.insert(keys[1].clone());
    assert!(dispatch::pass_seat(&root, "opus", &mut client).is_err());
    let state = dstate::load_state(&seat::seat_dir(&root, "opus"));
    assert!(
        state
            .items
            .values()
            .all(|i| i.phase == dstate::Phase::Staged),
        "the store after the loop never ran: {state:?}"
    );
    // The session ends — the hub marks the accepted key invoked — and
    // the next pass finds it inactive.
    mark(&hub, &keys[0], "invoked");
    hub.ctl.lock().unwrap().sessions.insert("s1".into(), false);
    assert_eq!(
        dispatch::pass_seat(&root, "opus", &mut client).unwrap(),
        Pass::Blocked
    );
    let state = dstate::load_state(&seat::seat_dir(&root, "opus"));
    let fresh: Vec<String> = state.items.keys().cloned().collect();
    assert_eq!(
        fresh,
        vec![format!("{}#2", keys[0]), format!("{}#2", keys[1])],
        "every in-flight item rotated, Staged on disk included"
    );
    // The resume keeps the session id: the old invoked mark must not
    // commit — accepted-but-unread mail is not archived.
    {
        let mut ctl = hub.ctl.lock().unwrap();
        ctl.fail_keys.clear();
        ctl.sessions.insert("s1".into(), true);
    }
    assert_eq!(
        dispatch::pass_seat(&root, "opus", &mut client).unwrap(),
        Pass::Waiting
    );
    assert_eq!(
        n_files(&root, "opus", "archive"),
        0,
        "unread mail is never archived on the old mark"
    );
    assert_eq!(
        hub.journal()
            .iter()
            .filter(|l| **l == format!("POST-MSG s1 {}", keys[0]))
            .count(),
        1,
        "the rotated key is never re-POSTed"
    );
    // Only the fresh keys' invocation commits.
    for key in &fresh {
        mark(&hub, key, "invoked");
    }
    assert_eq!(
        dispatch::pass_seat(&root, "opus", &mut client).unwrap(),
        Pass::Delivered
    );
    assert_eq!(n_files(&root, "opus", "archive"), 2);
}

/// Indeterminate means wait: nothing committed, nothing re-POSTed, and
/// waiting is not a failure.
#[test]
fn indeterminate_waits() {
    let (root, hub, mut client) = kit(&[("opus", "s1")], &["s1"]);
    send(&root, "opus", "indeterminate mail");
    mark(&hub, &only_key(&root, "opus"), "indeterminate");
    assert_eq!(
        dispatch::pass_seat(&root, "opus", &mut client).unwrap(),
        Pass::Waiting
    );
    assert_eq!(
        (n_files(&root, "opus", "archive"), n_posts(&hub.journal())),
        (0, 1)
    );
    assert!(!log_text(&root).contains("failure"));
}

/// An id absent from all three lists is re-POSTed with the same key.
#[test]
fn absent_reposts_with_the_same_key() {
    let (root, hub, mut client) = kit(&[("opus", "s1")], &["s1"]);
    send(&root, "opus", "lost by the hub");
    let key = only_key(&root, "opus"); // no mark: the hub lost it
    assert_eq!(
        dispatch::pass_seat(&root, "opus", &mut client).unwrap(),
        Pass::Waiting
    );
    let journal = hub.journal();
    let posts: Vec<&String> = journal
        .iter()
        .filter(|l| l.starts_with("POST-MSG"))
        .collect();
    assert!(
        posts.len() >= 2 && posts.iter().all(|l| l.ends_with(&key)),
        "{posts:?}"
    );
}

/// A crash between POST and commit resumes from dispatch.json without
/// a second distinct POST: the state says posted, so the next pass
/// polls instead of POSTing, then commits.
#[test]
fn crash_between_post_and_commit_resumes() {
    let (root, hub, mut client) = kit(&[("opus", "s1")], &["s1"]);
    send(&root, "opus", "survive the crash");
    let key = only_key(&root, "opus");
    mark(&hub, &key, "queued");
    dispatch::pass_seat(&root, "opus", &mut client).unwrap(); // POST, no commit
    mark(&hub, &key, "invoked");
    let mut client = crate::hub::Hub::new(hub.config()); // a "restart"
    assert_eq!(
        dispatch::pass_seat(&root, "opus", &mut client).unwrap(),
        Pass::Delivered
    );
    assert_eq!(
        (n_posts(&hub.journal()), n_files(&root, "opus", "archive")),
        (1, 1)
    );
}

/// A binding that changed while items were in flight re-POSTs them to
/// the new session under the same keys.
#[test]
fn a_changed_binding_reposts_in_flight_items() {
    let (root, hub, mut client) = kit(&[("opus", "s1")], &["s1", "s2"]);
    send(&root, "opus", "moved mid-flight");
    let key = only_key(&root, "opus");
    mark(&hub, &key, "queued");
    assert_eq!(
        dispatch::pass_seat(&root, "opus", &mut client).unwrap(),
        Pass::Waiting
    );
    write_bindings(&root, &[("opus", "s2")]);
    assert_eq!(
        dispatch::pass_seat(&root, "opus", &mut client).unwrap(),
        Pass::Waiting
    );
    let journal = hub.journal();
    let posts = |s: &str| journal.contains(&format!("POST-MSG {s} {key}"));
    assert!(posts("s1") && posts("s2"), "{journal:?}");
}

/// A manual read that took the file first counts as done: the next
/// pass prunes the key quietly — no new POST, no failure line.
#[test]
fn manual_drain_took_the_file_counts_as_done() {
    let (root, hub, mut client) = kit(&[("opus", "s1")], &["s1"]);
    send(&root, "opus", "taken by a manual read");
    mark(&hub, &only_key(&root, "opus"), "queued");
    dispatch::pass_seat(&root, "opus", &mut client).unwrap(); // POST, waiting
    let mut out = Vec::new();
    drain::drain(&root, "opus", &mut out).unwrap(); // the manual read
    assert_eq!(
        dispatch::pass_seat(&root, "opus", &mut client).unwrap(),
        Pass::Idle
    );
    assert_eq!(n_posts(&hub.journal()), 1);
    assert!(
        !log_text(&root).contains("failure"),
        "done elsewhere is not failure"
    );
}

/// An invoked file still in `draining/` is archived into a recreated
/// `archive/` and marked `Done`. When `archive` is a regular file,
/// `commit_invoked` returns an error and the phase is not `Done`.
#[test]
fn commit_invoked_recreates_missing_archive_and_errors_if_blocked() {
    let root = board_with(&[("opus", "s1")]);
    send(&root, "opus", "still invoked");
    let dir = seat::seat_dir(&root, "opus");
    let received = drain::receive(&root, "opus").unwrap();
    assert_eq!(received.directs.len(), 1);
    let name = received.directs[0].file_name.clone();
    std::fs::remove_dir_all(dir.join("archive")).unwrap();
    let key = dstate::direct_key("opus", &name);
    let mut state = dstate::DispatchState::default();
    state.items.insert(
        key.clone(),
        dstate::ItemState {
            phase: dstate::Phase::Posted,
            ..Default::default()
        },
    );
    let invoked = std::collections::BTreeSet::from([key.clone()]);
    dispatch::commit_invoked(&root, "opus", &received, &mut state, &invoked).unwrap();
    assert!(dir.join("archive").join(&name).is_file());
    assert!(!dir.join("draining").join(&name).exists());
    assert_eq!(state.items.get(&key).unwrap().phase, dstate::Phase::Done);

    send(&root, "opus", "blocked archive");
    let received = drain::receive(&root, "opus").unwrap();
    assert_eq!(received.directs.len(), 1);
    let blocked = received.directs[0].file_name.clone();
    std::fs::remove_dir_all(dir.join("archive")).unwrap();
    std::fs::write(dir.join("archive"), "not a directory").unwrap();
    let key = dstate::direct_key("opus", &blocked);
    let mut state = dstate::DispatchState::default();
    state.items.insert(
        key.clone(),
        dstate::ItemState {
            phase: dstate::Phase::Posted,
            ..Default::default()
        },
    );
    let invoked = std::collections::BTreeSet::from([key.clone()]);
    let err = dispatch::commit_invoked(&root, "opus", &received, &mut state, &invoked).unwrap_err();
    assert!(
        dir.join("draining").join(&blocked).is_file(),
        "source stays in draining: {err}"
    );
    assert!(dir.join("archive").is_file(), "{err}");
    assert_ne!(
        state.items.get(&key).unwrap().phase,
        dstate::Phase::Done,
        "{err}"
    );
}

/// One seat's hung hub does not delay another seat's delivery; the
/// blocked worker's own 10 s bound ends it.
#[test]
fn one_seats_hung_hub_does_not_delay_another() {
    let (root, hub, _client) = kit(&[("opus", "s1"), ("bll", "s2")], &["s1", "s2"]);
    {
        let mut ctl = hub.ctl.lock().unwrap();
        ctl.hang.insert("s1".into()); // opus's session never answers
    }
    send(&root, "opus", "stuck");
    send(&root, "bll", "flows");
    mark(&hub, &only_key(&root, "bll"), "invoked");
    let fast = Waits {
        first: Duration::from_millis(10),
        max: Duration::from_millis(10),
    };
    let cfg = hub.config();
    let stop = Arc::new(AtomicBool::new(false));
    let worker = |name: &'static str| {
        let (r, c, s) = (root.clone(), cfg.clone(), stop.clone());
        std::thread::spawn(move || dispatch::worker_loop(r, name.into(), c, s, fast))
    };
    let a = worker("opus");
    let b = worker("bll");
    wait_for(
        || n_files(&root, "bll", "archive") >= 1,
        "bll was delayed by opus's hung hub",
    );
    stop.store(true, Ordering::SeqCst);
    a.join().unwrap(); // opus times out at its own 10 s bound
    b.join().unwrap();
    let log = log_text(&root);
    assert!(
        log.contains("delivered seat=bll") && log.contains("failure seat=opus"),
        "{log}"
    );
}

/// The POSTed text is exactly the lines `seat read` prints for the
/// item — compared against read's own stdout, not a rebuilt copy of
/// the helper. The pass staged the file before the manual read, so
/// the read prints the redelivery line first and then exactly the
/// POSTed text. (2b deletes this test.)
#[test]
fn posted_text_is_exactly_the_drain_lines() {
    let (root, hub, mut client) = kit(&[("opus", "s1")], &["s1"]);
    verbs::cmd_send(&root, Some("opus"), "opus", "line one\nline two", None).unwrap();
    let key = only_key(&root, "opus");
    mark(&hub, &key, "queued"); // stays staged, so read prints it
    assert_eq!(
        dispatch::pass_seat(&root, "opus", &mut client).unwrap(),
        Pass::Waiting
    );
    let mut out = Vec::new();
    drain::drain(&root, "opus", &mut out).unwrap();
    let archived = msg::list_msg_dir(&seat::seat_dir(&root, "opus").join("archive"))
        .unwrap()
        .into_iter()
        .next()
        .unwrap();
    let (header, _) = msg::read_msg(&archived).unwrap();
    let text = String::from_utf8_lossy(&out);
    let rest = text.strip_prefix(&format!(
        "[redelivery] check whether you already did this; if so, only run: seat done {}\n",
        header.id
    ));
    // The POSTed text must exist AND match: asserting Some(...) so a
    // missing POST can never pass as None == None.
    let posted = hub.ctl.lock().unwrap().texts.get(&key).cloned();
    let posted = posted.as_deref().expect("the POST was recorded");
    assert_eq!(
        rest,
        Some(posted),
        "after the redelivery line, the POST must be byte for byte what read prints"
    );
}

/// Status's `awake` reads dispatch.json alone: true after a delivery,
/// false when older than 10 minutes or the binding moved.
#[test]
fn awake_reads_the_last_delivery_locally() {
    let (root, hub, mut client) = kit(&[("opus", "s1")], &["s1"]);
    send(&root, "opus", "wake up");
    mark(&hub, &only_key(&root, "opus"), "invoked");
    dispatch::pass_seat(&root, "opus", &mut client).unwrap();
    assert!(dstate::awake(&root, "opus"));
    let dir = seat::seat_dir(&root, "opus");
    let mut state = dstate::load_state(&dir);
    state.last_delivery.as_mut().unwrap().invoked_at =
        (chrono::Utc::now() - chrono::TimeDelta::try_minutes(11).unwrap()).to_rfc3339();
    dstate::store_state(&dir, &state).unwrap();
    assert!(!dstate::awake(&root, "opus"), "11 minutes old is not awake");
    let ld = state.last_delivery.as_mut().unwrap();
    ld.invoked_at = seat::now_ts();
    ld.session = "s9".into();
    dstate::store_state(&dir, &state).unwrap();
    assert!(
        !dstate::awake(&root, "opus"),
        "a moved binding is not awake"
    );
}

/// Pin both the ordinary doubling/cap and the deliberately uncapped
/// first wait. The sleeper records exact durations; the queued mail,
/// state bytes, complete hub journal and empty log must stay intact.
#[test]
fn backoff_characterization_queued_worker() {
    for (first, max, expected) in [(20, 50, [20, 40, 50, 50]), (70, 30, [70, 30, 30, 30])] {
        let (root, hub, _client) = kit(&[("opus", "s1")], &["s1"]);
        let _env = lock_env(&[
            ("SEAT_TMUX", OsString::from(fake_tmux())),
            ("SEAT_FAKE_STATE", root.join("tmux.state").into_os_string()),
        ]);
        send(&root, "opus", "still queued");
        let key = only_key(&root, "opus");
        mark(&hub, &key, "queued");
        let dir = seat::seat_dir(&root, "opus");
        let inbox = msg::list_msg_dir(&dir.join("inbox")).unwrap().remove(0);
        let staged = dir.join("draining").join(inbox.file_name().unwrap());
        let mail = std::fs::read(&inbox).unwrap();
        std::fs::rename(inbox, &staged).unwrap();
        let state = format!(
            "{{\n  \"session\": \"s1\",\n  \"items\": {{\n    \"{key}\": {{\n      \"phase\": \"posted\",\n      \"accepted_at\": \"2026-11-11T00:00:00Z\"\n    }}\n  }}\n}}\n"
        );
        std::fs::write(dir.join("dispatch.json"), &state).unwrap();
        let stop = Arc::new(AtomicBool::new(false));
        let sleeps = std::cell::RefCell::new(Vec::new());
        dispatch::worker_loop_with_sleep(
            root.clone(),
            "opus".into(),
            hub.config(),
            Arc::clone(&stop),
            Waits {
                first: Duration::from_millis(first),
                max: Duration::from_millis(max),
            },
            &|duration| {
                let mut sleeps = sleeps.borrow_mut();
                assert_eq!(duration, Duration::from_millis(expected[sleeps.len()]));
                sleeps.push(duration);
                if sleeps.len() == expected.len() {
                    stop.store(true, Ordering::SeqCst);
                }
            },
        );
        assert_eq!(*sleeps.borrow(), expected.map(Duration::from_millis));
        let mut journal = vec!["POST /api/auth".to_string()];
        // Stop is checked after each pass, so stopping in the last sleep
        // still lets one final pass complete.
        for _ in 0..=expected.len() {
            journal.extend([
                "GET /api/sessions/s1".into(),
                "POST /api/sessions/s1/messages/queued-state".into(),
                "GET /api/sessions/s1".into(),
            ]);
        }
        assert_eq!(hub.journal(), journal);
        assert_eq!(
            std::fs::read_to_string(dir.join("dispatch.json")).unwrap(),
            state
        );
        assert_eq!(std::fs::read(&staged).unwrap(), mail);
        assert_eq!(msg::list_msg_dir(&dir.join("draining")).unwrap(), [staged]);
        assert_eq!(n_files(&root, "opus", "inbox"), 0);
        assert_eq!(n_files(&root, "opus", "archive"), 0);
        assert_eq!(log_text(&root), "");
        assert!(!root.join("dispatch-alarms.json").exists());
    }
}

/// A session that ends and resumes under the same id inside one
/// queued-state backoff: the ending session marks the posted key
/// invoked, and the pass after the wait would see only the resumed
/// session. The worker reads the session at each 2 s of backoff, so
/// the inactive read between the end and the resume moves the key and
/// ends the wait at once; the mail is re-sent under the new key, never
/// archived on the old mark.
#[test]
fn resume_during_queued_backoff_keeps_the_ending_mark_uncommitted() {
    let (root, hub, _client) = kit(&[("opus", "s1")], &["s1"]);
    let _env = lock_env(&[
        ("SEAT_TMUX", OsString::from(fake_tmux())),
        ("SEAT_FAKE_STATE", root.join("tmux.state").into_os_string()),
    ]);
    send(&root, "opus", "queued, then the session ends");
    let key = only_key(&root, "opus");
    mark(&hub, &key, "queued");
    let dir = seat::seat_dir(&root, "opus");
    let inbox = msg::list_msg_dir(&dir.join("inbox")).unwrap().remove(0);
    std::fs::rename(
        &inbox,
        dir.join("draining").join(inbox.file_name().unwrap()),
    )
    .unwrap();
    let state = format!(
        "{{\n  \"session\": \"s1\",\n  \"items\": {{\n    \"{key}\": {{\n      \"phase\": \"posted\",\n      \"accepted_at\": \"2026-11-11T00:00:00Z\"\n    }}\n  }}\n}}\n"
    );
    std::fs::write(dir.join("dispatch.json"), &state).unwrap();
    let fresh = format!("{key}#2");
    let resent = format!("POST-MSG s1 {fresh}");
    let stop = Arc::new(AtomicBool::new(false));
    // Sleeper calls returned so far, and how many had returned when a
    // call first found the resend in the journal.
    let returned = std::cell::Cell::new(0usize);
    let before_resend = std::cell::Cell::new(None);
    dispatch::worker_loop_with_sleep(
        root.clone(),
        "opus".into(),
        hub.config(),
        Arc::clone(&stop),
        Waits {
            first: Duration::from_secs(5),
            max: Duration::from_secs(5),
        },
        &|duration| {
            assert_eq!(duration, Duration::from_millis(100));
            if before_resend.get().is_none() && hub.journal().contains(&resent) {
                before_resend.set(Some(returned.get()));
                stop.store(true, Ordering::SeqCst);
            }
            match returned.get() + 1 {
                // 2 s slept: the session ends, its mark on the posted
                // key, and resumes under the same id as the next read
                // answers.
                20 => {
                    mark(&hub, &key, "invoked");
                    hub.ctl.lock().unwrap().inactive_once.insert("s1".into());
                }
                // No read came: the resume lands anyway.
                21 => {
                    let mut ctl = hub.ctl.lock().unwrap();
                    if ctl.inactive_once.remove("s1") {
                        ctl.sessions.insert("s1".into(), true);
                    }
                }
                n if n > 500 => stop.store(true, Ordering::SeqCst), // never hang
                _ => {}
            }
            returned.set(returned.get() + 1);
        },
    );
    assert_eq!(
        before_resend.get(),
        Some(20),
        "the resend came late or never: {:?}",
        hub.journal()
    );
    assert_eq!(n_files(&root, "opus", "archive"), 0, "nothing archived");
    assert_eq!(n_files(&root, "opus", "draining"), 1, "still in flight");
    let state = dstate::load_state(&dir);
    assert_eq!(state.items.keys().collect::<Vec<_>>(), vec![&fresh]);
    assert_eq!(state.items[&fresh].phase, dstate::Phase::Posted);
    let log = log_text(&root);
    assert!(!log.contains("delivered"), "{log}");
}

/// A waiting worker sleeps up to its 5-minute queued-state backoff
/// between passes, but fresh work never waits behind it: a moved
/// binding and new inbox mail each wake the worker at once (the
/// 2-second scan's promise, held mid-backoff).
#[test]
fn fresh_work_wakes_a_backing_off_worker_at_once() {
    let (root, hub, _client) = kit(&[("opus", "s1")], &["s1", "s2"]);
    send(&root, "opus", "stuck queued");
    let key = only_key(&root, "opus");
    mark(&hub, &key, "queued");
    let stop = Arc::new(AtomicBool::new(false));
    let (r, cfg, s) = (root.clone(), hub.config(), Arc::clone(&stop));
    std::thread::spawn(move || {
        dispatch::worker_loop(
            r,
            "opus".into(),
            cfg,
            s,
            Waits {
                first: Duration::from_secs(30),
                max: Duration::from_secs(30),
            },
        )
    });
    let posted = |line: &str| hub.journal().iter().any(|l| l.contains(line));
    wait_for(
        || posted(&format!("POST-MSG s1 {key}")),
        "the first POST never happened",
    );
    write_bindings(&root, &[("opus", "s2")]);
    wait_for(
        || posted(&format!("POST-MSG s2 {key}")),
        "a moved binding waited behind the queued backoff",
    );
    send(&root, "opus", "fresh mail");
    wait_for(
        || {
            hub.journal()
                .iter()
                .filter(|l| l.starts_with("POST-MSG s2"))
                .count()
                >= 2
        },
        "new mail waited behind the queued backoff",
    );
    stop.store(true, Ordering::SeqCst);
}

/// The alarm bodies mailed to the seat named in `<root>/alarm-seat`
/// (the watcher's unread inbox, oldest first).
fn alarm_mail(root: &std::path::Path) -> Vec<String> {
    let to = std::fs::read_to_string(root.join("alarm-seat"))
        .unwrap()
        .trim()
        .to_string();
    msg::list_msg_dir(&seat::seat_dir(root, &to).join("inbox"))
        .unwrap()
        .iter()
        .filter_map(|p| msg::read_msg(p).ok().map(|(_, b)| b))
        .collect()
}

/// The alarm sink's board: `sb-watch` registered with a token, plus a
/// watcher seat named in `<root>/alarm-seat`.
fn watch_board(root: &std::path::Path, watcher: &str) {
    verbs::cmd_register(root, alarm::SEAT, "sb", None, None, Vec::new(), None, None).unwrap();
    verbs::cmd_register(root, watcher, "sb", None, None, Vec::new(), None, None).unwrap();
    std::fs::write(root.join("alarm-seat"), format!("{watcher}\n")).unwrap();
}

/// Compare all alarm output, normalizing only generated timestamps,
/// message ids and MACs; the latter still verify against the token.
fn assert_undelivered_output(root: &Path, details: &[&str], latched: bool) {
    let log: String = log_text(root)
        .split_inclusive('\n')
        .map(|line| {
            let (ts, rest) = line.split_once(' ').unwrap();
            chrono::DateTime::parse_from_rfc3339(ts).unwrap();
            rest
        })
        .collect();
    let expected_log: String = details
        .iter()
        .map(|detail| format!("alarm seat=opus cause=undelivered {detail}\n"))
        .collect();
    assert_eq!(log, expected_log);
    assert_eq!(
        std::fs::read_to_string(root.join("dispatch-alarms.json")).unwrap(),
        if latched {
            "{\"causes\":[\"undelivered:opus\"]}\n"
        } else {
            "{\"causes\":[]}\n"
        }
    );
    let files = msg::list_msg_dir(&seat::seat_dir(root, "diego").join("inbox")).unwrap();
    assert_eq!(files.len(), details.len());
    let token = verbs::sender_token(root, alarm::SEAT).unwrap();
    for (path, detail) in files.iter().zip(details) {
        let (header, _) = msg::read_msg(path).unwrap();
        chrono::NaiveDateTime::parse_from_str(&header.ts, "%Y%m%dT%H%M%S%.6f").unwrap();
        assert_eq!(
            path.file_name().unwrap().to_str().unwrap(),
            msg::filename_for(&header.ts, &header.id)
        );
        assert!(msg::verify_msg(path, &token).unwrap());
        assert_eq!(
            std::fs::read_to_string(path).unwrap(),
            format!(
                "{{\"dest\":\"diego\",\"from\":\"sb-watch\",\"id\":\"{}\",\"ts\":\"{}\",\"hmac\":\"{}\"}}\n\nseat opus: undelivered: {detail}",
                header.id, header.ts, header.hmac
            )
        );
    }
}

#[test]
fn undelivered_complete_output_through_recovery() {
    let root = board_with(&[]);
    watch_board(&root, "diego");
    let present = [
        "20260101T000000.000000-deadbeef.msg",
        "99990101T000000.000000-future.msg",
        "invalid-id.msg",
    ]
    .map(str::to_string)
    .into_iter()
    .collect();
    let delivered = ["deadbeef".to_string()].into_iter().collect();
    let empty = Default::default();
    alarm::undelivered(&root, "opus", &delivered, &present).unwrap();
    assert_eq!(log_text(&root), "");
    assert_eq!(alarm_mail(&root), Vec::<String>::new());
    assert!(!root.join("dispatch-alarms.json").exists());

    let detail = "an item has waited over 15 minutes undelivered";
    alarm::undelivered(&root, "opus", &empty, &present).unwrap();
    assert_undelivered_output(&root, &[detail], true);
    alarm::undelivered(&root, "opus", &empty, &present).unwrap();
    assert_undelivered_output(&root, &[detail], true);
    alarm::undelivered(&root, "opus", &delivered, &present).unwrap();
    assert_undelivered_output(&root, &[detail], false);
    alarm::undelivered(&root, "opus", &empty, &present).unwrap();
    assert_undelivered_output(&root, &[detail, detail], true);
}

/// Each session fact keeps its full page wording and error text.
/// A file aged 42m30s avoids crossing a whole-minute boundary; the
/// elapsed-time assertion makes that assumption explicit.
#[test]
fn undelivered_hapi_complete_page_outputs() {
    let mut env = lock_env(&[]);
    crate::testutil::with_throwaway_home(&mut env, |_| {
        for (body, fail_get, fail_queued, suffix) in [
            (
                r#"{"session":{"active":true,"thinking":false}}"#,
                false,
                false,
                " (posted, session idle for 42 min)",
            ),
            (
                r#"{"session":{"active":true}}"#,
                false,
                false,
                " (posted, waited 42 min, session thinking unknown)",
            ),
            (
                r#"{"session":{"active":false}}"#,
                false,
                false,
                " (posted, waited 42 min, session not active)",
            ),
            (
                "{}",
                true,
                false,
                " (posted, hub session read failed: hub: GET session s1: status 500)",
            ),
            (
                r#"{"session":{"active":true,"thinking":false}}"#,
                false,
                true,
                " (posted, waited 42 min, hub queued read failed: hub: queued-state: status 500 Internal Server Error)",
            ),
        ] {
            let (root, hub, mut client) = kit(&[("opus", "s1")], &[]);
            watch_board(&root, "diego");
            {
                let mut ctl = hub.ctl.lock().unwrap();
                ctl.get_bodies.insert("s1".into(), body.into());
                if fail_get {
                    ctl.fail_get.insert("s1".into());
                }
                if fail_queued {
                    ctl.fail_queued_state.insert("s1".into());
                }
            }
            let now = chrono::Utc::now();
            let old = now - chrono::TimeDelta::seconds(2550);
            let name = format!("{}-deadbeef.msg", old.format("%Y%m%dT%H%M%S%.6f"));
            let key = dstate::direct_key("opus", &name);
            mark(&hub, &key, "queued");
            let dir = seat::seat_dir(&root, "opus");
            let mail = dir.join("draining").join(&name);
            std::fs::write(&mail, "unchanged mail bytes\n").unwrap();
            let mut state = dstate::DispatchState {
                session: Some("s1".into()),
                ..Default::default()
            };
            state.items.insert(
                key,
                dstate::ItemState {
                    phase: dstate::Phase::Posted,
                    accepted_at: Some("2026-01-01T00:00:00Z".into()),
                    working_at: None,
                },
            );
            dstate::store_state(&dir, &state).unwrap();
            let stored = std::fs::read(dir.join("dispatch.json")).unwrap();
            let in_memory = serde_json::to_string(&state).unwrap();
            let present = [name].into_iter().collect();
            alarm::undelivered_hapi(
                &root,
                "opus",
                &dir,
                &mut state,
                &present,
                &mut client,
                "s1",
            )
            .unwrap();
            assert!(chrono::Utc::now() - now < chrono::TimeDelta::seconds(30));
            let detail = format!("an item has waited over 15 minutes undelivered{suffix}");
            assert_undelivered_output(&root, &[&detail], true);
            assert_eq!(std::fs::read(dir.join("dispatch.json")).unwrap(), stored);
            assert_eq!(serde_json::to_string(&state).unwrap(), in_memory);
            assert_eq!(std::fs::read_to_string(&mail).unwrap(), "unchanged mail bytes\n");
        }
    });
}

/// The frozen alarm contract, one matrix: each cause fires once (one
/// log line, one direct message from `sb-watch` to the seat named in
/// `<root>/alarm-seat`), retries stay silent,
/// recovery clears — a recovered hub clears even while the session
/// reads inactive — and a recurrence alarms again. HOME points at a
/// throwaway directory for the whole matrix, so nothing the test runs
/// can read the operator's `~/.hapi/settings.json`.
#[test]
fn alarm_matrix_once_per_cause_and_recovery() {
    let mut env = lock_env(&[]);
    crate::testutil::with_throwaway_home(&mut env, |_| {
        alarm_matrix_once_per_cause_and_recovery_isolated()
    });
}

fn alarm_matrix_once_per_cause_and_recovery_isolated() {
    let (root, hub, mut client) = kit(&[("opus", "s1")], &[]);
    watch_board(&root, "diego");
    hub.ctl.lock().unwrap().sessions.insert("s1".into(), false);

    // session-inactive: fires once across retries; failure lines stay.
    send(&root, "opus", "held for opus");
    assert_eq!(
        dispatch::pass_seat(&root, "opus", &mut client).unwrap(),
        Pass::Blocked
    );
    assert_eq!(
        dispatch::pass_seat(&root, "opus", &mut client).unwrap(),
        Pass::Blocked
    );
    let log = log_text(&root);
    assert_eq!(
        log.matches("alarm seat=opus cause=session-inactive")
            .count(),
        1
    );
    assert_eq!(log.matches("failure seat=opus").count(), 2, "{log}");
    assert_eq!(alarm_mail(&root).len(), 1);
    assert!(alarm_mail(&root)[0].starts_with("seat opus: session-inactive: session s1"));

    // Recovery clears (the session reads active again)…
    hub.ctl.lock().unwrap().sessions.insert("s1".into(), true);
    dispatch::pass_seat(&root, "opus", &mut client).unwrap();
    // …so a recurrence alarms again.
    hub.ctl.lock().unwrap().sessions.insert("s1".into(), false);
    assert_eq!(
        dispatch::pass_seat(&root, "opus", &mut client).unwrap(),
        Pass::Blocked
    );
    assert_eq!(log_text(&root).matches("cause=session-inactive").count(), 2);
    assert_eq!(alarm_mail(&root).len(), 2);

    // no-answer (per seat) and hub-auth (board-wide): once each,
    // then cleared by any successful hub response — this one reports
    // the session inactive, and the clear still holds.
    dispatch::log_failure(
        &root,
        "opus",
        &SeatError::Hub("GET session s1: timed out".into()),
    );
    dispatch::log_failure(
        &root,
        "opus",
        &SeatError::Hub("GET session s1: timed out".into()),
    );
    dispatch::log_failure(&root, "opus", &SeatError::Hub("auth refused twice".into()));
    assert_eq!(
        log_text(&root)
            .matches("alarm seat=opus cause=no-answer")
            .count(),
        1
    );
    assert_eq!(
        log_text(&root)
            .matches("alarm seat=board cause=hub-auth")
            .count(),
        1
    );
    assert_eq!(alarm_mail(&root).len(), 4);
    assert_eq!(
        dispatch::pass_seat(&root, "opus", &mut client).unwrap(),
        Pass::Blocked
    ); // the hub answered (active:false): the causes cleared…
    dispatch::log_failure(
        &root,
        "opus",
        &SeatError::Hub("GET session s1: timed out".into()),
    );
    dispatch::log_failure(&root, "opus", &SeatError::Hub("auth refused twice".into()));
    assert_eq!(log_text(&root).matches("cause=no-answer").count(), 2);
    assert_eq!(log_text(&root).matches("cause=hub-auth").count(), 2);
    assert_eq!(alarm_mail(&root).len(), 6);

    // undelivered: an item older than 15 minutes (the ts in its file
    // name) fires once; receive quarantines it, so the next pass
    // clears; a recurrence alarms again.
    let old = seat::seat_dir(&root, "opus")
        .join("inbox")
        .join("20260101T000000.000000-deadbeef.msg");
    std::fs::write(&old, "stale\n\nstale").unwrap();
    assert_eq!(
        dispatch::pass_seat(&root, "opus", &mut client).unwrap(),
        Pass::Blocked
    );
    assert_eq!(
        log_text(&root)
            .matches("alarm seat=opus cause=undelivered")
            .count(),
        1
    );
    assert_eq!(alarm_mail(&root).len(), 7);
    dispatch::pass_seat(&root, "opus", &mut client).unwrap(); // quarantined: clears
    std::fs::write(&old, "stale\n\nstale").unwrap();
    dispatch::pass_seat(&root, "opus", &mut client).unwrap();
    assert_eq!(log_text(&root).matches("cause=undelivered").count(), 2);
    assert_eq!(alarm_mail(&root).len(), 8);

    // webhook-failing: every failed ring logs one failure line with
    // its detail, strike 3 also alarms once, further failures keep
    // logging their line and stay silent on the alarm (the latch
    // holds), and a successful ring clears.
    let hook = FakeWebhook::start();
    verbs::cmd_register(&root, "grok", "sb", None, None, Vec::new(), None, None).unwrap();
    let gdir = seat::seat_dir(&root, "grok");
    std::fs::write(gdir.join(webhook::URL_FILE), format!("{}\n", hook.url())).unwrap();
    std::fs::write(gdir.join("bridge.key"), "k\n").unwrap();
    send(&root, "grok", "ring grok");
    let cfg = WebhookConfig::mem(hook.url(), "k".into(), None, false, None);
    // A 1ns backoff makes every pass's re-ring due at once.
    let waits = RingWaits {
        first: Duration::from_nanos(1),
        max: Duration::from_nanos(1),
    };
    hook.ctl.lock().unwrap().status = 500;
    for i in 1..=4u32 {
        webhook::ring_pass(&root, "grok", &cfg, waits, &|_| {}).unwrap();
        assert_eq!(
            log_text(&root)
                .matches(&format!("ring attempt {i} failed"))
                .count(),
            1,
            "every failed ring writes its own line"
        );
    }
    assert_eq!(
        log_text(&root)
            .matches("alarm seat=grok cause=webhook-failing")
            .count(),
        1
    );
    assert_eq!(alarm_mail(&root).len(), 9);
    hook.ctl.lock().unwrap().status = 0;
    send(&root, "grok", "ring again");
    assert!(matches!(
        webhook::ring_pass(&root, "grok", &cfg, waits, &|_| {}).unwrap(),
        webhook::RingOutcome::Rang
    ));
    send(&root, "grok", "and again");
    webhook::ring_pass(&root, "grok", &cfg, waits, &|_| {}).unwrap();
    assert_eq!(
        log_text(&root).matches("cause=webhook-failing").count(),
        1,
        "cleared by the successful ring"
    );
}

// ---- undelivered against a thinking session -------------------------

/// The fixture: one real message, renamed old (the file name
/// is what the alarm ages), already staged in `draining/`, and
/// recorded in `dispatch.json` as in flight `Posted` under its
/// delivery key — exactly the record a pass that POSTed it leaves
/// behind when the turn outlives the wait. Returns the delivery key.
fn old_posted_item(root: &std::path::Path, seat_name: &str, session: &str) -> String {
    send(root, seat_name, "a long turn");
    let dir = seat::seat_dir(root, seat_name);
    let inbox = dir.join("inbox");
    let fresh = msg::list_msg_dir(&inbox).unwrap()[0].clone();
    let old = "20260101T000000.000000-deadbeef.msg";
    std::fs::create_dir_all(dir.join("draining")).unwrap();
    std::fs::rename(&fresh, dir.join("draining").join(old)).unwrap();
    let key = dstate::direct_key(seat_name, old);
    let mut state = dstate::DispatchState {
        session: Some(session.into()),
        ..Default::default()
    };
    state.items.insert(
        key.clone(),
        dstate::ItemState {
            phase: dstate::Phase::Posted,
            accepted_at: Some(seat::now_ts()),
            working_at: None,
        },
    );
    dstate::store_state(&dir, &state).unwrap();
    key
}

/// The hub marks a queued message invoked only when the turn ends, so
/// a posted item on a thinking session is being worked — however long
/// the turn — and is not `undelivered`: no page while the session
/// thinks, and the record gets phase `working` with the time of the
/// read (the next pass re-reads, and the first read that does not say
/// thinking returns the item to `posted`). A second old file the
/// record does not hold as in-flight `Posted` still pages — the skip
/// is per file — and once every old file is worked again the latch
/// clears. The turn ends with the message still not invoked: the item
/// is `posted` again and one page names what the pass saw. An invoked
/// message clears as today. HOME points at a throwaway directory for
/// the whole case, like the alarm matrix.
#[test]
fn a_thinking_session_is_working_not_undelivered() {
    let mut env = lock_env(&[]);
    crate::testutil::with_throwaway_home(&mut env, |_| {
        a_thinking_session_is_working_not_undelivered_isolated()
    });
}

fn a_thinking_session_is_working_not_undelivered_isolated() {
    let (root, hub, mut client) = kit(&[("opus", "s1")], &[]);
    watch_board(&root, "diego");
    hub.ctl.lock().unwrap().get_bodies.insert(
        "s1".into(),
        r#"{"session":{"active":true,"thinking":true,"thinkingAt":60000}}"#.into(),
    );
    let key = old_posted_item(&root, "opus", "s1");
    mark(&hub, &key, "queued"); // posted, not invoked: the turn goes on

    // Thinking past the threshold: no page, nothing re-POSTed, and the
    // record holds `working` with the time of the read.
    assert_eq!(
        dispatch::pass_seat(&root, "opus", &mut client).unwrap(),
        Pass::Waiting
    );
    let log = log_text(&root);
    assert!(!log.contains("cause=undelivered"), "{log}");
    assert_eq!(n_posts(&hub.journal()), 0, "the item is already posted");
    let dir = seat::seat_dir(&root, "opus");
    let item = dstate::load_state(&dir).items.get(&key).unwrap().clone();
    assert_eq!(
        item.phase,
        dstate::Phase::Working,
        "the record gets the working phase"
    );
    assert!(item.working_at.is_some(), "with the time of the read");
    assert_eq!(n_files(&root, "opus", "draining"), 1);

    // A second old file the record does not hold as in-flight Posted —
    // never-posted mail — still pages: the skip is per file.
    std::fs::write(
        seat::seat_dir(&root, "opus")
            .join("inbox")
            .join("20260101T000000.000000-feedface.msg"),
        "stale\n\nstale",
    )
    .unwrap();
    assert_eq!(
        dispatch::pass_seat(&root, "opus", &mut client).unwrap(),
        Pass::Waiting
    );
    let log = log_text(&root);
    assert_eq!(
        log.matches("alarm seat=opus cause=undelivered").count(),
        1,
        "{log}"
    );
    assert_eq!(alarm_mail(&root).len(), 1);

    // The stale file is quarantined away; every old file is worked
    // again, and the latch clears (the next beat is the proof).
    assert_eq!(
        dispatch::pass_seat(&root, "opus", &mut client).unwrap(),
        Pass::Waiting
    );
    assert_eq!(
        log_text(&root).matches("cause=undelivered").count(),
        1,
        "no re-fire while the session works"
    );

    // The turn ends and the message is still not invoked: the item is
    // `posted` again and one page names the read, so a dead delivery
    // reads apart from a long turn.
    hub.ctl.lock().unwrap().get_bodies.insert(
        "s1".into(),
        r#"{"session":{"active":true,"thinking":false,"thinkingAt":0}}"#.into(),
    );
    assert_eq!(
        dispatch::pass_seat(&root, "opus", &mut client).unwrap(),
        Pass::Waiting
    );
    let item = dstate::load_state(&dir).items.get(&key).unwrap().clone();
    assert_eq!(
        item.phase,
        dstate::Phase::Posted,
        "the read that does not say thinking ends the working phase"
    );
    assert!(item.working_at.is_none());
    let log = log_text(&root);
    assert_eq!(
        log.matches("alarm seat=opus cause=undelivered").count(),
        2,
        "{log}"
    );
    assert!(
        log.contains("posted, session idle for"),
        "the page names what the pass saw: {log}"
    );
    assert_eq!(alarm_mail(&root).len(), 2);

    // Invoked clears as today: archived, delivered, and the next pass
    // clears the latch.
    mark(&hub, &key, "invoked");
    assert_eq!(
        dispatch::pass_seat(&root, "opus", &mut client).unwrap(),
        Pass::Delivered
    );
    dispatch::pass_seat(&root, "opus", &mut client).unwrap();
    assert_eq!(n_files(&root, "opus", "archive"), 1);
    assert!(
        !std::fs::read_to_string(root.join("dispatch-alarms.json"))
            .unwrap_or_default()
            .contains("undelivered:opus"),
        "the condition cleared"
    );
}

/// A hub error is never a skip: today's page still happens, the page
/// names the error it saw, and the delivery gate fails the pass as it
/// already did.
#[test]
fn a_hub_error_pages_undelivered_with_the_error_named() {
    let mut env = lock_env(&[]);
    crate::testutil::with_throwaway_home(&mut env, |_| {
        a_hub_error_pages_undelivered_with_the_error_named_isolated()
    });
}

fn a_hub_error_pages_undelivered_with_the_error_named_isolated() {
    let (root, hub, mut client) = kit(&[("opus", "s1")], &[]);
    watch_board(&root, "diego");
    hub.ctl.lock().unwrap().get_bodies.insert(
        "s1".into(),
        r#"{"session":{"active":true,"thinking":true,"thinkingAt":60000}}"#.into(),
    );
    let key = old_posted_item(&root, "opus", "s1");
    mark(&hub, &key, "queued");
    assert_eq!(
        dispatch::pass_seat(&root, "opus", &mut client).unwrap(),
        Pass::Waiting
    );
    assert!(!log_text(&root).contains("cause=undelivered"));

    // The hub stops answering the session read: the page happens with
    // the error named — never a silent skip.
    hub.ctl.lock().unwrap().fail_get.insert("s1".into());
    assert!(
        dispatch::pass_seat(&root, "opus", &mut client).is_err(),
        "the delivery gate fails as today"
    );
    let log = log_text(&root);
    assert_eq!(
        log.matches("alarm seat=opus cause=undelivered").count(),
        1,
        "{log}"
    );
    assert!(
        log.contains("posted, hub session read failed") && log.contains("status 500"),
        "the page names the error: {log}"
    );
    let mail = alarm_mail(&root);
    assert_eq!(mail.len(), 1);
    assert!(mail[0].contains("hub session read failed"));
}

/// The other hub error path: the session read
/// succeeds and says idle, but the queued-state read fails. That
/// failure is never a skip and never a bare idle page — the item's
/// invoked fact is unknown, so the page names the queued error (the
/// pass's later poll fails with the same error, but it cannot amend
/// the message already latched here).
#[test]
fn a_queued_read_failure_pages_with_the_error_named() {
    let mut env = lock_env(&[]);
    crate::testutil::with_throwaway_home(&mut env, |_| {
        a_queued_read_failure_pages_with_the_error_named_isolated()
    });
}

fn a_queued_read_failure_pages_with_the_error_named_isolated() {
    let (root, hub, mut client) = kit(&[("opus", "s1")], &[]);
    watch_board(&root, "diego");
    hub.ctl.lock().unwrap().get_bodies.insert(
        "s1".into(),
        r#"{"session":{"active":true,"thinking":false,"thinkingAt":0}}"#.into(),
    );
    let key = old_posted_item(&root, "opus", "s1");
    mark(&hub, &key, "queued"); // not invoked: the fact must come from the read
    hub.ctl
        .lock()
        .unwrap()
        .fail_queued_state
        .insert("s1".into());
    assert!(
        dispatch::pass_seat(&root, "opus", &mut client).is_err(),
        "the delivery gate fails as today"
    );
    let log = log_text(&root);
    assert_eq!(
        log.matches("alarm seat=opus cause=undelivered").count(),
        1,
        "{log}"
    );
    assert!(
        log.contains("posted, waited")
            && log.contains("hub queued read failed")
            && log.contains("status 500"),
        "the page names the queued error: {log}"
    );
    assert!(!log.contains("session idle"), "{log}");
    let mail = alarm_mail(&root);
    assert_eq!(mail.len(), 1);
    assert!(mail[0].contains("hub queued read failed"));
}

/// Only an explicit `thinking: true` skips. The fake hub's default
/// body for an active session omits the flag, and a missing fact is
/// never a working session — the missing flag pages, it does not hush,
/// and the page says the flag was not reported (idle means an
/// explicit `false`, as ever).
#[test]
fn a_missing_thinking_flag_does_not_skip() {
    let mut env = lock_env(&[]);
    crate::testutil::with_throwaway_home(&mut env, |_| {
        a_missing_thinking_flag_does_not_skip_isolated()
    });
}

fn a_missing_thinking_flag_does_not_skip_isolated() {
    let (root, hub, mut client) = kit(&[("opus", "s1")], &[]);
    watch_board(&root, "diego");
    hub.ctl.lock().unwrap().sessions.insert("s1".into(), true);
    let key = old_posted_item(&root, "opus", "s1");
    mark(&hub, &key, "queued");
    assert_eq!(
        dispatch::pass_seat(&root, "opus", &mut client).unwrap(),
        Pass::Waiting
    );
    let log = log_text(&root);
    assert_eq!(
        log.matches("alarm seat=opus cause=undelivered").count(),
        1,
        "a missing flag is not a working session: {log}"
    );
    assert!(
        log.contains("posted, waited") && log.contains("session thinking unknown"),
        "the page says the read did not report the flag: {log}"
    );
    assert!(!log.contains("session idle"), "{log}");
}

/// The pass that observes the turn end: the hub marks
/// a queued message invoked when the turn ends — the session is no
/// longer thinking — while the file still sits in `draining/`, because
/// the decision runs before this pass's poll commits and archives the
/// invoked mark. That pass must not page: an active session's invoked
/// item is delivered. Only a pass that reads the item still not
/// invoked, session not thinking, past the threshold, pages.
#[test]
fn the_pass_that_observes_invoked_does_not_page() {
    let mut env = lock_env(&[]);
    crate::testutil::with_throwaway_home(&mut env, |_| {
        the_pass_that_observes_invoked_does_not_page_isolated()
    });
}

fn the_pass_that_observes_invoked_does_not_page_isolated() {
    let (root, hub, mut client) = kit(&[("opus", "s1")], &[]);
    watch_board(&root, "diego");
    hub.ctl.lock().unwrap().get_bodies.insert(
        "s1".into(),
        r#"{"session":{"active":true,"thinking":true,"thinkingAt":60000}}"#.into(),
    );
    let key = old_posted_item(&root, "opus", "s1");
    mark(&hub, &key, "queued");

    // The turn runs past the threshold: working, no page.
    assert_eq!(
        dispatch::pass_seat(&root, "opus", &mut client).unwrap(),
        Pass::Waiting
    );
    assert!(!log_text(&root).contains("cause=undelivered"));

    // The turn ends and the hub has marked the message invoked: one
    // pass observes both facts together — not thinking, invoked, file
    // still in draining/ — and delivers without a page.
    hub.ctl.lock().unwrap().get_bodies.insert(
        "s1".into(),
        r#"{"session":{"active":true,"thinking":false,"thinkingAt":0}}"#.into(),
    );
    mark(&hub, &key, "invoked");
    assert_eq!(
        dispatch::pass_seat(&root, "opus", &mut client).unwrap(),
        Pass::Delivered
    );
    let log = log_text(&root);
    assert!(!log.contains("cause=undelivered"), "{log}");
    assert_eq!(n_files(&root, "opus", "archive"), 1);
    assert!(
        !std::fs::read_to_string(root.join("dispatch-alarms.json"))
            .unwrap_or_default()
            .contains("undelivered:opus"),
        "the condition never arose"
    );
}

/// The page words match the read: `session idle`
/// only for an explicit `thinking: false` on an active session — a
/// missing flag pages as `thinking unknown`, a session that is not
/// active (a 404 reads `Ok` with the flag unset) as `session not
/// active` — and both still page; the inactive pass keeps today's
/// file-age page beside its `session-inactive`.
#[test]
fn the_page_names_the_session_fact_it_actually_read() {
    let mut env = lock_env(&[]);
    crate::testutil::with_throwaway_home(&mut env, |_| {
        the_page_names_the_session_fact_it_actually_read_isolated()
    });
}

fn the_page_names_the_session_fact_it_actually_read_isolated() {
    let (root, hub, mut client) = kit(&[("opus", "s1"), ("bll", "s2")], &[]);
    watch_board(&root, "diego");
    // opus: active, the thinking flag missing from the answer.
    hub.ctl.lock().unwrap().sessions.insert("s1".into(), true);
    // bll: no session at all — the 404 reads Ok with the flag unset.
    let opus_key = old_posted_item(&root, "opus", "s1");
    let bll_key = old_posted_item(&root, "bll", "s2");
    mark(&hub, &opus_key, "queued");
    mark(&hub, &bll_key, "queued");
    assert_eq!(
        dispatch::pass_seat(&root, "opus", &mut client).unwrap(),
        Pass::Waiting
    );
    assert_eq!(
        dispatch::pass_seat(&root, "bll", &mut client).unwrap(),
        Pass::Blocked
    );
    let log = log_text(&root);
    assert!(
        log.contains("seat=opus cause=undelivered") && log.contains("seat=bll cause=undelivered"),
        "both still page: {log}"
    );
    assert!(
        log.matches("posted, waited").count() == 2
            && log.contains("session thinking unknown")
            && log.contains("session not active"),
        "the words match the read: {log}"
    );
    assert!(!log.contains("session idle"), "{log}");
}

/// dispatch.json and the alarm state survive a reload: both are
/// written with the board's durable shape (0600, no scratch left) and
/// reload equal; a re-fired cause stays latched across the reload.
/// HOME points at a throwaway directory, so nothing the test runs can
/// read the operator's `~/.hapi/settings.json`.
#[test]
fn dispatch_state_and_alarms_survive_a_reload() {
    let mut env = lock_env(&[]);
    crate::testutil::with_throwaway_home(&mut env, |_| {
        dispatch_state_and_alarms_survive_a_reload_isolated()
    });
}

fn dispatch_state_and_alarms_survive_a_reload_isolated() {
    use std::os::unix::fs::PermissionsExt;
    let root = crate::testutil::dispatchkit::board_with(&[]);
    verbs::cmd_register(&root, "alpha", "sb", None, None, Vec::new(), None, None).unwrap();
    let dir = seat::seat_dir(&root, "alpha");
    let mut state = dstate::DispatchState {
        session: Some("s1".into()),
        ..Default::default()
    };
    state
        .items
        .insert("seat:alpha:x.msg".into(), Default::default());
    dstate::store_state(&dir, &state).unwrap();
    assert_eq!(
        std::fs::metadata(dir.join("dispatch.json"))
            .unwrap()
            .permissions()
            .mode()
            & 0o777,
        0o600
    );
    assert_eq!(dstate::load_state(&dir).session.as_deref(), Some("s1"));
    assert_eq!(dstate::load_state(&dir).items.len(), 1);
    watch_board(&root, "diego");
    alarm::fire(&root, Some("alpha"), alarm::SESSION_INACTIVE, "s1 gone").unwrap();
    alarm::fire(&root, Some("alpha"), alarm::SESSION_INACTIVE, "again").unwrap();
    assert_eq!(alarm_mail(&root).len(), 1, "latched across the reload");
    let raw = std::fs::read_to_string(root.join("dispatch-alarms.json")).unwrap();
    assert!(raw.contains("session-inactive:alpha"), "{raw}");
    assert_eq!(
        std::fs::metadata(root.join("dispatch-alarms.json"))
            .unwrap()
            .permissions()
            .mode()
            & 0o777,
        0o600
    );
    let scratch: Vec<String> = std::fs::read_dir(&dir)
        .unwrap()
        .filter_map(|e| e.ok())
        .map(|e| e.file_name().to_string_lossy().to_string())
        .filter(|n| n.starts_with(".dispatch.json"))
        .collect();
    assert!(scratch.is_empty(), "scratch left: {scratch:?}");
}

/// The full bytes `store_state` writes: pretty JSON, every field in
/// order, exactly one trailing newline.
#[test]
fn dispatch_json_full_bytes_are_pinned() {
    let root = crate::testutil::dispatchkit::board_with(&[]);
    verbs::cmd_register(&root, "alpha", "sb", None, None, Vec::new(), None, None).unwrap();
    let dir = seat::seat_dir(&root, "alpha");
    let mut state = dstate::DispatchState {
        session: Some("s1".into()),
        last_delivery: Some(dstate::LastDelivery {
            session: "s1".into(),
            invoked_at: "t0".into(),
        }),
        ..Default::default()
    };
    state.items.insert(
        "seat:alpha:a.msg".into(),
        dstate::ItemState {
            phase: dstate::Phase::Posted,
            accepted_at: Some("t1".into()),
            working_at: None,
        },
    );
    state.ring = Some(dstate::RingState {
        rung: vec!["a.msg".into()],
        next_at: Some("t2".into()),
        backoff_ms: 120000,
        failures: 1,
    });
    state.pane_seen_at = Some("t3".into());
    state.pane_id = Some("%1".into());
    state.asleep = Some(dstate::Asleep {
        at: "t4".into(),
        reason: "idle".into(),
    });
    state.woken = Some(dstate::Woken {
        at: "t5".into(),
        key: "seat:alpha:a.msg".into(),
    });
    state.wake_hold = Some(dstate::WakeHold {
        at: "t6".into(),
        reason: "script answered up".into(),
    });
    dstate::store_state(&dir, &state).unwrap();
    assert_eq!(
        std::fs::read_to_string(dir.join("dispatch.json")).unwrap(),
        concat!(
            "{\n",
            "  \"session\": \"s1\",\n",
            "  \"last_delivery\": {\n",
            "    \"session\": \"s1\",\n",
            "    \"invoked_at\": \"t0\"\n",
            "  },\n",
            "  \"items\": {\n",
            "    \"seat:alpha:a.msg\": {\n",
            "      \"phase\": \"posted\",\n",
            "      \"accepted_at\": \"t1\"\n",
            "    }\n",
            "  },\n",
            "  \"ring\": {\n",
            "    \"rung\": [\n",
            "      \"a.msg\"\n",
            "    ],\n",
            "    \"next_at\": \"t2\",\n",
            "    \"backoff_ms\": 120000,\n",
            "    \"failures\": 1\n",
            "  },\n",
            "  \"pane_seen_at\": \"t3\",\n",
            "  \"pane_id\": \"%1\",\n",
            "  \"asleep\": {\n",
            "    \"at\": \"t4\",\n",
            "    \"reason\": \"idle\"\n",
            "  },\n",
            "  \"woken\": {\n",
            "    \"at\": \"t5\",\n",
            "    \"key\": \"seat:alpha:a.msg\"\n",
            "  },\n",
            "  \"wake_hold\": {\n",
            "    \"at\": \"t6\",\n",
            "    \"reason\": \"script answered up\"\n",
            "  }\n",
            "}\n",
        ),
        "pretty JSON, every field in order, exactly one trailing newline"
    );
}

/// The full bytes the alarm latch writes: compact JSON, the causes
/// sorted, exactly one trailing newline.
#[test]
fn dispatch_alarms_json_full_bytes_are_pinned() {
    let root = crate::testutil::dispatchkit::board_with(&[]);
    alarm::fire(&root, Some("alpha"), alarm::SESSION_INACTIVE, "s1 gone").unwrap();
    alarm::fire(&root, Some("alpha"), alarm::SESSION_INACTIVE, "again").unwrap();
    assert_eq!(
        std::fs::read_to_string(root.join("dispatch-alarms.json")).unwrap(),
        "{\"causes\":[\"session-inactive:alpha\"]}\n",
        "once per cause"
    );
    alarm::fire(&root, None, alarm::HUB_AUTH, "rejected").unwrap();
    assert_eq!(
        std::fs::read_to_string(root.join("dispatch-alarms.json")).unwrap(),
        "{\"causes\":[\"hub-auth:board\",\"session-inactive:alpha\"]}\n",
        "board-wide and per-seat causes, sorted"
    );
    alarm::clear(&root, None, alarm::HUB_AUTH).unwrap();
    assert_eq!(
        std::fs::read_to_string(root.join("dispatch-alarms.json")).unwrap(),
        "{\"causes\":[\"session-inactive:alpha\"]}\n",
        "a cleared cause is dropped from the file"
    );
}

/// Without `<root>/alarm-seat` the alarm is the log line only: the
/// cause still latches, and no message is sent anywhere.
#[test]
fn without_alarm_seat_the_log_line_is_the_whole_alarm() {
    let root = crate::testutil::dispatchkit::board_with(&[]);
    verbs::cmd_register(&root, "alpha", "sb", None, None, Vec::new(), None, None).unwrap();
    verbs::cmd_register(&root, alarm::SEAT, "sb", None, None, Vec::new(), None, None).unwrap();
    alarm::fire(&root, Some("alpha"), alarm::SESSION_INACTIVE, "s1 gone").unwrap();
    alarm::fire(&root, Some("alpha"), alarm::SESSION_INACTIVE, "again").unwrap();
    assert_eq!(
        log_text(&root)
            .matches("alarm seat=alpha cause=session-inactive")
            .count(),
        1,
        "once per cause, and the log line is written"
    );
    // No seat on this board received anything.
    for name in ["alpha", alarm::SEAT] {
        assert!(
            msg::list_msg_dir(&seat::seat_dir(&root, name).join("inbox"))
                .unwrap()
                .is_empty(),
            "{name} was mailed without an alarm-seat file"
        );
    }
    assert!(std::fs::read_to_string(root.join("dispatch-alarms.json"))
        .unwrap_or_default()
        .contains("session-inactive:alpha"));
}

/// A present `<root>/alarm-seat` naming a seat that is not on the
/// board is a failed sink, not the log-only case: the send fails, one
/// `alarm-post-failed` line is logged, and the cause stays latched
/// (a corrected file still receives nothing until the condition
/// clears and returns).
#[test]
fn an_alarm_seat_naming_a_missing_seat_is_a_failed_sink() {
    let root = crate::testutil::dispatchkit::board_with(&[]);
    verbs::cmd_register(&root, "alpha", "sb", None, None, Vec::new(), None, None).unwrap();
    verbs::cmd_register(&root, alarm::SEAT, "sb", None, None, Vec::new(), None, None).unwrap();
    std::fs::write(root.join("alarm-seat"), "ghost\n").unwrap();
    alarm::fire(&root, Some("alpha"), alarm::SESSION_INACTIVE, "s1 gone").unwrap();
    let log = log_text(&root);
    assert_eq!(
        log.matches("alarm seat=alpha cause=session-inactive")
            .count(),
        1
    );
    assert!(
        log.contains("alarm-post-failed"),
        "the failed sink is logged: {log}"
    );
    assert!(std::fs::read_to_string(root.join("dispatch-alarms.json"))
        .unwrap_or_default()
        .contains("session-inactive:alpha"));
    // Latched: a second fire of the same cause stays silent (the
    // failed-sink line is not another alarm).
    alarm::fire(&root, Some("alpha"), alarm::SESSION_INACTIVE, "again").unwrap();
    assert_eq!(
        log_text(&root)
            .matches("alarm seat=alpha cause=session-inactive")
            .count(),
        1
    );
    assert_eq!(
        log_text(&root).matches("alarm-post-failed").count(),
        1,
        "the retry did not re-attempt the sink"
    );
}

/// One dispatcher per board: `cmd_dispatch` holds an exclusive,
/// non-blocking lock on `<root>/dispatch.lock` for its whole life
/// (`--once` included), so a second dispatcher fails at once — never
/// waits — with one line naming the lock, and succeeds again once the
/// first lets go.
#[test]
fn a_second_dispatcher_exits_nonzero_while_the_first_holds_the_lock() {
    let root = crate::testutil::dispatchkit::board_with(&[]);
    let held = seat::Flock::dispatch(&root).unwrap();
    assert!(seat::dispatch_lock_path(&root).is_file());
    let err = dispatch::cmd_dispatch(&root, true).unwrap_err();
    let line = err.to_string();
    assert!(line.lines().count() == 1, "one line: {line}");
    assert!(
        line.contains(
            seat::dispatch_lock_path(&root)
                .display()
                .to_string()
                .as_str()
        ),
        "the lock is named: {line}"
    );
    // Released when the first holder drops: the next dispatcher runs.
    drop(held);
    dispatch::cmd_dispatch(&root, true).unwrap();
}

// ---- sleep and wake -------------------------------------------------

// lock_env now lives in testutil, beside ENV_LOCK; the lock_env_*
// characterizations below pin its restoration.

/// `lock_env` restores what it borrowed on a plain return: a variable
/// that had a value reads as that value again, one that was absent is
/// absent again. The probe names are read by no other test (each
/// characterization owns its own), so the unguarded setup races no
/// one.
#[test]
fn lock_env_restores_the_environment_on_return() {
    std::env::set_var("SEAT_GUARD_PROBE_RET_PRESENT", "original");
    std::env::remove_var("SEAT_GUARD_PROBE_RET_ABSENT");
    {
        let _env = lock_env(&[
            ("SEAT_GUARD_PROBE_RET_PRESENT", OsString::from("stub")),
            ("SEAT_GUARD_PROBE_RET_ABSENT", OsString::from("stub")),
        ]);
        assert_eq!(
            std::env::var_os("SEAT_GUARD_PROBE_RET_PRESENT"),
            Some(OsString::from("stub"))
        );
        assert_eq!(
            std::env::var_os("SEAT_GUARD_PROBE_RET_ABSENT"),
            Some(OsString::from("stub"))
        );
    }
    assert_eq!(
        std::env::var_os("SEAT_GUARD_PROBE_RET_PRESENT"),
        Some(OsString::from("original")),
        "the previous value is back"
    );
    assert_eq!(std::env::var_os("SEAT_GUARD_PROBE_RET_ABSENT"), None);
    std::env::remove_var("SEAT_GUARD_PROBE_RET_PRESENT");
}

/// The same restoration holds when the scope unwinds: the guard's
/// Drop runs during the panic, before any later test reads the env.
#[test]
fn lock_env_restores_the_environment_on_panic() {
    std::env::set_var("SEAT_GUARD_PROBE_PANIC_PRESENT", "original");
    std::env::remove_var("SEAT_GUARD_PROBE_PANIC_ABSENT");
    let unwound = std::panic::catch_unwind(|| {
        let _env = lock_env(&[
            ("SEAT_GUARD_PROBE_PANIC_PRESENT", OsString::from("stub")),
            ("SEAT_GUARD_PROBE_PANIC_ABSENT", OsString::from("stub")),
        ]);
        panic!("unwind under the guard");
    });
    assert!(unwound.is_err(), "the body must have unwound");
    assert_eq!(
        std::env::var_os("SEAT_GUARD_PROBE_PANIC_PRESENT"),
        Some(OsString::from("original"))
    );
    assert_eq!(std::env::var_os("SEAT_GUARD_PROBE_PANIC_ABSENT"), None);
    std::env::remove_var("SEAT_GUARD_PROBE_PANIC_PRESENT");
}

/// A later direct mutation of a guarded variable never survives the
/// scope: drop restores the value saved at construction, not the last
/// one written (the mid-test `env.set` overrides at the swap and
/// gone-socket cases lean on exactly this: the first saved value is
/// what drop restores).
#[test]
fn lock_env_discards_later_mutations_of_a_guarded_variable() {
    std::env::set_var("SEAT_GUARD_PROBE_MUT", "original");
    {
        let _env = lock_env(&[("SEAT_GUARD_PROBE_MUT", OsString::from("first"))]);
        std::env::set_var("SEAT_GUARD_PROBE_MUT", "second");
        assert_eq!(
            std::env::var_os("SEAT_GUARD_PROBE_MUT"),
            Some(OsString::from("second")),
            "the override is live inside the scope"
        );
    }
    assert_eq!(
        std::env::var_os("SEAT_GUARD_PROBE_MUT"),
        Some(OsString::from("original")),
        "the first saved value is what drop restores"
    );
    std::env::remove_var("SEAT_GUARD_PROBE_MUT");
}

/// `dir` first on PATH (the rest kept: the stubs shadow `dkt` and
/// `seat-role`, everything else still resolves).
fn path_with(dir: &Path) -> OsString {
    let prev = std::env::var_os("PATH").unwrap_or_default();
    OsString::from(format!("{}:{}", dir.display(), prev.to_string_lossy()))
}

/// Write `name` into `dir` as an executable `#!/bin/sh` script.
fn stub(dir: &Path, name: &str, body: &str) {
    use std::os::unix::fs::PermissionsExt;
    let p = dir.join(name);
    std::fs::write(&p, format!("#!/bin/sh\n{body}\n")).unwrap();
    std::fs::set_permissions(&p, std::fs::Permissions::from_mode(0o755)).unwrap();
}

/// A stub directory for the sleep/wake cases: a `dkt` answering
/// `dkt seats --json` (`Some(json)` prints it, `None` fails the map
/// read) and, when wanted, a `seat-role` whose wake is the given
/// body. The wake-success bodies are built by `wake_success`.
fn stub_kit(tag: &str, map_json: Option<&str>, seat_role_body: Option<&str>) -> PathBuf {
    let dir = std::env::temp_dir().join(format!(
        "seat-test-kit-{tag}-{}-{}",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .subsec_nanos()
    ));
    std::fs::create_dir_all(&dir).unwrap();
    match map_json {
        Some(json) => stub(&dir, "dkt", &format!("printf '%s' '{json}'")),
        None => stub(&dir, "dkt", "exit 1"),
    }
    if let Some(body) = seat_role_body {
        stub(&dir, "seat-role", body);
    }
    dir
}

/// The seat-role stub body for a successful wake: it refuses any call
/// but `wake <seat>` — the seat's own name, never its role — writes
/// the binding for `seat` → `session` at `root` (the script is the
/// only writer of that file), and answers the kit's awake JSON.
fn wake_success(root: &Path, seat: &str, session: &str) -> String {
    r#"
[ "$1" = "wake" ] && [ "$2" = "SEAT" ] || { echo "stub: expected wake SEAT, got $*" >&2; exit 9; }
printf '%s\n' '{"schema_version":1,"seats":{"SEAT":{"url":"https://hapi.bll.dev/sessions/SESSION","moved_at":"2026-10-23T12:00:00Z"}}}' > 'ROOT/hapi-sessions.json'
printf '%s' '{"status":"awake","url":"https://hapi.bll.dev/sessions/SESSION"}'
"#
    .replace("SEAT", seat)
    .replace("SESSION", session)
    .replace("ROOT", &root.display().to_string())
}

/// One sleep case's board: `seat` hapi-bound to `session`, up under
/// the fake multiplexer (state at `<root>/tmux.state`), registered
/// with `--idle-after 30m`, its pane first seen `minutes_ago`. The
/// board sits behind a fake `SEAT_ROLE_HOME` whose
/// `.local/share/seat` resolves to it — the supported configuration,
/// since the real wake script writes exactly that path. The caller's
/// env guard (`env`) holds ENV_LOCK, PATH holds the stub kit, SEAT_TMUX
/// is set; this helper's own variables go through the same guard.
fn up_and_seen(
    env: &mut crate::testutil::EnvGuard,
    seat: &str,
    session: &str,
    minutes_ago: i64,
    thinking_body: &str,
) -> (PathBuf, FakeHub, Hub) {
    let (root, hub, client) = kit(&[(seat, session)], &[]);
    let home = root.join("role-home");
    std::fs::create_dir_all(home.join(".local").join("share")).unwrap();
    std::os::unix::fs::symlink(&root, home.join(".local").join("share").join("seat")).unwrap();
    env.set("SEAT_ROLE_HOME", home.into_os_string());
    hub.ctl
        .lock()
        .unwrap()
        .get_bodies
        .insert(session.into(), thinking_body.into());
    verbs::cmd_register(
        &root,
        seat,
        "sb",
        None,
        Some(root.display().to_string()),
        vec!["/bin/sleep".into(), "30".into()],
        Some("30m".into()),
        None,
    )
    .unwrap();
    env.set("SEAT_FAKE_STATE", root.join("tmux.state").into_os_string());
    crate::session::cmd_up(&root, &[seat.to_string()]).unwrap();
    let live = crate::session::live_pane_id(seat)
        .expect("the fake multiplexer answers")
        .expect("the pane is up");
    let dir = seat::seat_dir(&root, seat);
    let mut state = dstate::load_state(&dir);
    state.pane_seen_at = Some(
        (chrono::Utc::now() - chrono::TimeDelta::try_minutes(minutes_ago).unwrap()).to_rfc3339(),
    );
    state.pane_id = Some(live);
    dstate::store_state(&dir, &state).unwrap();
    (root, hub, client)
}

/// A quiet session body for the thinking gate: explicitly not
/// thinking.
const QUIET: &str = r#"{"session":{"active":true,"thinking":false,"thinkingAt":0}}"#;

/// The seat is past its threshold with an empty inbox and a
/// non-thinking session: it sleeps — the pane dies through the `down`
/// path, dispatch.json records why — once and only once.
#[test]
fn idle_seat_sleeps_once_and_only_once() {
    let kit_dir = stub_kit("sleep-once", Some(r#"{"seats":{"opus":{}}}"#), None);
    let mut env = lock_env(&[
        ("PATH", path_with(&kit_dir)),
        ("SEAT_KIT", OsString::from("")),
        ("SEAT_TMUX", OsString::from(fake_tmux())),
    ]);
    let (root, _hub, mut client) = up_and_seen(&mut env, "opus", "s1", 31, QUIET);
    assert!(crate::session::running_seats(&fake_tmux())
        .unwrap()
        .contains("opus"));

    assert_eq!(
        dispatch::pass_seat(&root, "opus", &mut client).unwrap(),
        Pass::Idle
    );
    let dir = seat::seat_dir(&root, "opus");
    let state = dstate::load_state(&dir);
    assert_eq!(
        state.asleep,
        Some(dstate::Asleep {
            at: state.asleep.as_ref().unwrap().at.clone(),
            reason: "idle 30m".into(),
        }),
        "the record names the cause"
    );
    assert_eq!(state.pane_seen_at, None, "the clock died with the pane");
    assert!(
        !crate::session::running_seats(&fake_tmux())
            .unwrap()
            .contains("opus"),
        "the pane was killed"
    );
    let log = log_text(&root);
    assert!(log.contains("sleep seat=opus reason=idle 30m"), "{log}");

    // Only once: further passes are quiet, the record never moves,
    // and no error is raised for the seat that is already down.
    let at = dstate::load_state(&dir).asleep.unwrap().at;
    for _ in 0..2 {
        assert_eq!(
            dispatch::pass_seat(&root, "opus", &mut client).unwrap(),
            Pass::Idle
        );
    }
    let state = dstate::load_state(&dir);
    assert_eq!(state.asleep.as_ref().unwrap().at, at, "slept once");
    assert_eq!(log_text(&root).matches("sleep seat=opus").count(), 1);
    assert!(state.woken.is_none());
}

/// The idle clock is the pane fact plus a delivery to the currently
/// bound session: a delivery inside the window blocks sleep, a stale
/// one does not, and a delivery to a session the seat is no longer
/// bound to never counted.
#[test]
fn the_idle_clock_is_the_pane_plus_the_bound_delivery() {
    let kit_dir = stub_kit("sleep-clock", Some(r#"{"seats":{"opus":{}}}"#), None);
    let mut env = lock_env(&[
        ("PATH", path_with(&kit_dir)),
        ("SEAT_KIT", OsString::from("")),
        ("SEAT_TMUX", OsString::from(fake_tmux())),
    ]);

    // A delivery to the bound session just now: the clock is recent.
    let (root, _hub, mut client) = up_and_seen(&mut env, "opus", "s1", 31, QUIET);
    let dir = seat::seat_dir(&root, "opus");
    let mut state = dstate::load_state(&dir);
    state.last_delivery = Some(dstate::LastDelivery {
        session: "s1".into(),
        invoked_at: seat::now_ts(),
    });
    dstate::store_state(&dir, &state).unwrap();
    dispatch::pass_seat(&root, "opus", &mut client).unwrap();
    assert!(dstate::load_state(&dir).asleep.is_none(), "still awake");
    assert!(crate::session::running_seats(&fake_tmux())
        .unwrap()
        .contains("opus"));

    // The same delivery 31 minutes old: past the threshold.
    let mut state = dstate::load_state(&dir);
    state.last_delivery.as_mut().unwrap().invoked_at =
        (chrono::Utc::now() - chrono::TimeDelta::try_minutes(31).unwrap()).to_rfc3339();
    dstate::store_state(&dir, &state).unwrap();
    dispatch::pass_seat(&root, "opus", &mut client).unwrap();
    assert!(dstate::load_state(&dir).asleep.is_some(), "it sleeps");

    // A just-now delivery to a session that is not the binding does
    // not count: the clock is the pane fact alone.
    let (root, _hub, mut client) = up_and_seen(&mut env, "opus", "s1", 31, QUIET);
    let dir = seat::seat_dir(&root, "opus");
    let mut state = dstate::load_state(&dir);
    state.last_delivery = Some(dstate::LastDelivery {
        session: "s9".into(),
        invoked_at: seat::now_ts(),
    });
    dstate::store_state(&dir, &state).unwrap();
    dispatch::pass_seat(&root, "opus", &mut client).unwrap();
    assert!(
        dstate::load_state(&dir).asleep.is_some(),
        "a moved binding's delivery never counted"
    );
}

/// A thinking session is working, whatever the dispatch record says:
/// it never sleeps.
#[test]
fn a_thinking_session_never_sleeps() {
    let kit_dir = stub_kit("sleep-thinking", Some(r#"{"seats":{"opus":{}}}"#), None);
    let mut env = lock_env(&[
        ("PATH", path_with(&kit_dir)),
        ("SEAT_KIT", OsString::from("")),
        ("SEAT_TMUX", OsString::from(fake_tmux())),
    ]);
    let (root, hub, mut client) = up_and_seen(
        &mut env,
        "opus",
        "s1",
        31,
        r#"{"session":{"active":true,"thinking":true,"thinkingAt":60000}}"#,
    );
    dispatch::pass_seat(&root, "opus", &mut client).unwrap();
    let dir = seat::seat_dir(&root, "opus");
    assert!(dstate::load_state(&dir).asleep.is_none(), "working");
    assert!(
        crate::session::running_seats(&fake_tmux())
            .unwrap()
            .contains("opus"),
        "the pane stands"
    );
    assert!(
        hub.journal().contains(&"GET /api/sessions/s1".to_string()),
        "the hub was asked"
    );
    assert!(!log_text(&root).contains("sleep seat=opus"));
}

/// A missing `thinking` key, a non-boolean one, a 404, and a GET
/// error all mean not idle — a missing flag is never permission to
/// sleep.
#[test]
fn a_bad_thinking_answer_never_sleeps() {
    let kit_dir = stub_kit("sleep-bad-answer", Some(r#"{"seats":{"opus":{}}}"#), None);
    let mut env = lock_env(&[
        ("PATH", path_with(&kit_dir)),
        ("SEAT_KIT", OsString::from("")),
        ("SEAT_TMUX", OsString::from(fake_tmux())),
    ]);
    let cases: [(&str, Option<&str>); 4] = [
        ("missing key", Some(r#"{"session":{"active":true}}"#)),
        (
            "non-boolean",
            Some(r#"{"session":{"active":true,"thinking":"yes"}}"#),
        ),
        ("404", None),       // no sessions entry, no body: the fake answers 404
        ("GET error", None), // fail_get below answers 500
    ];
    for (name, body) in cases {
        let (root, hub, mut client) = up_and_seen(&mut env, "opus", "s1", 31, "");
        let mut ctl = hub.ctl.lock().unwrap();
        ctl.get_bodies.remove("s1"); // up_and_seen stored the empty body
        if let Some(body) = body {
            ctl.get_bodies.insert("s1".into(), body.into());
        }
        if name == "GET error" {
            ctl.fail_get.insert("s1".into());
        }
        drop(ctl);
        dispatch::pass_seat(&root, "opus", &mut client).unwrap();
        let dir = seat::seat_dir(&root, "opus");
        assert!(dstate::load_state(&dir).asleep.is_none(), "{name}: slept");
        assert!(
            crate::session::running_seats(&fake_tmux())
                .unwrap()
                .contains("opus"),
            "{name}: the pane stands"
        );
        assert!(
            hub.journal().contains(&"GET /api/sessions/s1".to_string()),
            "{name}: the hub was asked"
        );
    }
}

/// An in-flight item never sleeps, even past the threshold with a
/// quiet session: the mail is delivered first.
#[test]
fn an_in_flight_item_never_sleeps() {
    let kit_dir = stub_kit("sleep-inflight", Some(r#"{"seats":{"opus":{}}}"#), None);
    let mut env = lock_env(&[
        ("PATH", path_with(&kit_dir)),
        ("SEAT_KIT", OsString::from("")),
        ("SEAT_TMUX", OsString::from(fake_tmux())),
    ]);
    let (root, hub, mut client) = up_and_seen(&mut env, "opus", "s1", 31, QUIET);
    hub.ctl.lock().unwrap().sessions.insert("s1".into(), true);
    send(&root, "opus", "still working");
    let key = only_key(&root, "opus");
    mark(&hub, &key, "queued");
    assert_eq!(
        dispatch::pass_seat(&root, "opus", &mut client).unwrap(),
        Pass::Waiting
    );
    let dir = seat::seat_dir(&root, "opus");
    assert!(dstate::load_state(&dir).asleep.is_none(), "mail first");
    assert!(crate::session::running_seats(&fake_tmux())
        .unwrap()
        .contains("opus"));
}

/// A seat without `idle_after`, and a seat the dispatcher has never
/// seen a pane for, are never touched. The threshold-less seat runs
/// on the wake script's own board with its pane up, its clock old,
/// and everything else the sleep rule asks already holding — so the
/// missing `idle_after` is the only thing keeping it awake (remove
/// that gate and this case sleeps).
#[test]
fn a_seat_without_a_threshold_or_seen_pane_never_sleeps() {
    let kit_dir = stub_kit(
        "sleep-unarmed",
        Some(r#"{"seats":{"opus":{},"drowsy":{}}}"#),
        None,
    );
    let mut env = lock_env(&[
        ("PATH", path_with(&kit_dir)),
        ("SEAT_KIT", OsString::from("")),
        ("SEAT_TMUX", OsString::from(fake_tmux())),
    ]);

    let (root, hub, mut client) = kit(&[("opus", "s1"), ("drowsy", "s2")], &[]);
    // The board the wake script writes — `up_and_seen`'s symlink: on
    // this board every other sleep condition can hold.
    let home = root.join("role-home");
    std::fs::create_dir_all(home.join(".local").join("share")).unwrap();
    std::os::unix::fs::symlink(&root, home.join(".local").join("share").join("seat")).unwrap();
    env.set("SEAT_ROLE_HOME", home.into_os_string());
    hub.ctl
        .lock()
        .unwrap()
        .get_bodies
        .insert("s1".into(), QUIET.into());
    hub.ctl
        .lock()
        .unwrap()
        .get_bodies
        .insert("s2".into(), QUIET.into());
    // opus has no threshold; drowsy has the threshold but never a
    // seen pane (it is never up when a pass looks).
    verbs::cmd_register(
        &root,
        "opus",
        "sb",
        None,
        Some(root.display().to_string()),
        vec!["/bin/sleep".into(), "30".into()],
        None,
        None,
    )
    .unwrap();
    verbs::cmd_register(
        &root,
        "drowsy",
        "sb",
        None,
        Some(root.display().to_string()),
        vec!["/bin/sleep".into(), "30".into()],
        Some("30m".into()),
        None,
    )
    .unwrap();
    env.set("SEAT_FAKE_STATE", root.join("tmux.state").into_os_string());
    // opus's pane is up and its clock is 31 minutes old: without the
    // stored threshold this seat would sleep on this pass.
    crate::session::cmd_up(&root, &["opus".to_string()]).unwrap();
    let live = crate::session::live_pane_id("opus")
        .expect("the fake multiplexer answers")
        .expect("the pane is up");
    let dir = seat::seat_dir(&root, "opus");
    let mut state = dstate::load_state(&dir);
    state.pane_seen_at =
        Some((chrono::Utc::now() - chrono::TimeDelta::try_minutes(31).unwrap()).to_rfc3339());
    state.pane_id = Some(live);
    dstate::store_state(&dir, &state).unwrap();
    // drowsy goes down before any pass sees its pane: with no seen
    // pane it never sleeps.
    crate::session::cmd_up(&root, &["drowsy".to_string()]).unwrap();
    crate::session::cmd_down(&root, &["drowsy".to_string()]).unwrap();

    dispatch::pass_seat(&root, "opus", &mut client).unwrap();
    assert!(
        dstate::load_state(&dir).asleep.is_none(),
        "no threshold: never"
    );
    assert!(
        crate::session::running_seats(&fake_tmux())
            .unwrap()
            .contains("opus"),
        "the pane was never touched"
    );
    dispatch::pass_seat(&root, "drowsy", &mut client).unwrap();
    assert!(
        dstate::load_state(&seat::seat_dir(&root, "drowsy"))
            .asleep
            .is_none(),
        "no seen pane: never"
    );
    assert!(!log_text(&root).contains("sleep seat="));
}

/// `idle_after` on a seat missing from the docket seat map never
/// sleeps — the wake looks the seat up there by name, and another
/// record whose role is this seat's name does not stand in for it —
/// and neither does a map docket refuses to answer or answers
/// unreadably: a map that cannot be read is never permission to sleep.
#[test]
fn a_seat_missing_from_the_map_never_sleeps() {
    let missing = stub_kit(
        "sleep-noseat",
        Some(r#"{"seats":{"other":{"role":"opus"}}}"#),
        None,
    );
    let map_fails = stub_kit("sleep-nomap", None, None);
    let unreadable = stub_kit("sleep-badmap", Some("not a map"), None);
    for (name, kit_dir) in [
        ("seat missing from the map", missing),
        ("map read fails", map_fails),
        ("map unreadable", unreadable),
    ] {
        let mut env = lock_env(&[
            ("PATH", path_with(&kit_dir)),
            ("SEAT_KIT", OsString::from("")),
            ("SEAT_TMUX", OsString::from(fake_tmux())),
        ]);
        let (root, _hub, mut client) = up_and_seen(&mut env, "opus", "s1", 31, QUIET);
        dispatch::pass_seat(&root, "opus", &mut client).unwrap();
        assert!(
            dstate::load_state(&seat::seat_dir(&root, "opus"))
                .asleep
                .is_none(),
            "{name}: slept"
        );
        assert!(
            crate::session::running_seats(&fake_tmux())
                .unwrap()
                .contains("opus"),
            "{name}: the pane stands"
        );
    }
}

/// A seat whose map record carries no `role` sleeps and wakes like any
/// other: the sleep asks only that the seat is a record in the map, and
/// the wake runs `seat-role wake <seat>` by its name. Round trip: idle
/// past the threshold puts it down, mail wakes it and delivers in the
/// same pass.
#[test]
fn a_seat_with_no_role_sleeps_and_wakes() {
    let kit_dir = stub_kit(
        "sleep-wake-norole",
        Some(r#"{"seats":{"opus":{"name":"Claude","harness":"claude"}}}"#),
        None,
    );
    let mut env = lock_env(&[
        ("PATH", path_with(&kit_dir)),
        ("SEAT_KIT", OsString::from("")),
        ("SEAT_TMUX", OsString::from(fake_tmux())),
    ]);
    let (root, hub, mut client) = up_and_seen(&mut env, "opus", "s1", 31, QUIET);
    let dir = seat::seat_dir(&root, "opus");

    assert_eq!(
        dispatch::pass_seat(&root, "opus", &mut client).unwrap(),
        Pass::Idle
    );
    assert!(dstate::load_state(&dir).asleep.is_some(), "it slept");
    assert!(
        !crate::session::running_seats(&fake_tmux())
            .unwrap()
            .contains("opus"),
        "the pane was killed"
    );

    // The wake script is the seat-name stub: any other argument exits 9.
    stub(&kit_dir, "seat-role", &wake_success(&root, "opus", "s2"));
    hub.ctl.lock().unwrap().sessions.insert("s2".into(), true);
    send(&root, "opus", "wake up");
    let key = only_key(&root, "opus");
    mark(&hub, &key, "invoked");
    assert_eq!(
        dispatch::pass_seat(&root, "opus", &mut client).unwrap(),
        Pass::Delivered,
        "{}",
        log_text(&root)
    );
    let state = dstate::load_state(&dir);
    assert_eq!(state.asleep, None, "the mark is cleared");
    assert_eq!(state.woken.map(|w| w.key), Some(key.clone()));
    assert!(
        hub.journal().contains(&format!("POST-MSG s2 {key}")),
        "{:?}",
        hub.journal()
    );
    let log = log_text(&root);
    assert!(
        log.contains("wake seat=opus") && !log.contains("wake failed"),
        "{log}"
    );
}

/// Mail to an asleep seat runs the wake — the worker's first act, a
/// stubbed `seat-role` on PATH that writes the binding and prints the
/// kit's awake JSON — and delivers in the same pass, clearing
/// `asleep` and recording the delivery key that woke it.
#[test]
fn mail_to_an_asleep_seat_wakes_and_delivers_in_the_same_pass() {
    let root = board_with(&[("opus", "s1")]); // s1: the binding sleep left behind
    let kit_dir = stub_kit(
        "wake-deliver",
        Some(r#"{"seats":{"opus":{}}}"#),
        Some(&wake_success(&root, "opus", "s2")),
    );
    let hub = FakeHub::start();
    hub.ctl.lock().unwrap().sessions.insert("s2".into(), true);
    let mut client = Hub::new(hub.config());
    let _env = lock_env(&[
        ("PATH", path_with(&kit_dir)),
        ("SEAT_KIT", OsString::from("")),
        ("SEAT_TMUX", OsString::from(fake_tmux())),
        (
            "SEAT_FAKE_STATE",
            OsString::from(root.join("tmux.state").display().to_string()),
        ),
    ]);
    let dir = seat::seat_dir(&root, "opus");
    dstate::store_state(
        &dir,
        &dstate::DispatchState {
            asleep: Some(dstate::Asleep {
                at: "2026-10-23T00:00:00Z".into(),
                reason: "idle 30m".into(),
            }),
            ..Default::default()
        },
    )
    .unwrap();
    send(&root, "opus", "wake up");
    let key = only_key(&root, "opus");
    mark(&hub, &key, "invoked");

    assert_eq!(
        dispatch::pass_seat(&root, "opus", &mut client).unwrap(),
        Pass::Delivered,
        "the wake and the delivery share one pass"
    );
    let state = dstate::load_state(&dir);
    assert_eq!(state.asleep, None, "the mark is cleared");
    assert_eq!(state.woken.map(|w| w.key), Some(key.clone()));
    assert_eq!(n_files(&root, "opus", "archive"), 1);
    let journal = hub.journal();
    assert!(
        journal.contains(&format!("POST-MSG s2 {key}")),
        "{journal:?}"
    );
    assert!(
        !journal.iter().any(|l| l.starts_with("POST-MSG s1")),
        "the dead binding is never POSTed to"
    );
    assert!(
        log_text(&root).contains("wake seat=opus"),
        "the wake is logged"
    );
}

/// A failed wake leaves the seat asleep with the item in the inbox:
/// `busy` (no reason string), `refused` (with the script's reason),
/// and an `awake` answer with no binding after it all name themselves
/// in the failure line, and nothing is ever POSTed.
#[test]
fn a_failed_wake_leaves_the_seat_asleep() {
    struct Case {
        name: &'static str,
        body: &'static str,
        log_expects: &'static str,
    }
    let cases = [
        Case {
            name: "busy",
            body: r#"printf '%s' '{"status":"busy"}'"#,
            log_expects: "answered busy",
        },
        Case {
            name: "refused",
            body: r#"printf '%s' '{"status":"refused","reason":"Windows has 512 MB free; a wake needs 3000 MB"}'"#,
            log_expects: "Windows has 512 MB free",
        },
        Case {
            name: "awake but no binding",
            body: r#"printf '%s' '{"status":"awake","url":"https://hapi.bll.dev/sessions/s2"}'"#,
            log_expects: "no binding",
        },
    ];
    for case in cases {
        let root = board_with(&[]);
        verbs::cmd_register(&root, "opus", "sb", None, None, Vec::new(), None, None).unwrap();
        let kit_dir = stub_kit(
            "wake-fail",
            Some(r#"{"seats":{"opus":{}}}"#),
            Some(case.body),
        );
        let hub = FakeHub::start();
        hub.ctl.lock().unwrap().sessions.insert("s2".into(), true);
        let mut client = Hub::new(hub.config());
        let _env = lock_env(&[
            ("PATH", path_with(&kit_dir)),
            ("SEAT_KIT", OsString::from("")),
            ("SEAT_TMUX", OsString::from(fake_tmux())),
            (
                "SEAT_FAKE_STATE",
                OsString::from(root.join("tmux.state").display().to_string()),
            ),
        ]);
        let dir = seat::seat_dir(&root, "opus");
        let asleep = dstate::Asleep {
            at: "2026-10-23T00:00:00Z".into(),
            reason: "idle 30m".into(),
        };
        dstate::store_state(
            &dir,
            &dstate::DispatchState {
                asleep: Some(asleep.clone()),
                ..Default::default()
            },
        )
        .unwrap();
        send(&root, "opus", "still sleeping");

        assert_eq!(
            dispatch::pass_seat(&root, "opus", &mut client).unwrap(),
            Pass::Blocked,
            "{}: blocked, not an error",
            case.name
        );
        assert_eq!(
            dstate::load_state(&dir).asleep,
            Some(asleep),
            "{}: still asleep",
            case.name
        );
        assert_eq!(
            (
                n_files(&root, "opus", "inbox"),
                n_files(&root, "opus", "draining")
            ),
            (1, 0),
            "{}: the item stays in the inbox",
            case.name
        );
        assert_eq!(n_files(&root, "opus", "archive"), 0);
        let log = log_text(&root);
        assert!(
            log.contains("wake failed") && log.contains(case.log_expects),
            "{}: {log}",
            case.name
        );
        assert!(
            !hub.journal().iter().any(|l| l.starts_with("POST-MSG")),
            "{}: nothing was POSTed",
            case.name
        );
    }
}

/// The scan spawns a worker for an asleep seat whose inbox holds mail
/// even though hapi-sessions.json no longer names the seat
/// (seat-role's start_down pops the binding before `seat up`): one
/// `--once` scan wakes it and delivers.
#[test]
fn the_scan_wakes_an_asleep_seat_the_binding_no_longer_names() {
    let root = board_with(&[]); // no bindings file at all
    verbs::cmd_register(&root, "opus", "sb", None, None, Vec::new(), None, None).unwrap();
    let kit_dir = stub_kit(
        "scan-wake",
        Some(r#"{"seats":{"opus":{}}}"#),
        Some(&wake_success(&root, "opus", "s9")),
    );
    let hub = FakeHub::start();
    hub.ctl.lock().unwrap().sessions.insert("s9".into(), true);
    let mut client = Hub::new(hub.config());
    let _env = lock_env(&[
        ("PATH", path_with(&kit_dir)),
        ("SEAT_KIT", OsString::from("")),
        ("SEAT_TMUX", OsString::from(fake_tmux())),
        (
            "SEAT_FAKE_STATE",
            OsString::from(root.join("tmux.state").display().to_string()),
        ),
        ("HAPI_API_URL", OsString::from(hub.config().base)),
        ("CLI_API_TOKEN", OsString::from("test-token")),
    ]);
    let dir = seat::seat_dir(&root, "opus");
    dstate::store_state(
        &dir,
        &dstate::DispatchState {
            asleep: Some(dstate::Asleep {
                at: "2026-10-23T00:00:00Z".into(),
                reason: "idle 30m".into(),
            }),
            ..Default::default()
        },
    )
    .unwrap();
    send(&root, "opus", "find your seat");
    let key = only_key(&root, "opus");
    mark(&hub, &key, "invoked");

    let stop = Arc::new(AtomicBool::new(false));
    dispatch::run(
        &root,
        true,
        &stop,
        Waits {
            first: Duration::from_millis(5),
            max: Duration::from_millis(5),
        },
    )
    .unwrap();
    let state = dstate::load_state(&dir);
    assert_eq!(state.asleep, None, "woken by the scan");
    assert_eq!(state.woken.map(|w| w.key), Some(key.clone()));
    assert_eq!(n_files(&root, "opus", "archive"), 1);
    assert!(hub.journal().contains(&format!("POST-MSG s9 {key}")));
    // The one client here only proves the fake hub answers everyone;
    // the worker owned its own.
    let _ = &mut client;
}

/// The wake retry outranks the webhook route. A hapi seat that also
/// holds `webhook.url` (hapi wins while bound) and was slept loses its
/// binding to `start_down`'s pop; the popped seat would classify as
/// webhook, but mail must take the wake, not the hook: one `--once`
/// scan wakes it and delivers, and the hook is never rung.
#[test]
fn the_scan_wakes_an_asleep_seat_that_also_holds_a_webhook_url() {
    let root = board_with(&[]); // no bindings file at all
    verbs::cmd_register(&root, "opus", "sb", None, None, Vec::new(), None, None).unwrap();
    // A leftover hook file must not capture the wake retry.
    std::fs::write(
        seat::seat_dir(&root, "opus").join(webhook::URL_FILE),
        "https://127.0.0.1:9/hook\n",
    )
    .unwrap();
    let kit_dir = stub_kit(
        "scan-wake-hook",
        Some(r#"{"seats":{"opus":{}}}"#),
        Some(&wake_success(&root, "opus", "s9")),
    );
    let hub = FakeHub::start();
    hub.ctl.lock().unwrap().sessions.insert("s9".into(), true);
    let mut client = Hub::new(hub.config());
    let _env = lock_env(&[
        ("PATH", path_with(&kit_dir)),
        ("SEAT_KIT", OsString::from("")),
        ("SEAT_TMUX", OsString::from(fake_tmux())),
        (
            "SEAT_FAKE_STATE",
            OsString::from(root.join("tmux.state").display().to_string()),
        ),
        ("HAPI_API_URL", OsString::from(hub.config().base)),
        ("CLI_API_TOKEN", OsString::from("test-token")),
    ]);
    let dir = seat::seat_dir(&root, "opus");
    dstate::store_state(
        &dir,
        &dstate::DispatchState {
            asleep: Some(dstate::Asleep {
                at: "2026-10-23T00:00:00Z".into(),
                reason: "idle 30m".into(),
            }),
            ..Default::default()
        },
    )
    .unwrap();
    send(&root, "opus", "find your seat");
    let key = only_key(&root, "opus");
    mark(&hub, &key, "invoked");

    let stop = Arc::new(AtomicBool::new(false));
    dispatch::run(
        &root,
        true,
        &stop,
        Waits {
            first: Duration::from_millis(5),
            max: Duration::from_millis(5),
        },
    )
    .unwrap();
    let state = dstate::load_state(&dir);
    assert_eq!(state.asleep, None, "woken by the scan, not rung");
    assert_eq!(state.woken.map(|w| w.key), Some(key.clone()));
    assert_eq!(n_files(&root, "opus", "archive"), 1);
    assert!(hub.journal().contains(&format!("POST-MSG s9 {key}")));
    let log = log_text(&root);
    assert!(
        !log.contains("webhook failed"),
        "the hook was never rung: {log}"
    );
    assert!(
        !dir.join("webhook-attempted.json").exists(),
        "no ring record was written"
    );
    let _ = &mut client;
}

/// A sleep whose kill never landed — `try_sleep` records the sleep
/// before it stops the pane, and the process died between the two —
/// is finished by the next pass: the pane goes down, the record
/// stands, so mail still takes the wake path. A pane that came back
/// after a completed sleep (no pane fact beside the mark) ends the
/// sleep: the mark clears and that pane starts a fresh clock.
#[test]
fn a_pass_finishes_a_sleep_whose_kill_never_landed() {
    let kit_dir = stub_kit("sleep-finish", Some(r#"{"seats":{"opus":{}}}"#), None);
    let mut env = lock_env(&[
        ("PATH", path_with(&kit_dir)),
        ("SEAT_KIT", OsString::from("")),
        ("SEAT_TMUX", OsString::from(fake_tmux())),
    ]);
    let (root, _hub, mut client) = up_and_seen(&mut env, "opus", "s1", 31, QUIET);
    let dir = seat::seat_dir(&root, "opus");
    // Exactly what the record store leaves: the mark beside a standing
    // pane fact, the pane still up, the inbox empty.
    let mut state = dstate::load_state(&dir);
    state.asleep = Some(dstate::Asleep {
        at: seat::now_ts(),
        reason: "idle 30m".into(),
    });
    dstate::store_state(&dir, &state).unwrap();
    assert!(
        crate::session::running_seats(&fake_tmux())
            .unwrap()
            .contains("opus"),
        "the pane never went down"
    );

    assert_eq!(
        dispatch::pass_seat(&root, "opus", &mut client).unwrap(),
        Pass::Idle
    );
    let state = dstate::load_state(&dir);
    assert!(state.asleep.is_some(), "the record stands");
    assert_eq!(state.pane_seen_at, None, "the pane fact is cleared");
    assert!(
        !crate::session::running_seats(&fake_tmux())
            .unwrap()
            .contains("opus"),
        "the kill was finished"
    );
    assert!(
        log_text(&root).contains("sleep seat=opus") && log_text(&root).contains("finished=1"),
        "the finish is logged"
    );

    // A pane that came back after a completed sleep has no pane fact:
    // the early return ends the sleep — the mark clears and the
    // returned pane starts a fresh clock (presence prints `pane`).
    crate::session::cmd_up(&root, &["opus".to_string()]).unwrap();
    let back = crate::session::live_pane_id("opus")
        .expect("the fake multiplexer answers")
        .expect("the pane is up");
    assert_eq!(
        dispatch::pass_seat(&root, "opus", &mut client).unwrap(),
        Pass::Idle
    );
    let state = dstate::load_state(&dir);
    assert_eq!(state.asleep, None, "the returned pane ends the sleep");
    assert_eq!(
        state.pane_id,
        Some(back.clone()),
        "the clock times the returned pane"
    );
    let seen = chrono::DateTime::parse_from_rfc3339(state.pane_seen_at.as_deref().unwrap())
        .expect("the fresh timestamp parses");
    assert!(
        chrono::Utc::now().signed_duration_since(seen) < chrono::TimeDelta::try_minutes(1).unwrap(),
        "the returned pane's clock started over"
    );
    assert!(
        crate::session::running_seats(&fake_tmux())
            .unwrap()
            .contains("opus"),
        "a pane that came back is never killed"
    );
    assert_eq!(log_text(&root).matches("sleep seat=opus").count(), 1);
}

/// Mail to a seat whose sleep was recorded but never killed cancels
/// the pending kill — a last look at the owed set immediately before
/// the kill — and delivers in the same pass: the pane the mark named
/// stands, no wake runs, and the binding never moves.
#[test]
fn mail_to_an_unfinished_sleep_cancels_the_kill_and_delivers() {
    let root = board_with(&[("opus", "s1")]); // s1: the binding sleep left behind
    let kit_dir = stub_kit(
        "wake-finish",
        Some(r#"{"seats":{"opus":{}}}"#),
        // Installed to prove it is never called: a wake would move the
        // binding to s2 and the delivery with it.
        Some(&wake_success(&root, "opus", "s2")),
    );
    let hub = FakeHub::start();
    hub.ctl
        .lock()
        .unwrap()
        .get_bodies
        .insert("s1".into(), QUIET.into());
    hub.ctl.lock().unwrap().sessions.insert("s1".into(), true);
    let mut client = Hub::new(hub.config());
    let _env = lock_env(&[
        ("PATH", path_with(&kit_dir)),
        ("SEAT_KIT", OsString::from("")),
        ("SEAT_TMUX", OsString::from(fake_tmux())),
        (
            "SEAT_FAKE_STATE",
            OsString::from(root.join("tmux.state").display().to_string()),
        ),
    ]);
    verbs::cmd_register(
        &root,
        "opus",
        "sb",
        None,
        Some(root.display().to_string()),
        vec!["/bin/sleep".into(), "30".into()],
        Some("30m".into()),
        None,
    )
    .unwrap();
    crate::session::cmd_up(&root, &["opus".to_string()]).unwrap();
    let pane_id = crate::session::live_pane_id("opus")
        .expect("the fake multiplexer answers")
        .expect("the pane is up");
    let dir = seat::seat_dir(&root, "opus");
    // The record store's state: the mark beside the standing pane fact
    // naming the pane the clock timed.
    dstate::store_state(
        &dir,
        &dstate::DispatchState {
            asleep: Some(dstate::Asleep {
                at: "2026-10-23T00:00:00Z".into(),
                reason: "idle 30m".into(),
            }),
            pane_seen_at: Some("2026-10-23T00:00:00Z".into()),
            pane_id: Some(pane_id),
            ..Default::default()
        },
    )
    .unwrap();
    send(&root, "opus", "wake up");
    let key = only_key(&root, "opus");
    mark(&hub, &key, "invoked");

    assert_eq!(
        dispatch::pass_seat(&root, "opus", &mut client).unwrap(),
        Pass::Delivered,
        "cancel and delivery share one pass"
    );
    let state = dstate::load_state(&dir);
    assert_eq!(state.asleep, None, "the pending sleep is cancelled");
    assert_eq!(state.woken, None, "no wake ever ran");
    assert!(
        crate::session::running_seats(&fake_tmux())
            .unwrap()
            .contains("opus"),
        "the pane the mark named was never killed"
    );
    let log = log_text(&root);
    assert!(
        log.contains("cancelled=1 cause=mail-present")
            && !log.contains("finished=1")
            && !log.contains("wake seat=opus"),
        "the kill was cancelled before it landed: {log}"
    );
    assert_eq!(n_files(&root, "opus", "archive"), 1);
    let journal = hub.journal();
    assert!(
        journal.contains(&format!("POST-MSG s1 {key}")),
        "delivered on the standing binding: {journal:?}"
    );
    assert!(
        !journal.iter().any(|l| l.starts_with("POST-MSG s2")),
        "the wake stub never rewrote the binding: {journal:?}"
    );
}

/// The idle clock belongs to one pane: when the live pane is not the
/// pane the fact timed — the boot race, `seat up`, the gallery, or a
/// down-and-up that landed inside one 2 s scan — the clock starts
/// over, so a pane that just started is never killed on the previous
/// pane's old timestamp.
#[test]
fn a_new_pane_resets_the_idle_clock() {
    let kit_dir = stub_kit("sleep-new-pane", Some(r#"{"seats":{"opus":{}}}"#), None);
    let mut env = lock_env(&[
        ("PATH", path_with(&kit_dir)),
        ("SEAT_KIT", OsString::from("")),
        ("SEAT_TMUX", OsString::from(fake_tmux())),
    ]);
    let (root, _hub, mut client) = up_and_seen(&mut env, "opus", "s1", 31, QUIET);
    let dir = seat::seat_dir(&root, "opus");
    // The fact names a pane that is no longer the live one, with an
    // old timestamp: before the fix this pass would sleep the seat.
    let mut state = dstate::load_state(&dir);
    state.pane_id = Some("%0".into());
    dstate::store_state(&dir, &state).unwrap();
    let live = crate::session::live_pane_id("opus")
        .expect("the fake multiplexer answers")
        .expect("the pane is up");
    assert_ne!(state.pane_id, Some(live.clone()));

    assert_eq!(
        dispatch::pass_seat(&root, "opus", &mut client).unwrap(),
        Pass::Idle
    );
    let state = dstate::load_state(&dir);
    assert!(
        state.asleep.is_none(),
        "the new pane is never slept on the old clock"
    );
    assert_eq!(
        state.pane_id,
        Some(live),
        "the fact times the live pane now"
    );
    let seen = chrono::DateTime::parse_from_rfc3339(state.pane_seen_at.as_deref().unwrap())
        .expect("the fresh timestamp parses");
    assert!(
        chrono::Utc::now().signed_duration_since(seen) < chrono::TimeDelta::try_minutes(1).unwrap(),
        "the clock started over"
    );
    assert!(
        crate::session::running_seats(&fake_tmux())
            .unwrap()
            .contains("opus"),
        "the pane stands"
    );
    assert!(!log_text(&root).contains("sleep seat="));
}

/// Recovery of a pending sleep never kills a pane the decision did
/// not name: the dispatcher died between recording the sleep and the
/// kill, the timed pane is gone, and a replacement (`seat up`, the
/// gallery) stands in its place — the sleep is cancelled, the
/// replacement keeps a fresh clock, and its pane stands.
#[test]
fn a_pending_sleep_never_kills_a_replacement_pane() {
    let kit_dir = stub_kit("sleep-replaced", Some(r#"{"seats":{"opus":{}}}"#), None);
    let mut env = lock_env(&[
        ("PATH", path_with(&kit_dir)),
        ("SEAT_KIT", OsString::from("")),
        ("SEAT_TMUX", OsString::from(fake_tmux())),
    ]);
    let (root, _hub, mut client) = up_and_seen(&mut env, "opus", "s1", 31, QUIET);
    // A second seat's pane keeps the id counter above opus's, so the
    // replacement really is a different pane id.
    verbs::cmd_register(
        &root,
        "stay",
        "sb",
        None,
        Some(root.display().to_string()),
        vec!["/bin/sleep".into(), "30".into()],
        None,
        None,
    )
    .unwrap();
    crate::session::cmd_up(&root, &["stay".to_string()]).unwrap();
    let dir = seat::seat_dir(&root, "opus");
    let mut state = dstate::load_state(&dir);
    let old_pane = state.pane_id.clone().unwrap();
    state.asleep = Some(dstate::Asleep {
        at: seat::now_ts(),
        reason: "idle 30m".into(),
    });
    dstate::store_state(&dir, &state).unwrap();
    // Down and up land between scans: the next pass finds a new pane
    // beside the mark.
    crate::session::cmd_down(&root, &["opus".to_string()]).unwrap();
    crate::session::cmd_up(&root, &["opus".to_string()]).unwrap();
    let new_pane = crate::session::live_pane_id("opus")
        .expect("the fake multiplexer answers")
        .expect("the pane is up");
    assert_ne!(old_pane, new_pane, "the replacement is a different pane");

    assert_eq!(
        dispatch::pass_seat(&root, "opus", &mut client).unwrap(),
        Pass::Idle
    );
    let state = dstate::load_state(&dir);
    assert!(
        state.asleep.is_none(),
        "the sleep is cancelled, not finished"
    );
    assert_eq!(
        state.pane_id,
        Some(new_pane),
        "the replacement starts a fresh clock"
    );
    let seen = chrono::DateTime::parse_from_rfc3339(state.pane_seen_at.as_deref().unwrap())
        .expect("the fresh timestamp parses");
    assert!(
        chrono::Utc::now().signed_duration_since(seen) < chrono::TimeDelta::try_minutes(1).unwrap(),
        "the replacement's clock starts now"
    );
    assert!(
        crate::session::running_seats(&fake_tmux())
            .unwrap()
            .contains("opus"),
        "the replacement pane was never killed"
    );
    let log = log_text(&root);
    assert!(
        log.contains("cancelled=1 cause=pane-replaced")
            && !log.contains("finished=1")
            && !log.contains("pane_killed=true"),
        "{log}"
    );
}

/// A replacement that lands between recovery's own pane query and its
/// kill — the query verified the pane the mark names, the kill finds
/// another live pane under the seat — refuses the kill, and the
/// re-query cancels the sleep exactly as the first check would: the
/// mark and the fact clear, nothing dies, and mail that lands beside
/// the replacement delivers on the standing binding instead of
/// running the wake path against a live pane. The swap is driven by a
/// wrapper around the fake multiplexer: right after the first
/// `list-panes` it starts a second pane for the seat and kills the
/// one the mark named.
#[test]
fn a_replacement_between_recovery_pane_queries_cancels_the_sleep() {
    let kit_dir = stub_kit("sleep-mid-swap", Some(r#"{"seats":{"opus":{}}}"#), None);
    let mut env = lock_env(&[
        ("PATH", path_with(&kit_dir)),
        ("SEAT_KIT", OsString::from("")),
        ("SEAT_TMUX", OsString::from(fake_tmux())),
    ]);
    let (root, hub, mut client) = up_and_seen(&mut env, "opus", "s1", 31, QUIET);
    let dir = seat::seat_dir(&root, "opus");
    let mut state = dstate::load_state(&dir);
    let old_pane = state.pane_id.clone().unwrap();
    state.asleep = Some(dstate::Asleep {
        at: seat::now_ts(),
        reason: "idle 30m".into(),
    });
    dstate::store_state(&dir, &state).unwrap();

    // The wrapper delegates every call to the fake multiplexer and,
    // right after the first `list-panes` (recovery's pane query),
    // swaps the pane under the seat: a replacement starts and the
    // pane the mark named dies, so the kill's own query — after the
    // binding, session, and mail checks — finds the replacement.
    let fake = fake_tmux();
    let script = r#"
n=0
if [ "$1" = "list-panes" ]; then
    n=$(( $(cat 'COUNT' 2>/dev/null || echo 0) + 1 ))
    echo "$n" > 'COUNT'
fi
'FAKE' "$@"
status=$?
if [ "$1" = "list-panes" ] && [ "$n" -eq 1 ]; then
    new=$('FAKE' new-window -d -t swarm -n opus -P -F '#{pane_id}' -- /usr/bin/env -- /bin/sleep 30)
    'FAKE' set-option -p -t "$new" @seat opus
    'FAKE' kill-pane -t 'OLD'
fi
exit $status
"#
    .replace("FAKE", &fake)
    .replace("COUNT", &root.join("swap.count").display().to_string())
    .replace("OLD", &old_pane);
    stub(&root, "swap-tmux.sh", &script);
    env.set("SEAT_TMUX", root.join("swap-tmux.sh").into_os_string());

    assert_eq!(
        dispatch::pass_seat(&root, "opus", &mut client).unwrap(),
        Pass::Idle
    );
    let state = dstate::load_state(&dir);
    assert!(state.asleep.is_none(), "the refused kill cancels the sleep");
    let new_pane = crate::session::live_pane_id("opus")
        .expect("the fake multiplexer answers")
        .expect("the pane is up");
    assert_ne!(old_pane, new_pane, "the replacement is a different pane");
    assert_eq!(
        state.pane_id,
        Some(new_pane),
        "the replacement starts a fresh clock"
    );
    assert!(
        crate::session::running_seats(&fake)
            .unwrap()
            .contains("opus"),
        "the replacement pane was never killed"
    );
    let log = log_text(&root);
    assert!(
        log.contains("cancelled=1 cause=pane-replaced")
            && !log.contains("finished=1")
            && !log.contains("pane_killed=true"),
        "{log}"
    );

    // Mail beside the replacement delivers on the standing binding:
    // the cancelled sleep never runs the wake path.
    send(&root, "opus", "deliver me directly");
    let key = only_key(&root, "opus");
    mark(&hub, &key, "invoked");
    assert_eq!(
        dispatch::pass_seat(&root, "opus", &mut client).unwrap(),
        Pass::Delivered,
        "the mail delivers without a wake"
    );
    assert_eq!(n_files(&root, "opus", "archive"), 1);
    assert!(
        !log_text(&root).contains("wake"),
        "no wake ran against the live replacement: {}",
        log_text(&root)
    );
    assert!(
        hub.journal().contains(&format!("POST-MSG s1 {key}")),
        "delivered on the standing binding: {:?}",
        hub.journal()
    );
}

/// A pending sleep whose pane died on its own — a manual `down`, a
/// kill that half-landed — is completed by the pass that asks and
/// finds no live pane: only the fact clears, the mark stands, and the
/// settlement names the case it saw.
#[test]
fn a_pending_sleep_whose_pane_already_died_completes() {
    let kit_dir = stub_kit("sleep-already-gone", Some(r#"{"seats":{"opus":{}}}"#), None);
    let mut env = lock_env(&[
        ("PATH", path_with(&kit_dir)),
        ("SEAT_KIT", OsString::from("")),
        ("SEAT_TMUX", OsString::from(fake_tmux())),
    ]);
    let (root, _hub, mut client) = up_and_seen(&mut env, "opus", "s1", 31, QUIET);
    let dir = seat::seat_dir(&root, "opus");
    let mut state = dstate::load_state(&dir);
    state.asleep = Some(dstate::Asleep {
        at: seat::now_ts(),
        reason: "idle 30m".into(),
    });
    dstate::store_state(&dir, &state).unwrap();
    // The pane dies without the dispatcher (a manual `seat down`).
    crate::session::cmd_down(&root, &["opus".to_string()]).unwrap();

    assert_eq!(
        dispatch::pass_seat(&root, "opus", &mut client).unwrap(),
        Pass::Idle
    );
    let state = dstate::load_state(&dir);
    assert!(state.asleep.is_some(), "the record stands");
    assert_eq!(state.pane_seen_at, None, "the pane fact is cleared");
    let log = log_text(&root);
    assert!(
        log.contains("finished=1 cause=pane-gone") && !log.contains("pane_killed="),
        "the already-gone completion is logged: {log}"
    );
}

/// A multiplexer that cannot be asked settles nothing: the mark, the
/// pane fact, and the clock all stand untouched for a retry on the
/// next pass, and the settlement names the case it saw.
#[test]
fn a_pending_sleep_survives_an_unanswerable_multiplexer() {
    let kit_dir = stub_kit(
        "sleep-unreadable-tmux",
        Some(r#"{"seats":{"opus":{}}}"#),
        None,
    );
    let mut env = lock_env(&[
        ("PATH", path_with(&kit_dir)),
        ("SEAT_KIT", OsString::from("")),
        ("SEAT_TMUX", OsString::from(fake_tmux())),
    ]);
    let (root, _hub, mut client) = up_and_seen(&mut env, "opus", "s1", 31, QUIET);
    let dir = seat::seat_dir(&root, "opus");
    let before = {
        let mut state = dstate::load_state(&dir);
        state.asleep = Some(dstate::Asleep {
            at: "2026-10-23T00:00:00Z".into(),
            reason: "idle 30m".into(),
        });
        dstate::store_state(&dir, &state).unwrap();
        state
    };
    // The multiplexer goes away between passes (the socket died).
    env.set(
        "SEAT_TMUX",
        root.join("no-such-multiplexer").into_os_string(),
    );

    assert_eq!(
        dispatch::pass_seat(&root, "opus", &mut client).unwrap(),
        Pass::Idle
    );
    let state = dstate::load_state(&dir);
    assert_eq!(state.asleep, before.asleep, "the mark stands");
    assert_eq!(state.pane_seen_at, before.pane_seen_at, "the clock stands");
    assert_eq!(state.pane_id, before.pane_id, "the pane fact stands");
    assert!(
        crate::session::running_seats(&fake_tmux())
            .unwrap()
            .contains("opus"),
        "the pane was never asked to die"
    );
    let log = log_text(&root);
    assert!(
        log.contains("pending=1 cause=pane-unknown")
            && !log.contains("finished=1")
            && !log.contains("cancelled=1"),
        "the unanswerable multiplexer is named: {log}"
    );
}

/// Recovery of a pending sleep re-reads the one gate that can have
/// flipped since the record: the same pane on a session that resumed
/// work is never killed — the sleep is cancelled and the pane stands.
#[test]
fn a_pending_sleep_on_a_session_that_resumed_work_is_cancelled() {
    let kit_dir = stub_kit("sleep-resumed", Some(r#"{"seats":{"opus":{}}}"#), None);
    let mut env = lock_env(&[
        ("PATH", path_with(&kit_dir)),
        ("SEAT_KIT", OsString::from("")),
        ("SEAT_TMUX", OsString::from(fake_tmux())),
    ]);
    let (root, hub, mut client) = up_and_seen(
        &mut env,
        "opus",
        "s1",
        31,
        r#"{"session":{"active":true,"thinking":true,"thinkingAt":60000}}"#,
    );
    let dir = seat::seat_dir(&root, "opus");
    let mut state = dstate::load_state(&dir);
    state.asleep = Some(dstate::Asleep {
        at: seat::now_ts(),
        reason: "idle 30m".into(),
    });
    dstate::store_state(&dir, &state).unwrap();
    assert!(
        crate::session::running_seats(&fake_tmux())
            .unwrap()
            .contains("opus"),
        "the pane never went down"
    );

    assert_eq!(
        dispatch::pass_seat(&root, "opus", &mut client).unwrap(),
        Pass::Idle
    );
    let state = dstate::load_state(&dir);
    assert!(state.asleep.is_none(), "working: the sleep is cancelled");
    assert!(
        crate::session::running_seats(&fake_tmux())
            .unwrap()
            .contains("opus"),
        "the resumed pane was never killed"
    );
    assert!(
        hub.journal().contains(&"GET /api/sessions/s1".to_string()),
        "recovery re-read the session before deciding"
    );
    let log = log_text(&root);
    assert!(
        log.contains("cancelled=1 cause=session-working") && !log.contains("finished=1"),
        "{log}"
    );
}

/// The kill names the pane the clock timed, not the first swarm pane
/// listed for the seat: a dead-but-listed pane never shields the live
/// one — the sleep kills the timed pane, and `cmd_down` (no `only_if`)
/// still kills by seat name, dead-but-listed included.
#[test]
fn the_sleep_kills_the_pane_the_mark_names_not_the_first_listed() {
    let kit_dir = stub_kit("sleep-named-pane", Some(r#"{"seats":{"opus":{}}}"#), None);
    let mut env = lock_env(&[
        ("PATH", path_with(&kit_dir)),
        ("SEAT_KIT", OsString::from("")),
        ("SEAT_TMUX", OsString::from(fake_tmux())),
    ]);
    let (root, hub, mut client) = kit(&[("opus", "s1")], &[]);
    let home = root.join("role-home");
    std::fs::create_dir_all(home.join(".local").join("share")).unwrap();
    std::os::unix::fs::symlink(&root, home.join(".local").join("share").join("seat")).unwrap();
    env.set("SEAT_ROLE_HOME", home.into_os_string());
    hub.ctl
        .lock()
        .unwrap()
        .get_bodies
        .insert("s1".into(), QUIET.into());
    // A launch whose command dies at once leaves a dead-but-listed
    // pane tagged for the seat (`up` reports the failure; the pane
    // stays listed).
    verbs::cmd_register(
        &root,
        "opus",
        "sb",
        None,
        Some(root.display().to_string()),
        vec!["seat-die".into()],
        Some("30m".into()),
        None,
    )
    .unwrap();
    env.set("SEAT_FAKE_STATE", root.join("tmux.state").into_os_string());
    assert!(crate::session::cmd_up(&root, &["opus".to_string()]).is_err());
    // The real launch joins it under the same seat name, live.
    verbs::cmd_register(
        &root,
        "opus",
        "sb",
        None,
        Some(root.display().to_string()),
        vec!["/bin/sleep".into(), "30".into()],
        Some("30m".into()),
        None,
    )
    .unwrap();
    crate::session::cmd_up(&root, &["opus".to_string()]).unwrap();
    let live = crate::session::live_pane_id("opus")
        .expect("the fake multiplexer answers")
        .expect("the pane is up");
    let listed = crate::session::panes(&fake_tmux()).unwrap();
    assert!(
        listed.iter().any(|p| p.seat == "opus" && p.dead),
        "a dead pane is listed first for the seat"
    );
    let dir = seat::seat_dir(&root, "opus");
    let mut state = dstate::load_state(&dir);
    state.pane_seen_at =
        Some((chrono::Utc::now() - chrono::TimeDelta::try_minutes(31).unwrap()).to_rfc3339());
    state.pane_id = Some(live);
    dstate::store_state(&dir, &state).unwrap();

    assert_eq!(
        dispatch::pass_seat(&root, "opus", &mut client).unwrap(),
        Pass::Idle
    );
    let state = dstate::load_state(&dir);
    assert!(state.asleep.is_some(), "the seat slept");
    assert_eq!(state.pane_seen_at, None, "the pane fact is cleared");
    assert!(
        !crate::session::running_seats(&fake_tmux())
            .unwrap()
            .contains("opus"),
        "the live pane the clock timed was killed, not shielded"
    );
    let log = log_text(&root);
    assert!(
        log.contains("sleep seat=opus") && log.contains("pane_killed=true"),
        "the kill landed: {log}"
    );

    // `cmd_down` keeps killing by seat name, dead-but-listed included:
    // the leftover dead listing dies with it.
    crate::session::cmd_down(&root, &["opus".to_string()]).unwrap();
    let after: Vec<String> = crate::session::panes(&fake_tmux())
        .unwrap()
        .into_iter()
        .filter(|p| p.seat == "opus")
        .map(|p| p.id)
        .collect();
    assert!(
        after.is_empty(),
        "down took the dead listing too: {after:?}"
    );
}

/// When a different live pane has taken the seat at kill time — the
/// pane the clock timed is gone and another runs under the same name —
/// the sleep `try_sleep` just recorded is cancelled: the mark it
/// stored clears, nothing is killed, and the pane stands. The pass's
/// own pane-fact check would have reset the clock; this is the swap
/// that lands inside one pass, so the case is driven directly.
#[test]
fn a_sleep_is_cancelled_when_a_different_live_pane_remains() {
    let kit_dir = stub_kit(
        "sleep-other-live-pane",
        Some(r#"{"seats":{"opus":{}}}"#),
        None,
    );
    let mut env = lock_env(&[
        ("PATH", path_with(&kit_dir)),
        ("SEAT_KIT", OsString::from("")),
        ("SEAT_TMUX", OsString::from(fake_tmux())),
    ]);
    let (root, _hub, mut client) = up_and_seen(&mut env, "opus", "s1", 31, QUIET);
    let dir = seat::seat_dir(&root, "opus");
    // The fact names a pane that is no longer live; another live pane
    // holds the seat.
    let mut state = dstate::load_state(&dir);
    state.pane_id = Some("%0".into());
    dstate::store_state(&dir, &state).unwrap();
    let live = crate::session::live_pane_id("opus")
        .expect("the fake multiplexer answers")
        .expect("the pane is up");
    assert_ne!(state.pane_id, Some(live));

    let mut st = dstate::load_state(&dir);
    crate::sleep::try_sleep(&root, "opus", "s1", &mut st, &mut client).unwrap();
    assert_eq!(st.asleep, None, "the mark it just stored is cleared");
    assert_eq!(st.pane_seen_at, None, "the fact clears with it");
    assert!(
        crate::session::running_seats(&fake_tmux())
            .unwrap()
            .contains("opus"),
        "nothing was killed"
    );
    assert!(
        log_text(&root).contains("cancelled=1 cause=pane-replaced"),
        "the cancel is logged: {}",
        log_text(&root)
    );
}

/// `try_sleep`'s kill-then-verify tail pinned in full, all four
/// outcomes: the kill lands (the mark stands, the fact clears); the
/// timed pane died on its own before the kill (a refused kill whose
/// re-query finds no live pane completes the sleep with
/// `pane_killed=false`); a replacement stands (a refused kill whose
/// re-query names a pane the decision never named cancels the sleep);
/// and a multiplexer that cannot be asked again leaves the stored
/// mark pending beside the fact. Every block pins the call's return,
/// its one sleep line, and the whole resulting dispatch.json.
#[test]
fn try_sleeps_kill_then_verify_tail_full_outputs_are_pinned() {
    // The kill lands: the sleep stands, only the fact clears.
    {
        let kit_dir = stub_kit(
            "sleep-tail-pin-landed",
            Some(r#"{"seats":{"opus":{}}}"#),
            None,
        );
        let mut env = lock_env(&[
            ("PATH", path_with(&kit_dir)),
            ("SEAT_KIT", OsString::from("")),
            ("SEAT_TMUX", OsString::from(fake_tmux())),
        ]);
        let (root, _hub, mut client) = up_and_seen(&mut env, "opus", "s1", 31, QUIET);
        let dir = seat::seat_dir(&root, "opus");
        let mut st = dstate::load_state(&dir);
        assert!(crate::sleep::try_sleep(&root, "opus", "s1", &mut st, &mut client).unwrap());
        assert_eq!(
            masked_log(&root),
            "<ts> sleep seat=opus reason=idle 30m pane_killed=true"
        );
        let at = dstate::load_state(&dir).asleep.unwrap().at;
        assert_eq!(
            masked_state(&dir, &[at.as_str()]),
            concat!(
                "{\n",
                "  \"items\": {},\n",
                "  \"asleep\": {\n",
                "    \"at\": \"<ts>\",\n",
                "    \"reason\": \"idle 30m\"\n",
                "  }\n",
                "}\n"
            )
        );
    }

    // The timed pane died on its own before the kill: the kill names
    // nothing, the re-query finds no live pane, the sleep completes.
    {
        let kit_dir = stub_kit(
            "sleep-tail-pin-gone",
            Some(r#"{"seats":{"opus":{}}}"#),
            None,
        );
        let mut env = lock_env(&[
            ("PATH", path_with(&kit_dir)),
            ("SEAT_KIT", OsString::from("")),
            ("SEAT_TMUX", OsString::from(fake_tmux())),
        ]);
        let (root, _hub, mut client) = up_and_seen(&mut env, "opus", "s1", 31, QUIET);
        let dir = seat::seat_dir(&root, "opus");
        crate::session::cmd_down(&root, &["opus".to_string()]).unwrap();
        let mut st = dstate::load_state(&dir);
        st.pane_id = Some("%0".into()); // never a live id: ids start at %1
        dstate::store_state(&dir, &st).unwrap();
        let mut st = dstate::load_state(&dir);
        assert!(crate::sleep::try_sleep(&root, "opus", "s1", &mut st, &mut client).unwrap());
        assert_eq!(
            masked_log(&root),
            "<ts> sleep seat=opus reason=idle 30m pane_killed=false"
        );
        let at = dstate::load_state(&dir).asleep.unwrap().at;
        assert_eq!(
            masked_state(&dir, &[at.as_str()]),
            concat!(
                "{\n",
                "  \"items\": {},\n",
                "  \"asleep\": {\n",
                "    \"at\": \"<ts>\",\n",
                "    \"reason\": \"idle 30m\"\n",
                "  }\n",
                "}\n"
            )
        );
    }

    // A replacement stands: the refused kill's re-query names a pane
    // the decision never named, and the sleep is cancelled.
    {
        let kit_dir = stub_kit(
            "sleep-tail-pin-replaced",
            Some(r#"{"seats":{"opus":{}}}"#),
            None,
        );
        let mut env = lock_env(&[
            ("PATH", path_with(&kit_dir)),
            ("SEAT_KIT", OsString::from("")),
            ("SEAT_TMUX", OsString::from(fake_tmux())),
        ]);
        let (root, _hub, mut client) = up_and_seen(&mut env, "opus", "s1", 31, QUIET);
        let dir = seat::seat_dir(&root, "opus");
        let mut st = dstate::load_state(&dir);
        st.pane_id = Some("%0".into()); // never a live id: ids start at %1
        dstate::store_state(&dir, &st).unwrap();
        let mut st = dstate::load_state(&dir);
        assert!(!crate::sleep::try_sleep(&root, "opus", "s1", &mut st, &mut client).unwrap());
        assert_eq!(
            masked_log(&root),
            "<ts> sleep seat=opus reason=idle 30m cancelled=1 cause=pane-replaced"
        );
        assert_eq!(
            masked_state(&dir, &[]),
            concat!("{\n", "  \"items\": {}\n", "}\n"),
            "the cancel cleared every fact"
        );
        assert!(
            crate::session::running_seats(&fake_tmux())
                .unwrap()
                .contains("opus"),
            "the replacement was never killed"
        );
    }

    // The multiplexer cannot be asked again: the refused kill's
    // re-query cannot even run, and the stored mark stays pending
    // beside the fact for the next pass. The wrapper delegates the
    // kill's own query and deletes itself right after, so the next
    // spawn — the re-query — finds no program to run (a failing
    // `list-panes` answer reads as an empty pane set, not as an
    // unanswerable multiplexer).
    {
        let kit_dir = stub_kit(
            "sleep-tail-pin-pending",
            Some(r#"{"seats":{"opus":{}}}"#),
            None,
        );
        let mut env = lock_env(&[
            ("PATH", path_with(&kit_dir)),
            ("SEAT_KIT", OsString::from("")),
            ("SEAT_TMUX", OsString::from(fake_tmux())),
        ]);
        let (root, _hub, mut client) = up_and_seen(&mut env, "opus", "s1", 31, QUIET);
        let dir = seat::seat_dir(&root, "opus");
        let mut st = dstate::load_state(&dir);
        st.pane_id = Some("%0".into()); // never a live id: ids start at %1
        st.pane_seen_at = Some("2026-10-22T00:00:00Z".into());
        dstate::store_state(&dir, &st).unwrap();
        let fake = fake_tmux();
        let script = r#"
if [ "$1" = "list-panes" ]; then
    'FAKE' "$@"
    status=$?
    rm -f "$0"
    exit $status
fi
'FAKE' "$@"
"#
        .replace("FAKE", &fake);
        stub(&root, "vanish-tmux.sh", &script);
        env.set("SEAT_TMUX", root.join("vanish-tmux.sh").into_os_string());
        let mut st = dstate::load_state(&dir);
        assert!(crate::sleep::try_sleep(&root, "opus", "s1", &mut st, &mut client).unwrap());
        assert_eq!(
            masked_log(&root),
            "<ts> sleep seat=opus reason=idle 30m pane_killed=false pending=1"
        );
        let at = dstate::load_state(&dir).asleep.unwrap().at;
        assert_eq!(
            masked_state(&dir, &[at.as_str()]),
            concat!(
                "{\n",
                "  \"items\": {},\n",
                "  \"pane_seen_at\": \"2026-10-22T00:00:00Z\",\n",
                "  \"pane_id\": \"%0\",\n",
                "  \"asleep\": {\n",
                "    \"at\": \"<ts>\",\n",
                "    \"reason\": \"idle 30m\"\n",
                "  }\n",
                "}\n"
            )
        );
        assert!(
            crate::session::running_seats(&fake_tmux())
                .unwrap()
                .contains("opus"),
            "the refused kill never stopped the pane"
        );
    }
}

/// `settle_pending_sleep`'s kill-then-verify tail — the same tail
/// `try_sleep` runs — pinned in full, all four outcomes: the kill
/// lands; the pane dies between recovery's own query and its kill (a
/// refused kill whose re-query finds no live pane completes with
/// `pane_killed=false`); a replacement lands between the same two
/// queries (a refused kill whose re-query names it cancels); and a
/// re-query the multiplexer cannot answer leaves the mark and the
/// fact untouched. Every block pins the settlement's one sleep line
/// and the whole resulting dispatch.json; the pane moves between the
/// queries are driven by a wrapper around the fake multiplexer, as
/// the mid-swap case already is.
#[test]
fn settlements_kill_then_verify_tail_full_outputs_are_pinned() {
    // The kill lands: the sleep stands, only the fact clears.
    {
        let kit_dir = stub_kit(
            "settle-tail-pin-landed",
            Some(r#"{"seats":{"opus":{}}}"#),
            None,
        );
        let mut env = lock_env(&[
            ("PATH", path_with(&kit_dir)),
            ("SEAT_KIT", OsString::from("")),
            ("SEAT_TMUX", OsString::from(fake_tmux())),
        ]);
        let (root, _hub, mut client) = up_and_seen(&mut env, "opus", "s1", 31, QUIET);
        let dir = seat::seat_dir(&root, "opus");
        let mut state = dstate::load_state(&dir);
        state.asleep = Some(dstate::Asleep {
            at: "2026-10-23T00:00:00Z".into(),
            reason: "idle 30m".into(),
        });
        state.pane_seen_at = Some("2026-10-22T00:00:00Z".into());
        dstate::store_state(&dir, &state).unwrap();
        let mut st = dstate::load_state(&dir);
        crate::sleep::settle_pending_sleep(&root, "opus", &mut st, &mut client).unwrap();
        assert_eq!(
            masked_log(&root),
            "<ts> sleep seat=opus reason=idle 30m pane_killed=true finished=1"
        );
        assert_eq!(
            masked_state(&dir, &[]),
            concat!(
                "{\n",
                "  \"items\": {},\n",
                "  \"asleep\": {\n",
                "    \"at\": \"2026-10-23T00:00:00Z\",\n",
                "    \"reason\": \"idle 30m\"\n",
                "  }\n",
                "}\n"
            )
        );
        assert!(
            !crate::session::running_seats(&fake_tmux())
                .unwrap()
                .contains("opus"),
            "the kill landed"
        );
    }

    // The pane dies between recovery's query and its kill: the kill
    // names nothing, the re-query finds no live pane, the sleep
    // completes. The wrapper kills the recorded pane right after the
    // first `list-panes` and delegates everything else.
    {
        let kit_dir = stub_kit(
            "settle-tail-pin-gone",
            Some(r#"{"seats":{"opus":{}}}"#),
            None,
        );
        let mut env = lock_env(&[
            ("PATH", path_with(&kit_dir)),
            ("SEAT_KIT", OsString::from("")),
            ("SEAT_TMUX", OsString::from(fake_tmux())),
        ]);
        let (root, _hub, mut client) = up_and_seen(&mut env, "opus", "s1", 31, QUIET);
        let dir = seat::seat_dir(&root, "opus");
        let mut state = dstate::load_state(&dir);
        let old_pane = state.pane_id.clone().unwrap();
        state.asleep = Some(dstate::Asleep {
            at: "2026-10-23T00:00:00Z".into(),
            reason: "idle 30m".into(),
        });
        state.pane_seen_at = Some("2026-10-22T00:00:00Z".into());
        dstate::store_state(&dir, &state).unwrap();
        let fake = fake_tmux();
        let count = root.join("tmux-calls");
        let script = r#"
n=0
if [ "$1" = "list-panes" ]; then
    n=$(( $(cat 'COUNT' 2>/dev/null || echo 0) + 1 ))
    echo "$n" > 'COUNT'
fi
if [ "$1" = "list-panes" ] && [ "$n" -eq 1 ]; then
    'FAKE' "$@"
    status=$?
    'FAKE' kill-pane -t 'OLD'
    exit $status
fi
'FAKE' "$@"
"#
        .replace("FAKE", &fake)
        .replace("COUNT", &count.display().to_string())
        .replace("OLD", &old_pane);
        stub(&root, "dying-tmux.sh", &script);
        env.set("SEAT_TMUX", root.join("dying-tmux.sh").into_os_string());
        let mut st = dstate::load_state(&dir);
        crate::sleep::settle_pending_sleep(&root, "opus", &mut st, &mut client).unwrap();
        assert_eq!(
            masked_log(&root),
            "<ts> sleep seat=opus reason=idle 30m pane_killed=false finished=1"
        );
        assert_eq!(
            masked_state(&dir, &[]),
            concat!(
                "{\n",
                "  \"items\": {},\n",
                "  \"asleep\": {\n",
                "    \"at\": \"2026-10-23T00:00:00Z\",\n",
                "    \"reason\": \"idle 30m\"\n",
                "  }\n",
                "}\n"
            )
        );
    }

    // A replacement lands between recovery's query and its kill: the
    // refused kill's re-query names it, and the sleep is cancelled —
    // the same swap wrapper the mid-swap case drives.
    {
        let kit_dir = stub_kit(
            "settle-tail-pin-replaced",
            Some(r#"{"seats":{"opus":{}}}"#),
            None,
        );
        let mut env = lock_env(&[
            ("PATH", path_with(&kit_dir)),
            ("SEAT_KIT", OsString::from("")),
            ("SEAT_TMUX", OsString::from(fake_tmux())),
        ]);
        let (root, _hub, mut client) = up_and_seen(&mut env, "opus", "s1", 31, QUIET);
        let dir = seat::seat_dir(&root, "opus");
        let mut state = dstate::load_state(&dir);
        let old_pane = state.pane_id.clone().unwrap();
        state.asleep = Some(dstate::Asleep {
            at: "2026-10-23T00:00:00Z".into(),
            reason: "idle 30m".into(),
        });
        state.pane_seen_at = Some("2026-10-22T00:00:00Z".into());
        dstate::store_state(&dir, &state).unwrap();
        let fake = fake_tmux();
        let count = root.join("tmux-calls");
        let script = r#"
n=0
if [ "$1" = "list-panes" ]; then
    n=$(( $(cat 'COUNT' 2>/dev/null || echo 0) + 1 ))
    echo "$n" > 'COUNT'
fi
'FAKE' "$@"
status=$?
if [ "$1" = "list-panes" ] && [ "$n" -eq 1 ]; then
    new=$('FAKE' new-window -d -t swarm -n opus -P -F '#{pane_id}' -- /usr/bin/env -- /bin/sleep 30)
    'FAKE' set-option -p -t "$new" @seat opus
    'FAKE' kill-pane -t 'OLD'
fi
exit $status
"#
        .replace("FAKE", &fake)
        .replace("COUNT", &count.display().to_string())
        .replace("OLD", &old_pane);
        stub(&root, "swap-tmux.sh", &script);
        env.set("SEAT_TMUX", root.join("swap-tmux.sh").into_os_string());
        let mut st = dstate::load_state(&dir);
        crate::sleep::settle_pending_sleep(&root, "opus", &mut st, &mut client).unwrap();
        assert_eq!(
            masked_log(&root),
            "<ts> sleep seat=opus reason=idle 30m cancelled=1 cause=pane-replaced"
        );
        assert_eq!(
            masked_state(&dir, &[]),
            concat!("{\n", "  \"items\": {}\n", "}\n"),
            "the cancel cleared every fact"
        );
        assert!(
            crate::session::running_seats(&fake_tmux())
                .unwrap()
                .contains("opus"),
            "the replacement was never killed"
        );
    }

    // The multiplexer cannot be asked again after the refused kill:
    // the mark, the fact, and the clock all stand untouched. The
    // wrapper kills the recorded pane right after the first
    // `list-panes`, delegates the kill's own query, and deletes
    // itself right after that, so the re-query's spawn finds no
    // program to run.
    {
        let kit_dir = stub_kit(
            "settle-tail-pin-pending",
            Some(r#"{"seats":{"opus":{}}}"#),
            None,
        );
        let mut env = lock_env(&[
            ("PATH", path_with(&kit_dir)),
            ("SEAT_KIT", OsString::from("")),
            ("SEAT_TMUX", OsString::from(fake_tmux())),
        ]);
        let (root, _hub, mut client) = up_and_seen(&mut env, "opus", "s1", 31, QUIET);
        let dir = seat::seat_dir(&root, "opus");
        let mut state = dstate::load_state(&dir);
        let old_pane = state.pane_id.clone().unwrap();
        state.asleep = Some(dstate::Asleep {
            at: "2026-10-23T00:00:00Z".into(),
            reason: "idle 30m".into(),
        });
        state.pane_seen_at = Some("2026-10-22T00:00:00Z".into());
        dstate::store_state(&dir, &state).unwrap();
        let before = std::fs::read_to_string(dir.join("dispatch.json")).unwrap();
        let fake = fake_tmux();
        let count = root.join("tmux-calls");
        let script = r#"
n=0
if [ "$1" = "list-panes" ]; then
    n=$(( $(cat 'COUNT' 2>/dev/null || echo 0) + 1 ))
    echo "$n" > 'COUNT'
fi
if [ "$1" = "list-panes" ] && [ "$n" -eq 1 ]; then
    'FAKE' "$@"
    status=$?
    'FAKE' kill-pane -t 'OLD'
    exit $status
fi
if [ "$1" = "list-panes" ] && [ "$n" -eq 2 ]; then
    'FAKE' "$@"
    status=$?
    rm -f "$0"
    exit $status
fi
'FAKE' "$@"
"#
        .replace("FAKE", &fake)
        .replace("COUNT", &count.display().to_string())
        .replace("OLD", &old_pane);
        stub(&root, "vanish-tmux.sh", &script);
        env.set("SEAT_TMUX", root.join("vanish-tmux.sh").into_os_string());
        let mut st = dstate::load_state(&dir);
        crate::sleep::settle_pending_sleep(&root, "opus", &mut st, &mut client).unwrap();
        assert_eq!(
            masked_log(&root),
            "<ts> sleep seat=opus reason=idle 30m pending=1 cause=pane-unknown"
        );
        assert_eq!(
            std::fs::read_to_string(dir.join("dispatch.json")).unwrap(),
            before,
            "the unanswerable re-query wrote nothing"
        );
    }
}

/// The mail re-check guards the initial sleep's record too, and it
/// reads the pass's whole owed set: mail in `inbox/` or already in
/// `draining/` stops the store — no mark, no kill, the pane stands.
#[test]
fn a_sleep_re_checks_owed_mail_before_storing_the_mark() {
    let kit_dir = stub_kit("sleep-mail-recheck", Some(r#"{"seats":{"opus":{}}}"#), None);
    let mut env = lock_env(&[
        ("PATH", path_with(&kit_dir)),
        ("SEAT_KIT", OsString::from("")),
        ("SEAT_TMUX", OsString::from(fake_tmux())),
    ]);
    let (root, _hub, mut client) = up_and_seen(&mut env, "opus", "s1", 31, QUIET);
    let dir = seat::seat_dir(&root, "opus");

    // Mail in the inbox: no sleep.
    send(&root, "opus", "landed during the pass");
    let mut st = dstate::load_state(&dir);
    crate::sleep::try_sleep(&root, "opus", "s1", &mut st, &mut client).unwrap();
    assert_eq!(st.asleep, None, "inbox mail stops the sleep");
    assert!(
        crate::session::running_seats(&fake_tmux())
            .unwrap()
            .contains("opus"),
        "the pane stands"
    );

    // The same file already in draining: still owed, still no sleep.
    let inbox = dir.join("inbox");
    let file = msg::list_msg_dir(&inbox).unwrap()[0].clone();
    let draining = dir.join("draining");
    std::fs::create_dir_all(&draining).unwrap();
    std::fs::rename(&file, draining.join(file.file_name().unwrap())).unwrap();
    let mut st = dstate::load_state(&dir);
    crate::sleep::try_sleep(&root, "opus", "s1", &mut st, &mut client).unwrap();
    assert_eq!(st.asleep, None, "draining mail stops the sleep too");
    assert!(
        crate::session::running_seats(&fake_tmux())
            .unwrap()
            .contains("opus"),
        "the pane still stands"
    );
    assert!(
        !log_text(&root).contains("sleep seat="),
        "no sleep was recorded: {}",
        log_text(&root)
    );
}

/// A GET error while settling a pending sleep is no decision about
/// the session — but owed mail still is: mail that arrives while the
/// GET still errors cancels the mark without waiting for the hub (no
/// wake runs, the pane the kill never reached stands), and only the
/// delivery itself waits for the hub to answer. With nothing owed the
/// mark, the pane fact, and the clock all stay untouched for a retry
/// on the next pass (the threshold never restarts), and the log names
/// the case; the recovered pass then delivers the staged mail.
#[test]
fn a_pending_sleep_survives_a_get_error_and_cancels_on_mail() {
    let kit_dir = stub_kit("sleep-get-error", Some(r#"{"seats":{"opus":{}}}"#), None);
    let mut env = lock_env(&[
        ("PATH", path_with(&kit_dir)),
        ("SEAT_KIT", OsString::from("")),
        ("SEAT_TMUX", OsString::from(fake_tmux())),
    ]);
    let (root, hub, mut client) = up_and_seen(&mut env, "opus", "s1", 31, QUIET);
    let dir = seat::seat_dir(&root, "opus");
    let before = dstate::load_state(&dir);
    let mut pending = before.clone();
    pending.asleep = Some(dstate::Asleep {
        at: "2026-10-23T00:00:00Z".into(),
        reason: "idle 30m".into(),
    });
    dstate::store_state(&dir, &pending).unwrap();
    hub.ctl.lock().unwrap().fail_get.insert("s1".into());

    assert_eq!(
        dispatch::pass_seat(&root, "opus", &mut client).unwrap(),
        Pass::Idle
    );
    let state = dstate::load_state(&dir);
    assert!(
        state.asleep.is_some(),
        "a GET error never cancels the sleep"
    );
    assert_eq!(state.asleep.unwrap().at, "2026-10-23T00:00:00Z");
    assert_eq!(
        state.pane_seen_at, before.pane_seen_at,
        "the clock never restarted"
    );
    assert_eq!(state.pane_id, before.pane_id, "the pane fact stands");
    assert!(
        crate::session::running_seats(&fake_tmux())
            .unwrap()
            .contains("opus"),
        "nothing was killed"
    );
    let log = log_text(&root);
    assert!(
        log.contains("pending=1 cause=get-error")
            && !log.contains("cancelled=1")
            && !log.contains("finished=1"),
        "the unreadable answer is named: {log}"
    );

    // Mail while the GET still errors: owed mail is a decided miss
    // whatever the unreadable session said, so the mark cancels now —
    // no wake runs and the pane the kill never reached stands. The
    // delivery gate's own GET is the one the hub is failing, so the
    // pass surfaces that error with the mail staged.
    send(&root, "opus", "while the hub is unreadable");
    let key = only_key(&root, "opus");
    mark(&hub, &key, "invoked");
    assert!(
        dispatch::pass_seat(&root, "opus", &mut client).is_err(),
        "the delivery gate's own GET fails while the hub errors"
    );
    let state = dstate::load_state(&dir);
    assert_eq!(
        state.asleep, None,
        "owed mail cancels the sleep even through a GET error"
    );
    assert!(
        crate::session::running_seats(&fake_tmux())
            .unwrap()
            .contains("opus"),
        "the pane the mark named was never killed"
    );
    let log = log_text(&root);
    assert!(
        log.contains("cancelled=1 cause=mail-present")
            && !log.contains("wake seat=opus")
            && !log.contains("wake failed"),
        "mail cancels through the unreadable session without a wake: {log}"
    );

    // The hub answers again: the staged mail delivers on the pass
    // that recovers.
    hub.ctl.lock().unwrap().fail_get.remove("s1");
    assert_eq!(
        dispatch::pass_seat(&root, "opus", &mut client).unwrap(),
        Pass::Delivered,
        "delivery shares the recovered pass"
    );
    let state = dstate::load_state(&dir);
    assert_eq!(state.asleep, None, "the mail cancelled the sleep");
    assert_eq!(n_files(&root, "opus", "archive"), 1);
    assert!(
        crate::session::running_seats(&fake_tmux())
            .unwrap()
            .contains("opus"),
        "the pane was never killed"
    );
    assert!(
        log_text(&root).contains("cancelled=1 cause=mail-present"),
        "{}",
        log_text(&root)
    );
}

/// Recovery's decided misses: a session that no longer reads quiet —
/// a 404, the flag gone with the session — and a binding that
/// disappeared each cancel the pending sleep, clear the pane fact
/// with the mark (so the clock restarts), and leave the pane standing.
#[test]
fn a_pending_sleep_on_a_missing_session_or_binding_cancels() {
    // A 404 on the session GET: `thinking` cannot read exactly false.
    {
        let kit_dir = stub_kit("sleep-404", Some(r#"{"seats":{"opus":{}}}"#), None);
        let mut env = lock_env(&[
            ("PATH", path_with(&kit_dir)),
            ("SEAT_KIT", OsString::from("")),
            ("SEAT_TMUX", OsString::from(fake_tmux())),
        ]);
        let (root, hub, mut client) = up_and_seen(&mut env, "opus", "s1", 31, QUIET);
        hub.ctl.lock().unwrap().get_bodies.remove("s1"); // no body, no session: 404
        let dir = seat::seat_dir(&root, "opus");
        let mut state = dstate::load_state(&dir);
        state.asleep = Some(dstate::Asleep {
            at: "2026-10-23T00:00:00Z".into(),
            reason: "idle 30m".into(),
        });
        dstate::store_state(&dir, &state).unwrap();
        dispatch::pass_seat(&root, "opus", &mut client).unwrap();
        let state = dstate::load_state(&dir);
        assert_eq!(state.asleep, None, "a 404 is a decided miss");
        let seen = chrono::DateTime::parse_from_rfc3339(state.pane_seen_at.as_deref().unwrap())
            .expect("the fresh timestamp parses");
        assert!(
            chrono::Utc::now().signed_duration_since(seen)
                < chrono::TimeDelta::try_minutes(31).unwrap(),
            "the standing pane's clock restarted"
        );
        assert!(
            crate::session::running_seats(&fake_tmux())
                .unwrap()
                .contains("opus"),
            "the pane stands"
        );
        assert!(
            log_text(&root).contains("cancelled=1 cause=session-working"),
            "{}",
            log_text(&root)
        );
    }
    // No binding at all: there is nothing quiet to re-read.
    {
        let kit_dir = stub_kit("sleep-no-binding", Some(r#"{"seats":{"opus":{}}}"#), None);
        let mut env = lock_env(&[
            ("PATH", path_with(&kit_dir)),
            ("SEAT_KIT", OsString::from("")),
            ("SEAT_TMUX", OsString::from(fake_tmux())),
        ]);
        let (root, _hub, mut client) = up_and_seen(&mut env, "opus", "s1", 31, QUIET);
        crate::testutil::write_bindings(&root, &[]);
        let dir = seat::seat_dir(&root, "opus");
        let mut state = dstate::load_state(&dir);
        state.asleep = Some(dstate::Asleep {
            at: "2026-10-23T00:00:00Z".into(),
            reason: "idle 30m".into(),
        });
        dstate::store_state(&dir, &state).unwrap();
        dispatch::pass_seat(&root, "opus", &mut client).unwrap();
        let state = dstate::load_state(&dir);
        assert_eq!(state.asleep, None, "no binding is a decided miss");
        assert_eq!(state.pane_seen_at, None, "the fact clears with the mark");
        assert!(
            crate::session::running_seats(&fake_tmux())
                .unwrap()
                .contains("opus"),
            "the pane stands"
        );
        assert!(
            log_text(&root).contains("cancelled=1 cause=no-binding"),
            "{}",
            log_text(&root)
        );
    }
}

/// The script's `up` answer is a hold, not a retry: a pane runs with
/// no phone session, so the script is not called again while that
/// pane stands (it answers `up` precisely so the caller stops); once
/// the pane is verifiably gone the wake runs again and delivers.
#[test]
fn an_up_answer_is_held_not_retried_while_the_pane_stands() {
    let root = board_with(&[]); // the wake stub writes the binding
    verbs::cmd_register(
        &root,
        "opus",
        "sb",
        None,
        Some(root.display().to_string()),
        vec!["/bin/sleep".into(), "30".into()],
        None,
        None,
    )
    .unwrap();
    let counter = root.join("wake-calls");
    let body = r#"
[ "$1" = "wake" ] && [ "$2" = "opus" ] || { echo "stub: expected wake opus, got $*" >&2; exit 9; }
n=$(cat 'COUNT' 2>/dev/null || echo 0)
n=$((n+1))
echo "$n" > 'COUNT'
if [ "$n" -ge 2 ]; then
  printf '%s\n' '{"schema_version":1,"seats":{"opus":{"url":"https://hapi.bll.dev/sessions/s2","moved_at":"2026-10-23T12:00:00Z"}}}' > 'ROOT/hapi-sessions.json'
  printf '%s' '{"status":"awake","url":"https://hapi.bll.dev/sessions/s2"}'
else
  printf '%s' '{"status":"up","reason":"opus is running in its terminal, but its command resumes an old session, so it has no phone session yet"}'
fi
"#
    .replace("COUNT", &counter.display().to_string())
    .replace("ROOT", &root.display().to_string());
    let kit_dir = stub_kit(
        "wake-up-hold",
        Some(r#"{"seats":{"opus":{}}}"#),
        Some(&body),
    );
    let hub = FakeHub::start();
    hub.ctl.lock().unwrap().sessions.insert("s2".into(), true);
    let mut client = Hub::new(hub.config());
    let _env = lock_env(&[
        ("PATH", path_with(&kit_dir)),
        ("SEAT_KIT", OsString::from("")),
        ("SEAT_TMUX", OsString::from(fake_tmux())),
        (
            "SEAT_FAKE_STATE",
            OsString::from(root.join("tmux.state").display().to_string()),
        ),
    ]);
    let dir = seat::seat_dir(&root, "opus");
    let calls = || {
        std::fs::read_to_string(&counter)
            .unwrap_or_default()
            .trim()
            .to_string()
    };
    dstate::store_state(
        &dir,
        &dstate::DispatchState {
            asleep: Some(dstate::Asleep {
                at: "2026-10-23T00:00:00Z".into(),
                reason: "idle 30m".into(),
            }),
            ..Default::default()
        },
    )
    .unwrap();
    send(&root, "opus", "wake up");
    let key = only_key(&root, "opus");
    mark(&hub, &key, "invoked");

    // The first wake answers up: one failure line, the hold recorded,
    // the mail kept.
    assert_eq!(
        dispatch::pass_seat(&root, "opus", &mut client).unwrap(),
        Pass::Blocked
    );
    assert_eq!(calls(), "1");
    assert!(
        dstate::load_state(&dir).wake_hold.is_some(),
        "the up answer is held"
    );
    assert_eq!(n_files(&root, "opus", "inbox"), 1);
    assert!(
        log_text(&root).contains("answered up"),
        "the reason is reported"
    );

    // The pane the script started stands: the next pass never calls
    // the script and never re-reports.
    crate::session::cmd_up(&root, &["opus".to_string()]).unwrap();
    assert_eq!(
        dispatch::pass_seat(&root, "opus", &mut client).unwrap(),
        Pass::Blocked
    );
    assert_eq!(calls(), "1", "the script was not called again");
    assert_eq!(
        log_text(&root).matches("wake failed").count(),
        1,
        "the hold is not re-reported every pass"
    );
    assert!(
        !hub.journal().iter().any(|l| l.starts_with("POST-MSG")),
        "nothing was POSTed"
    );

    // The pane gone: the wake runs again and now delivers.
    crate::session::cmd_down(&root, &["opus".to_string()]).unwrap();
    assert_eq!(
        dispatch::pass_seat(&root, "opus", &mut client).unwrap(),
        Pass::Delivered
    );
    assert_eq!(calls(), "2", "the pane gone re-armed the wake");
    let state = dstate::load_state(&dir);
    assert_eq!(state.asleep, None, "woken");
    assert_eq!(state.wake_hold, None, "the hold is spent");
    assert_eq!(state.woken.map(|w| w.key), Some(key.clone()));
    assert_eq!(n_files(&root, "opus", "archive"), 1);
}

/// One log line with every wall-clock time masked (the leading
/// timestamp and any `field=<rfc3339>` inside it): every other byte
/// of the line is pinned.
fn mask_times(line: &str) -> String {
    line.split(' ')
        .map(|tok| match tok.split_once('=') {
            Some((k, v)) if chrono::DateTime::parse_from_rfc3339(v).is_ok() => {
                format!("{k}=<ts>")
            }
            _ if chrono::DateTime::parse_from_rfc3339(tok).is_ok() => "<ts>".to_string(),
            _ => tok.to_string(),
        })
        .collect::<Vec<_>>()
        .join(" ")
}

/// dispatch.log's whole text, every line time-masked.
fn masked_log(root: &Path) -> String {
    log_text(root)
        .lines()
        .map(mask_times)
        .collect::<Vec<_>>()
        .join("\n")
}

/// dispatch.json's full bytes with the given wall-clock values
/// masked: field order, spellings, and every other byte pinned.
fn masked_state(dir: &Path, times: &[&str]) -> String {
    let mut raw = std::fs::read_to_string(dir.join("dispatch.json")).unwrap();
    for t in times {
        raw = raw.replace(t, "<ts>");
    }
    raw
}

/// The asleep preamble's complete outputs on a successful wake: the
/// pass verdict, every log line (times masked), the full final
/// dispatch.json, the full hub journal, and the file layout — the
/// full-output pin for the block `sleep::asleep_preamble` now owns.
#[test]
fn a_successful_wake_pass_full_outputs_are_pinned() {
    let root = board_with(&[("opus", "s1")]); // s1: the binding sleep left behind
    let kit_dir = stub_kit(
        "wake-pin",
        Some(r#"{"seats":{"opus":{}}}"#),
        Some(&wake_success(&root, "opus", "s2")),
    );
    let hub = FakeHub::start();
    hub.ctl.lock().unwrap().sessions.insert("s2".into(), true);
    let mut client = Hub::new(hub.config());
    let _env = lock_env(&[
        ("PATH", path_with(&kit_dir)),
        ("SEAT_KIT", OsString::from("")),
        ("SEAT_TMUX", OsString::from(fake_tmux())),
        (
            "SEAT_FAKE_STATE",
            OsString::from(root.join("tmux.state").display().to_string()),
        ),
    ]);
    let dir = seat::seat_dir(&root, "opus");
    dstate::store_state(
        &dir,
        &dstate::DispatchState {
            asleep: Some(dstate::Asleep {
                at: "2026-10-23T00:00:00Z".into(),
                reason: "idle 30m".into(),
            }),
            ..Default::default()
        },
    )
    .unwrap();
    send(&root, "opus", "wake up");
    let key = only_key(&root, "opus");
    mark(&hub, &key, "invoked");

    assert_eq!(
        dispatch::pass_seat(&root, "opus", &mut client).unwrap(),
        Pass::Delivered
    );
    assert_eq!(
        masked_log(&root),
        format!(
            "<ts> wake seat=opus seat-role wake answered awake\n\
             <ts> delivered seat=opus key={key} accepted-at=<ts> invoked-at=<ts>"
        )
    );
    let state = dstate::load_state(&dir);
    let times = [
        state.items[&key].accepted_at.clone().unwrap(),
        state.last_delivery.as_ref().unwrap().invoked_at.clone(),
        state.woken.as_ref().unwrap().at.clone(),
    ];
    assert_eq!(
        masked_state(&dir, &times.iter().map(String::as_str).collect::<Vec<_>>()),
        format!(
            concat!(
                "{{\n",
                "  \"session\": \"s2\",\n",
                "  \"last_delivery\": {{\n",
                "    \"session\": \"s2\",\n",
                "    \"invoked_at\": \"<ts>\"\n",
                "  }},\n",
                "  \"items\": {{\n",
                "    \"{key}\": {{\n",
                "      \"phase\": \"done\",\n",
                "      \"accepted_at\": \"<ts>\"\n",
                "    }}\n",
                "  }},\n",
                "  \"woken\": {{\n",
                "    \"at\": \"<ts>\",\n",
                "    \"key\": \"{key}\"\n",
                "  }}\n",
                "}}\n"
            ),
            key = key
        )
    );
    assert_eq!(
        hub.journal(),
        vec![
            "POST /api/auth".to_string(),
            "GET /api/sessions/s2".to_string(),
            "POST /api/sessions/s2/messages".to_string(),
            format!("POST-MSG s2 {key}"),
            "POST /api/sessions/s2/messages/queued-state".to_string(),
            "GET /api/sessions/s2".to_string(),
        ]
    );
    assert_eq!(
        (
            n_files(&root, "opus", "inbox"),
            n_files(&root, "opus", "draining"),
            n_files(&root, "opus", "archive")
        ),
        (0, 0, 1)
    );
}

/// The failed wake's complete outputs, both shapes: `busy` leaves
/// the record byte-identical and writes exactly one failure line;
/// `up` records the hold beside the mark with the script's full
/// reason. Neither ever reaches the hub.
#[test]
fn failed_and_up_wake_passes_full_outputs_are_pinned() {
    let root = board_with(&[]);
    verbs::cmd_register(&root, "opus", "sb", None, None, Vec::new(), None, None).unwrap();
    verbs::cmd_register(&root, "bll", "sb", None, None, Vec::new(), None, None).unwrap();
    let body = r#"
{ [ "$1" = "wake" ] && { [ "$2" = "opus" ] || [ "$2" = "bll" ]; }; } || { echo "stub: expected wake opus|bll, got $*" >&2; exit 9; }
if [ "$2" = "opus" ]; then
  printf '%s' '{"status":"busy"}'
else
  printf '%s' '{"status":"up","reason":"pane is up; no phone session yet"}'
fi
"#;
    let kit_dir = stub_kit(
        "wake-fail-pin",
        Some(r#"{"seats":{"opus":{},"bll":{}}}"#),
        Some(body),
    );
    let hub = FakeHub::start();
    let mut client = Hub::new(hub.config());
    let _env = lock_env(&[
        ("PATH", path_with(&kit_dir)),
        ("SEAT_KIT", OsString::from("")),
        ("SEAT_TMUX", OsString::from(fake_tmux())),
        (
            "SEAT_FAKE_STATE",
            OsString::from(root.join("tmux.state").display().to_string()),
        ),
    ]);
    let stored = dstate::DispatchState {
        asleep: Some(dstate::Asleep {
            at: "2026-10-23T00:00:00Z".into(),
            reason: "idle 30m".into(),
        }),
        ..Default::default()
    };
    for seat in ["opus", "bll"] {
        dstate::store_state(&seat::seat_dir(&root, seat), &stored).unwrap();
        send(&root, seat, "still sleeping");
    }

    // busy: blocked, the record never moved, one line.
    let opus_dir = seat::seat_dir(&root, "opus");
    let before = std::fs::read_to_string(opus_dir.join("dispatch.json")).unwrap();
    assert_eq!(
        dispatch::pass_seat(&root, "opus", &mut client).unwrap(),
        Pass::Blocked
    );
    assert_eq!(
        masked_state(&opus_dir, &[]),
        before,
        "busy wrote nothing to the record"
    );
    assert_eq!(n_files(&root, "opus", "inbox"), 1);
    assert_eq!(n_files(&root, "opus", "archive"), 0);

    // up: blocked, the hold recorded beside the mark.
    assert_eq!(
        dispatch::pass_seat(&root, "bll", &mut client).unwrap(),
        Pass::Blocked
    );
    let bll_dir = seat::seat_dir(&root, "bll");
    let hold_at = dstate::load_state(&bll_dir).wake_hold.unwrap().at;
    assert_eq!(
        masked_state(&bll_dir, &[hold_at.as_str()]),
        concat!(
            "{\n",
            "  \"items\": {},\n",
            "  \"asleep\": {\n",
            "    \"at\": \"2026-10-23T00:00:00Z\",\n",
            "    \"reason\": \"idle 30m\"\n",
            "  },\n",
            "  \"wake_hold\": {\n",
            "    \"at\": \"<ts>\",\n",
            "    \"reason\": \"seat-role wake bll answered up: pane is up; no phone session yet\"\n",
            "  }\n",
            "}\n"
        )
    );
    assert_eq!(
        masked_log(&root),
        "<ts> failure seat=opus wake failed: seat-role wake opus answered busy; mail stays in the inbox\n\
         <ts> failure seat=bll wake failed: seat-role wake bll answered up: pane is up; no phone session yet; \
         mail stays in the inbox while the pane stands"
    );
    assert!(
        hub.journal().is_empty(),
        "neither wake ever reached the hub: {:?}",
        hub.journal()
    );
    assert_eq!(n_files(&root, "bll", "inbox"), 1);
    assert_eq!(n_files(&root, "bll", "archive"), 0);
}

/// The remaining asleep-preamble paths' complete outputs: a held
/// wake neither logs nor writes while its pane stands, re-arms and
/// delivers once the pane is verifiably gone; a completed sleep with
/// a live pane back ends itself with a fresh pane fact and no line;
/// a completed sleep with no pane and no mail changes nothing at
/// all; a pending sleep whose pane was replaced cancels with one
/// sleep line and an empty record.
#[test]
fn held_wake_resume_and_settle_passes_full_outputs_are_pinned() {
    let root = board_with(&[]); // the wake stub writes the binding
    for seat in ["opus", "bll", "cat", "dog"] {
        verbs::cmd_register(
            &root,
            seat,
            "sb",
            None,
            Some(root.display().to_string()),
            vec!["/bin/sleep".into(), "30".into()],
            None,
            None,
        )
        .unwrap();
    }
    let counter = root.join("wake-calls");
    let body = r#"
[ "$1" = "wake" ] && [ "$2" = "opus" ] || { echo "stub: expected wake opus, got $*" >&2; exit 9; }
n=$(cat 'COUNT' 2>/dev/null || echo 0)
n=$((n+1))
echo "$n" > 'COUNT'
if [ "$n" -ge 2 ]; then
  printf '%s\n' '{"schema_version":1,"seats":{"opus":{"url":"https://hapi.bll.dev/sessions/s2","moved_at":"2026-10-23T12:00:00Z"}}}' > 'ROOT/hapi-sessions.json'
  printf '%s' '{"status":"awake","url":"https://hapi.bll.dev/sessions/s2"}'
else
  printf '%s' '{"status":"up","reason":"opus runs in its terminal resuming an old session; no phone session yet"}'
fi
"#
    .replace("COUNT", &counter.display().to_string())
    .replace("ROOT", &root.display().to_string());
    let kit_dir = stub_kit(
        "wake-preamble-pin",
        Some(r#"{"seats":{"opus":{}}}"#),
        Some(&body),
    );
    let hub = FakeHub::start();
    hub.ctl.lock().unwrap().sessions.insert("s2".into(), true);
    let mut client = Hub::new(hub.config());
    let _env = lock_env(&[
        ("PATH", path_with(&kit_dir)),
        ("SEAT_KIT", OsString::from("")),
        ("SEAT_TMUX", OsString::from(fake_tmux())),
        (
            "SEAT_FAKE_STATE",
            OsString::from(root.join("tmux.state").display().to_string()),
        ),
    ]);
    let calls = || {
        std::fs::read_to_string(&counter)
            .unwrap_or_default()
            .trim()
            .to_string()
    };
    let opus_dir = seat::seat_dir(&root, "opus");
    dstate::store_state(
        &opus_dir,
        &dstate::DispatchState {
            asleep: Some(dstate::Asleep {
                at: "2026-10-23T00:00:00Z".into(),
                reason: "idle 30m".into(),
            }),
            ..Default::default()
        },
    )
    .unwrap();
    send(&root, "opus", "wake up");
    let key = only_key(&root, "opus");
    mark(&hub, &key, "invoked");

    // The up answer: one failure line, the hold recorded, mail kept.
    assert_eq!(
        dispatch::pass_seat(&root, "opus", &mut client).unwrap(),
        Pass::Blocked
    );
    assert_eq!(calls(), "1");
    let up_line = "<ts> failure seat=opus wake failed: seat-role wake opus answered up: \
opus runs in its terminal resuming an old session; no phone session yet; \
mail stays in the inbox while the pane stands";
    assert_eq!(masked_log(&root), up_line);
    let held = std::fs::read_to_string(opus_dir.join("dispatch.json")).unwrap();

    // The pane the script started stands: no line, no write, no call.
    crate::session::cmd_up(&root, &["opus".to_string()]).unwrap();
    assert_eq!(
        dispatch::pass_seat(&root, "opus", &mut client).unwrap(),
        Pass::Blocked
    );
    assert_eq!(calls(), "1", "the script was not called again");
    assert_eq!(masked_log(&root), up_line, "the hold is not re-reported");
    assert_eq!(
        std::fs::read_to_string(opus_dir.join("dispatch.json")).unwrap(),
        held,
        "the held pass wrote nothing"
    );

    // The pane verifiably gone: the wake re-arms and now delivers.
    crate::session::cmd_down(&root, &["opus".to_string()]).unwrap();
    assert_eq!(
        dispatch::pass_seat(&root, "opus", &mut client).unwrap(),
        Pass::Delivered
    );
    assert_eq!(calls(), "2", "the pane gone re-armed the wake");
    assert_eq!(
        masked_log(&root),
        format!(
            "{up_line}\n\
             <ts> wake seat=opus seat-role wake answered awake\n\
             <ts> delivered seat=opus key={key} accepted-at=<ts> invoked-at=<ts>"
        )
    );
    let state = dstate::load_state(&opus_dir);
    let times = [
        state.items[&key].accepted_at.clone().unwrap(),
        state.last_delivery.as_ref().unwrap().invoked_at.clone(),
        state.woken.as_ref().unwrap().at.clone(),
    ];
    assert_eq!(
        masked_state(
            &opus_dir,
            &times.iter().map(String::as_str).collect::<Vec<_>>()
        ),
        format!(
            concat!(
                "{{\n",
                "  \"session\": \"s2\",\n",
                "  \"last_delivery\": {{\n",
                "    \"session\": \"s2\",\n",
                "    \"invoked_at\": \"<ts>\"\n",
                "  }},\n",
                "  \"items\": {{\n",
                "    \"{key}\": {{\n",
                "      \"phase\": \"done\",\n",
                "      \"accepted_at\": \"<ts>\"\n",
                "    }}\n",
                "  }},\n",
                "  \"woken\": {{\n",
                "    \"at\": \"<ts>\",\n",
                "    \"key\": \"{key}\"\n",
                "  }}\n",
                "}}\n"
            ),
            key = key
        )
    );
    assert_eq!(
        hub.journal(),
        vec![
            "POST /api/auth".to_string(),
            "GET /api/sessions/s2".to_string(),
            "POST /api/sessions/s2/messages".to_string(),
            format!("POST-MSG s2 {key}"),
            "POST /api/sessions/s2/messages/queued-state".to_string(),
            "GET /api/sessions/s2".to_string(),
        ],
        "only the delivering pass reached the hub"
    );
    assert_eq!(n_files(&root, "opus", "archive"), 1);
    let after_delivery = masked_log(&root);

    // A completed sleep with a live pane back beside the mark: the
    // sleep ends itself, the pane fact starts fresh, no line at all.
    let bll_dir = seat::seat_dir(&root, "bll");
    dstate::store_state(
        &bll_dir,
        &dstate::DispatchState {
            asleep: Some(dstate::Asleep {
                at: "2026-10-23T00:00:00Z".into(),
                reason: "idle 30m".into(),
            }),
            ..Default::default()
        },
    )
    .unwrap();
    crate::session::cmd_up(&root, &["bll".to_string()]).unwrap();
    let bll_pane = crate::session::live_pane_id("bll")
        .expect("the fake multiplexer answers")
        .expect("bll's pane is up");
    assert_eq!(
        dispatch::pass_seat(&root, "bll", &mut client).unwrap(),
        Pass::Idle
    );
    assert_eq!(masked_log(&root), after_delivery, "the resume logs nothing");
    let seen_at = dstate::load_state(&bll_dir).pane_seen_at.unwrap();
    assert_eq!(
        masked_state(&bll_dir, &[seen_at.as_str()]),
        format!(
            concat!(
                "{{\n",
                "  \"items\": {{}},\n",
                "  \"pane_seen_at\": \"<ts>\",\n",
                "  \"pane_id\": \"{pane}\"\n",
                "}}\n"
            ),
            pane = bll_pane
        )
    );

    // A completed sleep with no pane and no mail: nothing at all.
    let cat_dir = seat::seat_dir(&root, "cat");
    let cat_state = dstate::DispatchState {
        asleep: Some(dstate::Asleep {
            at: "2026-10-23T00:00:00Z".into(),
            reason: "idle 30m".into(),
        }),
        ..Default::default()
    };
    dstate::store_state(&cat_dir, &cat_state).unwrap();
    let cat_before = std::fs::read_to_string(cat_dir.join("dispatch.json")).unwrap();
    assert_eq!(
        dispatch::pass_seat(&root, "cat", &mut client).unwrap(),
        Pass::Idle
    );
    assert_eq!(
        masked_log(&root),
        after_delivery,
        "the quiet pass logs nothing"
    );
    assert_eq!(
        std::fs::read_to_string(cat_dir.join("dispatch.json")).unwrap(),
        cat_before,
        "the quiet pass wrote nothing"
    );

    // A pending sleep whose pane was replaced: the settlement
    // cancels with one sleep line and an empty record.
    let dog_dir = seat::seat_dir(&root, "dog");
    dstate::store_state(
        &dog_dir,
        &dstate::DispatchState {
            pane_seen_at: Some("2026-10-22T00:00:00Z".into()),
            pane_id: Some("%0".into()), // never a live id: ids start at %1
            asleep: Some(dstate::Asleep {
                at: "2026-10-23T00:00:00Z".into(),
                reason: "idle 30m".into(),
            }),
            ..Default::default()
        },
    )
    .unwrap();
    crate::session::cmd_up(&root, &["dog".to_string()]).unwrap();
    assert_eq!(
        dispatch::pass_seat(&root, "dog", &mut client).unwrap(),
        Pass::Idle
    );
    assert_eq!(
        masked_log(&root),
        format!(
            "{after_delivery}\n\
             <ts> sleep seat=dog reason=idle 30m cancelled=1 cause=pane-replaced"
        )
    );
    assert_eq!(
        masked_state(&dog_dir, &[]),
        concat!("{\n", "  \"items\": {}\n", "}\n"),
        "the cancel cleared every fact"
    );
}

/// seat-role fixes its board at `<SEAT_ROLE_HOME>/.local/share/seat`
/// and calls `seat up` with no `--root`, so a dispatcher on any other
/// board could sleep a seat whose wake would rewrite another board's
/// bindings. Such a board never sleeps; the board the script writes
/// still does.
#[test]
fn a_board_the_wake_script_cannot_write_never_sleeps() {
    let kit_dir = stub_kit("sleep-other-board", Some(r#"{"seats":{"opus":{}}}"#), None);
    let mut env = lock_env(&[
        ("PATH", path_with(&kit_dir)),
        ("SEAT_KIT", OsString::from("")),
        ("SEAT_TMUX", OsString::from(fake_tmux())),
    ]);
    let (root, _hub, mut client) = up_and_seen(&mut env, "opus", "s1", 31, QUIET);
    // Point the script's home at a different board.
    let other = crate::testutil::temp_root("other-board-home");
    std::fs::create_dir_all(other.join(".local").join("share").join("seat")).unwrap();
    env.set("SEAT_ROLE_HOME", other.into_os_string());
    let dir = seat::seat_dir(&root, "opus");

    dispatch::pass_seat(&root, "opus", &mut client).unwrap();
    assert!(
        dstate::load_state(&dir).asleep.is_none(),
        "a board the wake cannot write never sleeps"
    );
    assert!(
        crate::session::running_seats(&fake_tmux())
            .unwrap()
            .contains("opus"),
        "the pane stands"
    );
    assert!(!log_text(&root).contains("sleep seat="));

    // The same seat on the board the script writes still sleeps.
    env.set("SEAT_ROLE_HOME", root.join("role-home").into_os_string());
    dispatch::pass_seat(&root, "opus", &mut client).unwrap();
    assert!(
        dstate::load_state(&dir).asleep.is_some(),
        "the supported board sleeps"
    );
    assert!(
        !crate::session::running_seats(&fake_tmux())
            .unwrap()
            .contains("opus"),
        "the pane went down"
    );
}

// ---- pending recovery and the working phase -------------------------

/// One `--once` scan: a worker per scheduled seat, exactly one pass
/// each, then the scan returns.
fn one_pass_scan(root: &Path) {
    let stop = Arc::new(AtomicBool::new(false));
    dispatch::run(
        root,
        true,
        &stop,
        Waits {
            first: Duration::from_millis(5),
            max: Duration::from_millis(5),
        },
    )
    .unwrap();
}

/// A dispatcher restart leaves an unbound asleep seat carrying a
/// pending sleep mark with an empty inbox: the scan schedules it —
/// no binding, no mail — and the first pass settles the mark through
/// the no-binding cancel, logging one settlement line and no failure.
#[test]
fn the_scan_settles_a_pending_sleep_with_no_binding_and_no_mail() {
    let root = board_with(&[]); // no bindings at all
    verbs::cmd_register(
        &root,
        "opus",
        "sb",
        None,
        Some(root.display().to_string()),
        vec!["/bin/sleep".into(), "30".into()],
        None,
        None,
    )
    .unwrap();
    // No kit is stubbed and PATH is left alone: the cancel path never
    // wakes, so nothing in this pass consults the kit.
    let hub = FakeHub::start();
    let _env = lock_env(&[
        ("SEAT_TMUX", OsString::from(fake_tmux())),
        (
            "SEAT_FAKE_STATE",
            OsString::from(root.join("tmux.state").display().to_string()),
        ),
        ("HAPI_API_URL", OsString::from(hub.config().base)),
        ("CLI_API_TOKEN", OsString::from("test-token")),
    ]);
    // The restart's leftover: the sleep mark beside a pane fact naming
    // the live pane — a kill that never landed — and an empty inbox.
    crate::session::cmd_up(&root, &["opus".to_string()]).unwrap();
    let pane = crate::session::live_pane_id("opus")
        .expect("the fake multiplexer answers")
        .expect("the pane is up");
    let dir = seat::seat_dir(&root, "opus");
    dstate::store_state(
        &dir,
        &dstate::DispatchState {
            asleep: Some(dstate::Asleep {
                at: "2026-10-23T00:00:00Z".into(),
                reason: "idle 30m".into(),
            }),
            pane_seen_at: Some("2026-10-23T00:00:00Z".into()),
            pane_id: Some(pane),
            ..Default::default()
        },
    )
    .unwrap();

    one_pass_scan(&root);

    let state = dstate::load_state(&dir);
    assert_eq!(
        state.asleep, None,
        "the pending sleep is settled on the first pass"
    );
    assert_eq!(state.pane_seen_at, None, "the pane fact cleared with it");
    assert!(
        crate::session::running_seats(&fake_tmux())
            .unwrap()
            .contains("opus"),
        "the pane was never killed"
    );
    let log = log_text(&root);
    assert!(
        log.contains("cancelled=1 cause=no-binding"),
        "the settlement logs its line: {log}"
    );
    assert!(
        !log.contains("failure") && !log.contains("wake"),
        "no binding and no mail is not a delivery failure: {log}"
    );
}

/// The mixed-age case: a turn marks every in-flight posted item
/// `working`, younger mail included; the turn ends between one pass's
/// session read and its poll, so the pass archives the older item and
/// leaves the younger one stored `working`. Once the session reads
/// idle, the next pass — nothing old owed, the younger file fresh —
/// must still re-read the session and return the item to `posted`,
/// and the alarm stays silent until the item's own file crosses the
/// threshold (a late alarm, never a false one).
#[test]
fn a_stored_working_item_returns_to_posted_when_the_session_stops_thinking() {
    let (root, hub, _client) = kit(&[("opus", "s1")], &[]);
    let thinking = r#"{"session":{"active":true,"thinking":true,"thinkingAt":60000}}"#;
    hub.ctl
        .lock()
        .unwrap()
        .get_bodies
        .insert("s1".into(), thinking.into());
    let _env = lock_env(&[
        ("SEAT_TMUX", OsString::from(fake_tmux())),
        (
            "SEAT_FAKE_STATE",
            OsString::from(root.join("tmux.state").display().to_string()),
        ),
        ("HAPI_API_URL", OsString::from(hub.config().base)),
        ("CLI_API_TOKEN", OsString::from("test-token")),
    ]);
    // The older item: posted in an earlier turn, its file old, still
    // queued. The younger one arrives mid-turn and stays fresh.
    let old_key = old_posted_item(&root, "opus", "s1");
    send(&root, "opus", "the younger one");
    let young_key = only_key(&root, "opus");
    mark(&hub, &old_key, "queued");
    mark(&hub, &young_key, "queued");
    let dir = seat::seat_dir(&root, "opus");

    // Pass one: the older item is worked (no page), the younger is
    // posted.
    one_pass_scan(&root);
    let item = dstate::load_state(&dir)
        .items
        .get(&young_key)
        .unwrap()
        .clone();
    assert_eq!(item.phase, dstate::Phase::Posted);

    // Pass two: the session is on the turn, so both in-flight items
    // are stored `working`, younger mail included.
    one_pass_scan(&root);
    for key in [&old_key, &young_key] {
        let item = dstate::load_state(&dir).items.get(key).unwrap().clone();
        assert_eq!(item.phase, dstate::Phase::Working, "{key}");
    }

    // The turn ends between pass three's session read and its poll:
    // the hub has already marked the older item invoked while the
    // session still reads thinking. The pass archives the older item
    // and leaves the younger one stored `working` — the stale fact.
    mark(&hub, &old_key, "invoked");
    one_pass_scan(&root);
    let state = dstate::load_state(&dir);
    assert_eq!(
        state.items.get(&old_key).unwrap().phase,
        dstate::Phase::Done
    );
    let item = state.items.get(&young_key).unwrap().clone();
    assert_eq!(
        item.phase,
        dstate::Phase::Working,
        "the stale fact is stored"
    );
    assert_eq!(n_files(&root, "opus", "archive"), 1);

    // The session goes idle. The next pass owes nothing old, but the
    // stored `working` item is re-read and returned to `posted`.
    hub.ctl
        .lock()
        .unwrap()
        .get_bodies
        .insert("s1".into(), QUIET.into());
    one_pass_scan(&root);
    let item = dstate::load_state(&dir)
        .items
        .get(&young_key)
        .unwrap()
        .clone();
    assert_eq!(
        item.phase,
        dstate::Phase::Posted,
        "the stale working phase is gone on the next pass"
    );
    assert_eq!(item.working_at, None);
    assert_eq!(
        n_files(&root, "opus", "draining"),
        1,
        "the younger item is still in flight"
    );
    assert_eq!(
        n_posts(&hub.journal()),
        1,
        "the younger item was posted exactly once"
    );
    let log = log_text(&root);
    assert!(
        !log.contains("cause=undelivered"),
        "no page before the item's own threshold: {log}"
    );
}

/// The heartbeat: every `--once` pass writes
/// `<root>/dispatch-heartbeat` — one rfc3339 timestamp and a
/// newline — even on a board whose every seat is pull (no workers
/// spawned at all), leaves no temp file behind, and stays at mode
/// 0600. The mail watchdog's liveness fact is written by the loop
/// itself, not by any worker.
#[test]
fn a_pass_writes_the_heartbeat_on_a_pull_board() {
    let root = crate::testutil::temp_board("dispatch-heartbeat");
    // A registered seat with no binding and no webhook.url: pull.
    verbs::cmd_register(&root, "parked", "sb", None, None, Vec::new(), None, None).unwrap();
    let beat = root.join("dispatch-heartbeat");
    assert!(!beat.exists(), "nothing before the first pass");
    let stop = Arc::new(AtomicBool::new(false));
    dispatch::run(
        &root,
        true,
        &stop,
        Waits {
            first: Duration::from_millis(5),
            max: Duration::from_millis(5),
        },
    )
    .unwrap();
    let raw = std::fs::read_to_string(&beat).unwrap();
    let stamp = raw.strip_suffix('\n').unwrap_or(raw.as_str());
    assert!(
        chrono::DateTime::parse_from_rfc3339(stamp).is_ok(),
        "an rfc3339 timestamp: {raw:?}"
    );
    assert_eq!(raw.matches('\n').count(), 1, "exactly one newline: {raw:?}");
    use std::os::unix::fs::PermissionsExt;
    let mode = std::fs::metadata(&beat).unwrap().permissions().mode();
    assert_eq!(mode & 0o777, 0o600);
    let leftovers: Vec<_> = std::fs::read_dir(&root)
        .unwrap()
        .filter_map(|e| e.ok())
        .filter(|e| e.file_name().to_string_lossy().contains(".tmp"))
        .collect();
    assert!(leftovers.is_empty(), "no temp left: {leftovers:?}");
}

/// The one `failure` rest a broken `dispatch.json` must log. Pinned
/// here, not read from the pass, so a wording change fails the check.
const DISPATCH_JSON_UNPARSED: &str =
    "dispatch.json does not parse; mail stays in the inbox until the file is repaired or removed";

/// The one `failure` rest when `dispatch.json` is present but cannot
/// be read. Pinned here, not read from the pass.
const DISPATCH_JSON_UNREADABLE: &str =
    "dispatch.json cannot be read; mail stays in the inbox until the file is repaired or removed";

fn failure_lines(log: &str) -> Vec<&str> {
    log.lines().filter(|l| l.contains(" failure ")).collect()
}

fn alarm_lines(log: &str) -> Vec<&str> {
    log.lines().filter(|l| l.contains(" alarm ")).collect()
}

/// A present `dispatch.json` that does not parse blocks the pass: the
/// bytes stay `{`, the direct stays out of `archive/`, the hub journal
/// has no `POST-MSG`, one `failure` line carries the rest, and
/// `dispatch-alarms.json` holds `dispatch-state` for the seat.
#[test]
fn a_dispatch_json_that_does_not_parse_blocks_the_pass_and_keeps_the_mail() {
    let (root, hub, mut client) = kit(&[("opus", "s1")], &["s1"]);
    send(&root, "opus", "do not archive me");
    mark(&hub, &only_key(&root, "opus"), "invoked");
    let path = seat::seat_dir(&root, "opus").join("dispatch.json");
    std::fs::write(&path, "{").unwrap();
    assert_eq!(
        dispatch::pass_seat(&root, "opus", &mut client).unwrap(),
        Pass::Blocked
    );
    assert_eq!(std::fs::read_to_string(&path).unwrap(), "{");
    assert_eq!(n_files(&root, "opus", "archive"), 0, "nothing archived");
    assert_eq!(
        n_files(&root, "opus", "inbox") + n_files(&root, "opus", "draining"),
        1,
        "the mail stays in inbox/ or draining/"
    );
    assert!(
        !hub.journal().iter().any(|l| l.starts_with("POST-MSG")),
        "{:?}",
        hub.journal()
    );
    let log = log_text(&root);
    let failures = failure_lines(&log);
    assert_eq!(failures.len(), 1, "{log}");
    assert!(failures[0].contains(DISPATCH_JSON_UNPARSED), "{log}");
    let alarms = std::fs::read_to_string(root.join("dispatch-alarms.json")).unwrap();
    assert!(alarms.contains("dispatch-state:opus"), "{alarms}");
}

/// The next pass over the same broken file logs `failure` again. The
/// alarm latches once, so the log has one `alarm` line.
#[test]
fn a_second_pass_over_the_broken_file_logs_again_and_alarms_once() {
    let (root, hub, mut client) = kit(&[("opus", "s1")], &["s1"]);
    send(&root, "opus", "still broken");
    mark(&hub, &only_key(&root, "opus"), "invoked");
    let path = seat::seat_dir(&root, "opus").join("dispatch.json");
    std::fs::write(&path, "{").unwrap();
    assert_eq!(
        dispatch::pass_seat(&root, "opus", &mut client).unwrap(),
        Pass::Blocked
    );
    assert_eq!(
        dispatch::pass_seat(&root, "opus", &mut client).unwrap(),
        Pass::Blocked
    );
    assert_eq!(std::fs::read_to_string(&path).unwrap(), "{");
    let log = log_text(&root);
    assert_eq!(failure_lines(&log).len(), 2, "{log}");
    assert_eq!(alarm_lines(&log).len(), 1, "{log}");
    assert!(
        failure_lines(&log)
            .iter()
            .all(|l| l.contains(DISPATCH_JSON_UNPARSED)),
        "{log}"
    );
    assert_eq!(log.matches("cause=dispatch-state").count(), 1, "{log}");
}

/// Removing the broken file clears `dispatch-state`. The next pass is
/// the fresh-seat delivery: `Pass::Delivered`, the invoked direct
/// archived, one `POST-MSG`.
#[test]
fn a_repaired_dispatch_json_clears_the_alarm_and_delivers() {
    let (root, hub, mut client) = kit(&[("opus", "s1")], &["s1"]);
    send(&root, "opus", "deliver after repair");
    let key = only_key(&root, "opus");
    mark(&hub, &key, "invoked");
    let path = seat::seat_dir(&root, "opus").join("dispatch.json");
    std::fs::write(&path, "{").unwrap();
    assert_eq!(
        dispatch::pass_seat(&root, "opus", &mut client).unwrap(),
        Pass::Blocked
    );
    std::fs::remove_file(&path).unwrap();
    assert_eq!(
        dispatch::pass_seat(&root, "opus", &mut client).unwrap(),
        Pass::Delivered
    );
    let alarms = std::fs::read_to_string(root.join("dispatch-alarms.json")).unwrap_or_default();
    assert!(
        !alarms.contains("dispatch-state:opus"),
        "alarm cause is gone: {alarms}"
    );
    assert_eq!(n_files(&root, "opus", "archive"), 1);
    assert_eq!(n_files(&root, "opus", "inbox"), 0);
    assert_eq!(n_files(&root, "opus", "draining"), 0);
    assert_eq!(n_posts(&hub.journal()), 1);
    let log = log_text(&root);
    assert!(log.contains("delivered seat=opus"), "{log}");
    assert!(log.contains(&format!("key={key}")), "{log}");
}

/// A missing `dispatch.json` stays a normal pass: the default state,
/// one invoked direct delivered and archived, no parse failure.
#[test]
fn a_missing_dispatch_json_is_a_normal_pass() {
    let (root, hub, mut client) = kit(&[("opus", "s1")], &["s1"]);
    let path = seat::seat_dir(&root, "opus").join("dispatch.json");
    assert!(!path.exists(), "a fresh seat has no dispatch.json");
    send(&root, "opus", "fresh seat");
    let key = only_key(&root, "opus");
    mark(&hub, &key, "invoked");
    assert_eq!(
        dispatch::pass_seat(&root, "opus", &mut client).unwrap(),
        Pass::Delivered
    );
    assert_eq!(n_files(&root, "opus", "archive"), 1);
    assert_eq!(n_files(&root, "opus", "inbox"), 0);
    assert_eq!(n_files(&root, "opus", "draining"), 0);
    assert_eq!(n_posts(&hub.journal()), 1);
    let log = log_text(&root);
    assert!(log.contains("delivered seat=opus"), "{log}");
    assert!(log.contains(&format!("key={key}")), "{log}");
    assert!(failure_lines(&log).is_empty(), "{log}");
    let alarms = std::fs::read_to_string(root.join("dispatch-alarms.json")).unwrap_or_default();
    assert!(!alarms.contains("dispatch-state"), "{alarms}");
}

/// A present `dispatch.json` that cannot be read (mode 000) blocks
/// the pass: the bytes stay, the direct stays out of `archive/`, the
/// hub journal has no `POST-MSG`, one `failure` line says the file
/// cannot be read, and `dispatch-alarms.json` holds `dispatch-state`
/// for the seat. Skipped when run as root — root reads mode 000, so
/// the read does not fail.
#[test]
fn an_unreadable_dispatch_json_blocks_the_pass_and_keeps_the_mail() {
    use std::os::unix::fs::PermissionsExt;
    if unsafe { libc::geteuid() } == 0 {
        eprintln!("skipped: root reads a mode 000 file");
        return;
    }
    let (root, hub, mut client) = kit(&[("opus", "s1")], &["s1"]);
    send(&root, "opus", "do not archive me");
    mark(&hub, &only_key(&root, "opus"), "invoked");
    let path = seat::seat_dir(&root, "opus").join("dispatch.json");
    // Valid state, so a pass that fell through to `load_state` would
    // deliver and archive the invoked direct.
    let body = "{}";
    std::fs::write(&path, body).unwrap();
    std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o000)).unwrap();
    let result = dispatch::pass_seat(&root, "opus", &mut client);
    let mode = std::fs::metadata(&path).unwrap().permissions().mode() & 0o777;
    std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o644)).unwrap();
    assert_eq!(result.unwrap(), Pass::Blocked);
    assert_eq!(mode, 0o000, "the pass must not replace the file");
    assert_eq!(std::fs::read_to_string(&path).unwrap(), body);
    assert_eq!(n_files(&root, "opus", "archive"), 0, "nothing archived");
    assert_eq!(
        n_files(&root, "opus", "inbox") + n_files(&root, "opus", "draining"),
        1,
        "the mail stays in inbox/ or draining/"
    );
    assert!(
        !hub.journal().iter().any(|l| l.starts_with("POST-MSG")),
        "{:?}",
        hub.journal()
    );
    let log = log_text(&root);
    let failures = failure_lines(&log);
    assert_eq!(failures.len(), 1, "{log}");
    assert!(failures[0].contains(DISPATCH_JSON_UNREADABLE), "{log}");
    let alarms = std::fs::read_to_string(root.join("dispatch-alarms.json")).unwrap();
    assert!(alarms.contains("dispatch-state:opus"), "{alarms}");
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

/// One good file and one mode-000 file whose item is already `Staged`.
/// The hub reports both keys invoked. The good file is archived; the
/// stuck key is not posted, not logged `delivered`, and stays
/// `Staged`. Set that item to `Posted` and report it absent: still not
/// posted, and the phase stays `Posted`. On main the mode-000 file is
/// quarantined and its key is dropped.
#[test]
fn stuck_inflight_key_is_kept_unposted_and_not_marked_done() {
    use std::os::unix::fs::PermissionsExt;
    if skip_mode_000() {
        return;
    }
    let (root, hub, mut client) = kit(&[("opus", "s1")], &["s1"]);
    send(&root, "opus", "good mail");
    let good_key = only_key(&root, "opus");
    let dir = seat::seat_dir(&root, "opus");
    let stuck_name = format!("{}-stuck00a.msg", msg::now_ts());
    let draining = dir.join("draining");
    std::fs::create_dir_all(&draining).unwrap();
    let stuck_path = draining.join(&stuck_name);
    std::fs::write(&stuck_path, b"unreadable").unwrap();
    std::fs::set_permissions(&stuck_path, std::fs::Permissions::from_mode(0o000)).unwrap();
    let stuck_key = dstate::direct_key("opus", &stuck_name);
    let mut state = dstate::DispatchState {
        session: Some("s1".into()),
        ..Default::default()
    };
    state.items.insert(
        stuck_key.clone(),
        dstate::ItemState {
            phase: dstate::Phase::Staged,
            accepted_at: None,
            working_at: None,
        },
    );
    dstate::store_state(&dir, &state).unwrap();
    mark(&hub, &good_key, "invoked");
    mark(&hub, &stuck_key, "invoked");

    assert_eq!(
        dispatch::pass_seat(&root, "opus", &mut client).unwrap(),
        Pass::Waiting
    );
    assert_eq!(n_files(&root, "opus", "archive"), 1);
    assert_eq!(n_files(&root, "opus", "draining"), 1);
    assert!(stuck_path.exists(), "the stuck file stays in draining/");
    assert!(!drain::leased(&stuck_path), "a stuck file is not leased");
    assert_eq!(n_files(&root, "opus", "quarantine"), 0);
    let journal = hub.journal();
    assert!(
        journal
            .iter()
            .any(|l| l.contains(&format!("POST-MSG s1 {good_key}"))),
        "{journal:?}"
    );
    assert!(
        !journal.iter().any(|l| l.contains(&stuck_key)),
        "the stuck key is not posted: {journal:?}"
    );
    let log = log_text(&root);
    assert_eq!(log.matches("stuck seat=opus").count(), 1, "{log}");
    assert!(
        log.contains(&format!("stuck seat=opus file={stuck_name}")),
        "{log}"
    );
    assert!(
        log.lines()
            .any(|l| l.contains("delivered seat=opus") && l.contains(&good_key)),
        "{log}"
    );
    assert!(
        !log.lines()
            .any(|l| l.contains("delivered seat=opus") && l.contains(&stuck_key)),
        "the stuck key is not logged delivered: {log}"
    );
    let state = dstate::load_state(&dir);
    assert_eq!(state.items[&stuck_key].phase, dstate::Phase::Staged);
    assert_eq!(state.items[&good_key].phase, dstate::Phase::Done);

    // Absent, already Posted: still not posted, phase stays Posted.
    let mut state = dstate::load_state(&dir);
    state.items.get_mut(&stuck_key).unwrap().phase = dstate::Phase::Posted;
    dstate::store_state(&dir, &state).unwrap();
    hub.ctl.lock().unwrap().marks.remove(&stuck_key);
    let posts = n_posts(&hub.journal());
    assert_eq!(
        dispatch::pass_seat(&root, "opus", &mut client).unwrap(),
        Pass::Waiting
    );
    assert_eq!(n_posts(&hub.journal()), posts, "still not posted");
    assert!(
        !hub.journal().iter().any(|l| l.contains(&stuck_key)),
        "{:?}",
        hub.journal()
    );
    assert_eq!(
        dstate::load_state(&dir).items[&stuck_key].phase,
        dstate::Phase::Posted
    );
    assert!(stuck_path.exists(), "still in draining/");
    assert_eq!(n_files(&root, "opus", "quarantine"), 0);
}

/// An old mode-000 file already `Posted` (file-name `ts` before the
/// undelivered cutoff), on an active session, and the hub reports that
/// key invoked: the stuck line is logged, the file is renamed into
/// `archive/` without being read, and the key is `Done`. The same with
/// the item already `Working` and the session reporting `thinking:
/// true`, so `undelivered_hapi` leaves the phase `Working` until
/// `commit_invoked`. On main the mode-000 file is quarantined and its
/// key is dropped.
#[test]
fn invoked_posted_or_working_stuck_file_is_renamed_to_archive_and_marked_done() {
    use std::os::unix::fs::PermissionsExt;
    if skip_mode_000() {
        return;
    }
    let (root, hub, mut client) = kit(&[("opus", "s1")], &["s1"]);
    let dir = seat::seat_dir(&root, "opus");
    let plant = |name: &str, phase: dstate::Phase| {
        let draining = dir.join("draining");
        std::fs::create_dir_all(&draining).unwrap();
        let path = draining.join(name);
        std::fs::write(&path, b"unreadable").unwrap();
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o000)).unwrap();
        let key = dstate::direct_key("opus", name);
        let mut state = dstate::DispatchState {
            session: Some("s1".into()),
            ..Default::default()
        };
        state.items.insert(
            key.clone(),
            dstate::ItemState {
                phase,
                accepted_at: Some(seat::now_ts()),
                working_at: None,
            },
        );
        dstate::store_state(&dir, &state).unwrap();
        key
    };
    let posted = "20260101T000000.000000-deadbeef.msg";
    let key = plant(posted, dstate::Phase::Posted);
    mark(&hub, &key, "invoked");
    assert_eq!(
        dispatch::pass_seat(&root, "opus", &mut client).unwrap(),
        Pass::Delivered
    );
    let log = log_text(&root);
    assert!(
        log.contains(&format!("stuck seat=opus file={posted}")),
        "{log}"
    );
    assert!(!log.contains("cause=undelivered"), "{log}");
    assert!(!dir.join("draining").join(posted).exists());
    assert!(dir.join("archive").join(posted).exists());
    assert_eq!(n_files(&root, "opus", "quarantine"), 0);
    assert_eq!(
        dstate::load_state(&dir).items[&key].phase,
        dstate::Phase::Done
    );
    assert!(
        !hub.journal().iter().any(|l| l.starts_with("POST-MSG")),
        "archived without a post: {:?}",
        hub.journal()
    );

    // Already Working, and the session is thinking, so the phase stays
    // Working until commit_invoked archives the unread file.
    hub.ctl.lock().unwrap().get_bodies.insert(
        "s1".into(),
        r#"{"session":{"active":true,"thinking":true,"thinkingAt":60000}}"#.into(),
    );
    let working = "20260101T000000.000000-cafebabe.msg";
    let key = plant(working, dstate::Phase::Working);
    mark(&hub, &key, "invoked");
    let posts = n_posts(&hub.journal());
    assert_eq!(
        dispatch::pass_seat(&root, "opus", &mut client).unwrap(),
        Pass::Delivered
    );
    let log = log_text(&root);
    assert!(
        log.contains(&format!("stuck seat=opus file={working}")),
        "{log}"
    );
    assert_eq!(log.matches("cause=undelivered").count(), 0, "{log}");
    assert!(!dir.join("draining").join(working).exists());
    assert!(dir.join("archive").join(working).exists());
    assert!(dir.join("archive").join(posted).exists());
    assert_eq!(n_files(&root, "opus", "quarantine"), 0);
    assert_eq!(n_files(&root, "opus", "draining"), 0);
    assert_eq!(
        dstate::load_state(&dir).items[&key].phase,
        dstate::Phase::Done
    );
    assert_eq!(n_posts(&hub.journal()), posts, "still not posted");
}

/// `dispatch.log` lines whose kind is `stuck` or `unstuck`, in order.
/// The kind is the second word: `unstuck` contains the substring
/// `stuck`, so a substring count cannot separate them.
fn stuck_log_kinds(root: &Path) -> Vec<String> {
    log_text(root)
        .lines()
        .filter_map(|line| {
            let mut parts = line.split_whitespace();
            let _ts = parts.next()?;
            let kind = parts.next()?;
            matches!(kind, "stuck" | "unstuck").then(|| kind.to_string())
        })
        .collect()
}

/// One mode-000 `.msg` in `draining/`, named with a fresh timestamp so
/// the undelivered alarm does not also fire. No in-flight key is
/// inserted: the pass stays Idle.
fn plant_mode_000(dir: &Path, name: &str) -> std::path::PathBuf {
    use std::os::unix::fs::PermissionsExt;
    let draining = dir.join("draining");
    std::fs::create_dir_all(&draining).unwrap();
    let path = draining.join(name);
    std::fs::write(&path, b"unreadable").unwrap();
    std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o000)).unwrap();
    path
}

/// One mode-000 file and no in-flight key, on an active bound seat.
/// Five passes, each a fresh `pass_seat` (the scan starts a worker,
/// the worker exits Idle, the next scan loads `dispatch.json`). The
/// log holds one `stuck` line. On the base each pass logs it: five.
#[test]
fn a_stuck_file_on_an_idle_seat_is_logged_once_across_passes() {
    if skip_mode_000() {
        return;
    }
    let (root, _hub, mut client) = kit(&[("opus", "s1")], &["s1"]);
    let dir = seat::seat_dir(&root, "opus");
    let name = format!("{}-stuck00a.msg", msg::now_ts());
    let stuck_path = plant_mode_000(&dir, &name);

    let mut remembered: Option<dstate::StuckLogged> = None;
    for n in 1..=5 {
        assert_eq!(
            dispatch::pass_seat(&root, "opus", &mut client).unwrap(),
            Pass::Idle,
            "pass {n}"
        );
        // The scan's next worker loads dispatch.json. It does not keep
        // the previous pass's memory.
        let reloaded = dstate::load_state(&dir);
        let pair = reloaded
            .stuck_logged
            .iter()
            .next()
            .cloned()
            .unwrap_or_else(|| panic!("pass {n} did not leave the pair on disk"));
        assert_eq!(pair.file, name, "pass {n}");
        assert!(pair.error.contains("io error:"), "pass {n}: {}", pair.error);
        match &remembered {
            None => remembered = Some(pair),
            Some(first) => assert_eq!(&pair, first, "pass {n} rewrote the pair"),
        }
    }
    assert!(stuck_path.exists(), "the file stays in draining/");
    assert_eq!(n_files(&root, "opus", "draining"), 1);
    assert_eq!(
        stuck_log_kinds(&root),
        vec!["stuck".to_string()],
        "one stuck line across five passes: {}",
        log_text(&root)
    );
    assert_eq!(
        log_text(&root).lines().count(),
        1,
        "the idle passes log nothing else: {}",
        log_text(&root)
    );
}

/// Stuck for two passes, then made readable and delivered, then a new
/// unreadable file. The stuck and unstuck lines are one `stuck`, one
/// `unstuck`, one `stuck`. The delivering pass also writes `delivered`;
/// that line is not one of the three. On the base there is no `unstuck`
/// line and the second pass logs `stuck` again.
#[test]
fn a_stuck_file_that_recovers_logs_unstuck_and_a_second_failure_logs_again() {
    use std::os::unix::fs::PermissionsExt;
    if skip_mode_000() {
        return;
    }
    let (root, hub, mut client) = kit(&[("opus", "s1")], &["s1"]);
    send(&root, "opus", "will stick");
    let dir = seat::seat_dir(&root, "opus");
    let inbox = msg::list_msg_dir(&dir.join("inbox")).unwrap();
    assert_eq!(inbox.len(), 1);
    let name = inbox[0].file_name().unwrap().to_str().unwrap().to_string();
    let key = dstate::direct_key("opus", &name);
    let draining = dir.join("draining");
    std::fs::create_dir_all(&draining).unwrap();
    let stuck_path = draining.join(&name);
    std::fs::rename(&inbox[0], &stuck_path).unwrap();
    std::fs::set_permissions(&stuck_path, std::fs::Permissions::from_mode(0o000)).unwrap();

    for n in 1..=2 {
        assert_eq!(
            dispatch::pass_seat(&root, "opus", &mut client).unwrap(),
            Pass::Idle,
            "stuck pass {n}"
        );
    }
    assert_eq!(stuck_log_kinds(&root), vec!["stuck".to_string()]);

    std::fs::set_permissions(&stuck_path, std::fs::Permissions::from_mode(0o600)).unwrap();
    mark(&hub, &key, "invoked");
    assert_eq!(
        dispatch::pass_seat(&root, "opus", &mut client).unwrap(),
        Pass::Delivered,
        "the recovered file is delivered"
    );
    assert!(dir.join("archive").join(&name).exists(), "archived");
    assert!(
        dstate::load_state(&dir).stuck_logged.is_empty(),
        "the cleared pair is dropped on disk"
    );

    let again = format!("{}-stuck00b.msg", msg::now_ts());
    plant_mode_000(&dir, &again);
    assert_eq!(
        dispatch::pass_seat(&root, "opus", &mut client).unwrap(),
        Pass::Idle
    );

    let log = log_text(&root);
    assert_eq!(
        stuck_log_kinds(&root),
        vec![
            "stuck".to_string(),
            "unstuck".to_string(),
            "stuck".to_string()
        ],
        "{log}"
    );
    let kinds: Vec<&str> = log
        .lines()
        .filter(|line| {
            let kind = line.split_whitespace().nth(1);
            matches!(kind, Some("stuck") | Some("unstuck"))
        })
        .collect();
    assert!(
        kinds[0].contains(&format!("file={name}"))
            && kinds[0].split_whitespace().nth(1) == Some("stuck"),
        "{log}"
    );
    assert!(
        kinds[1].contains(&format!("file={name}"))
            && kinds[1].split_whitespace().nth(1) == Some("unstuck"),
        "{log}"
    );
    assert!(
        kinds[2].contains(&format!("file={again}"))
            && kinds[2].split_whitespace().nth(1) == Some("stuck"),
        "{log}"
    );
    assert_eq!(
        log.lines()
            .filter(|line| line.split_whitespace().nth(1) == Some("delivered"))
            .count(),
        1,
        "the delivering pass also writes delivered: {log}"
    );
}

/// A `dispatch.json` written before `stuck_logged` existed parses, and
/// the missing field is an empty set: the first stuck pass logs once
/// and the second does not. A parse-only check already passes on the
/// base; the second pass is what fails there (it logs `stuck` again).
#[test]
fn an_old_dispatch_json_without_the_new_field_still_loads() {
    if skip_mode_000() {
        return;
    }
    let (root, _hub, mut client) = kit(&[("opus", "s1")], &["s1"]);
    let dir = seat::seat_dir(&root, "opus");
    let path = dir.join("dispatch.json");
    let old = "{\n  \"items\": {}\n}\n";
    std::fs::write(&path, old).unwrap();
    assert!(
        !old.contains("stuck_logged"),
        "the fixture must omit the field"
    );
    let parsed: dstate::DispatchState = serde_json::from_str(old).unwrap();
    assert!(
        parsed.stuck_logged.is_empty(),
        "an absent field is an empty set"
    );
    assert_eq!(
        std::fs::read_to_string(&path).unwrap(),
        old,
        "the pass has not rewritten the file yet"
    );

    let name = format!("{}-stuck00c.msg", msg::now_ts());
    plant_mode_000(&dir, &name);
    assert_eq!(
        dispatch::pass_seat(&root, "opus", &mut client).unwrap(),
        Pass::Idle,
        "the old file parses; a parse failure would be Blocked"
    );
    assert_eq!(
        dispatch::pass_seat(&root, "opus", &mut client).unwrap(),
        Pass::Idle
    );
    let log = log_text(&root);
    assert!(
        !log.contains("does not parse"),
        "the old file parsed: {log}"
    );
    assert_eq!(
        stuck_log_kinds(&root),
        vec!["stuck".to_string()],
        "empty set, then remembered: {log}"
    );
    let reloaded = dstate::load_state(&dir);
    assert_eq!(reloaded.stuck_logged.len(), 1);
    assert_eq!(reloaded.stuck_logged.iter().next().unwrap().file, name);
}
