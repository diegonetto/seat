//! The webhook adapter's Check cases: the signal bytes against a
//! committed fixture (fixed ts, nonce and key), the payload doorbell
//! ported from `test_grok_doorbell.py` (verification, carry-once,
//! failed-post-no-retry, suppression), the re-ring that stops once
//! the bot read, and the worker that steps aside when its seat
//! becomes hapi-bound. Nothing here touches the live board or panel:
//! every root is a throwaway and every POST targets the local
//! receiver.
use crate::dstate::load_state;
use crate::testutil::fakewebhook::FakeWebhook;
use crate::testutil::{lock_env, temp_board, temp_root, wait_for, write_bindings};
use crate::webhook::{self, RingOutcome, RingWaits, WebhookConfig};
use crate::{msg, seat, verbs};
use std::ffi::OsString;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::Duration;

const TS: &str = "2026-10-20T00:00:00Z";
const NONCE: &str = "00112233445566778899aabbccddeeff";
const KEY: &str = "bridge-secret";
const HOUR: Duration = Duration::from_secs(3600);
const MAIL_TS: &str = "20261015T204500.000000";

fn no_sleep(_: Duration) {}
fn hour_waits() -> RingWaits {
    RingWaits {
        first: HOUR,
        max: HOUR,
    }
}

fn fixture(name: &str) -> String {
    std::fs::read_to_string(format!("tests/fixtures/{name}"))
        .unwrap()
        .trim_end()
        .to_string()
}

/// The signal body and headers, byte for byte the committed fixture,
/// through a live POST.
#[test]
fn signal_body_and_headers_match_the_fixture() {
    let hook = FakeWebhook::start();
    let cfg = WebhookConfig::mem(hook.url(), KEY.into(), None, false, None);
    let body = webhook::signal_body("eng-grokbot", TS, NONCE);
    assert_eq!(body, fixture("webhook-signal.body"));
    webhook::post(&cfg, &body, 1, &no_sleep).unwrap();
    let (headers, sent) = hook.hits()[0].clone();
    assert_eq!(sent, fixture("webhook-signal.body"));
    for line in fixture("webhook-signal.headers").lines() {
        assert!(headers.contains(line), "missing {line} in {headers}");
    }
}

fn kotek_dir(root: &Path) -> PathBuf {
    seat::seat_dir(root, "kotek-grokbot")
}

/// Pin one signal POST whole — the complete body and the complete
/// header block the receiver records — comparing complete outputs,
/// not substrings. The only nondeterministic bytes are handled
/// explicitly: the UTC `ts` and the 32-lowercase-hex `nonce` are read
/// out of the captured body, validated for shape, and substituted
/// back so every other byte stays pinned; the signature is recomputed
/// over the exact captured body; the receiver's ephemeral `host:port`
/// comes from the hook itself.
fn pin_signal_post(hook: &FakeWebhook, hit: usize) {
    let (headers, body) = hook.hits()[hit].clone();
    let (ts, after_ts) = body
        .strip_prefix("{\"schema_version\":1,\"seat\":\"kotek-grokbot\",\"ts\":\"")
        .and_then(|r| r.split_once("\",\"nonce\":\""))
        .unwrap_or_else(|| panic!("signal body does not parse: {body}"));
    let (nonce, tail) = after_ts
        .split_once("\"}")
        .unwrap_or_else(|| panic!("signal body does not parse: {body}"));
    assert_eq!(tail, "", "bytes after the closing brace: {tail:?}");
    assert_eq!(ts.len(), 20, "second-resolution UTC ts: {ts}");
    chrono::DateTime::parse_from_rfc3339(ts).expect("RFC 3339 ts");
    assert_eq!(nonce.len(), 32, "16 bytes as 32 hex chars: {nonce}");
    assert!(
        nonce
            .bytes()
            .all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f')),
        "lowercase hex nonce: {nonce}"
    );
    assert_eq!(
        body,
        format!(
            "{{\"schema_version\":1,\"seat\":\"kotek-grokbot\",\"ts\":\"{ts}\",\"nonce\":\"{nonce}\"}}"
        ),
        "the complete body, byte for byte"
    );
    let sig = webhook::signature_hex(KEY, &body);
    let url = hook.url();
    let host = url.strip_prefix("http://").unwrap_or_default();
    assert_eq!(
        headers,
        format!(
            "accept-encoding: gzip\ncontent-length: {}\nuser-agent: ureq/3.4.2\naccept: */*\nhost: {host}\ncontent-type: application/json\nx-memo-signature: sha256={sig}\n",
            body.len()
        ),
        "the complete header block, line for line"
    );
}

/// Pin one payload POST whole — the complete body and the complete
/// header block the receiver records — the payload twin of
/// `pin_signal_post`, normalizing the same nondeterministic bytes: the
/// UTC `ts` and the 32-lowercase-hex `nonce` are read out of the
/// captured body, validated for shape, and substituted back so every
/// other byte stays pinned; the signature is recomputed over the exact
/// captured body; the receiver's ephemeral `host:port` comes from the
/// hook itself.
fn pin_payload_post(hook: &FakeWebhook, hit: usize, id: &str, text: &str) {
    let (headers, body) = hook.hits()[hit].clone();
    let quoted_text = serde_json::to_string(text).unwrap();
    let (ts, rest) = body
        .strip_prefix("{\"schema_version\":1,\"seat\":\"kotek-grokbot\",\"ts\":\"")
        .and_then(|r| r.split_once("\",\"nonce\":\""))
        .unwrap_or_else(|| panic!("payload body does not parse: {body}"));
    let tail = format!(
        "\",\"from\":\"inbox\",\"id\":\"{id}\",\"text\":{quoted_text},\"thread\":\"inbox\"}}"
    );
    let nonce = rest
        .strip_suffix(&tail)
        .unwrap_or_else(|| panic!("payload body does not parse: {body}"));
    assert_eq!(ts.len(), 20, "second-resolution UTC ts: {ts}");
    chrono::DateTime::parse_from_rfc3339(ts).expect("RFC 3339 ts");
    assert_eq!(nonce.len(), 32, "16 bytes as 32 hex chars: {nonce}");
    assert!(
        nonce
            .bytes()
            .all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f')),
        "lowercase hex nonce: {nonce}"
    );
    assert_eq!(
        body,
        format!(
            "{{\"schema_version\":1,\"seat\":\"kotek-grokbot\",\"ts\":\"{ts}\",\"nonce\":\"{nonce}\",\"from\":\"inbox\",\"id\":\"{id}\",\"text\":{quoted_text},\"thread\":\"inbox\"}}"
        ),
        "the complete body, byte for byte"
    );
    let sig = webhook::signature_hex(KEY, &body);
    let url = hook.url();
    let host = url.strip_prefix("http://").unwrap_or_default();
    assert_eq!(
        headers,
        format!(
            "accept-encoding: gzip\ncontent-length: {}\nuser-agent: ureq/3.4.2\naccept: */*\nhost: {host}\ncontent-type: application/json\nx-memo-signature: sha256={sig}\n",
            body.len()
        ),
        "the complete header block, line for line"
    );
}

/// Pin the complete persisted ring state — every byte of
/// `dispatch.json` after a pass — with its one nondeterministic field,
/// `next_at`, read out, parsed as rfc3339, and bounded by the pass's
/// own window (`before` through `after`, taken around the pass) shifted
/// by the backoff, then substituted back so every other byte stays
/// pinned.
fn pin_ring_state(
    dir: &Path,
    rung: &[String],
    backoff_ms: u64,
    before: chrono::DateTime<chrono::Utc>,
    after: chrono::DateTime<chrono::Utc>,
) {
    let delay = chrono::TimeDelta::from_std(Duration::from_millis(backoff_ms)).unwrap();
    let next = load_state(dir).ring.unwrap().next_at.unwrap();
    let at = chrono::DateTime::parse_from_rfc3339(&next)
        .unwrap()
        .with_timezone(&chrono::Utc);
    assert!(
        at >= before + delay && at <= after + delay,
        "next_at {next} is not {backoff_ms} ms out inside the pass's window"
    );
    let entries = rung.iter().map(|f| format!("\"{f}\"")).collect::<Vec<_>>();
    assert_eq!(
        std::fs::read_to_string(dir.join("dispatch.json")).unwrap(),
        format!(
            "{{\n  \"items\": {{}},\n  \"ring\": {{\n    \"rung\": [\n      {}\n    ],\n    \"next_at\": \"{next}\",\n    \"backoff_ms\": {backoff_ms},\n    \"failures\": 0\n  }}\n}}\n",
            entries.join(",\n      ")
        ),
        "the complete dispatch.json, byte for byte"
    );
}

/// Pin the complete `dispatch.log` — exactly this many lines — with
/// each line's one nondeterministic field, the rfc3339 stamp `log_line`
/// writes, read out, validated, and substituted back so every other
/// byte stays pinned. An absent log is the empty list.
fn pin_log(root: &Path, expected: &[&str]) {
    let raw = std::fs::read_to_string(root.join("dispatch.log")).unwrap_or_default();
    let lines: Vec<&str> = if raw.is_empty() {
        Vec::new()
    } else {
        assert!(
            raw.ends_with('\n'),
            "a log line without its newline: {raw:?}"
        );
        raw.strip_suffix('\n').unwrap().split('\n').collect()
    };
    assert_eq!(lines.len(), expected.len(), "the complete log: {raw:?}");
    for (line, rest) in lines.iter().zip(expected) {
        let (stamp, tail) = line
            .split_once(' ')
            .unwrap_or_else(|| panic!("a log line without its stamp: {line}"));
        chrono::DateTime::parse_from_rfc3339(stamp)
            .unwrap_or_else(|e| panic!("the stamp is not rfc3339 ({stamp}): {e}"));
        assert_eq!(tail, *rest, "the complete line minus its stamp");
    }
}

/// The signal ring `ring_once` sends in signal mode (no payload
/// marker): exactly one POST, its complete body and complete header
/// block pinned whole by `pin_signal_post`.
#[test]
fn signal_mode_ring_once_pins_the_whole_post() {
    let hook = FakeWebhook::start();
    let cfg = WebhookConfig::mem(hook.url(), KEY.into(), None, false, None);
    let root = temp_root("signal-pin");
    assert!(webhook::ring_once(&root, "kotek-grokbot", &cfg, &no_sleep).unwrap());
    assert_eq!(hook.hits().len(), 1);
    pin_signal_post(&hook, 0);
}

/// Payload mode's fallback ring — unverified other mail waits, so no
/// payload is due — sends the very same complete POST, pinned whole
/// by the same check: both signal sends are byte-identical.
#[test]
fn payload_fallback_ring_once_pins_the_whole_post() {
    let hook = FakeWebhook::start();
    let root = kotek_board(&hook.url());
    hq_mail(&root, "plain note", "aaaa1111", "other", false);
    assert!(
        webhook::ring_once(&root, "kotek-grokbot", &payload_cfg(&hook.url()), &no_sleep).unwrap()
    );
    assert_eq!(hook.hits().len(), 1);
    pin_signal_post(&hook, 0);
}

/// kotek's board: the payload seat plus the `inbox` and `other` seats
/// (`test_grok_doorbell.py`'s setUp, on a temp root).
fn kotek_board(hook_url: &str) -> PathBuf {
    let root = temp_board("kotek");
    for name in ["kotek-grokbot", "inbox", "other"] {
        verbs::cmd_register(&root, name, "sb", None, None, Vec::new(), None, None).unwrap();
    }
    let dir = kotek_dir(&root);
    std::fs::write(dir.join(webhook::URL_FILE), format!("{hook_url}\n")).unwrap();
    std::fs::write(dir.join("bridge.key"), "bridge-secret\n").unwrap();
    std::fs::write(dir.join("webhook.payload"), b"").unwrap();
    root
}

