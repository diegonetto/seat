//! The `webhook` adapter: the Grok bots read the board themselves,
//! so it never runs `receive` and never archives — it rings, and
//! re-rings (1 min doubling to 1 h) until every rung message in
//! `inbox/` or `draining/` has been taken by the bot's read. Two
//! modes: **signal** POSTs `{"schema_version":1,"seat":..,"ts":..,
//! "nonce":..}` HMAC'd with `bridge.key`, never a message body;
//! **payload mode** (enabled by `<seat>/webhook.payload`) carries
//! verified direct mail from the `inbox` seat in the body at most once
//! per message id; everything else gets the signal. A marker file
//! `<seat>/webhook.hq-ack` adds the hq receipt (see `hq_receipt`).
use crate::alarm;
pub(crate) use crate::backoff::Waits as RingWaits;
use crate::backoff::SLICE;
use crate::board;
use crate::dispatch::{route_of, Route};
use crate::dstate::{load_state, log_line, store_state, RingState};
use crate::error::{Result, SeatError};
use crate::identity::Bindings;
use crate::msg;
use crate::seat;
use hmac::{Hmac, Mac};
use sha2::Sha256;
use std::collections::{BTreeSet, HashMap};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::Duration;

const HTTP_TIMEOUT: Duration = Duration::from_secs(10);
const MAX_BODY: usize = 8192; // the cap on a message payload mode carries
const SUPPRESSED: &str = "no POST sent: an attempted hq message is still unread";
/// Where the hq receipt goes, and how long it may take.
const HQ_INGEST_URL: &str = "https://hq.bll.dev/ingest/seat-delivery";
const HQ_RECEIPT_TIMEOUT: Duration = Duration::from_secs(5);

/// The seat-directory file that stages a seat's webhook URL; holding
/// it is what routes an unbound seat to the webhook worker.
pub(crate) const URL_FILE: &str = "webhook.url";
/// The seat-directory record of ids a payload POST delivered (see
/// `id_list`); `done` reads it to retire a delivered inbox id.
pub(crate) const DELIVERED_FILE: &str = "webhook-delivered.json";

/// Re-ring backoff (1 min doubling to 1 h; tests pass something tiny).
pub(crate) const PROD_RING_WAITS: RingWaits = RingWaits {
    first: Duration::from_secs(60),
    max: Duration::from_secs(60 * 60),
};

#[derive(Debug, PartialEq, Eq)]
pub(crate) enum RingOutcome {
    Rang,    // a POST went out; the burst is open
    Waiting, // burst open, next ring not due yet
    Idle,    // nothing to ring: the bot's read took everything
}

#[derive(Clone)]
pub(crate) struct WebhookConfig {
    pub(crate) url: String,
    pub(crate) key: String,
    pub(crate) authorization: Option<String>,
    pub(crate) payload_mode: bool,
    /// Where the hq delivery receipt goes after a payload delivery:
    /// the ingest URL when the seat directory holds the marker file
    /// `webhook.hq-ack` (the same shape as `webhook.payload`), else
    /// None — no receipts. `load` only ever stages the hardcoded
    /// production URL; tests point it at the local receiver.
    pub(crate) hq_ack_url: Option<String>,
}

/// The first line of a config file, trimmed (None when absent/empty).
pub(crate) fn private_line(path: &Path) -> Result<Option<String>> {
    match std::fs::read_to_string(path) {
        Ok(raw) => Ok(raw
            .lines()
            .next()
            .map(|l| l.trim().to_string())
            .filter(|l| !l.is_empty())),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(e) => Err(SeatError::Io(e)),
    }
}

/// Tests load a URL that points at the local plaintext receiver:
/// with `SEAT_WEBHOOK_ALLOW_HTTP` set, an `http://` URL loads too.
/// The seam is compile-time, like `WebhookConfig::mem`'s: only the
/// test build reads the variable, and a shipped binary fails closed
/// on anything but `https://` whatever its environment says.
#[cfg(test)]
fn http_allowed() -> bool {
    std::env::var_os("SEAT_WEBHOOK_ALLOW_HTTP").is_some()
}

/// The production rule: no environment lets `http://` through.
#[cfg(not(test))]
fn http_allowed() -> bool {
    false
}

