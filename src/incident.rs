//! One mail per incident. When the machine chokes, ten alarms come in
//! three minutes and say one thing. The first is mailed at once and
//! opens an incident; those that follow are held, and go in one mail
//! when `QUIET_MIN` minutes brought no new one, or every `NEWS_MIN`
//! while they keep coming. An alarm that stays alone is one mail.
//!
//! The dispatcher's alarms come from `alarm::fire`, every other one
//! through `seat alarm TEXT`. Every process reports under one lock, and
//! the dispatcher's scan calls [`settle`] to send what is due.
use crate::dstate::log_line;
use crate::error::Result;
use crate::{alarm, seat};
use chrono::{DateTime, TimeDelta, Utc};
use serde::{Deserialize, Serialize};
use std::collections::BTreeSet;
use std::path::Path;
use std::time::Duration;

/// Minutes without a new alarm that end an incident.
const QUIET_MIN: i64 = 10;
/// Minutes an alarm is held at most while the incident goes on.
const NEWS_MIN: i64 = 15;
/// What a held alarm keeps of its first line.
const LINE_MAX: usize = 200;
/// How far the clock may step back inside an incident.
const CLOCK_SLIP_MIN: i64 = 2;
/// How long a report waits for another one before it mails by itself.
const LOCK_WAIT: Duration = Duration::from_secs(10);
const STATE_FILE: &str = "alarm-incident.json";

#[derive(Debug, Serialize, Deserialize)]
struct Incident {
    /// When the last mail of this incident went out.
    mailed: DateTime<Utc>,
    /// When the held alarms are told though more keep coming.
    news: DateTime<Utc>,
    /// When the last alarm came.
    last: DateTime<Utc>,
    /// A mail said that the alarms go on, so one must say that they ended.
    goes_on: bool,
    /// The dispatcher's causes among them, as `alarm` latches them.
    causes: BTreeSet<String>,
    /// The alarms no mail has told yet, in order.
    held: Vec<(DateTime<Utc>, String)>,
}

fn minutes(n: i64) -> TimeDelta {
    TimeDelta::try_minutes(n).unwrap_or_default()
}

fn clock(at: DateTime<Utc>) -> String {
    at.with_timezone(&chrono::Local)
        .format("%-I:%M %p")
        .to_string()
}

/// The open incident. A file whose words make no sense is none. One that
/// could not be read is an error: it may hold alarms nobody was told.
fn load(root: &Path) -> Result<Option<Incident>> {
    match std::fs::read(root.join(STATE_FILE)) {
        Ok(bytes) => Ok(serde_json::from_slice(&bytes).ok()),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(e) => Err(e.into()),
    }
}

#[cfg(test)]
pub(crate) fn held(root: &Path) -> Vec<String> {
    let held = load(root).unwrap().map_or(Vec::new(), |open| open.held);
    held.into_iter().map(|(_, line)| line).collect()
}

fn store(root: &Path, incident: &Incident) -> Result<()> {
    seat::atomic_write_json(&root.join(STATE_FILE), serde_json::to_string(incident)?)
}

/// An alarm's first line, cut: a held one is this, the log has it too.
fn first_line(text: &str) -> String {
    let line = text.lines().next().unwrap_or_default();
    line.chars().take(LINE_MAX).collect()
}

/// Mail the alarm seat; an absent or empty `alarm-seat` mails nobody.
fn mail(root: &Path, body: &str) -> Result<()> {
    if let Some(to) = alarm::alarm_seat(root)? {
        crate::verbs::send(root, Some(alarm::SEAT), &to, body, None)?;
    }
    Ok(())
}

/// `seat alarm TEXT`: what watches the machine reports here instead of
/// mailing. It goes out as `sb-watch`, so a seat's own session is refused.
pub fn cmd_alarm(root: &Path, text: &str, session: Option<&str>) -> Result<()> {
    crate::board::ensure_board(root)?;
    crate::identity::resolve_for_send(root, Some(alarm::SEAT), session)?;
    log_line(root, "alarm", "board", &first_line(text));
    report(root, text, None)
}

/// Take one alarm in. `cause` is the dispatcher's own latch key. The
/// caller has logged it. Where the incident cannot be had, for a lock, a
/// full disk or a failed read, the alarm is mailed by itself, and what
/// the file holds stays as it is.
pub(crate) fn report(root: &Path, text: &str, cause: Option<String>) -> Result<()> {
    // The time is read under the lock, so alarms of one moment are in order.
    let taken = match seat::Flock::incident(root, Some(LOCK_WAIT)) {
        Ok(Some(_lock)) => report_locked(root, text, cause, Utc::now()),
        Ok(None) => Ok(false),
        Err(e) => Err(e),
    };
    match taken {
        Ok(true) => return Ok(()),
        Ok(false) => {}
        Err(e) => log_line(root, "failure", "board", &format!("incident: {e}")),
    }
    mail(root, text)
}