/// Inbox mail for kotek, the exact shape the Python test writes: the
/// MAC is always keyed by the inbox token (so `sender` need not be
/// inbox, which then fails verification, like `sender="other-seat"`).
fn hq_mail(root: &Path, text: &str, id: &str, sender: &str, tamper: bool) -> PathBuf {
    let token = msg::read_token(&seat::seat_dir(root, "inbox").join("token")).unwrap();
    let head = msg::Header {
        dest: "kotek-grokbot".into(),
        from: sender.into(),
        id: id.into(),
        ts: MAIL_TS.into(),
        hmac: String::new(),
        session: None,
    };
    let mac = msg::compute_hmac(&token, &head, text.as_bytes()).unwrap();
    let head = format!(
        "{{\"dest\":\"kotek-grokbot\",\"from\":\"{sender}\",\"id\":\"{id}\",\"ts\":\"{MAIL_TS}\",\"hmac\":\"{mac}\"}}"
    );
    let body = if tamper { "altered" } else { text };
    let path = kotek_dir(root)
        .join("inbox")
        .join(format!("{MAIL_TS}-{id}.msg"));
    std::fs::write(&path, format!("{head}\n\n{body}")).unwrap();
    path
}

fn payload_cfg(hook_url: &str) -> WebhookConfig {
    WebhookConfig::mem(hook_url.into(), KEY.into(), None, true, None)
}

/// The doorbell's cases from `test_grok_doorbell.py`: a verified
/// message is carried once with the exact payload body; a tampered
/// MAC never leaks; a failed POST is attempted exactly once, never
/// re-POSTed, and other mail cannot ring a signal over it.
#[test]
fn payload_doorbell_ports_the_python_cases() {
    let hook = FakeWebhook::start();
    let root = kotek_board(&hook.url());
    let seat_name = "kotek-grokbot";
    // An empty webhook.auth file (the Python setUp) sends no auth header.
    std::fs::write(kotek_dir(&root).join("webhook.auth"), b"").unwrap();

    // carry-once: exactly one payload POST, the exact body and signature.
    let carried = hq_mail(&root, "hello Mariola", "abcdef12", "inbox", false);
    assert!(webhook::ring_once(&root, seat_name, &payload_cfg(&hook.url()), &no_sleep).unwrap());
    let (headers, body) = hook.hits()[0].clone();
    // The exact serialization and field order of the Python doorbell's
    // `json.dumps(..., ensure_ascii=False, separators=(",", ":"))`.
    let (ts, nonce) = body
        .strip_prefix("{\"schema_version\":1,\"seat\":\"kotek-grokbot\",\"ts\":\"")
        .and_then(|r| r.split_once("\",\"nonce\":\""))
        .and_then(|(ts, r)| {
            r.split_once("\",\"from\":\"inbox\",\"id\":\"abcdef12\",\"text\":\"hello Mariola\",\"thread\":\"inbox\"}")
                .map(|(nonce, tail)| (ts.to_string(), (nonce, tail)))
        })
        .map(|(ts, (nonce, tail))| {
            assert_eq!(tail, "");
            (ts, nonce.to_string())
        })
        .unwrap_or_else(|| panic!("payload body shape: {body}"));
    assert!(ts.len() == 20 && ts.ends_with('Z'), "UTC ts: {ts}");
    assert_eq!(nonce.len(), 32);
    assert!(nonce.bytes().all(|b| b.is_ascii_hexdigit()));
    assert!(headers.contains(
        format!(
            "x-memo-signature: sha256={}",
            webhook::signature_hex(KEY, &body)
        )
        .as_str()
    ));
    assert!(headers.contains("content-type: application/json"));
    assert!(!headers.contains("authorization:"));
    assert_eq!(
        webhook::id_list(&kotek_dir(&root).join(webhook::DELIVERED_FILE)),
        ["abcdef12".to_string()]
    );
    assert!(
        !webhook::ring_once(&root, seat_name, &payload_cfg(&hook.url()), &no_sleep).unwrap(),
        "a delivered id never rides twice"
    );
    assert_eq!(hook.hits().len(), 1);
    // The bot's own read took the carried mail out of inbox/.
    std::fs::remove_file(&carried).unwrap();

    // verification: a tampered MAC never leaks; other mail gets the signal.
    let bad = hq_mail(&root, "secret", "feedface", "inbox", true);
    assert!(webhook::verified_hq_mail(&bad, &root, seat_name).is_none());
    assert!(webhook::ring_once(&root, seat_name, &payload_cfg(&hook.url()), &no_sleep).unwrap());
    let signal = hook.hits()[1].1.clone();
    assert!(signal.starts_with("{\"schema_version\":1,\"seat\":\"kotek-grokbot\""));
    assert!(!signal.contains("secret") && !signal.contains("altered"));

    // failed-post-no-retry: one attempt, recorded as attempted only.
    hook.ctl.lock().unwrap().status = 500;
    hq_mail(&root, "uncertain", "12345678", "inbox", false);
    assert!(webhook::ring_once(&root, seat_name, &payload_cfg(&hook.url()), &no_sleep).is_err());
    assert_eq!(hook.hits().len(), 3, "a payload POST has no retry");
    assert!(
        webhook::id_list(&kotek_dir(&root).join("webhook-attempted.json"))
            .contains(&"12345678".to_string()),
        "the attempt is recorded before the send"
    );
    assert_ne!(
        webhook::id_list(&kotek_dir(&root).join(webhook::DELIVERED_FILE)),
        ["12345678".to_string()],
        "a failed POST is never marked delivered"
    );

    // suppression: no second routine for the attempted id, and other
    // mail must not make the bot read an attempted message twice.
    hook.ctl.lock().unwrap().status = 0;
    hook.ctl.lock().unwrap().hits.clear();
    assert!(!webhook::ring_once(&root, seat_name, &payload_cfg(&hook.url()), &no_sleep).unwrap());
    hq_mail(&root, "other mail", "99999999", "other", false);
    assert!(!webhook::ring_once(&root, seat_name, &payload_cfg(&hook.url()), &no_sleep).unwrap());
    assert!(hook.hits().is_empty(), "{:?}", hook.hits());
}

/// The webhook verifier pins the pre-session wire format: hq mail is
/// MAC'd without a session even when the header carries one. Both
/// claims are digests computed outside the crate (python3 `hmac`,
/// key = 16 bytes of 0x07, the fixed inbox token this test stages):
/// only the no-session claim rides the payload, while the message
/// path (`verify_msg`) accepts exactly the session claim — the two
/// verifiers disagree over a session-bearing header by design.
#[test]
fn verified_hq_mail_pins_the_no_session_mac_even_for_session_headers() {
    let hook = FakeWebhook::start();
    let root = kotek_board(&hook.url());
    let token = hex::encode([7u8; 16]);
    std::fs::write(seat::seat_dir(&root, "inbox").join("token"), &token).unwrap();
    const NO_SESSION: &str = "32571bfa0f1cbd23170f273fc0d701030a94b8b985901281d337d8e11e716c4d";
    const WITH_SESSION: &str = "3bf3ffcdb6c9a17208cfe6e211b6cbb0a34ea60bf78ee1a8f45095fc884f400e";
    let write = |hmac: &str, session: Option<&str>| {
        let p = kotek_dir(&root)
            .join("inbox")
            .join(format!("{MAIL_TS}-abcdef12.msg"));
        let sess = session
            .map(|s| format!(",\"session\":\"{s}\""))
            .unwrap_or_default();
        std::fs::write(
            &p,
            format!(
                "{{\"dest\":\"kotek-grokbot\",\"from\":\"inbox\",\"id\":\"abcdef12\",\"ts\":\"{MAIL_TS}\",\"hmac\":\"{hmac}\"{sess}}}\n\nhello Mariola"
            ),
        )
        .unwrap();
        p
    };
    // A session-bearing header with the no-session claim rides the
    // payload; the message path refuses it (it feeds the session).
    let p = write(NO_SESSION, Some("sess-42"));
    assert_eq!(
        webhook::verified_hq_mail(&p, &root, "kotek-grokbot"),
        Some(("abcdef12".to_string(), "hello Mariola".to_string()))
    );
    assert!(
        !msg::verify_msg(&p, &token).unwrap(),
        "the message path demands the session claim"
    );
    // The session claim — exactly what verify_msg checks — is refused
    // here: verified_hq_mail feeds no session to the MAC.
    let p = write(WITH_SESSION, Some("sess-42"));
    assert!(webhook::verified_hq_mail(&p, &root, "kotek-grokbot").is_none());
    assert!(msg::verify_msg(&p, &token).unwrap());
    // A sessionless header with the no-session claim rides too, and
    // the message path agrees.
    let p = write(NO_SESSION, None);
    assert!(webhook::verified_hq_mail(&p, &root, "kotek-grokbot").is_some());
    assert!(msg::verify_msg(&p, &token).unwrap());
}

#[test]
fn backoff_characterization_production_ring_waits() {
    assert_eq!(
        (webhook::PROD_RING_WAITS.first, webhook::PROD_RING_WAITS.max),
        (Duration::from_secs(60), Duration::from_secs(3600))
    );
}

/// An already delivered payload suppresses POSTs while its burst
/// keeps backing off. Pin every state byte, the initial cap, doubling,
/// the repeated cap, and the reset when the bot reads the burst.
#[test]
fn backoff_characterization_ring_state() {
    for (first, max, expected) in [(3, 10, [3000, 6000, 10000, 10000]), (20, 7, [7000; 4])] {
        let hook = FakeWebhook::start();
        let root = kotek_board(&hook.url());
        let dir = kotek_dir(&root);
        let file = hq_mail(&root, "already delivered", "abcdef12", "inbox", false);
        let mail = std::fs::read(&file).unwrap();
        let delivered = "[\"abcdef12\"]\n";
        std::fs::write(dir.join(webhook::DELIVERED_FILE), delivered).unwrap();
        let cfg = payload_cfg(&hook.url());
        let waits = RingWaits {
            first: Duration::from_secs(first),
            max: Duration::from_secs(max),
        };
        // The fifth pass is a new burst, after the fourth was drained.
        for (pass, backoff_ms) in expected.into_iter().chain([expected[0]]).enumerate() {
            let before = chrono::Utc::now();
            assert_eq!(
                webhook::ring_pass(&root, "kotek-grokbot", &cfg, waits, &|_| {
                    panic!("a suppressed payload must not retry HTTP")
                })
                .unwrap(),
                RingOutcome::Waiting
            );
            let after = chrono::Utc::now();
            let mut state = load_state(&dir);
            let next = state.ring.as_ref().unwrap().next_at.as_deref().unwrap();
            let at = chrono::DateTime::parse_from_rfc3339(next).unwrap();
            let delay = chrono::TimeDelta::milliseconds(backoff_ms);
            assert!(at >= before + delay && at <= after + delay);
            assert_eq!(
                std::fs::read_to_string(dir.join("dispatch.json")).unwrap(),
                format!(
                    "{{\n  \"items\": {{}},\n  \"ring\": {{\n    \"rung\": [\n      \"{MAIL_TS}-abcdef12.msg\"\n    ],\n    \"next_at\": \"{next}\",\n    \"backoff_ms\": {backoff_ms},\n    \"failures\": 0\n  }}\n}}\n"
                )
            );
            assert_eq!(std::fs::read(&file).unwrap(), mail);
            if pass == 3 {
                std::fs::remove_file(&file).unwrap();
                assert_eq!(
                    webhook::ring_pass(&root, "kotek-grokbot", &cfg, waits, &no_sleep).unwrap(),
                    RingOutcome::Idle
                );
                assert_eq!(
                    std::fs::read_to_string(dir.join("dispatch.json")).unwrap(),
                    "{\n  \"items\": {}\n}\n"
                );
                hq_mail(&root, "already delivered", "abcdef12", "inbox", false);
            } else {
                state.ring.as_mut().unwrap().next_at = Some("2000-01-01T00:00:00Z".into());
                crate::dstate::store_state(&dir, &state).unwrap();
            }
        }
        assert_eq!(hook.hits(), Vec::<(String, String)>::new());
        assert_eq!(
            std::fs::read_to_string(dir.join(webhook::DELIVERED_FILE)).unwrap(),
            delivered
        );
        assert!(!dir.join("webhook-attempted.json").exists());
        assert!(!root.join("dispatch.log").exists());
        assert!(!root.join("dispatch-alarms.json").exists());
        assert!(msg::list_msg_dir(&dir.join("draining")).unwrap().is_empty());
        assert!(msg::list_msg_dir(&dir.join("archive")).unwrap().is_empty());
    }
}