impl WebhookConfig {
    /// Fail closed like the scripts: no URL/key staged, or a URL not
    /// starting `https://`, is an error and nothing is sent.
    pub(crate) fn load(dir: &Path) -> Result<WebhookConfig> {
        let url = private_line(&dir.join(URL_FILE))?
            .ok_or_else(|| SeatError::Webhook("no webhook.url staged".into()))?;
        let plain_http = http_allowed() && url.starts_with("http://");
        if !url.starts_with("https://") && !plain_http {
            return Err(SeatError::Webhook(
                "webhook.url does not start https://".into(),
            ));
        }
        let key = private_line(&dir.join("bridge.key"))?
            .ok_or_else(|| SeatError::Webhook("no bridge.key staged".into()))?;
        let authorization = private_line(&dir.join("webhook.auth"))?.map(|auth| {
            auth.strip_prefix("Authorization:")
                .map(|rest| rest.trim().to_string())
                .unwrap_or(auth)
        });
        Ok(WebhookConfig {
            url,
            key,
            authorization,
            payload_mode: dir.join("webhook.payload").exists(),
            hq_ack_url: dir
                .join("webhook.hq-ack")
                .exists()
                .then_some(HQ_INGEST_URL.to_string()),
        })
    }

    /// In memory, for tests pointing the POST at a local receiver.
    #[cfg(test)]
    pub(crate) fn mem(
        url: String,
        key: String,
        authorization: Option<String>,
        payload_mode: bool,
        hq_ack_url: Option<String>,
    ) -> WebhookConfig {
        WebhookConfig {
            url,
            key,
            authorization,
            payload_mode,
            hq_ack_url,
        }
    }
}

/// The signal body; the receiver checks the MAC over these exact bytes.
pub(crate) fn signal_body(seat: &str, ts: &str, nonce: &str) -> String {
    format!("{{\"schema_version\":1,\"seat\":\"{seat}\",\"ts\":\"{ts}\",\"nonce\":\"{nonce}\"}}")
}

/// `X-Memo-Signature`: the full HMAC-SHA256 hex digest of the exact
/// body with `bridge.key`.
pub(crate) fn signature_hex(key: &str, body: &str) -> String {
    let mut mac = Hmac::<Sha256>::new_from_slice(key.as_bytes()).expect("hmac takes any key");
    mac.update(body.as_bytes());
    hex::encode(mac.finalize().into_bytes())
}

/// One POST with the shared headers. A signal retries 3x (the
/// script's `2*attempt` backoff between); a payload POST is attempted
/// exactly once (at most once per message). A redirect is not
/// followed: 301, 302, 303, 307, and 308 are this response, and the
/// Location URL is never requested.
pub(crate) fn post(
    cfg: &WebhookConfig,
    body: &str,
    attempts: usize,
    sleeper: &dyn Fn(Duration),
) -> std::result::Result<(), String> {
    // Not `http_agent`: that helper keeps ureq's default of 10
    // redirects, so a 3xx whose Location returns 2xx would count as
    // delivery.
    let agent = ureq::Agent::new_with_config(
        ureq::config::Config::builder()
            .http_status_as_error(false)
            .timeout_global(Some(HTTP_TIMEOUT))
            .max_redirects(0)
            .build(),
    );
    let sig = signature_hex(&cfg.key, body);
    let mut last = String::new();
    for attempt in 1..=attempts {
        let mut req = agent
            .post(&cfg.url)
            .header("Content-Type", "application/json")
            .header("X-Memo-Signature", format!("sha256={sig}").as_str());
        if let Some(auth) = &cfg.authorization {
            req = req.header("Authorization", auth);
        }
        let failed = match req.send(body) {
            Ok(resp) if (200..300).contains(&resp.status().as_u16()) => return Ok(()),
            Ok(resp) => format!("HTTP {}", resp.status().as_u16()),
            Err(e) => e.to_string(),
        };
        last = failed;
        if attempt < attempts {
            sleeper(Duration::from_secs(2 * attempt as u64));
        }
    }
    Err(format!(
        "webhook failed after {attempts} attempt(s) ({last})"
    ))
}

/// The Cloudflare Access service-token pair from
/// `~/.config/bll-ingest/env`: `KEY=VALUE` lines (split at the first `=`), comment and other lines
/// skipped. Missing values are an error that names nothing secret.
/// The same file is read by hq's `scripts/bridge_client.py` (its
/// `ENV_FILE`): a change to its path or shape changes both readers.
fn ingest_env() -> std::result::Result<(String, String), String> {
    let path = board::home_dir()
        .join(".config")
        .join("bll-ingest")
        .join("env");
    let raw = std::fs::read_to_string(&path)
        .map_err(|e| format!("no readable {}: {e}", path.display()))?;
    let mut values = HashMap::new();
    for line in raw.lines() {
        if let Some((name, value)) = line.split_once('=') {
            if !line.starts_with('#') {
                values.insert(name.to_string(), value.to_string());
            }
        }
    }
    match (
        values.get("ACCESS_CLIENT_ID"),
        values.get("ACCESS_CLIENT_SECRET"),
    ) {
        (Some(id), Some(secret)) => Ok((id.clone(), secret.clone())),
        _ => Err("ACCESS_CLIENT_ID/ACCESS_CLIENT_SECRET missing from the ingest env".into()),
    }
}