/// Whether the incident has the alarm: held, or mailed as its first.
fn report_locked(
    root: &Path,
    text: &str,
    cause: Option<String>,
    now: DateTime<Utc>,
) -> Result<bool> {
    if alarm::alarm_seat(root)?.is_none() {
        return Ok(true); // the log line is the whole alarm
    }
    settle_locked(root, now)?;
    if let Some(mut open) = load(root)? {
        open.last = open.last.max(now);
        open.causes.extend(cause);
        open.held.push((now, first_line(text)));
        store(root, &open)?;
        return Ok(true);
    }
    // The mail goes first: a send that fails opens nothing, so the next
    // alarm is tried at once.
    if let Err(e) = mail(root, text) {
        log_line(root, "failure", "board", &format!("incident: {e}"));
        return Ok(false);
    }
    let opened = store(
        root,
        &Incident {
            mailed: now,
            news: now + minutes(NEWS_MIN),
            last: now,
            goes_on: false,
            causes: cause.into_iter().collect(),
            held: Vec::new(),
        },
    );
    if let Err(e) = opened {
        log_line(root, "failure", "board", &format!("incident: {e}"));
    }
    Ok(true)
}

/// Is there an incident to settle? One look for a file.
pub(crate) fn is_open(root: &Path) -> bool {
    root.join(STATE_FILE).exists()
}

/// Send what is due. The dispatcher calls it from a thread of its own,
/// for a mail may wait on a lock; the incident's, when another has it,
/// is left to the next scan.
pub(crate) fn settle(root: &Path) -> Result<()> {
    match seat::Flock::incident(root, None)? {
        Some(_lock) => settle_locked(root, Utc::now()),
        None => Ok(()),
    }
}

fn settle_locked(root: &Path, now: DateTime<Utc>) -> Result<()> {
    let Some(mut open) = load(root)? else {
        return Ok(());
    };
    // A clock set far back leaves a time to come: that one is over too.
    let over = now - open.last >= minutes(QUIET_MIN) || open.last - now > minutes(CLOCK_SLIP_MIN);
    let news = !open.held.is_empty() && now >= open.news;
    if !over && !news {
        return Ok(());
    }
    // Mail, then state: a process killed between the two mails twice. A
    // closing one that fails is not sent again, every alarm in it stands in
    // the log; news that fails is told with the next.
    if !open.held.is_empty() || open.goes_on {
        match mail(root, &summary(root, &open, over)) {
            Ok(()) => {
                open.mailed = now;
                open.goes_on = true;
                open.held.clear();
            }
            Err(e) => log_line(
                root,
                "alarm-post-failed",
                "board",
                &format!("incident error={e}"),
            ),
        }
    }
    if over {
        return Ok(std::fs::remove_file(root.join(STATE_FILE))?);
    }
    open.news = now + minutes(NEWS_MIN);
    store(root, &open)
}