/// Re-ring backs off while the rung mail waits, and stops once the
/// bot's own read took every rung message (the burst closes).
#[test]
fn re_ring_stops_once_the_bot_drained() {
    let hook = FakeWebhook::start();
    let root = kotek_board(&hook.url());
    hq_mail(&root, "ring me", "abcdef12", "inbox", false);
    let cfg = payload_cfg(&hook.url());
    assert_eq!(
        webhook::ring_pass(&root, "kotek-grokbot", &cfg, hour_waits(), &no_sleep).unwrap(),
        RingOutcome::Rang
    );
    assert_eq!(
        webhook::ring_pass(&root, "kotek-grokbot", &cfg, hour_waits(), &no_sleep).unwrap(),
        RingOutcome::Waiting,
        "nothing new and the next ring is not due yet"
    );
    assert_eq!(hook.hits().len(), 1);
    // The bot read: the file left inbox/ and draining/.
    std::fs::remove_file(
        kotek_dir(&root)
            .join("inbox")
            .join(format!("{MAIL_TS}-abcdef12.msg")),
    )
    .unwrap();
    assert_eq!(
        webhook::ring_pass(&root, "kotek-grokbot", &cfg, hour_waits(), &no_sleep).unwrap(),
        RingOutcome::Idle
    );
    assert_eq!(
        webhook::ring_pass(&root, "kotek-grokbot", &cfg, hour_waits(), &no_sleep).unwrap(),
        RingOutcome::Idle
    );
    assert_eq!(hook.hits().len(), 1, "no ring after the read");
    assert!(load_state(&kotek_dir(&root)).ring.is_none(), "burst closed");
}

/// A webhook seat that becomes hapi-bound changes worker: the webhook
/// worker rechecks its route before each pass and during its waits,
/// exits, and the routing seam hands the seat to hapi even with
/// `webhook.url` still staged.
#[test]
fn a_webhook_seat_that_becomes_hapi_bound_changes_worker() {
    let hook = FakeWebhook::start();
    let root = kotek_board(&hook.url());
    hq_mail(&root, "ring me", "abcdef12", "inbox", false);
    let cfg = payload_cfg(&hook.url());
    let done = Arc::new(AtomicBool::new(false));
    let (r, d) = (root.clone(), Arc::clone(&done));
    let stop = Arc::new(AtomicBool::new(false));
    std::thread::spawn(move || {
        webhook::worker_loop(r, "kotek-grokbot".into(), stop, hour_waits(), Some(cfg));
        d.store(true, Ordering::SeqCst);
    });
    wait_for(|| !hook.hits().is_empty(), "the first ring never happened");
    write_bindings(&root, &[("kotek-grokbot", "s1")]);
    wait_for(
        || done.load(Ordering::SeqCst),
        "the webhook worker did not step aside",
    );
    let names = vec!["kotek-grokbot".to_string()];
    let (hapi, hooks) =
        crate::dispatch::route_seats(&root, &crate::identity::Bindings::load(&root), &names);
    assert_eq!(
        (hapi, hooks),
        (vec!["kotek-grokbot".to_string()], Vec::<String>::new()),
        "hapi wins even with webhook.url staged"
    );
}

/// Removing `webhook.url` stops this seat's worker: the route is
/// rechecked with the full routing rule — hapi binding, else
/// `webhook.url`, else pull — before each pass and during waits, so
/// once neither hapi nor webhook claims the seat the worker exits
/// during its re-ring wait instead of ringing a pull seat for an
/// hour.
#[test]
fn removing_webhook_url_stops_the_worker() {
    let hook = FakeWebhook::start();
    let root = kotek_board(&hook.url());
    hq_mail(&root, "ring me", "abcdef12", "inbox", false);
    let cfg = payload_cfg(&hook.url());
    let done = Arc::new(AtomicBool::new(false));
    let (r, d) = (root.clone(), Arc::clone(&done));
    let stop = Arc::new(AtomicBool::new(false));
    std::thread::spawn(move || {
        webhook::worker_loop(r, "kotek-grokbot".into(), stop, hour_waits(), Some(cfg));
        d.store(true, Ordering::SeqCst);
    });
    wait_for(|| !hook.hits().is_empty(), "the first ring never happened");
    std::fs::remove_file(kotek_dir(&root).join(webhook::URL_FILE)).unwrap();
    wait_for(
        || done.load(Ordering::SeqCst),
        "removing webhook.url did not stop the worker",
    );
    assert_eq!(hook.hits().len(), 1, "no ring after the route left webhook");
    let names = vec!["kotek-grokbot".to_string()];
    let (hapi, hooks) =
        crate::dispatch::route_seats(&root, &crate::identity::Bindings::load(&root), &names);
    assert!(
        hapi.is_empty() && hooks.is_empty(),
        "the seat is pull now: {hapi:?} {hooks:?}"
    );
}

/// The routing rule, spelled once in `route_of`, on one board: bound
/// with `webhook.url` staged is hapi, `webhook.url` alone is webhook,
/// neither is pull; removing `webhook.url` turns the webhook seat to
/// pull, and `still_webhook` (which reloads the bindings every call)
/// says so on its next call.
#[test]
fn route_of_is_hapi_then_webhook_then_pull() {
    use crate::dispatch::{route_of, Route};
    use crate::identity::Bindings;
    let root = temp_board("route-of");
    for name in ["bound", "hooked", "pulled"] {
        verbs::cmd_register(&root, name, "sb", None, None, Vec::new(), None, None).unwrap();
    }
    for name in ["bound", "hooked"] {
        let url = seat::seat_dir(&root, name).join(webhook::URL_FILE);
        std::fs::write(url, "http://127.0.0.1:9/\n").unwrap();
    }
    write_bindings(&root, &[("bound", "s1")]);
    let bindings = Bindings::load(&root);
    assert_eq!(route_of(&root, &bindings, "bound"), Route::Hapi);
    assert_eq!(route_of(&root, &bindings, "hooked"), Route::Webhook);
    assert_eq!(route_of(&root, &bindings, "pulled"), Route::Pull);
    assert!(!webhook::still_webhook(&root, "bound"));
    assert!(webhook::still_webhook(&root, "hooked"));
    assert!(!webhook::still_webhook(&root, "pulled"));

    std::fs::remove_file(seat::seat_dir(&root, "hooked").join(webhook::URL_FILE)).unwrap();
    assert_eq!(route_of(&root, &bindings, "hooked"), Route::Pull);
    assert!(!webhook::still_webhook(&root, "hooked"));
}

/// `seat dispatch --once` sets stop immediately after spawning its
/// workers (the scan's last act before it joins them), so a webhook
/// worker must not let an already-set stop flag skip its first pass:
/// the spawned worker rings once — the pass `--once` exists to run —
/// and only then honours stop and exits, so `--once` never returns
/// before every spawned worker's first pass.
#[test]
fn a_worker_spawned_with_stop_set_still_completes_its_first_pass() {
    let hook = FakeWebhook::start();
    let root = kotek_board(&hook.url());
    hq_mail(&root, "ring me", "abcdef12", "inbox", false);
    let cfg = payload_cfg(&hook.url());
    let done = Arc::new(AtomicBool::new(false));
    let (r, d) = (root.clone(), Arc::clone(&done));
    // Set before the spawn, exactly as the --once scan does.
    let stop = Arc::new(AtomicBool::new(true));
    std::thread::spawn(move || {
        webhook::worker_loop(r, "kotek-grokbot".into(), stop, hour_waits(), Some(cfg));
        d.store(true, Ordering::SeqCst);
    });
    wait_for(
        || !hook.hits().is_empty(),
        "stop was checked before the first pass: --once returned without ringing",
    );
    wait_for(|| done.load(Ordering::SeqCst), "the worker never exited");
    assert_eq!(hook.hits().len(), 1, "exactly the first pass, then stop");
}

/// The re-ring wait's new-mail arm: a file the burst has not rung that
/// appears while the worker sleeps out an hour-long backoff wakes it
/// at once, and the next pass rings the new mail. Every output of both
/// passes is pinned whole: both POSTs by `pin_payload_post`, the
/// persisted state after each pass by `pin_ring_state` (the hour cap
/// doubling holds at the hour), the id records' exact
/// bytes, and the complete log: the undelivered alarm the first pass
/// fires (the month-old fixture mail was undelivered when that pass
/// started), one `delivered` line per POST. The alarm latch stays set,
/// because the second pass's new mail was still undelivered when it
/// started.
#[test]
fn new_mail_wakes_the_re_ring_wait() {
    let hook = FakeWebhook::start();
    let root = kotek_board(&hook.url());
    hq_mail(&root, "ring me", "abcdef12", "inbox", false);
    let dir = kotek_dir(&root);
    let cfg = payload_cfg(&hook.url());
    let done = Arc::new(AtomicBool::new(false));
    let stop = Arc::new(AtomicBool::new(false));
    let (r, d, s) = (root.clone(), Arc::clone(&done), Arc::clone(&stop));
    let start = chrono::Utc::now();
    std::thread::spawn(move || {
        webhook::worker_loop(r, "kotek-grokbot".into(), s, hour_waits(), Some(cfg));
        d.store(true, Ordering::SeqCst);
    });
    wait_for(|| hook.hits().len() == 1, "the first ring never happened");
    wait_for(
        || load_state(&dir).ring.is_some(),
        "the first pass never recorded its burst",
    );
    pin_payload_post(&hook, 0, "abcdef12", "ring me");
    pin_ring_state(
        &dir,
        &[format!("{MAIL_TS}-abcdef12.msg")],
        3_600_000,
        start,
        chrono::Utc::now(),
    );
    assert_eq!(
        std::fs::read_to_string(dir.join(webhook::DELIVERED_FILE)).unwrap(),
        "[\"abcdef12\"]\n"
    );
    assert_eq!(
        std::fs::read_to_string(dir.join("webhook-attempted.json")).unwrap(),
        "[\"abcdef12\"]\n"
    );
    let second = chrono::Utc::now();
    hq_mail(&root, "second note", "99999999", "inbox", false);
    wait_for(|| hook.hits().len() == 2, "new mail did not wake the wait");
    stop.store(true, Ordering::SeqCst);
    wait_for(|| done.load(Ordering::SeqCst), "the worker never exited");
    pin_payload_post(&hook, 1, "99999999", "second note");
    pin_ring_state(
        &dir,
        &[
            format!("{MAIL_TS}-99999999.msg"),
            format!("{MAIL_TS}-abcdef12.msg"),
        ],
        3_600_000,
        second,
        chrono::Utc::now(),
    );
    assert_eq!(
        std::fs::read_to_string(dir.join(webhook::DELIVERED_FILE)).unwrap(),
        "[\"abcdef12\",\"99999999\"]\n"
    );
    assert_eq!(
        std::fs::read_to_string(dir.join("webhook-attempted.json")).unwrap(),
        "[\"abcdef12\",\"99999999\"]\n"
    );
    pin_log(
        &root,
        &[
            "alarm seat=kotek-grokbot cause=undelivered an item has waited over 15 minutes undelivered",
            "delivered seat=kotek-grokbot id=abcdef12 mode=payload",
            "delivered seat=kotek-grokbot id=99999999 mode=payload",
        ],
    );
    assert_eq!(
        std::fs::read_to_string(root.join("dispatch-alarms.json")).unwrap(),
        "{\"causes\":[\"undelivered:kotek-grokbot\"]}\n"
    );
}