/// The hq receipt (enabled by the seat marker `webhook.hq-ack`): POST
/// `{"seat", "message_id"}` to the hq ingest URL with the Access
/// service-token headers from `~/.config/bll-ingest/env`, User-Agent
/// `bll-seat-mail/1 (Slix)`, 5 s timeout. Follows no redirect: a 301,
/// 302, or 303 is an error and the Location host is never requested.
/// Best effort — the caller drops a failure (never resends it; the
/// payload delivery stands) — and the secret values never reach a log.
pub(crate) fn hq_receipt(
    url: &str,
    seat: &str,
    message_id: &str,
) -> std::result::Result<(), String> {
    let (client_id, client_secret) = ingest_env()?;
    // Not `http_agent`: that helper keeps ureq's default of 10
    // redirects. Zero here returns the 3xx as this response, so the
    // POST body is not replayed. `RedirectFailed` is ureq's refusal
    // to replay a 307/308 body, and it runs only while a redirect
    // is followed.
    let agent = ureq::Agent::new_with_config(
        ureq::config::Config::builder()
            .http_status_as_error(false)
            .timeout_global(Some(HQ_RECEIPT_TIMEOUT))
            .max_redirects(0)
            .build(),
    );
    // Python `json.dumps` default separators: a space after each colon.
    let body = format!(
        "{{\"seat\": {}, \"message_id\": {}}}",
        serde_json::to_string(seat).unwrap_or_default(),
        serde_json::to_string(message_id).unwrap_or_default()
    );
    let resp = agent
        .post(url)
        .header("Content-Type", "application/json")
        .header("User-Agent", "bll-seat-mail/1 (Slix)")
        .header("CF-Access-Client-Id", client_id.as_str())
        .header("CF-Access-Client-Secret", client_secret.as_str())
        .send(&body);
    match resp {
        Ok(r) if (200..300).contains(&r.status().as_u16()) => Ok(()),
        Ok(r) => Err(format!("HTTP {}", r.status().as_u16())),
        Err(e) => Err(e.to_string()),
    }
}

/// File names in `inbox/` and `draining/`: work the bot's own read
/// owes (it removes both). Leased mail — a file in `draining/` inside
/// its `--lease` deadline, a future mtime — is left out: every caller
/// (the 2 s scan, `ring_pass`, the worker's waits,
/// `alarm::undelivered`, the sleep checks) then sees leased mail as
/// not owed until its deadline passes, and as owed again after it.
pub(crate) fn present_files(dir: &Path) -> BTreeSet<String> {
    let mut present = BTreeSet::new();
    for stage in ["inbox", "draining"] {
        for p in msg::list_msg_dir(&dir.join(stage)).unwrap_or_default() {
            if stage == "draining" && crate::drain::leased(&p) {
                continue;
            }
            if let Some(name) = p.file_name().and_then(|n| n.to_str()) {
                present.insert(name.to_string());
            }
        }
    }
    present
}

/// The message id a mail file name carries: the `<id>` of
/// `<ts>-<id>.msg` — everything after the name's last `-`, with its
/// `.msg` suffix gone.
fn file_id(name: &str) -> &str {
    let stem = name.strip_suffix(".msg").unwrap_or(name);
    stem.rsplit_once('-').map(|(_, id)| id).unwrap_or(stem)
}

/// Is this seat still webhook-routed? The full routing rule, not just
/// the hapi half: a seat in `hapi-sessions.json` is hapi (even with
/// `webhook.url` staged), a seat whose `webhook.url` is gone is pull —
/// either way this worker must step aside, so the scan can hand the
/// seat to the hapi worker or leave it to read when it chooses. The
/// bindings are loaded fresh on every call, so a rebind is seen at once.
pub(crate) fn still_webhook(root: &Path, seat_name: &str) -> bool {
    route_of(root, &Bindings::load(root), seat_name) == Route::Webhook
}

fn now_utc() -> String {
    chrono::Utc::now().format("%Y-%m-%dT%H:%M:%SZ").to_string()
}