/// The held alarms in one mail: equal ones once, with the time of the
/// first and their count, and which of the dispatcher's causes stand.
fn summary(root: &Path, open: &Incident, over: bool) -> String {
    let mut body = match over {
        true => format!("No new alarm since {}.", clock(open.last)),
        false => "The alarms go on.".to_string(),
    };
    if !open.held.is_empty() {
        body += &format!(
            " After my mail of {} came {} more:",
            clock(open.mailed),
            open.held.len()
        );
    }
    let mut told = BTreeSet::new();
    for (at, line) in &open.held {
        if told.insert(line) {
            let times = open.held.iter().filter(|(_, other)| other == line).count();
            body += &format!("\n- {}: {line}", clock(*at));
            if times > 1 {
                body += &format!(" ({times} times)");
            }
        }
    }
    if open.causes.is_empty() {
        return body;
    }
    body + &match alarm::standing(root) {
        None => "\nWhether the seats among them are well again could not be read.".to_string(),
        Some(now) => match now.intersection(&open.causes).cloned().collect::<Vec<_>>() {
            still if still.is_empty() => "\nThe seats among them are well again.".to_string(),
            still => format!("\nStill so: {}.", still.join(", ")),
        },
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{msg, testutil::temp_board, testutil::write_bindings, verbs};
    use std::path::PathBuf;

    fn board() -> PathBuf {
        let root = temp_board("incident");
        for name in [alarm::SEAT, "watcher"] {
            verbs::cmd_register(&root, name, None, Vec::new(), None, None).unwrap();
        }
        std::fs::write(root.join("alarm-seat"), "watcher\n").unwrap();
        root
    }

    fn mails(root: &Path) -> Vec<String> {
        msg::list_msg_dir(&seat::seat_dir(root, "watcher").join("inbox"))
            .unwrap()
            .iter()
            .map(|path| msg::read_msg(path).unwrap().1)
            .collect()
    }

    fn start() -> DateTime<Utc> {
        "2026-01-01T12:00:00Z".parse().unwrap()
    }

    #[test]
    fn a_squeeze_is_one_mail_and_one_that_closes_it() {
        let root = board();
        let at = |n| start() + minutes(n);
        report_locked(&root, "a.service failed\n    its journal", None, at(0)).unwrap();
        assert_eq!(mails(&root), ["a.service failed\n    its journal"]);
        report_locked(&root, "b.service failed\n    its journal", None, at(1)).unwrap();
        report_locked(&root, &"x".repeat(300), None, at(2)).unwrap();
        report_locked(&root, "b.service failed\n    another", None, at(3)).unwrap();
        settle_locked(&root, at(12)).unwrap();
        assert_eq!(mails(&root).len(), 1, "nine quiet minutes are not ten");
        settle_locked(&root, at(13)).unwrap();
        settle_locked(&root, at(14)).unwrap();
        assert_eq!(
            mails(&root)[1..],
            [format!(
                "No new alarm since {}. After my mail of {} came 3 more:\n\
                 - {}: b.service failed (2 times)\n- {}: {}",
                clock(at(3)),
                clock(at(0)),
                clock(at(1)),
                clock(at(2)),
                "x".repeat(LINE_MAX)
            )]
        );
        report_locked(&root, "c.service failed", None, at(15)).unwrap();
        assert_eq!(mails(&root)[2], "c.service failed", "the next incident");
    }

    #[test]
    fn an_alarm_that_stays_alone_is_one_mail() {
        let root = board();
        report_locked(&root, "one", None, start()).unwrap();
        settle_locked(&root, start() + minutes(10)).unwrap();
        assert!(!root.join(STATE_FILE).exists());
        // No scan ran: the next report ends the old incident itself.
        report_locked(&root, "two", None, start() + minutes(20)).unwrap();
        report_locked(&root, "three", None, start() + minutes(40)).unwrap();
        assert_eq!(mails(&root), ["one", "two", "three"]);
    }

    #[test]
    fn a_long_incident_tells_its_news_every_fifteen_minutes() {
        let root = board();
        let at = |n| start() + minutes(n);
        for n in 0..=20 {
            settle_locked(&root, at(n)).unwrap();
            report_locked(&root, &format!("alarm {n}"), None, at(n)).unwrap();
        }
        let now = mails(&root);
        assert_eq!(now.len(), 2, "{now:?}");
        assert!(now[1].starts_with("The alarms go on. "), "{}", now[1]);
        assert!(
            now[1].contains(&format!("came 14 more:\n- {}: alarm 1\n", clock(at(1)))),
            "{}",
            now[1]
        );
        settle_locked(&root, at(30)).unwrap();
        let last = mails(&root).pop().unwrap();
        assert!(last.contains("came 6 more:\n"), "{last}");
        assert!(last.contains(": alarm 15\n"), "{last}");
        assert!(!root.join(STATE_FILE).exists());
    }

    #[test]
    fn the_closing_mail_names_what_still_stands() {
        let root = board();
        alarm::fire(&root, Some("a"), alarm::NO_ANSWER, "silent").unwrap();
        alarm::fire(&root, Some("b"), alarm::NO_ANSWER, "silent").unwrap();
        alarm::clear(&root, Some("a"), alarm::NO_ANSWER).unwrap();
        settle_locked(&root, Utc::now() + minutes(11)).unwrap();
        let close = mails(&root).pop().unwrap();
        assert!(
            close.ends_with(": seat b: no-answer: silent\nStill so: no-answer:b."),
            "{close}"
        );
        alarm::fire(&root, Some("a"), alarm::NO_ANSWER, "silent").unwrap();
        alarm::fire(&root, Some("c"), alarm::NO_ANSWER, "silent").unwrap();
        for name in ["a", "c"] {
            alarm::clear(&root, Some(name), alarm::NO_ANSWER).unwrap();
        }
        settle_locked(&root, Utc::now() + minutes(11)).unwrap();
        let close = mails(&root).pop().unwrap();
        assert!(
            close.ends_with("The seats among them are well again."),
            "{close}"
        );
    }

    /// The news mail takes what is held, so nothing is at the end: the
    /// reader, whose last word was that it goes on, hears that it ended.
    #[test]
    fn an_incident_that_went_on_is_always_closed() {
        let root = board();
        let at = |n| start() + minutes(n);
        report_locked(&root, "one", None, at(0)).unwrap();
        report_locked(&root, "two", None, at(6)).unwrap();
        for n in 7..=30 {
            settle_locked(&root, at(n)).unwrap();
        }
        let now = mails(&root);
        assert_eq!(now.len(), 3, "{now:?}");
        assert!(now[1].starts_with("The alarms go on."), "{}", now[1]);
        assert_eq!(now[2], format!("No new alarm since {}.", clock(at(6))));
    }

    #[test]
    fn alarms_of_one_moment_are_one_incident() {
        let root = board();
        std::thread::scope(|scope| {
            for n in 0..12 {
                let root = &root;
                scope.spawn(move || cmd_alarm(root, &format!("alarm {n}"), None).unwrap());
                scope.spawn(move || settle(root).unwrap());
            }
        });
        assert_eq!(mails(&root).len(), 1);
        assert_eq!(held(&root).len(), 11);
        let log = std::fs::read_to_string(root.join("dispatch.log")).unwrap();
        assert_eq!(log.matches(" alarm seat=board alarm ").count(), 12, "{log}");
    }

    #[test]
    fn a_lock_that_hangs_holds_up_no_scan() {
        let root = board();
        cmd_alarm(&root, "one", None).unwrap();
        let _held = seat::Flock::incident(&root, None).unwrap().unwrap();
        settle(&root).unwrap();
        assert!(
            seat::Flock::incident(&root, Some(Duration::from_millis(30)))
                .unwrap()
                .is_none()
        );
    }

    #[test]
    fn a_later_mail_that_fails_is_logged_and_not_sent_again() {
        let root = board();
        let at = |n| start() + minutes(n);
        report_locked(&root, "one", None, at(0)).unwrap();
        report_locked(&root, "two", None, at(1)).unwrap();
        std::fs::write(root.join("alarm-seat"), "nobody\n").unwrap();
        settle_locked(&root, at(11)).unwrap();
        std::fs::write(root.join("alarm-seat"), "watcher\n").unwrap();
        settle_locked(&root, at(12)).unwrap();
        assert_eq!(mails(&root), ["one"]);
        let log = std::fs::read_to_string(root.join("dispatch.log")).unwrap();
        assert!(log.contains("alarm-post-failed"), "{log}");
    }

    /// Held alarms outlive a state that cannot be read or written: the new
    /// one is mailed by itself, and what was held is told later.
    #[test]
    fn a_state_that_fails_once_loses_nothing() {
        let root = board();
        for text in ["one", "two"] {
            cmd_alarm(&root, text, None).unwrap();
        }
        let file = root.join(STATE_FILE);
        let kept = std::fs::read(&file).unwrap();
        std::fs::remove_file(&file).unwrap();
        std::fs::create_dir(&file).unwrap(); // neither read nor replaced
        cmd_alarm(&root, "three", None).unwrap();
        assert_eq!(mails(&root), ["one", "three"]);
        std::fs::remove_dir(&file).unwrap();
        std::fs::write(&file, kept).unwrap();
        assert_eq!(held(&root), ["two"]);
    }

    #[test]
    fn a_lock_that_cannot_be_had_mails_the_alarm_by_itself() {
        let root = board();
        std::fs::create_dir(root.join("alarm-incident.lock")).unwrap();
        cmd_alarm(&root, "one", None).unwrap();
        cmd_alarm(&root, "two", None).unwrap();
        assert_eq!(mails(&root), ["one", "two"]);
    }

    #[test]
    fn news_that_fails_is_told_with_the_next() {
        let root = board();
        let at = |n| start() + minutes(n);
        for n in [0, 7, 14] {
            report_locked(&root, &format!("alarm {n}"), None, at(n)).unwrap();
        }
        std::fs::write(root.join("alarm-seat"), "nobody\n").unwrap();
        for n in 15..18 {
            settle_locked(&root, at(n)).unwrap();
        }
        let log = std::fs::read_to_string(root.join("dispatch.log")).unwrap();
        assert_eq!(
            log.matches("alarm-post-failed").count(),
            1,
            "one try: {log}"
        );
        std::fs::write(root.join("alarm-seat"), "watcher\n").unwrap();
        settle_locked(&root, at(24)).unwrap();
        let close = mails(&root).pop().unwrap();
        assert!(close.contains("came 2 more:\n"), "{close}");
    }

    /// A name that does not read is not "nobody": what is held stays, a
    /// closing mail that fails is logged, and who reports hears of it.
    #[test]
    fn an_alarm_seat_that_does_not_read_loses_no_alarm() {
        let root = board();
        let at = |n| start() + minutes(n);
        for n in [0, 7, 14] {
            report_locked(&root, &format!("alarm {n}"), None, at(n)).unwrap();
        }
        let file = root.join("alarm-seat");
        std::fs::remove_file(&file).unwrap();
        std::fs::create_dir(&file).unwrap();
        settle_locked(&root, at(15)).unwrap();
        assert_eq!(held(&root).len(), 2);
        settle_locked(&root, at(24)).unwrap();
        let log = std::fs::read_to_string(root.join("dispatch.log")).unwrap();
        assert_eq!(log.matches("alarm-post-failed").count(), 2, "{log}");
        assert!(cmd_alarm(&root, "told to nobody", None).is_err());
        assert_eq!(mails(&root), ["alarm 0"]);
    }

    #[test]
    fn causes_that_do_not_read_are_not_called_well() {
        let root = board();
        for name in ["a", "b"] {
            alarm::fire(&root, Some(name), alarm::NO_ANSWER, "silent").unwrap();
        }
        std::fs::write(root.join("dispatch-alarms.json"), "{").unwrap();
        settle_locked(&root, Utc::now() + minutes(11)).unwrap();
        let close = mails(&root).pop().unwrap();
        assert!(close.ends_with("could not be read."), "{close}");
    }

    /// A mail waits for the sender's own lock; the scan goes on meanwhile.
    #[test]
    fn a_mail_that_waits_holds_up_no_scan() {
        let root = board();
        report_locked(&root, "one", None, start()).unwrap();
        report_locked(&root, "two", None, start()).unwrap();
        let lock = std::fs::File::create(seat::meta_lock_path(&seat::seat_dir(&root, alarm::SEAT)));
        let lock = lock.unwrap();
        let fd = std::os::fd::AsRawFd::as_raw_fd(&lock);
        assert_eq!(unsafe { libc::flock(fd, libc::LOCK_EX) }, 0);
        let stop = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
        std::thread::scope(|scope| {
            let scan = scope
                .spawn(|| crate::dispatch::run(&root, false, &stop, crate::dispatch::PROD_WAITS));
            std::thread::sleep(Duration::from_millis(500));
            stop.store(true, std::sync::atomic::Ordering::SeqCst);
            scan.join().unwrap().unwrap();
        });
        drop(lock);
    }

    #[test]
    fn the_scan_closes_an_incident() {
        let root = board();
        report_locked(&root, "one", None, start()).unwrap();
        report_locked(&root, "two", None, start()).unwrap();
        let stop = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
        crate::dispatch::run(&root, true, &stop, crate::dispatch::PROD_WAITS).unwrap();
        assert_eq!(mails(&root).len(), 2);
    }

    #[test]
    fn no_alarm_seat_opens_nothing() {
        let root = board();
        std::fs::remove_file(root.join("alarm-seat")).unwrap();
        cmd_alarm(&root, "one", None).unwrap();
        std::fs::write(root.join("alarm-seat"), "watcher\n").unwrap();
        cmd_alarm(&root, "two", None).unwrap();
        assert_eq!(mails(&root), ["two"]);
    }

    #[test]
    fn a_broken_state_or_a_clock_set_back_mails_at_once() {
        let root = board();
        std::fs::write(root.join(STATE_FILE), "{").unwrap();
        report_locked(&root, "one", None, start()).unwrap();
        report_locked(&root, "two", None, start() - minutes(60)).unwrap();
        assert_eq!(mails(&root), ["one", "two"]);
    }

    #[test]
    fn a_first_mail_that_fails_opens_nothing() {
        let root = board();
        std::fs::write(root.join("alarm-seat"), "nobody\n").unwrap();
        assert!(cmd_alarm(&root, "one", None).is_err());
        assert!(!root.join(STATE_FILE).exists());
        std::fs::write(root.join("alarm-seat"), "watcher\n").unwrap();
        report_locked(&root, "two", None, start()).unwrap();
        assert_eq!(mails(&root), ["two"]);
    }

    #[test]
    fn a_seats_own_session_raises_no_alarm() {
        let root = board();
        write_bindings(&root, &[("watcher", "s1")]);
        assert!(cmd_alarm(&root, "one", Some("s1")).is_err());
        cmd_alarm(&root, "two", None).unwrap();
        assert_eq!(mails(&root), ["two"]);
    }
}