/// The re-ring wait's empty-inbox arm: when the bot's read takes every
/// file while the worker sleeps, nothing is present and the wait ends
/// at once — the next pass prunes the burst closed and the worker
/// returns Idle instead of sleeping the backoff out. The first pass's
/// POST is pinned whole, its persisted state by `pin_ring_state`, and
/// after the close `dispatch.json` is pinned to its exact no-ring
/// bytes. The alarm the first pass fired (the month-old fixture mail,
/// undelivered when that pass started) is pinned cleared by the
/// closing pass, which found nothing old and undelivered.
#[test]
fn an_emptied_inbox_ends_the_re_ring_wait() {
    let hook = FakeWebhook::start();
    let root = kotek_board(&hook.url());
    hq_mail(&root, "ring me", "abcdef12", "inbox", false);
    let dir = kotek_dir(&root);
    let cfg = payload_cfg(&hook.url());
    let done = Arc::new(AtomicBool::new(false));
    let (r, d) = (root.clone(), Arc::clone(&done));
    let stop = Arc::new(AtomicBool::new(false));
    let start = chrono::Utc::now();
    std::thread::spawn(move || {
        webhook::worker_loop(r, "kotek-grokbot".into(), stop, hour_waits(), Some(cfg));
        d.store(true, Ordering::SeqCst);
    });
    wait_for(|| hook.hits().len() == 1, "the first ring never happened");
    wait_for(
        || load_state(&dir).ring.is_some(),
        "the first pass never recorded its burst",
    );
    pin_payload_post(&hook, 0, "abcdef12", "ring me");
    pin_ring_state(
        &dir,
        &[format!("{MAIL_TS}-abcdef12.msg")],
        3_600_000,
        start,
        chrono::Utc::now(),
    );
    assert_eq!(
        std::fs::read_to_string(dir.join(webhook::DELIVERED_FILE)).unwrap(),
        "[\"abcdef12\"]\n"
    );
    assert_eq!(
        std::fs::read_to_string(dir.join("webhook-attempted.json")).unwrap(),
        "[\"abcdef12\"]\n"
    );
    std::fs::remove_file(dir.join("inbox").join(format!("{MAIL_TS}-abcdef12.msg"))).unwrap();
    wait_for(
        || done.load(Ordering::SeqCst),
        "an emptied inbox did not end the wait",
    );
    assert_eq!(hook.hits().len(), 1);
    assert_eq!(
        std::fs::read_to_string(dir.join("dispatch.json")).unwrap(),
        "{\n  \"items\": {}\n}\n",
        "the burst closed: no ring at all in the state"
    );
    assert_eq!(
        std::fs::read_to_string(dir.join(webhook::DELIVERED_FILE)).unwrap(),
        "[\"abcdef12\"]\n"
    );
    assert_eq!(
        std::fs::read_to_string(dir.join("webhook-attempted.json")).unwrap(),
        "[\"abcdef12\"]\n"
    );
    pin_log(
        &root,
        &[
            "alarm seat=kotek-grokbot cause=undelivered an item has waited over 15 minutes undelivered",
            "delivered seat=kotek-grokbot id=abcdef12 mode=payload",
        ],
    );
    assert_eq!(
        std::fs::read_to_string(root.join("dispatch-alarms.json")).unwrap(),
        "{\"causes\":[]}\n",
        "the closing pass cleared the latch"
    );
}

/// The re-ring wait re-reads the persisted state every slice: a burst
/// record cleared on disk while the worker sleeps makes the
/// still-present mail new again and wakes the wait. The woken pass
/// sends no POST (the id is already delivered, so suppression holds)
/// — the wake is observable only in the burst record coming back, a
/// fresh burst at the first backoff again. The first pass's POST is
/// pinned whole, the state after each pass by `pin_ring_state`, the id
/// records' exact bytes, and the alarm the first pass fired pinned
/// cleared by the woken pass (its mail is delivered, so nothing old is
/// owed).
#[test]
fn a_persisted_state_change_wakes_the_re_ring_wait() {
    let hook = FakeWebhook::start();
    let root = kotek_board(&hook.url());
    hq_mail(&root, "ring me", "abcdef12", "inbox", false);
    let dir = kotek_dir(&root);
    let cfg = payload_cfg(&hook.url());
    let done = Arc::new(AtomicBool::new(false));
    let stop = Arc::new(AtomicBool::new(false));
    let (r, d, s) = (root.clone(), Arc::clone(&done), Arc::clone(&stop));
    let start = chrono::Utc::now();
    std::thread::spawn(move || {
        webhook::worker_loop(r, "kotek-grokbot".into(), s, hour_waits(), Some(cfg));
        d.store(true, Ordering::SeqCst);
    });
    wait_for(|| hook.hits().len() == 1, "the first ring never happened");
    wait_for(
        || load_state(&dir).ring.is_some(),
        "the first pass never recorded its burst",
    );
    pin_payload_post(&hook, 0, "abcdef12", "ring me");
    pin_ring_state(
        &dir,
        &[format!("{MAIL_TS}-abcdef12.msg")],
        3_600_000,
        start,
        chrono::Utc::now(),
    );
    assert_eq!(
        std::fs::read_to_string(dir.join(webhook::DELIVERED_FILE)).unwrap(),
        "[\"abcdef12\"]\n"
    );
    assert_eq!(
        std::fs::read_to_string(dir.join("webhook-attempted.json")).unwrap(),
        "[\"abcdef12\"]\n"
    );
    let cleared = chrono::Utc::now();
    let mut state = load_state(&dir);
    state.ring = None;
    crate::dstate::store_state(&dir, &state).unwrap();
    wait_for(
        || load_state(&dir).ring.is_some(),
        "a persisted state change did not wake the wait",
    );
    stop.store(true, Ordering::SeqCst);
    wait_for(|| done.load(Ordering::SeqCst), "the worker never exited");
    assert_eq!(hook.hits().len(), 1, "the delivered id never rides twice");
    pin_ring_state(
        &dir,
        &[format!("{MAIL_TS}-abcdef12.msg")],
        3_600_000,
        cleared,
        chrono::Utc::now(),
    );
    assert_eq!(
        std::fs::read_to_string(dir.join(webhook::DELIVERED_FILE)).unwrap(),
        "[\"abcdef12\"]\n"
    );
    assert_eq!(
        std::fs::read_to_string(dir.join("webhook-attempted.json")).unwrap(),
        "[\"abcdef12\"]\n"
    );
    pin_log(
        &root,
        &[
            "alarm seat=kotek-grokbot cause=undelivered an item has waited over 15 minutes undelivered",
            "delivered seat=kotek-grokbot id=abcdef12 mode=payload",
        ],
    );
    assert_eq!(
        std::fs::read_to_string(root.join("dispatch-alarms.json")).unwrap(),
        "{\"causes\":[]}\n",
        "the woken pass cleared the latch"
    );
}

/// The re-ring wait's deadline arm: with nothing new on disk at all,
/// the deadline the worker cached after its pass (50 ms out) alone
/// wakes the wait, and the woken pass doubles the backoff into the
/// 100 ms cap — where every suppressed pass after it stays, so the
/// final state is stable however late the stop lands. (The first
/// pass's own complete outputs are the sibling cases' to pin: same
/// setup, and this one's second pass follows in ~100 ms.) The one
/// POST is pinned whole, the final state by `pin_ring_state`, the id
/// records' exact bytes, and the alarm the first pass fired pinned
/// cleared by every later pass (the mail is delivered, nothing old is
/// owed).
#[test]
fn the_cached_deadline_wakes_the_re_ring_wait() {
    let hook = FakeWebhook::start();
    let root = kotek_board(&hook.url());
    hq_mail(&root, "ring me", "abcdef12", "inbox", false);
    let dir = kotek_dir(&root);
    let cfg = payload_cfg(&hook.url());
    let waits = RingWaits {
        first: Duration::from_millis(50),
        max: Duration::from_millis(100),
    };
    let done = Arc::new(AtomicBool::new(false));
    let stop = Arc::new(AtomicBool::new(false));
    let (r, d, s) = (root.clone(), Arc::clone(&done), Arc::clone(&stop));
    let start = chrono::Utc::now();
    std::thread::spawn(move || {
        webhook::worker_loop(r, "kotek-grokbot".into(), s, waits, Some(cfg));
        d.store(true, Ordering::SeqCst);
    });
    wait_for(|| hook.hits().len() == 1, "the first ring never happened");
    wait_for(
        || {
            load_state(&dir)
                .ring
                .as_ref()
                .is_some_and(|r| r.backoff_ms == 100)
        },
        "the cached deadline did not wake the wait",
    );
    stop.store(true, Ordering::SeqCst);
    wait_for(|| done.load(Ordering::SeqCst), "the worker never exited");
    assert_eq!(hook.hits().len(), 1, "the delivered id never rides twice");
    pin_payload_post(&hook, 0, "abcdef12", "ring me");
    pin_ring_state(
        &dir,
        &[format!("{MAIL_TS}-abcdef12.msg")],
        100,
        start + chrono::TimeDelta::from_std(Duration::from_millis(50)).unwrap(),
        chrono::Utc::now(),
    );
    assert_eq!(
        std::fs::read_to_string(dir.join(webhook::DELIVERED_FILE)).unwrap(),
        "[\"abcdef12\"]\n"
    );
    assert_eq!(
        std::fs::read_to_string(dir.join("webhook-attempted.json")).unwrap(),
        "[\"abcdef12\"]\n"
    );
    pin_log(
        &root,
        &[
            "alarm seat=kotek-grokbot cause=undelivered an item has waited over 15 minutes undelivered",
            "delivered seat=kotek-grokbot id=abcdef12 mode=payload",
        ],
    );
    assert_eq!(
        std::fs::read_to_string(root.join("dispatch-alarms.json")).unwrap(),
        "{\"causes\":[]}\n",
        "every pass after the first cleared the latch"
    );
}

/// The wait reads an unreadable deadline as not yet due — the caller
/// difference `due_at` does not share, where an unreadable deadline in
/// an open burst is due: a malformed `next_at` rewritten into
/// `dispatch.json` while the worker sleeps never wakes it, awake or
/// asleep, cached or reloaded (none of those read an instant out of
/// it). Whether the wait caches its deadline at all is the sibling
/// readable case below; this one pins that the rewritten bytes stand
/// exactly, with the first pass's POST, state, id records, the complete
/// log (the undelivered alarm and the first pass's `delivered` line)
/// and its still-latched cause (no second pass runs to clear it) all
/// pinned whole.
#[test]
fn an_unreadable_deadline_rewritten_on_disk_never_wakes_the_wait() {
    let hook = FakeWebhook::start();
    let root = kotek_board(&hook.url());
    hq_mail(&root, "ring me", "abcdef12", "inbox", false);
    let dir = kotek_dir(&root);
    let cfg = payload_cfg(&hook.url());
    let done = Arc::new(AtomicBool::new(false));
    let stop = Arc::new(AtomicBool::new(false));
    let (r, d, s) = (root.clone(), Arc::clone(&done), Arc::clone(&stop));
    let start = chrono::Utc::now();
    std::thread::spawn(move || {
        webhook::worker_loop(r, "kotek-grokbot".into(), s, hour_waits(), Some(cfg));
        d.store(true, Ordering::SeqCst);
    });
    wait_for(|| hook.hits().len() == 1, "the first ring never happened");
    wait_for(
        || load_state(&dir).ring.is_some(),
        "the first pass never recorded its burst",
    );
    pin_payload_post(&hook, 0, "abcdef12", "ring me");
    pin_ring_state(
        &dir,
        &[format!("{MAIL_TS}-abcdef12.msg")],
        3_600_000,
        start,
        chrono::Utc::now(),
    );
    assert_eq!(
        std::fs::read_to_string(dir.join(webhook::DELIVERED_FILE)).unwrap(),
        "[\"abcdef12\"]\n"
    );
    assert_eq!(
        std::fs::read_to_string(dir.join("webhook-attempted.json")).unwrap(),
        "[\"abcdef12\"]\n"
    );
    // Readable JSON, unreadable timestamp.
    let mut state = load_state(&dir);
    state.ring.as_mut().unwrap().next_at = Some("not-a-timestamp".into());
    crate::dstate::store_state(&dir, &state).unwrap();
    std::thread::sleep(Duration::from_millis(300));
    assert_eq!(
        std::fs::read_to_string(dir.join("dispatch.json")).unwrap(),
        format!(
            "{{\n  \"items\": {{}},\n  \"ring\": {{\n    \"rung\": [\n      \"{MAIL_TS}-abcdef12.msg\"\n    ],\n    \"next_at\": \"not-a-timestamp\",\n    \"backoff_ms\": 3600000,\n    \"failures\": 0\n  }}\n}}\n"
        ),
        "no pass ran over the unreadable rewrite: the bytes stand exactly"
    );
    stop.store(true, Ordering::SeqCst);
    wait_for(|| done.load(Ordering::SeqCst), "the worker never exited");
    assert_eq!(hook.hits().len(), 1);
    assert_eq!(
        std::fs::read_to_string(dir.join(webhook::DELIVERED_FILE)).unwrap(),
        "[\"abcdef12\"]\n"
    );
    assert_eq!(
        std::fs::read_to_string(dir.join("webhook-attempted.json")).unwrap(),
        "[\"abcdef12\"]\n"
    );
    pin_log(
        &root,
        &[
            "alarm seat=kotek-grokbot cause=undelivered an item has waited over 15 minutes undelivered",
            "delivered seat=kotek-grokbot id=abcdef12 mode=payload",
        ],
    );
    assert_eq!(
        std::fs::read_to_string(root.join("dispatch-alarms.json")).unwrap(),
        "{\"causes\":[\"undelivered:kotek-grokbot\"]}\n",
        "no second pass ran: the first ring's latch stands"
    );
}