/// The payload body: Python's
/// `json.dumps(body, ensure_ascii=False, separators=(",", ":"))` with
/// this exact field order.
pub(crate) fn payload_body(seat: &str, ts: &str, nonce: &str, id: &str, text: &str) -> String {
    let q = |s: &str| serde_json::to_string(s).unwrap_or_else(|_| "\"\"".into());
    format!(
        concat!(
            "{{\"schema_version\":1,\"seat\":{},\"ts\":{},\"nonce\":{},",
            "\"from\":\"inbox\",\"id\":{},\"text\":{},\"thread\":\"inbox\"}}"
        ),
        q(seat),
        q(ts),
        q(nonce),
        q(id),
        q(text)
    )
}

/// Verified direct mail from the hq `inbox` seat: a real file (never a symlink) of at most 8192 bytes, a header
/// with `dest` = this seat, `from` = `inbox`, an 8-lowercase-hex id,
/// and a MAC over `dest|from|id|ts|body` (BOM stripped, no session)
/// keyed by the inbox seat's token. Everything else is None and gets
/// the signal.
pub(crate) fn verified_hq_mail(path: &Path, root: &Path, seat: &str) -> Option<(String, String)> {
    let meta = std::fs::symlink_metadata(path).ok()?;
    if meta.file_type().is_symlink() || !meta.is_file() || meta.len() > MAX_BODY as u64 {
        return None;
    }
    let (header, body) = msg::read_msg(path).ok()?;
    if header.dest != seat || header.from != "inbox" {
        return None;
    }
    let token = msg::read_token(&seat::token_path(&seat::seat_dir(root, "inbox"))).ok()?;
    // No session in the MAC's id slot, even when the header carries
    // one: hq mail is signed over the legacy sessionless form.
    msg::verify_hmac(&token, &header, body.as_bytes(), None)
        .ok()?
        .then_some((header.id, body))
}

/// The at-most-once records (`webhook-attempted.json`,
/// `webhook-delivered.json` in the seat directory): arrays of ids, the
/// last 1000 kept. The whole file is valid or the list is empty.
pub(crate) fn id_list(path: &Path) -> Vec<String> {
    match seat::read_json::<Vec<String>>(path) {
        Some(list) if list.iter().all(|s| msg::valid_msg_id(s)) => list,
        _ => Vec::new(),
    }
}

fn save_id_list(path: &Path, ids: &[String]) -> Result<()> {
    let keep = &ids[ids.len().saturating_sub(1000)..];
    seat::atomic_write_json(path, serde_json::to_string(keep)?)
}

/// The signal ring both modes send: a fresh body — new UTC ts, new
/// 32-hex nonce, in that order — POSTed with the script's 3-attempt
/// retry. `Ok(true)`: a POST went out.
fn ring_signal(
    cfg: &WebhookConfig,
    seat: &str,
    sleeper: &dyn Fn(Duration),
) -> std::result::Result<bool, String> {
    let body = signal_body(
        seat,
        &now_utc(),
        &msg::rand_hex(16).map_err(|e| e.to_string())?,
    );
    post(cfg, &body, 3, sleeper).map(|()| true)
}

/// One ring: the payload for payload seats, the plain signal
/// otherwise. `Ok(true)` — a POST went out; `Ok(false)` — mail waits
/// but nothing was sent (payload mode's suppression); `Err` — a POST
/// was attempted and failed.
pub(crate) fn ring_once(
    root: &Path,
    seat: &str,
    cfg: &WebhookConfig,
    sleeper: &dyn Fn(Duration),
) -> std::result::Result<bool, String> {
    if !cfg.payload_mode {
        return ring_signal(cfg, seat, sleeper);
    }
    let dir = seat::seat_dir(root, seat);
    let (attempted_path, delivered_path) =
        (dir.join("webhook-attempted.json"), dir.join(DELIVERED_FILE));
    let mut attempted = id_list(&attempted_path);
    let mut delivered = id_list(&delivered_path);
    let seen: BTreeSet<String> = attempted.iter().chain(delivered.iter()).cloned().collect();
    let files = msg::list_msg_dir(&dir.join("inbox")).unwrap_or_default();
    let mut pending: Vec<(String, String)> = Vec::new();
    let mut pending_ids: BTreeSet<String> = BTreeSet::new(); // at-most-once per id
    let mut other_mail = files.is_empty(); // nothing in inbox/: still signal
    let mut attempted_hq_still_unread = false;
    for path in &files {
        match verified_hq_mail(path, root, seat) {
            Some((id, text)) if !seen.contains(&id) && pending_ids.insert(id.clone()) => {
                pending.push((id, text))
            }
            Some(_) => attempted_hq_still_unread = true,
            None => other_mail = true,
        }
    }
    if pending.is_empty() {
        // While an attempted hq message is still unread, a signal
        // would make the bot read and answer it twice.
        if other_mail && !attempted_hq_still_unread {
            return ring_signal(cfg, seat, sleeper);
        }
        return Ok(false);
    }
    let mut failures = Vec::new();
    for (id, text) in pending {
        // Attempt-before-send, durable: a record that cannot be
        // persisted stops the POST — a restart must not carry it twice.
        attempted.push(id.clone());
        save_id_list(&attempted_path, &attempted)
            .map_err(|e| format!("recording the attempt failed: {e}"))?;
        let body = payload_body(
            seat,
            &now_utc(),
            &msg::rand_hex(16).map_err(|e| e.to_string())?,
            &id,
            &text,
        );
        match post(cfg, &body, 1, sleeper) {
            Ok(()) => {
                delivered.push(id.clone());
                save_id_list(&delivered_path, &delivered)
                    .map_err(|e| format!("recording the delivery failed: {e}"))?;
                log_line(root, "delivered", seat, &format!("id={id} mode=payload"));
                // The hq receipt (`webhook.hq-ack`), best effort: a
                // failed receipt is dropped — never resent — and the
                // delivery stands. No detail is logged, so no secret
                // can leak.
                if let Some(url) = &cfg.hq_ack_url {
                    if hq_receipt(url, seat, &id).is_err() {
                        log_line(root, "failure", seat, &format!("hq receipt {id} failed"));
                    }
                }
            }
            Err(e) => failures.push(format!("{id}: {e}")),
        }
    }
    if failures.is_empty() {
        Ok(true)
    } else {
        Err(failures.join("; "))
    }
}