/// The wait caches its deadline from the pass that opened it: a
/// readable, long-expired `next_at` rewritten into `dispatch.json`
/// while the worker sleeps never wakes it — the cached hour is the
/// only instant that counts. A worker that reloaded its deadline every
/// slice would read the expired instant, wake within a slice or two
/// and run a pass (rewriting `next_at` to the future), so the expired
/// bytes surviving is exactly what distinguishes caching from
/// reloading. One startup race exists — the rewrite can land between
/// the pass's `store_state` and the worker's deadline read, which also
/// runs a single pass — so on finding the rewrite overwritten the test
/// lets the worker settle into its new hour and rewrites once more:
/// only a real reload wakes twice. Every output is
/// pinned whole (the POST, the state after the first pass, the id
/// records, the complete log — the undelivered alarm and the first
/// pass's `delivered` line); the alarm latch is the one bit the race
/// pass moves (it clears it), so both its values are accepted.
#[test]
fn a_readable_expired_deadline_rewritten_on_disk_never_wakes_the_wait() {
    const EXPIRED: &str = "2000-01-01T00:00:00Z";
    let hook = FakeWebhook::start();
    let root = kotek_board(&hook.url());
    hq_mail(&root, "ring me", "abcdef12", "inbox", false);
    let dir = kotek_dir(&root);
    let cfg = payload_cfg(&hook.url());
    let done = Arc::new(AtomicBool::new(false));
    let stop = Arc::new(AtomicBool::new(false));
    let (r, d, s) = (root.clone(), Arc::clone(&done), Arc::clone(&stop));
    let start = chrono::Utc::now();
    std::thread::spawn(move || {
        webhook::worker_loop(r, "kotek-grokbot".into(), s, hour_waits(), Some(cfg));
        d.store(true, Ordering::SeqCst);
    });
    wait_for(|| hook.hits().len() == 1, "the first ring never happened");
    wait_for(
        || load_state(&dir).ring.is_some(),
        "the first pass never recorded its burst",
    );
    pin_payload_post(&hook, 0, "abcdef12", "ring me");
    pin_ring_state(
        &dir,
        &[format!("{MAIL_TS}-abcdef12.msg")],
        3_600_000,
        start,
        chrono::Utc::now(),
    );
    assert_eq!(
        std::fs::read_to_string(dir.join(webhook::DELIVERED_FILE)).unwrap(),
        "[\"abcdef12\"]\n"
    );
    assert_eq!(
        std::fs::read_to_string(dir.join("webhook-attempted.json")).unwrap(),
        "[\"abcdef12\"]\n"
    );
    for round in 0..2 {
        let mut state = load_state(&dir);
        state.ring.as_mut().unwrap().next_at = Some(EXPIRED.into());
        crate::dstate::store_state(&dir, &state).unwrap();
        std::thread::sleep(Duration::from_millis(300));
        if load_state(&dir).ring.and_then(|r| r.next_at) == Some(EXPIRED.to_string()) {
            break; // no pass ran over the expired rewrite
        }
        assert!(
            round == 0,
            "passes ran over the rewritten expired deadline twice: \
             the wait reloads its deadline instead of caching it"
        );
        // The pass was the startup race: the rewrite landed between
        // the pass's store and the worker's deadline read. The worker
        // has long since cached a fresh hour — rewrite into that wait.
        std::thread::sleep(Duration::from_millis(100));
    }
    stop.store(true, Ordering::SeqCst);
    wait_for(|| done.load(Ordering::SeqCst), "the worker never exited");
    assert_eq!(hook.hits().len(), 1, "the delivered id never rides twice");
    assert_eq!(
        std::fs::read_to_string(dir.join("dispatch.json")).unwrap(),
        format!(
            "{{\n  \"items\": {{}},\n  \"ring\": {{\n    \"rung\": [\n      \"{MAIL_TS}-abcdef12.msg\"\n    ],\n    \"next_at\": \"{EXPIRED}\",\n    \"backoff_ms\": 3600000,\n    \"failures\": 0\n  }}\n}}\n"
        ),
        "no pass ran over the expired rewrite: the bytes stand exactly"
    );
    assert_eq!(
        std::fs::read_to_string(dir.join(webhook::DELIVERED_FILE)).unwrap(),
        "[\"abcdef12\"]\n"
    );
    assert_eq!(
        std::fs::read_to_string(dir.join("webhook-attempted.json")).unwrap(),
        "[\"abcdef12\"]\n"
    );
    pin_log(
        &root,
        &[
            "alarm seat=kotek-grokbot cause=undelivered an item has waited over 15 minutes undelivered",
            "delivered seat=kotek-grokbot id=abcdef12 mode=payload",
        ],
    );
    let alarms = std::fs::read_to_string(root.join("dispatch-alarms.json")).unwrap();
    assert!(
        alarms == "{\"causes\":[\"undelivered:kotek-grokbot\"]}\n" || alarms == "{\"causes\":[]}\n",
        "the first ring's latch, or cleared by the race pass: {alarms}"
    );
}

/// The env seam that lets a disk-loaded config point at the local
/// plaintext receiver: `WebhookConfig::load` refuses an `http://`
/// URL unless this is set, and only these tests set it.
const HTTP_ENV: &str = "SEAT_WEBHOOK_ALLOW_HTTP";

/// kotek's board without the payload marker: a signal-mode seat whose
/// `webhook.url` is loaded from disk (see `HTTP_ENV`).
fn signal_board(hook_url: &str) -> PathBuf {
    let root = kotek_board(hook_url);
    std::fs::remove_file(kotek_dir(&root).join("webhook.payload")).unwrap();
    root
}

/// Mail young enough that no `undelivered` alarm fires while a case
/// runs: the file name's ts is now. Signal mode never reads the
/// bytes, only the name.
fn fresh_mail(root: &Path, id: &str) -> String {
    let name = format!(
        "{}-{id}.msg",
        chrono::Utc::now().format("%Y%m%dT%H%M%S%.6f")
    );
    std::fs::write(kotek_dir(root).join("inbox").join(&name), "ring me\n").unwrap();
    name
}

/// Rewind the burst's deadline so the next `ring_pass` is due at once
/// (the clock never waits in a test).
fn rewind_deadline(dir: &Path) {
    let mut state = load_state(dir);
    state.ring.as_mut().unwrap().next_at = Some("2000-01-01T00:00:00Z".into());
    crate::dstate::store_state(dir, &state).unwrap();
}

/// `wait_for` with a ceiling wide enough for a failed signal ring:
/// the script's 3 attempts sleep 2 s then 4 s between them, so the
/// ring — and the re-ring behind it — takes real seconds.
fn wait_for_slow(pred: impl Fn() -> bool, msg: &str) {
    let deadline = std::time::Instant::now() + Duration::from_secs(30);
    while !pred() {
        assert!(std::time::Instant::now() < deadline, "{msg}");
        std::thread::sleep(Duration::from_millis(10));
    }
}

/// A corrected file takes effect at the next ring: the worker re-reads
/// the seat's webhook files before every pass, so a first ring refused
/// 401 (no `webhook.auth` staged) followed by `webhook.auth` written
/// while the message is still in `inbox/` — the bot never drained, the
/// burst stayed open — sends the next ring with the Authorization
/// header, and it succeeds. Fails on main, where the worker loads its
/// config once at spawn and reuses it for the whole burst: every later
/// ring goes out bearer-less and fails again.
#[test]
fn a_webhook_auth_written_mid_burst_is_sent_by_the_next_ring() {
    let _env = lock_env(&[(HTTP_ENV, OsString::from("1"))]);
    let hook = FakeWebhook::start();
    hook.ctl.lock().unwrap().status = 401; // the receiver refuses a bearer-less ring
    let root = signal_board(&hook.url());
    let dir = kotek_dir(&root);
    fresh_mail(&root, "authfix1");
    let done = Arc::new(AtomicBool::new(false));
    let stop = Arc::new(AtomicBool::new(false));
    let (r, d, s) = (root.clone(), Arc::clone(&done), Arc::clone(&stop));
    // The re-ring deadline is stamped from the pass's start, and the
    // first ring's retries sleep 6 s before the pass ends, so the
    // first wait — and the max that caps it — must outlast them:
    // the re-ring stays in the future after the retries, giving the
    // correction a window to land before the worker's re-read.
    let waits = RingWaits {
        first: Duration::from_secs(8),
        max: Duration::from_secs(8),
    };
    std::thread::spawn(move || {
        webhook::worker_loop(r, "kotek-grokbot".into(), s, waits, None);
        d.store(true, Ordering::SeqCst);
    });
    // The first ring: the script's 3 attempts, every one 401, none
    // authorized (waited one attempt at a time — the retries sleep
    // 2 s then 4 s, past a single `wait_for` ceiling). Only the
    // first two are waited out before the correction: the third
    // attempt returns with the deadline already close, and the pass
    // must not end before the file is on disk.
    for wanted in 1..=2 {
        wait_for_slow(
            || hook.hits().len() == wanted,
            "the first ring's attempts never finished",
        );
    }
    for (headers, _) in &hook.hits() {
        assert!(
            !headers.contains("authorization:"),
            "no auth staged: {headers}"
        );
    }
    // The correction, written mid-burst with the mail still in
    // inbox/, inside the 4 s retry sleep that follows the second
    // attempt: on disk well before the pass ends, so the re-read
    // before the next ring cannot miss it.
    std::fs::write(dir.join("webhook.auth"), "Bearer tok-123\n").unwrap();
    wait_for_slow(
        || hook.hits().len() == 3,
        "the first ring's last attempt never finished",
    );
    // The receiver accepts again — only now, after the last attempt
    // of the failed ring, so the burst stays open for the re-ring.
    hook.ctl.lock().unwrap().status = 0;
    wait_for_slow(
        || hook.hits().len() == 4,
        "the next ring never carried the correction",
    );
    let (headers, _) = hook.hits()[3].clone();
    assert!(
        headers.contains("authorization: Bearer tok-123\n"),
        "the re-read config's auth header: {headers}"
    );
    stop.store(true, Ordering::SeqCst);
    wait_for(|| done.load(Ordering::SeqCst), "the worker never exited");
    assert_eq!(hook.hits().len(), 4, "no further ring before the stop");
    pin_log(
        &root,
        &[
            concat!(
                "failure seat=kotek-grokbot ring attempt 1 failed: ",
                "webhook failed after 3 attempt(s) (HTTP 401) ",
                "(check webhook.auth: one line, \"Bearer <token>\")"
            ),
            "rung seat=kotek-grokbot id=authfix1",
        ],
    );
    assert!(
        !root.join("dispatch-alarms.json").exists(),
        "one failed ring alarms nothing"
    );
    let ring = load_state(&dir).ring.unwrap();
    assert_eq!(ring.failures, 0, "the successful ring reset the backoff");
}

/// Every failed ring writes its `failure` line with its detail: four
/// 401 rings in a row leave four lines (each ending in the auth hint),
/// and the `webhook-failing` alarm still fires exactly once — strike
/// 3 logs its line and fires the alarm, strike 4 logs its line and
/// stays silent (the latch holds). On main strikes 3 and 4 log
/// nothing: two lines and the alarm were the whole trace.
#[test]
fn four_failed_rings_log_four_failure_lines_and_fire_the_alarm_once() {
    let hook = FakeWebhook::start();
    hook.ctl.lock().unwrap().status = 401;
    let root = signal_board(&hook.url());
    let dir = kotek_dir(&root);
    let name = fresh_mail(&root, "fourfail");
    let cfg = WebhookConfig::mem(hook.url(), KEY.into(), None, false, None);
    for n in 1..=4u32 {
        if n > 1 {
            rewind_deadline(&dir);
        }
        assert_eq!(
            webhook::ring_pass(&root, "kotek-grokbot", &cfg, hour_waits(), &no_sleep).unwrap(),
            RingOutcome::Waiting,
            "ring {n}: a failed ring is a waiting pass"
        );
        assert_eq!(hook.hits().len(), 3 * n as usize, "3 attempts per ring");
    }
    pin_log(
        &root,
        &[
            concat!(
                "failure seat=kotek-grokbot ring attempt 1 failed: ",
                "webhook failed after 3 attempt(s) (HTTP 401) ",
                "(check webhook.auth: one line, \"Bearer <token>\")"
            ),
            concat!(
                "failure seat=kotek-grokbot ring attempt 2 failed: ",
                "webhook failed after 3 attempt(s) (HTTP 401) ",
                "(check webhook.auth: one line, \"Bearer <token>\")"
            ),
            concat!(
                "failure seat=kotek-grokbot ring attempt 3 failed: ",
                "webhook failed after 3 attempt(s) (HTTP 401) ",
                "(check webhook.auth: one line, \"Bearer <token>\")"
            ),
            concat!(
                "alarm seat=kotek-grokbot cause=webhook-failing ",
                "3 rings failed in a row (webhook failed after 3 attempt(s) (HTTP 401))"
            ),
            concat!(
                "failure seat=kotek-grokbot ring attempt 4 failed: ",
                "webhook failed after 3 attempt(s) (HTTP 401) ",
                "(check webhook.auth: one line, \"Bearer <token>\")"
            ),
        ],
    );
    assert_eq!(
        std::fs::read_to_string(root.join("dispatch-alarms.json")).unwrap(),
        "{\"causes\":[\"webhook-failing:kotek-grokbot\"]}\n",
        "the alarm latched once, cleared by nothing"
    );
    let ring = load_state(&dir).ring.unwrap();
    assert_eq!(ring.failures, 4);
    assert_eq!(
        ring.backoff_ms, 3_600_000,
        "the backoff kept doubling to the cap"
    );
    assert_eq!(ring.rung, [name]);
}

/// A reload that fails during an open burst skips the ring, not the
/// worker: with the message still in `inbox/`, removing `bridge.key`
/// makes the next due ring write one `failure` line naming the missing
/// file, send nothing, and touch no state — the burst's rung list and
/// backoff stand exactly as the last good ring left them — and once
/// the file is restored the following ring succeeds. On main the
/// worker never re-reads its files, so it rings on with the config it
/// was spawned with and the missing-file line never appears.
#[test]
fn a_failed_reload_mid_burst_skips_the_ring_not_the_worker() {
    let _env = lock_env(&[(HTTP_ENV, OsString::from("1"))]);
    let hook = FakeWebhook::start();
    let root = signal_board(&hook.url());
    let dir = kotek_dir(&root);
    let name = fresh_mail(&root, "reloadfix");
    let done = Arc::new(AtomicBool::new(false));
    let stop = Arc::new(AtomicBool::new(false));
    let (r, d, s) = (root.clone(), Arc::clone(&done), Arc::clone(&stop));
    let waits = RingWaits {
        first: Duration::from_secs(2),
        max: Duration::from_secs(2),
    };
    std::thread::spawn(move || {
        webhook::worker_loop(r, "kotek-grokbot".into(), s, waits, None);
        d.store(true, Ordering::SeqCst);
    });
    wait_for(|| hook.hits().len() == 1, "the first ring never happened");
    wait_for(
        || load_state(&dir).ring.is_some(),
        "the first pass never recorded its burst",
    );
    let state_after_pass1 = std::fs::read_to_string(dir.join("dispatch.json")).unwrap();
    // The burst is open; the operator breaks the config.
    std::fs::remove_file(dir.join("bridge.key")).unwrap();
    wait_for(
        || {
            std::fs::read_to_string(root.join("dispatch.log"))
                .unwrap_or_default()
                .contains("no bridge.key staged")
        },
        "the broken reload never logged",
    );
    assert_eq!(hook.hits().len(), 1, "a skipped ring sends nothing");
    assert!(!done.load(Ordering::SeqCst), "the worker must stay alive");
    assert_eq!(
        std::fs::read_to_string(dir.join("dispatch.json")).unwrap(),
        state_after_pass1,
        "the skipped ring touched no state: rung, backoff, deadline, failures"
    );
    // The file restored: the following ring succeeds.
    std::fs::write(dir.join("bridge.key"), format!("{KEY}\n")).unwrap();
    wait_for(
        || hook.hits().len() == 2,
        "the restored config never rang again",
    );
    stop.store(true, Ordering::SeqCst);
    wait_for(|| done.load(Ordering::SeqCst), "the worker never exited");
    assert_eq!(hook.hits().len(), 2);
    pin_log(
        &root,
        &[
            "rung seat=kotek-grokbot id=reloadfix",
            "failure seat=kotek-grokbot webhook: no bridge.key staged",
            "rung seat=kotek-grokbot id=reloadfix",
        ],
    );
    assert!(
        !root.join("dispatch-alarms.json").exists(),
        "a skipped reload alarms nothing"
    );
    let ring = load_state(&dir).ring.unwrap();
    assert_eq!(ring.failures, 0, "a skipped ring is not a failed ring");
    assert_eq!(ring.backoff_ms, 2_000);
    assert_eq!(ring.rung, [name]);
}

/// Write the ingest env file (`KEY=VALUE` lines) into the current
/// (throwaway) HOME.
fn ingest_env_file() {
    let home = std::env::var_os("HOME")
        .map(std::path::PathBuf::from)
        .expect("HOME set");
    let dir = home.join(".config").join("bll-ingest");
    std::fs::create_dir_all(&dir).unwrap();
    std::fs::write(
        dir.join("env"),
        "# bll ingest credentials\nACCESS_CLIENT_ID=cf-client-123\nACCESS_CLIENT_SECRET=cf-secret-456\nOTHER=ignored\n",
    )
    .unwrap();
}

fn ack_cfg(hook_url: &str, ack_url: &str) -> WebhookConfig {
    WebhookConfig::mem(
        hook_url.into(),
        KEY.into(),
        None,
        true,
        Some(ack_url.into()),
    )
}

/// The hq delivery receipt, the doorbell's `report_delivery` ported
/// unchanged (the seat marker `webhook.hq-ack` in place of
/// `KOTEK_HQ_ACK=1`): exactly one receipt POST after each successful
/// payload delivery — `{"seat", "message_id"}` with the two Access
/// headers from `~/.config/bll-ingest/env`, User-Agent
/// `bll-seat-mail/1 (Slix)` — and none without the marker. The
/// marker-to-URL wiring goes through `WebhookConfig::load` itself:
/// HOME is a throwaway so the operator's real env file is never read,
/// and since the local receivers cannot speak https (load refuses a
/// `webhook.url` that does not start `https://`), the url stages a
/// placeholder and both POST targets are pointed at the receivers
/// after the load — load's on-disk decisions (payload marker,
/// hq-ack marker) are the production ones. The secrets never reach
/// the log.
#[test]
fn hq_receipt_follows_each_payload_delivery_when_marked() {
    let mut env = lock_env(&[]);
    crate::testutil::with_throwaway_home(&mut env, |_| {
        hq_receipt_follows_each_payload_delivery_when_marked_isolated()
    });
}

fn hq_receipt_follows_each_payload_delivery_when_marked_isolated() {
    let hook = FakeWebhook::start(); // the payload POSTs
    let hq = FakeWebhook::start(); // the receipt POSTs
    let root = kotek_board(&hook.url());
    ingest_env_file();
    std::fs::write(kotek_dir(&root).join("webhook.hq-ack"), b"").unwrap();
    std::fs::write(
        kotek_dir(&root).join(webhook::URL_FILE),
        "https://panel.invalid/\n",
    )
    .unwrap();
    hq_mail(&root, "hello Mariola", "abcdef12", "inbox", false);
    let mut cfg = WebhookConfig::load(&kotek_dir(&root)).unwrap();
    assert!(cfg.payload_mode, "the payload marker loaded");
    assert_eq!(
        cfg.hq_ack_url.as_deref(),
        Some("https://hq.bll.dev/ingest/seat-delivery"),
        "the hq-ack marker stages the ingest URL"
    );
    cfg.url = hook.url();
    cfg.hq_ack_url = Some(hq.url()); // the receiver stands in for the ingest
    assert!(webhook::ring_once(&root, "kotek-grokbot", &cfg, &no_sleep).unwrap());
    assert_eq!(hook.hits().len(), 1, "the payload POST");
    assert_eq!(hq.hits().len(), 1, "exactly one receipt");
    let (headers, body) = hq.hits()[0].clone();
    // The doorbell's json.dumps default separators, field for field.
    assert_eq!(
        body, "{\"seat\": \"kotek-grokbot\", \"message_id\": \"abcdef12\"}",
        "the exact receipt body"
    );
    assert!(
        headers.contains("user-agent: bll-seat-mail/1 (Slix)\n"),
        "{headers}"
    );
    assert!(
        headers.contains("cf-access-client-id: cf-client-123\n"),
        "{headers}"
    );
    assert!(
        headers.contains("cf-access-client-secret: cf-secret-456\n"),
        "{headers}"
    );
    assert!(
        headers.contains("content-type: application/json\n"),
        "{headers}"
    );
    // A delivered id never rides twice, and no stray receipt follows.
    assert!(!webhook::ring_once(&root, "kotek-grokbot", &cfg, &no_sleep).unwrap());
    assert_eq!(hq.hits().len(), 1);
    let log = std::fs::read_to_string(root.join("dispatch.log")).unwrap_or_default();
    assert!(
        !log.contains("cf-client-123") && !log.contains("cf-secret-456"),
        "secrets in the log: {log}"
    );

    // Without the marker load stages no receipt URL at all, and the
    // delivery sends none.
    std::fs::remove_file(kotek_dir(&root).join("webhook.hq-ack")).unwrap();
    hq_mail(&root, "second mail", "999999ab", "inbox", false);
    let mut plain = WebhookConfig::load(&kotek_dir(&root)).unwrap();
    assert!(plain.hq_ack_url.is_none(), "no marker: no receipt URL");
    plain.url = hook.url();
    assert!(webhook::ring_once(&root, "kotek-grokbot", &plain, &no_sleep).unwrap());
    assert_eq!(hook.hits().len(), 2, "the second payload POST");
    assert_eq!(hq.hits().len(), 1, "no marker: no receipt");
}

/// The receipt is best effort, exactly as in the doorbell: a refused
/// (or unsendable) receipt is one attempt, never resent, and the
/// payload delivery stands — the id is delivered and the ring
/// succeeded. HOME is a throwaway; the receipt URL is the local
/// receiver.
#[test]
fn a_failed_hq_receipt_is_best_effort_and_never_resent() {
    let mut env = lock_env(&[]);
    crate::testutil::with_throwaway_home(&mut env, |_| {
        a_failed_hq_receipt_is_best_effort_and_never_resent_isolated()
    });
}

fn a_failed_hq_receipt_is_best_effort_and_never_resent_isolated() {
    let hook = FakeWebhook::start();
    let hq = FakeWebhook::start();
    hq.ctl.lock().unwrap().status = 500; // the ingest refuses
    let root = kotek_board(&hook.url());
    ingest_env_file();
    hq_mail(&root, "uncertain receipt", "abcdef12", "inbox", false);
    let cfg = ack_cfg(&hook.url(), &hq.url());
    assert!(
        webhook::ring_once(&root, "kotek-grokbot", &cfg, &no_sleep).unwrap(),
        "the delivery stands: a failed receipt is not a failed ring"
    );
    assert_eq!(
        webhook::id_list(&kotek_dir(&root).join(webhook::DELIVERED_FILE)),
        ["abcdef12".to_string()],
        "the id is delivered"
    );
    assert_eq!(hq.hits().len(), 1, "one receipt attempt");
    // Never resent: nothing at all is sent for a delivered id.
    assert!(!webhook::ring_once(&root, "kotek-grokbot", &cfg, &no_sleep).unwrap());
    assert_eq!(hq.hits().len(), 1, "the failed receipt is not retried");
    // One failure line, no detail, no secrets.
    let log = std::fs::read_to_string(root.join("dispatch.log")).unwrap_or_default();
    assert!(log.contains("hq receipt abcdef12 failed"), "{log}");
    assert!(
        !log.contains("cf-secret-456") && !log.contains("cf-client-123"),
        "{log}"
    );

    // Missing credentials: the receipt is skipped, the delivery still
    // stands.
    let home = std::env::var_os("HOME")
        .map(std::path::PathBuf::from)
        .expect("HOME set");
    std::fs::remove_file(home.join(".config").join("bll-ingest").join("env")).unwrap();
    hq_mail(&root, "no credentials", "87654321", "inbox", false);
    assert!(webhook::ring_once(&root, "kotek-grokbot", &cfg, &no_sleep).unwrap());
    assert!(
        webhook::id_list(&kotek_dir(&root).join(webhook::DELIVERED_FILE))
            .contains(&"87654321".to_string()),
        "delivered without a receipt"
    );
    assert_eq!(hq.hits().len(), 1, "no receipt without credentials");
}