/// What a failed ring's `failure` line adds when the receiver
/// refused the auth: the file that fixes it and its one-line format.
/// The hint names the shape, never a secret value.
const AUTH_HINT: &str = "(check webhook.auth: one line, \"Bearer <token>\")";

/// A failed ring's logged detail: an HTTP 401 or 403 ends with the
/// `webhook.auth` hint; every other detail logs exactly as it failed.
fn with_auth_hint(detail: &str) -> String {
    if detail.contains("HTTP 401") || detail.contains("HTTP 403") {
        format!("{detail} {AUTH_HINT}")
    } else {
        detail.to_string()
    }
}

/// Every failed ring logs its `failure` line with the detail; strike
/// 3 and beyond also fire the `webhook-failing` alarm (once per
/// cause — later strikes log their line and stay silent).
fn strike(root: &Path, seat: &str, n: u32, detail: &str) -> Result<()> {
    log_line(
        root,
        "failure",
        seat,
        &format!("ring attempt {n} failed: {}", with_auth_hint(detail)),
    );
    if n >= 3 {
        alarm::fire(
            root,
            Some(seat),
            alarm::WEBHOOK_FAILING,
            &format!("{n} rings failed in a row ({detail})"),
        )
    } else {
        Ok(())
    }
}

/// The re-ring deadline of a burst, `ring.next_at` parsed as rfc3339
/// and normalized to UTC: None when the timestamp is absent or
/// malformed. The two waiters read a None differently, so each keeps
/// its own reading at its call site: `due_at` treats it as due (an
/// open burst must not fall silent on a deadline it cannot read), the
/// worker's wait loop as not yet due (it never rings on its own over
/// a deadline it could not read).
fn ring_deadline(next_at: Option<&str>) -> Option<chrono::DateTime<chrono::Utc>> {
    next_at
        .and_then(|t| chrono::DateTime::parse_from_rfc3339(t).ok())
        .map(|at| at.with_timezone(&chrono::Utc))
}

fn due_at(ring: &RingState, now: chrono::DateTime<chrono::Utc>) -> bool {
    !ring.rung.is_empty() && ring_deadline(ring.next_at.as_deref()).is_none_or(|at| now >= at)
}

/// Should this worker stop waiting and run a pass? The one spelling of
/// the rule both waiters share: a present file the burst has not rung
/// is new mail, and a deadline already read as up makes the pass due.
/// What the two spellings disagree on stays at their call sites:
/// `ring_pass` prunes its rung before this and reads an unreadable
/// deadline as due (`due_at`); the worker's wait loop caches its
/// deadline for the whole wait, treats an unreadable one as not yet
/// due, and wakes when nothing is present (the burst closed externally
/// while it slept).
fn wake_condition(rung: &BTreeSet<&String>, present: &BTreeSet<String>, deadline_up: bool) -> bool {
    present.iter().any(|f| !rung.contains(f)) || deadline_up
}