/// Absolute `Location` (`http://` or `https://`) of a receiver that
/// records a hit only if something actually connects.
fn absolute_location(landed: &FakeWebhook, scheme: &str) -> String {
    format!(
        "{scheme}://{}/landed",
        landed.url().trim_start_matches("http://")
    )
}

/// A 301, 302, or 303 from the receipt URL is an error, and the
/// Location host — absolute `http://` or `https://` — receives no
/// request. HOME is a throwaway so the ingest env is the test's.
#[test]
fn hq_receipt_redirect_is_not_followed() {
    let mut env = lock_env(&[]);
    crate::testutil::with_throwaway_home(&mut env, |_| {
        hq_receipt_redirect_is_not_followed_isolated()
    });
}

fn hq_receipt_redirect_is_not_followed_isolated() {
    ingest_env_file();
    for status in [301_u16, 302, 303] {
        for scheme in ["http", "https"] {
            let hq = FakeWebhook::start();
            let landed = FakeWebhook::start();
            let location = absolute_location(&landed, scheme);
            {
                let mut ctl = hq.ctl.lock().unwrap();
                ctl.status = status;
                ctl.location = Some(location);
            }
            webhook::hq_receipt(&hq.url(), "kotek-grokbot", "abcdef12")
                .expect_err(&format!("a {status} to {scheme}:// is an error"));
            assert_eq!(
                hq.hits().len(),
                1,
                "{status} {scheme}: the receipt URL was requested once"
            );
            assert_eq!(
                landed.hits().len(),
                0,
                "{status} {scheme}: the Location host parsed no request"
            );
            assert_eq!(
                landed.connects(),
                0,
                "{status} {scheme}: the Location host accepted no connection"
            );
        }
    }
}

/// The request that receives the redirect is still the receipt: both
/// Access headers and the `{"seat", "message_id"}` body, on the URL
/// argument, with nothing sent to the Location host.
#[test]
fn hq_receipt_redirect_keeps_the_access_headers_on_the_first_request() {
    let mut env = lock_env(&[]);
    crate::testutil::with_throwaway_home(&mut env, |_| {
        hq_receipt_redirect_keeps_the_access_headers_on_the_first_request_isolated()
    });
}

fn hq_receipt_redirect_keeps_the_access_headers_on_the_first_request_isolated() {
    ingest_env_file();
    let hq = FakeWebhook::start();
    let landed = FakeWebhook::start();
    {
        let mut ctl = hq.ctl.lock().unwrap();
        ctl.status = 302;
        ctl.location = Some(absolute_location(&landed, "https"));
    }
    webhook::hq_receipt(&hq.url(), "kotek-grokbot", "abcdef12")
        .expect_err("the redirect is an error");
    assert_eq!(hq.hits().len(), 1, "the one request, to the URL argument");
    assert_eq!(landed.connects(), 0, "the Location host was not contacted");
    let (headers, body) = hq.hits()[0].clone();
    assert_eq!(
        body, "{\"seat\": \"kotek-grokbot\", \"message_id\": \"abcdef12\"}",
        "the exact receipt body"
    );
    assert!(
        headers.contains("cf-access-client-id: cf-client-123\n"),
        "{headers}"
    );
    assert!(
        headers.contains("cf-access-client-secret: cf-secret-456\n"),
        "{headers}"
    );
}

/// A redirected receipt stays best effort, the same path a 500 takes:
/// `ring_once` returns true, the id stays delivered, the log line is
/// `hq receipt <id> failed` with no status, no Location host, and no
/// secret, and the next ring sends no second receipt.
#[test]
fn hq_receipt_redirect_logs_failure_without_the_secret() {
    let mut env = lock_env(&[]);
    crate::testutil::with_throwaway_home(&mut env, |_| {
        hq_receipt_redirect_logs_failure_without_the_secret_isolated()
    });
}

fn hq_receipt_redirect_logs_failure_without_the_secret_isolated() {
    let hook = FakeWebhook::start();
    let hq = FakeWebhook::start();
    let landed = FakeWebhook::start();
    let host = landed.url().trim_start_matches("http://").to_string();
    {
        let mut ctl = hq.ctl.lock().unwrap();
        ctl.status = 301;
        ctl.location = Some(format!("https://{host}/landed"));
    }
    let root = kotek_board(&hook.url());
    ingest_env_file();
    hq_mail(&root, "redirected receipt", "abcdef12", "inbox", false);
    let cfg = ack_cfg(&hook.url(), &hq.url());
    assert!(
        webhook::ring_once(&root, "kotek-grokbot", &cfg, &no_sleep).unwrap(),
        "the delivery stands: a redirected receipt is not a failed ring"
    );
    assert_eq!(
        webhook::id_list(&kotek_dir(&root).join(webhook::DELIVERED_FILE)),
        ["abcdef12".to_string()],
        "the id is delivered"
    );
    assert_eq!(hq.hits().len(), 1, "one receipt attempt");
    assert_eq!(landed.connects(), 0, "the Location host was not contacted");
    assert!(!webhook::ring_once(&root, "kotek-grokbot", &cfg, &no_sleep).unwrap());
    assert_eq!(hq.hits().len(), 1, "the failed receipt is not retried");
    assert_eq!(landed.connects(), 0, "the retry did not contact Location");
    assert_eq!(hook.hits().len(), 1, "the delivered payload is not resent");
    pin_log(
        &root,
        &[
            "delivered seat=kotek-grokbot id=abcdef12 mode=payload",
            "failure seat=kotek-grokbot hq receipt abcdef12 failed",
        ],
    );
    let log = std::fs::read_to_string(root.join("dispatch.log")).unwrap_or_default();
    assert!(
        !log.contains("cf-secret-456") && !log.contains("cf-client-123"),
        "access values in the log: {log}"
    );
    assert!(!log.contains(&host), "the Location host in the log: {log}");
}

/// A missing ingest env names the exact path it could not read:
/// `$HOME/.config/bll-ingest/env`, HOME read with the `.` fallback,
/// no other spelling.
#[test]
fn a_missing_ingest_env_names_the_home_path() {
    let mut env = lock_env(&[]);
    crate::testutil::with_throwaway_home(&mut env, |_| {
        let home = std::env::var_os("HOME")
            .map(PathBuf::from)
            .expect("HOME set");
        let err =
            webhook::hq_receipt("https://hq.invalid/", "kotek-grokbot", "abcdef12").unwrap_err();
        assert_eq!(
            err,
            format!(
                "no readable {}: No such file or directory (os error 2)",
                home.join(".config")
                    .join("bll-ingest")
                    .join("env")
                    .display()
            ),
            "the error names the HOME-derived path"
        );
    });
}

/// One `rung` line per successful signal ring, and none for anything
/// else: the first ring names the ids it newly covers (in send-time
/// order), a failed ring writes only its `failure` line, a re-ring
/// with nothing new names the present ids, and new mail mid-burst is
/// the only id the next ring's line carries. On main the `Ok(true)`
/// arm logged nothing in signal mode.
#[test]
fn a_successful_signal_ring_logs_one_rung_line() {
    let hook = FakeWebhook::start();
    let root = signal_board(&hook.url());
    let dir = kotek_dir(&root);
    let cfg = WebhookConfig::mem(hook.url(), KEY.into(), None, false, None);
    fresh_mail(&root, "aaaabbbb");
    fresh_mail(&root, "ccccdddd");

    assert_eq!(
        webhook::ring_pass(&root, "kotek-grokbot", &cfg, hour_waits(), &no_sleep).unwrap(),
        RingOutcome::Rang
    );
    pin_log(&root, &["rung seat=kotek-grokbot id=aaaabbbb,ccccdddd"]);

    // A failed ring writes its failure line and no rung line.
    hook.ctl.lock().unwrap().status = 401;
    rewind_deadline(&dir);
    assert_eq!(
        webhook::ring_pass(&root, "kotek-grokbot", &cfg, hour_waits(), &no_sleep).unwrap(),
        RingOutcome::Waiting
    );
    pin_log(
        &root,
        &[
            "rung seat=kotek-grokbot id=aaaabbbb,ccccdddd",
            concat!(
                "failure seat=kotek-grokbot ring attempt 1 failed: ",
                "webhook failed after 3 attempt(s) (HTTP 401) ",
                "(check webhook.auth: one line, \"Bearer <token>\")"
            ),
        ],
    );

    // A re-ring with nothing new names the present ids again.
    hook.ctl.lock().unwrap().status = 0;
    rewind_deadline(&dir);
    assert_eq!(
        webhook::ring_pass(&root, "kotek-grokbot", &cfg, hour_waits(), &no_sleep).unwrap(),
        RingOutcome::Rang
    );
    pin_log(
        &root,
        &[
            "rung seat=kotek-grokbot id=aaaabbbb,ccccdddd",
            concat!(
                "failure seat=kotek-grokbot ring attempt 1 failed: ",
                "webhook failed after 3 attempt(s) (HTTP 401) ",
                "(check webhook.auth: one line, \"Bearer <token>\")"
            ),
            "rung seat=kotek-grokbot id=aaaabbbb,ccccdddd",
        ],
    );

    // New mail mid-burst: the next ring newly covers only it.
    fresh_mail(&root, "eeeeffff");
    rewind_deadline(&dir);
    assert_eq!(
        webhook::ring_pass(&root, "kotek-grokbot", &cfg, hour_waits(), &no_sleep).unwrap(),
        RingOutcome::Rang
    );
    pin_log(
        &root,
        &[
            "rung seat=kotek-grokbot id=aaaabbbb,ccccdddd",
            concat!(
                "failure seat=kotek-grokbot ring attempt 1 failed: ",
                "webhook failed after 3 attempt(s) (HTTP 401) ",
                "(check webhook.auth: one line, \"Bearer <token>\")"
            ),
            "rung seat=kotek-grokbot id=aaaabbbb,ccccdddd",
            "rung seat=kotek-grokbot id=eeeeffff",
        ],
    );
}

/// Held mail is owed by nobody until its lease passes, and owed again
/// the moment it does. While the lease holds, `present_files` is
/// empty, `ring_pass` is idle (no POST, the burst never opens) and
/// `alarm::undelivered` does not fire even for mail whose header `ts`
/// is a month old. Once the file's mtime moves into the past the same
/// file is present again, a `ring_pass` rings it though no new mail
/// arrived, and the next `--lease` prints it again. On main a lease did
/// not exist and the month-old mail paged and rang at once.
#[test]
fn held_mail_is_owed_by_nobody_until_its_lease_passes() {
    let hook = FakeWebhook::start();
    let root = signal_board(&hook.url());
    let dir = kotek_dir(&root);
    let cfg = WebhookConfig::mem(hook.url(), KEY.into(), None, false, None);
    let file = hq_mail(&root, "old held", "abcdef12", "inbox", false);

    // The bot holds: printed, leased in draining/, archived by nobody.
    let mut printed = Vec::new();
    crate::drain::hold(&root, "kotek-grokbot", &mut printed).unwrap();
    assert!(String::from_utf8(printed).unwrap().contains("old held"));
    let staged = dir.join("draining").join(file.file_name().unwrap());
    assert!(crate::drain::leased(&staged));
    assert!(msg::list_msg_dir(&dir.join("archive")).unwrap().is_empty());

    // While the lease holds: nothing present, the pass is idle, no
    // POST, and no undelivered alarm for the month-old held message.
    assert!(webhook::present_files(&dir).is_empty());
    assert_eq!(
        webhook::ring_pass(&root, "kotek-grokbot", &cfg, hour_waits(), &no_sleep).unwrap(),
        RingOutcome::Idle
    );
    assert!(hook.hits().is_empty());
    // The lease's own trace is the only line: who took the mail.
    let raw = std::fs::read_to_string(root.join("dispatch.log")).unwrap();
    let leased_line = raw
        .lines()
        .next()
        .unwrap()
        .split_once(' ')
        .unwrap()
        .1
        .to_string();
    let who = format!(
        " pid={} ppid={} parent=",
        std::process::id(),
        std::os::unix::process::parent_id()
    );
    assert!(
        leased_line.starts_with("leased seat=kotek-grokbot id=abcdef12 until=")
            && leased_line.contains(&who),
        "the lease's trace: {leased_line}"
    );
    pin_log(&root, &[&leased_line]);
    assert!(!root.join("dispatch-alarms.json").exists());

    // The deadline passes (the lease clock is the file's mtime): the
    // same file is present again and the ring fires with no new mail.
    crate::drain::set_mtime(
        &staged,
        std::time::SystemTime::now() - std::time::Duration::from_secs(1),
    )
    .unwrap();
    assert!(!crate::drain::leased(&staged));
    let mut present = std::collections::BTreeSet::new();
    present.insert(file.file_name().unwrap().to_str().unwrap().to_string());
    assert_eq!(webhook::present_files(&dir), present);
    assert_eq!(
        webhook::ring_pass(&root, "kotek-grokbot", &cfg, hour_waits(), &no_sleep).unwrap(),
        RingOutcome::Rang
    );
    assert_eq!(hook.hits().len(), 1, "the ring fired with no new mail");
    // Owed again: the month-old mail pages, then the ring's line.
    pin_log(
        &root,
        &[
            &leased_line,
            "alarm seat=kotek-grokbot cause=undelivered an item has waited over 15 minutes undelivered",
            "rung seat=kotek-grokbot id=abcdef12",
        ],
    );

    // And the next --lease prints it again — under the redelivery
    // line first, since it was shown before.
    let mut printed2 = Vec::new();
    crate::drain::hold(&root, "kotek-grokbot", &mut printed2).unwrap();
    let reprint = String::from_utf8(printed2).unwrap();
    assert!(reprint.contains("old held"));
    assert!(
        reprint.starts_with(
            "[redelivery] check whether you already did this; if so, only run: seat done abcdef12\n"
        ),
        "the reprint starts with the redelivery line: {reprint}"
    );
    assert!(crate::drain::leased(&staged), "re-leased by the new lease");
}

/// Payload mode keeps its `delivered` line and adds no `rung` line: a
/// successful payload ring logs exactly the `undelivered` alarm it
/// inherited (the fixture mail is a month old) plus one `delivered`
/// line per carried id — and never a `rung`.
#[test]
fn a_payload_ring_logs_no_rung_line() {
    let hook = FakeWebhook::start();
    let root = kotek_board(&hook.url());
    hq_mail(&root, "payload only", "abcdef12", "inbox", false);
    let cfg = payload_cfg(&hook.url());
    assert_eq!(
        webhook::ring_pass(&root, "kotek-grokbot", &cfg, hour_waits(), &no_sleep).unwrap(),
        RingOutcome::Rang
    );
    assert_eq!(hook.hits().len(), 1);
    pin_log(
        &root,
        &[
            "alarm seat=kotek-grokbot cause=undelivered an item has waited over 15 minutes undelivered",
            "delivered seat=kotek-grokbot id=abcdef12 mode=payload",
        ],
    );
}

/// A 301, 302, 303, 307, or 308 from `webhook.url` is not a payload
/// delivery. Each status is tried with an absolute `http` and `https`
/// Location (`absolute_location`) whose receiver would answer 200.
/// `ring_once` returns the status, the id is attempted and not
/// delivered, the original URL is hit once, and the Location host
/// accepts no connection.
#[test]
fn payload_redirect_is_not_a_delivery() {
    let mut n = 0u32;
    for status in [301_u16, 302, 303, 307, 308] {
        for scheme in ["http", "https"] {
            n += 1;
            let hook = FakeWebhook::start();
            let landed = FakeWebhook::start();
            {
                let mut ctl = hook.ctl.lock().unwrap();
                ctl.status = status;
                ctl.location = Some(absolute_location(&landed, scheme));
            }
            let root = kotek_board(&hook.url());
            let id = format!("{n:08x}");
            hq_mail(&root, "redirected", &id, "inbox", false);
            let err =
                webhook::ring_once(&root, "kotek-grokbot", &payload_cfg(&hook.url()), &no_sleep)
                    .expect_err(&format!("a {status} to {scheme}:// is not a delivery"));
            assert_eq!(
                err,
                format!("{id}: webhook failed after 1 attempt(s) (HTTP {status})"),
                "{status} {scheme}"
            );
            assert!(
                webhook::id_list(&kotek_dir(&root).join("webhook-attempted.json")).contains(&id),
                "{status} {scheme}: the attempt is recorded before the send"
            );
            assert!(
                !webhook::id_list(&kotek_dir(&root).join(webhook::DELIVERED_FILE)).contains(&id),
                "{status} {scheme}: a redirect is absent from the delivered set"
            );
            assert_eq!(
                hook.hits().len(),
                1,
                "{status} {scheme}: the original URL was requested once"
            );
            assert_eq!(
                landed.hits().len(),
                0,
                "{status} {scheme}: the Location host parsed no request"
            );
            assert_eq!(
                landed.connects(),
                0,
                "{status} {scheme}: the Location host accepted no connection"
            );
        }
    }
}

/// A redirected payload stays unread. Month-old verified hq mail
/// (`hq_mail`, from `inbox`, in `inbox/`) on a `webhook.payload` seat
/// whose URL answers 301 with a Location that would return 200: three
/// due passes send one POST, the id stays out of the delivered set, the
/// undelivered and webhook-failing alarms latch, and `drain::done`
/// refuses the inbox file.
#[test]
fn redirected_payload_stays_undelivered_and_refuses_done() {
    let hook = FakeWebhook::start();
    let landed = FakeWebhook::start();
    {
        let mut ctl = hook.ctl.lock().unwrap();
        ctl.status = 301;
        ctl.location = Some(absolute_location(&landed, "https"));
    }
    let root = kotek_board(&hook.url());
    let seat_name = "kotek-grokbot";
    let id = "abcdef12";
    let path = hq_mail(&root, "month old", id, "inbox", false);
    assert!(
        webhook::verified_hq_mail(&path, &root, seat_name).is_some(),
        "verified hq mail from inbox, still in inbox/"
    );
    assert!(kotek_dir(&root).join("webhook.payload").is_file());
    let cfg = payload_cfg(&hook.url());
    let dir = kotek_dir(&root);
    for n in 1..=3u32 {
        if n > 1 {
            rewind_deadline(&dir);
        }
        assert_eq!(
            webhook::ring_pass(&root, seat_name, &cfg, hour_waits(), &no_sleep).unwrap(),
            RingOutcome::Waiting,
            "ring {n}: a redirect is not a successful ring"
        );
        assert_eq!(hook.hits().len(), 1, "ring {n}: no further POST");
        assert_eq!(landed.hits().len(), 0, "ring {n}: Location parsed nothing");
        assert_eq!(landed.connects(), 0, "ring {n}: Location accepted nothing");
    }
    assert!(
        !webhook::id_list(&dir.join(webhook::DELIVERED_FILE)).contains(&id.to_string()),
        "the redirected id stays out of the delivered set"
    );
    pin_log(
        &root,
        &[
            concat!(
                "alarm seat=kotek-grokbot cause=undelivered ",
                "an item has waited over 15 minutes undelivered"
            ),
            concat!(
                "failure seat=kotek-grokbot ring attempt 1 failed: ",
                "abcdef12: webhook failed after 1 attempt(s) (HTTP 301)"
            ),
            concat!(
                "failure seat=kotek-grokbot ring attempt 2 failed: ",
                "no POST sent: an attempted hq message is still unread"
            ),
            concat!(
                "failure seat=kotek-grokbot ring attempt 3 failed: ",
                "no POST sent: an attempted hq message is still unread"
            ),
            concat!(
                "alarm seat=kotek-grokbot cause=webhook-failing ",
                "3 rings failed in a row ",
                "(no POST sent: an attempted hq message is still unread)"
            ),
        ],
    );
    let alarms = std::fs::read_to_string(root.join("dispatch-alarms.json")).unwrap();
    assert!(alarms.contains("undelivered:kotek-grokbot"), "{alarms}");
    assert!(alarms.contains("webhook-failing:kotek-grokbot"), "{alarms}");
    let mut err = Vec::new();
    let done_err = crate::drain::done(&root, None, &[id.to_string()], &mut err).unwrap_err();
    assert_eq!(
        done_err.to_string(),
        format!("done: id {id} is unread in {seat_name}/inbox; read it first")
    );
    assert!(path.is_file(), "the file stays in inbox/");
}

/// A redirect is not a successful signal ring. The same five statuses
/// and both Location schemes: the first `ring_pass` is the `post` error
/// after 3 hits on the original URL, the Location host is not contacted,
/// and the log is one `failure` line and no `rung`. Three due passes on
/// 301 each log that same `post` text, then latch `webhook-failing`.
/// The mail is `fresh_mail`, so `undelivered` stays quiet.
#[test]
fn signal_redirect_is_not_a_successful_ring() {
    let seat_name = "kotek-grokbot";
    for status in [301_u16, 302, 303, 307, 308] {
        for scheme in ["http", "https"] {
            let hook = FakeWebhook::start();
            let landed = FakeWebhook::start();
            {
                let mut ctl = hook.ctl.lock().unwrap();
                ctl.status = status;
                ctl.location = Some(absolute_location(&landed, scheme));
            }
            let root = signal_board(&hook.url());
            fresh_mail(&root, "sigred01");
            let cfg = WebhookConfig::mem(hook.url(), KEY.into(), None, false, None);
            assert_eq!(
                webhook::ring_pass(&root, seat_name, &cfg, hour_waits(), &no_sleep).unwrap(),
                RingOutcome::Waiting,
                "{status} {scheme}: ring_once's error is not a successful ring"
            );
            assert_eq!(
                load_state(&kotek_dir(&root)).ring.unwrap().failures,
                1,
                "{status} {scheme}: the pass took the Err arm"
            );
            assert_eq!(
                hook.hits().len(),
                3,
                "{status} {scheme}: three attempts, each to the original URL"
            );
            assert_eq!(landed.hits().len(), 0, "{status} {scheme}");
            assert_eq!(landed.connects(), 0, "{status} {scheme}");
            let line = format!(
                "failure seat={seat_name} ring attempt 1 failed: webhook failed after 3 attempt(s) (HTTP {status})"
            );
            pin_log(&root, &[&line]);
        }
    }

    let hook = FakeWebhook::start();
    let landed = FakeWebhook::start();
    {
        let mut ctl = hook.ctl.lock().unwrap();
        ctl.status = 301;
        ctl.location = Some(absolute_location(&landed, "https"));
    }
    let root = signal_board(&hook.url());
    let dir = kotek_dir(&root);
    fresh_mail(&root, "sig301aa");
    let cfg = WebhookConfig::mem(hook.url(), KEY.into(), None, false, None);
    let detail = "webhook failed after 3 attempt(s) (HTTP 301)";
    for n in 1..=3u32 {
        if n > 1 {
            rewind_deadline(&dir);
        }
        assert_eq!(
            webhook::ring_pass(&root, seat_name, &cfg, hour_waits(), &no_sleep).unwrap(),
            RingOutcome::Waiting,
            "ring {n}"
        );
        assert_eq!(
            hook.hits().len(),
            3 * n as usize,
            "ring {n}: 3 attempts per pass, still the original URL"
        );
        assert_eq!(landed.hits().len(), 0, "ring {n}");
        assert_eq!(landed.connects(), 0, "ring {n}");
    }
    let lines = [
        format!("failure seat={seat_name} ring attempt 1 failed: {detail}"),
        format!("failure seat={seat_name} ring attempt 2 failed: {detail}"),
        format!("failure seat={seat_name} ring attempt 3 failed: {detail}"),
        format!("alarm seat={seat_name} cause=webhook-failing 3 rings failed in a row ({detail})"),
    ];
    let expected: Vec<&str> = lines.iter().map(String::as_str).collect();
    pin_log(&root, &expected);
    let alarms = std::fs::read_to_string(root.join("dispatch-alarms.json")).unwrap();
    assert!(
        alarms.contains(&format!("webhook-failing:{seat_name}")),
        "{alarms}"
    );
    assert!(
        !alarms.contains("undelivered:"),
        "fresh signal mail must not latch undelivered: {alarms}"
    );
}