/// One pass for one webhook seat: ring on a burst of new mail, re-ring
/// with the doubling backoff until every rung message — a file in
/// `inbox/`/`draining/` — has been taken by the bot's read. Three
/// failed rings in a row are the `webhook-failing` alarm; owed mail
/// older than 15 minutes by its header `ts` is `undelivered` (both
/// once per cause).
pub(crate) fn ring_pass(
    root: &Path,
    seat: &str,
    cfg: &WebhookConfig,
    waits: RingWaits,
    sleeper: &dyn Fn(Duration),
) -> Result<RingOutcome> {
    let dir = seat::seat_dir(root, seat);
    let mut state = load_state(&dir);
    let mut ring = state.ring.clone().unwrap_or_default();
    let now = chrono::Utc::now();
    let present = present_files(&seat::seat_dir(root, seat));
    let delivered: BTreeSet<String> = if cfg.payload_mode {
        id_list(&dir.join(DELIVERED_FILE)).into_iter().collect()
    } else {
        BTreeSet::new()
    };
    alarm::undelivered(root, seat, &delivered, &present)?;
    // The previous rung set, read before the prune below: a
    // successful ring's `rung` line names what this ring newly
    // covers, so the covered-before set must survive the prune.
    let prev_rung: BTreeSet<String> = ring.rung.iter().cloned().collect();
    // Prune what the bot's read took; an empty rung set closes the
    // burst and resets the backoff.
    ring.rung.retain(|f| present.contains(f));
    if ring.rung.is_empty() {
        ring = RingState::default();
    }
    let rung: BTreeSet<&String> = ring.rung.iter().collect();
    if !wake_condition(&rung, &present, due_at(&ring, now)) {
        if state.ring != Some(ring.clone()) {
            state.ring = (!ring.rung.is_empty()).then_some(ring);
            store_state(&dir, &state)?;
        }
        return Ok(if state.ring.is_none() {
            RingOutcome::Idle
        } else {
            RingOutcome::Waiting
        });
    }
    let mut rang = false;
    match ring_once(root, seat, cfg, sleeper) {
        Ok(true) => {
            ring.failures = 0;
            alarm::clear(root, Some(seat), alarm::WEBHOOK_FAILING)?;
            // One `rung` line per successful signal ring: the ids of
            // the files this ring newly covers (present minus the
            // previous rung set), or of every present file when a
            // re-ring found nothing new. Payload mode keeps its
            // `delivered` lines and adds nothing.
            if !cfg.payload_mode {
                let mut covered: Vec<&String> =
                    present.iter().filter(|f| !prev_rung.contains(*f)).collect();
                if covered.is_empty() {
                    covered = present.iter().collect();
                }
                let ids = covered
                    .iter()
                    .map(|f| file_id(f))
                    .collect::<Vec<_>>()
                    .join(",");
                log_line(root, "rung", seat, &format!("id={ids}"));
            }
            rang = true;
        }
        Err(detail) => {
            ring.failures += 1;
            strike(root, seat, ring.failures, &detail)?;
        }
        // Suppression after a failed POST in this burst: still failing.
        Ok(false) if ring.failures > 0 => {
            ring.failures += 1;
            strike(root, seat, ring.failures, SUPPRESSED)?;
        }
        Ok(false) => {} // suppression working: no POST, no failure
    }
    ring.rung = present.into_iter().collect();
    let base = if ring.backoff_ms == 0 {
        waits.first
    } else {
        Duration::from_millis(ring.backoff_ms).saturating_mul(2)
    };
    let backoff = base.min(waits.max);
    ring.backoff_ms = backoff.as_millis() as u64;
    ring.next_at =
        Some((now + chrono::TimeDelta::from_std(backoff).unwrap_or_default()).to_rfc3339());
    state.ring = Some(ring);
    store_state(&dir, &state)?;
    Ok(if rang {
        RingOutcome::Rang
    } else {
        RingOutcome::Waiting
    })
}

/// The wait after a ring skipped for a config that would not load:
/// the skipped ring wrote no state, so the burst's own deadline —
/// kept as it was, else its kept backoff, else the first wait —
/// paces the next attempt. Only stop and a route change end the wait
/// early; the worker neither spins on the broken files nor dies with
/// mail still owed a ring.
fn wait_skipped_ring(root: &Path, dir: &Path, seat: &str, stop: &AtomicBool, waits: RingWaits) {
    let ring = load_state(dir).ring.unwrap_or_default();
    let now = chrono::Utc::now();
    let retry_in = ring_deadline(ring.next_at.as_deref())
        .filter(|at| *at > now)
        .map(|at| at - now)
        .or_else(|| {
            (ring.backoff_ms > 0).then(|| {
                chrono::TimeDelta::from_std(Duration::from_millis(ring.backoff_ms))
                    .unwrap_or_default()
            })
        })
        .or_else(|| chrono::TimeDelta::from_std(waits.first).ok())
        .unwrap_or_default();
    let retry_at = now + retry_in;
    while chrono::Utc::now() < retry_at {
        if stop.load(Ordering::SeqCst) || !still_webhook(root, seat) {
            return;
        }
        std::thread::sleep(SLICE);
    }
}

/// The worker body: pass after pass while the burst is open, sleeping
/// to the next re-ring and woken at once by new mail. Idle or a route
/// change (the seat became hapi-bound — the scan spawns the hapi
/// worker instead — or `webhook.url` was removed, the seat falling
/// back to pull) ends it; the scan retries in 2 s. The first pass
/// always runs even with stop already set (`--once` sets stop
/// immediately after spawning, and the worker it spawned must still
/// ring once before it returns); stop ends the loop only after a
/// completed pass. `cfg` overrides the on-disk config (tests point
/// the POST at a local receiver); without it the seat's webhook files
/// are re-read before every pass, so a corrected file takes effect at
/// the next ring — a load that fails logs one `failure` line, sends
/// nothing, leaves the burst and its backoff exactly as they were,
/// and the worker lives on to try the next due ring.
pub(crate) fn worker_loop(
    root: PathBuf,
    seat: String,
    stop: Arc<AtomicBool>,
    waits: RingWaits,
    cfg: Option<WebhookConfig>,
) {
    let dir = seat::seat_dir(&root, &seat);
    let sleeper = |d: Duration| std::thread::sleep(d);
    let mut first = true;
    loop {
        if (!first && stop.load(Ordering::SeqCst)) || !still_webhook(&root, &seat) {
            return;
        }
        let loaded = match &cfg {
            Some(override_cfg) => Ok(override_cfg.clone()),
            None => WebhookConfig::load(&dir),
        };
        let pass_cfg = match loaded {
            Ok(cfg) => cfg,
            Err(e) => {
                if present_files(&dir).is_empty() {
                    return; // the bot read the burst: nothing owes a ring
                }
                log_line(&root, "failure", &seat, &e.to_string());
                first = false; // a skipped pass counts: stop may end the loop
                wait_skipped_ring(&root, &dir, &seat, &stop, waits);
                continue;
            }
        };
        match ring_pass(&root, &seat, &pass_cfg, waits, &sleeper) {
            Ok(RingOutcome::Idle) => return,
            Ok(_) => {}
            Err(e) => {
                log_line(&root, "failure", &seat, &e.to_string());
                return;
            }
        }
        // A pass completed: stop may end the loop from here on.
        first = false;
        // Sleep to the next re-ring, woken early by new mail, a route
        // change or stop; the burst closing externally also wakes. The
        // deadline is the one cached here for the whole wait: a
        // `next_at` rewritten on disk while the worker sleeps does not
        // move it.
        let deadline = ring_deadline(
            load_state(&dir)
                .ring
                .as_ref()
                .and_then(|r| r.next_at.as_deref()),
        );
        loop {
            if stop.load(Ordering::SeqCst) || !still_webhook(&root, &seat) {
                return;
            }
            let state = load_state(&dir);
            let rung: BTreeSet<&String> = state
                .ring
                .as_ref()
                .map(|r| r.rung.iter().collect())
                .unwrap_or_default();
            let present = present_files(&seat::seat_dir(&root, &seat));
            if present.is_empty()
                || wake_condition(
                    &rung,
                    &present,
                    deadline.is_some_and(|d| chrono::Utc::now() >= d),
                )
            {
                break;
            }
            std::thread::sleep(SLICE);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::testutil::temp_root;
    use std::os::unix::fs::PermissionsExt;

    /// The full bytes `save_id_list` writes: compact JSON, exactly one
    /// trailing newline, mode 0600 — and only the last 1000 ids kept.
    #[test]
    fn save_id_list_pins_full_bytes_and_the_last_1000() {
        let dir = temp_root("webhook-id-list");
        let path = dir.join("webhook-attempted.json");
        save_id_list(&path, &["abcdef12".into(), "feedface".into()]).unwrap();
        assert_eq!(
            std::fs::read_to_string(&path).unwrap(),
            "[\"abcdef12\",\"feedface\"]\n",
            "compact JSON, exactly one trailing newline"
        );
        assert_eq!(
            std::fs::metadata(&path).unwrap().permissions().mode() & 0o777,
            0o600
        );
        let many: Vec<String> = (0..1002).map(|i| format!("{i:08x}")).collect();
        save_id_list(&path, &many).unwrap();
        let kept: Vec<String> = (2..1002).map(|i| format!("\"{i:08x}\"")).collect();
        assert_eq!(
            std::fs::read_to_string(&path).unwrap(),
            format!("[{}]\n", kept.join(",")),
            "the oldest ids beyond 1000 are dropped"
        );
    }

    fn ring_state(rung: &[&str], next_at: Option<&str>) -> RingState {
        RingState {
            rung: rung.iter().map(|s| s.to_string()).collect(),
            next_at: next_at.map(str::to_string),
            ..Default::default()
        }
    }

    /// The auth hint, the whole three-case rule, through `strike`
    /// itself: a 401 detail and a 403 detail each end with the
    /// `webhook.auth` hint — the file and its one-line format, never
    /// a secret value — and a 500 (like every other detail) logs
    /// exactly as it failed.
    #[test]
    fn the_failure_detail_carries_the_auth_hint_for_401_and_403_only() {
        let root = temp_root("webhook-auth-hint");
        strike(
            &root,
            "kotek-grokbot",
            1,
            "webhook failed after 3 attempt(s) (HTTP 401)",
        )
        .unwrap();
        strike(
            &root,
            "kotek-grokbot",
            1,
            "abcdef12: webhook failed after 1 attempt(s) (HTTP 403)",
        )
        .unwrap();
        strike(
            &root,
            "kotek-grokbot",
            1,
            "abcdef12: webhook failed after 1 attempt(s) (HTTP 500)",
        )
        .unwrap();
        let raw = std::fs::read_to_string(root.join("dispatch.log")).unwrap();
        let tails: Vec<&str> = raw
            .strip_suffix('\n')
            .unwrap()
            .split('\n')
            .map(|l| l.split_once(' ').unwrap().1)
            .collect();
        assert_eq!(
            tails,
            [
                "failure seat=kotek-grokbot ring attempt 1 failed: webhook failed after 3 attempt(s) (HTTP 401) (check webhook.auth: one line, \"Bearer <token>\")",
                "failure seat=kotek-grokbot ring attempt 1 failed: abcdef12: webhook failed after 1 attempt(s) (HTTP 403) (check webhook.auth: one line, \"Bearer <token>\")",
                "failure seat=kotek-grokbot ring attempt 1 failed: abcdef12: webhook failed after 1 attempt(s) (HTTP 500)",
            ],
            "the complete log minus the stamps"
        );
        assert!(!raw.contains("Bearer tok-"), "no secret is ever logged");
        assert!(
            !root.join("dispatch-alarms.json").exists(),
            "no alarm before strike 3"
        );
    }

    /// `due_at`'s whole truth table, the ring-pass half of the wake
    /// rule: only an open burst (a nonempty rung) can be due; inside
    /// an open burst a missing or malformed `next_at` reads as due (the
    /// burst must not fall silent on a deadline it cannot read), a
    /// readable one is due at the exact boundary `now == at` and after
    /// but not before, and a non-UTC offset names the same instant.
    #[test]
    fn due_at_pins_missing_invalid_and_boundary_deadlines() {
        let now = chrono::Utc::now();
        // An open burst: a missing or malformed deadline is due.
        assert!(due_at(&ring_state(&["a"], None), now));
        assert!(due_at(&ring_state(&["a"], Some("not-a-timestamp")), now));
        // The boundary is inclusive: due at `now == at`, not before.
        assert!(due_at(
            &ring_state(&["a"], Some(now.to_rfc3339().as_str())),
            now
        ));
        assert!(!due_at(
            &ring_state(
                &["a"],
                Some((now + chrono::TimeDelta::seconds(60)).to_rfc3339().as_str())
            ),
            now
        ));
        assert!(due_at(
            &ring_state(
                &["a"],
                Some((now - chrono::TimeDelta::seconds(60)).to_rfc3339().as_str())
            ),
            now
        ));
        // A +02:00 offset is the same instant, not the same wall time.
        let offset = chrono::FixedOffset::east_opt(2 * 3600).unwrap();
        assert!(due_at(
            &ring_state(
                &["a"],
                Some(
                    (now - chrono::TimeDelta::hours(2))
                        .with_timezone(&offset)
                        .to_rfc3339()
                        .as_str()
                )
            ),
            now
        ));
        // No burst (an empty rung): never due, whatever the deadline.
        assert!(!due_at(&ring_state(&[], None), now));
        assert!(!due_at(&ring_state(&[], Some("2000-01-01T00:00:00Z")), now));
    }
}
