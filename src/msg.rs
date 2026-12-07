use crate::error::{Result, SeatError};
use chrono::Utc;
use hmac::{Hmac, Mac};
use serde::{Deserialize, Serialize};
use sha2::Sha256;
use std::fs::OpenOptions;
use std::io::{Read, Write};
use std::os::unix::fs::OpenOptionsExt;
use std::path::{Path, PathBuf};

pub type HmacSha256 = Hmac<Sha256>;

/// Token files hold 16 random bytes as 32 hex chars (mode 0600, O_EXCL).
pub const TOKEN_HEX_LEN: usize = 32;
/// Message id: 4 random bytes as 8 hex chars.
pub const ID_HEX_LEN: usize = 8;

const BOM: &[u8] = &[0xEF, 0xBB, 0xBF];

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Header {
    pub dest: String,
    pub from: String,
    pub id: String,
    pub ts: String,
    pub hmac: String,
    /// Optional sender session id (the unbound sender's
    /// `HAPI_SESSION_ID`). Absent on every message written before the
    /// identity rule and on every bound sender's message; covered by
    /// the HMAC like the other header fields when present (fed to the
    /// MAC inside the id slot: `dest|from|<id>:<session>|ts|body`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub session: Option<String>,
}

/// Strip a leading UTF-8 BOM from a body before MACing (write and verify
/// both strip, so a BOM in a body never breaks verification).
pub fn strip_bom(bytes: &[u8]) -> &[u8] {
    match bytes.strip_prefix(BOM) {
        Some(rest) => strip_bom(rest),
        None => bytes,
    }
}

/// A message id is exactly `ID_HEX_LEN` **lowercase** hex characters.
/// Anything else in a header is an unreadable message (quarantined by
/// the receive path), and is never written.
pub fn valid_msg_id(id: &str) -> bool {
    id.len() == ID_HEX_LEN
        && id
            .bytes()
            .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
}

/// The optional `session` header is 1-64 characters of `[A-Za-z0-9-]`.
/// Anything else in a header is an unreadable message (quarantined by
/// the receive path), and is never written — a malformed
/// `HAPI_SESSION_ID` is refused at `send`/`post` time instead of being
/// published and then quarantined on read.
pub fn valid_session(session: &str) -> bool {
    !session.is_empty()
        && session.len() <= 64
        && session
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'-')
}

fn random_bytes(n: usize) -> Result<Vec<u8>> {
    let mut f = std::fs::File::open("/dev/urandom")?;
    let mut buf = vec![0u8; n];
    f.read_exact(&mut buf)?;
    Ok(buf)
}

/// `n` random bytes as 2n lowercase hex chars (ids, webhook nonces).
pub fn rand_hex(n: usize) -> Result<String> {
    Ok(hex::encode(random_bytes(n)?))
}

/// MAC input is `dest|from|id|ts|body` with the body BOM-stripped, and
/// the optional `session` value lives **in the id slot**, joined by a
/// colon: `dest|from|<id>:<session>|ts|body` when present. A message id
/// is exactly 8 lowercase hex characters and can never contain `:`, so
/// the absent form (`dest|from|id|ts|body`) is byte-identical to the
/// old format (every existing message still verifies) while the two
/// forms can never collide: feeding the session after the body let a
/// body ending in `|X` impersonate `session = X`, because the body
/// itself may contain `|`. In the id slot the field cannot be spoofed
/// from the body.
fn mac_update(mac: &mut HmacSha256, header: &Header, body: &[u8], session: Option<&str>) {
    mac.update(header.dest.as_bytes());
    mac.update(b"|");
    mac.update(header.from.as_bytes());
    mac.update(b"|");
    mac.update(header.id.as_bytes());
    if let Some(s) = session {
        mac.update(b":");
        mac.update(s.as_bytes());
    }
    mac.update(b"|");
    mac.update(header.ts.as_bytes());
    mac.update(b"|");
    mac.update(strip_bom(body));
}

fn token_key(token_hex: &str) -> Result<Vec<u8>> {
    hex::decode(token_hex.trim()).map_err(|_| SeatError::BadToken("sender".to_string()))
}

/// HMAC-SHA256 **full** hex digest (64 chars), keyed by the sender
/// token, over the header's own fields — the `hmac` field it carries
/// is ignored; this mints it.
pub fn compute_hmac(token_hex: &str, header: &Header, body: &[u8]) -> Result<String> {
    let key = token_key(token_hex)?;
    let mut mac =
        HmacSha256::new_from_slice(&key).map_err(|_| SeatError::BadToken("sender".to_string()))?;
    mac_update(&mut mac, header, body, header.session.as_deref());
    Ok(hex::encode(mac.finalize().into_bytes()))
}

/// Constant-time verification via `hmac::Mac::verify_slice`, against
/// the `hmac` field the header claims. `session` is what the MAC's id
/// slot is fed: `header.session.as_deref()` on the message path
/// (`verify_msg`), `None` where the legacy, sessionless form is pinned
/// (the webhook's hq mail). A truncated or malformed MAC claim simply
/// does not verify — decided before the token, so a malformed claim is
/// `Ok(false)` even for an invalid token.
pub fn verify_hmac(
    token_hex: &str,
    header: &Header,
    body: &[u8],
    session: Option<&str>,
) -> Result<bool> {
    let Ok(tag) = hex::decode(header.hmac.trim()) else {
        return Ok(false);
    };
    let key = token_key(token_hex)?;
    let mut mac =
        HmacSha256::new_from_slice(&key).map_err(|_| SeatError::BadToken("sender".to_string()))?;
    mac_update(&mut mac, header, body, session);
    Ok(mac.verify_slice(&tag).is_ok())
}

/// Mint a seat token: 16 random bytes, hex-encoded (32 hex chars),
/// written mode 0600 with O_CREAT|O_EXCL. Existing token files are an
/// error — tokens are minted exactly once per seat.
pub fn mint_token(path: &Path) -> Result<String> {
    let hex_str = hex::encode(random_bytes(TOKEN_HEX_LEN / 2)?);
    let mut f = OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(0o600)
        .open(path)?;
    f.write_all(hex_str.as_bytes())?;
    Ok(hex_str)
}

pub fn read_token(path: &Path) -> Result<String> {
    let raw = std::fs::read_to_string(path)?;
    Ok(raw.trim().to_string())
}

/// Board timestamp used in both filename and header:
/// `YYYYMMDDTHHMMSS.ffffff` (lexicographically sortable).
pub fn now_ts() -> String {
    Utc::now().format("%Y%m%dT%H%M%S%.6f").to_string()
}

pub fn new_id() -> Result<String> {
    Ok(hex::encode(random_bytes(ID_HEX_LEN / 2)?))
}

pub fn filename_for(ts: &str, id: &str) -> String {
    format!("{ts}-{id}.msg")
}

/// Write a `.msg` file: line 1 JSON header, blank line, raw body.
/// `session` is the optional sender-session header value, MAC'd inside
/// the id slot (`<id>:<session>`); `None` writes none, exactly the old
/// format. A malformed session value is refused here — never
/// published. Returns the path and the header that was written.
pub fn write_msg(
    dir: &Path,
    dest: &str,
    from: &str,
    token_hex: &str,
    body: &str,
    session: Option<&str>,
) -> Result<(PathBuf, Header)> {
    if let Some(s) = session.filter(|s| !valid_session(s)) {
        return Err(SeatError::BadHeader(format!(
            "session id {s:?} is not 1-64 characters of [A-Za-z0-9-]"
        )));
    }
    let ts = now_ts();
    let id = new_id()?;
    let mut header = Header {
        dest: dest.to_string(),
        from: from.to_string(),
        id,
        ts,
        hmac: String::new(),
        session: session.map(str::to_string),
    };
    header.hmac = compute_hmac(token_hex, &header, body.as_bytes())?;
    let mut path = dir.join(filename_for(&header.ts, &header.id));
    // Same-microsecond + same random id is vanishingly rare, but never
    // clobber: regenerate until the name is free.
    for _ in 0..8 {
        if !path.exists() {
            break;
        }
        header.id = new_id()?;
        header.ts = now_ts();
        header.hmac = compute_hmac(token_hex, &header, body.as_bytes())?;
        path = dir.join(filename_for(&header.ts, &header.id));
    }
    let content = format!("{}\n\n{}", serde_json::to_string(&header)?, body);
    // Atomic publish: write a dot-prefixed `.tmp` scratch name in the
    // SAME directory (not ending in `.msg`, so a concurrent read —
    // which only lists `*.msg` — never sees a half-written message),
    // fsync, then rename into place.
    let tmp = dir.join(format!(".{}.tmp", filename_for(&header.ts, &header.id)));
    let mut f = OpenOptions::new().write(true).create_new(true).open(&tmp)?;
    f.write_all(content.as_bytes())?;
    f.sync_all()?;
    std::fs::rename(&tmp, &path)?;
    Ok((path, header))
}

/// Read a `.msg` file into (header, body). Corrupt headers are a named
/// error, not a panic. A header whose `id` is not exactly
/// `ID_HEX_LEN` lowercase hex, or whose `session` is not 1-64
/// characters of `[A-Za-z0-9-]`, is refused the same way: an
/// unreadable message the receive path quarantines.
pub fn read_msg(path: &Path) -> Result<(Header, String)> {
    let raw = std::fs::read(path)?;
    let split = raw
        .windows(2)
        .position(|w| w == b"\n\n")
        .ok_or_else(|| SeatError::BadBody {
            path: path.to_path_buf(),
        })?;
    let (head, body) = (&raw[..split], &raw[split + 2..]);
    let header: Header = serde_json::from_slice(head).map_err(|source| SeatError::CorruptMsg {
        path: path.to_path_buf(),
        source,
    })?;
    if !valid_msg_id(&header.id) {
        return Err(SeatError::BadHeader(format!(
            "message id {:?} is not {} lowercase hex characters",
            header.id, ID_HEX_LEN
        )));
    }
    if let Some(s) = header.session.as_deref().filter(|s| !valid_session(s)) {
        return Err(SeatError::BadHeader(format!(
            "session id {s:?} is not 1-64 characters of [A-Za-z0-9-]"
        )));
    }
    let body = String::from_utf8(body.to_vec()).map_err(|_| SeatError::BadBody {
        path: path.to_path_buf(),
    })?;
    Ok((header, body))
}

/// Read a message and verify its MAC with the sender's token. The
/// header's optional `session` field (absent on old messages) is fed
/// to the MAC inside the id slot when present.
///
/// Test-only: nothing outside the suite calls it, and a binary crate
/// warns on a `pub` function the build itself does not use.
#[cfg(test)]
pub fn verify_msg(path: &Path, sender_token: &str) -> Result<bool> {
    let (header, body) = read_msg(path)?;
    verify_hmac(
        sender_token,
        &header,
        body.as_bytes(),
        header.session.as_deref(),
    )
}

/// List `*.msg` files in a directory, oldest first (filenames are
/// timestamp-prefixed and sortable). A missing directory is an empty
/// inbox, not an error.
pub fn list_msg_dir(dir: &Path) -> Result<Vec<PathBuf>> {
    let mut names: Vec<PathBuf> = match std::fs::read_dir(dir) {
        Ok(entries) => entries
            .filter_map(|e| e.ok())
            .map(|e| e.path())
            .filter(|p| {
                p.file_name()
                    .and_then(|n| n.to_str())
                    .is_some_and(|n| n.ends_with(".msg"))
            })
            .collect(),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(Vec::new()),
        Err(e) => return Err(SeatError::Io(e)),
    };
    names.sort();
    Ok(names)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::testutil::temp_root;
    use std::os::unix::fs::PermissionsExt;

    /// A header with the given fields and an empty `hmac`, for tests
    /// that sign it with `compute_hmac` or pin a claim in it.
    fn head(dest: &str, from: &str, id: &str, ts: &str, session: Option<&str>) -> Header {
        Header {
            dest: dest.into(),
            from: from.into(),
            id: id.into(),
            ts: ts.into(),
            hmac: String::new(),
            session: session.map(str::to_string),
        }
    }

    #[test]
    fn good_mac_verifies() {
        let root = temp_root("msg-good");
        let token = mint_token(&root.join("token")).unwrap();
        let (path, header) =
            write_msg(&root, "beta", "alpha", &token, "hello board", None).unwrap();

        // Layout: JSON header line, blank line, raw body.
        let raw = std::fs::read_to_string(&path).unwrap();
        let mut parts = raw.splitn(3, '\n');
        let head_line = parts.next().unwrap();
        assert!(serde_json::from_str::<Header>(head_line).is_ok());
        assert_eq!(parts.next().unwrap(), "");
        assert_eq!(parts.next().unwrap(), "hello board");

        // Filename: <YYYYMMDDTHHMMSS.ffffff>-<8-hex-id>.msg
        let name = path.file_name().unwrap().to_str().unwrap();
        assert!(check_filename(name));

        // The MAC is the full SHA-256 digest as 64 hex chars, never
        // truncated.
        assert_eq!(header.hmac.len(), 64);
        assert!(header.hmac.chars().all(|c| c.is_ascii_hexdigit()));
        assert!(verify_msg(&path, &token).unwrap());
    }

    #[test]
    fn write_msg_publishes_atomically_no_tmp_left() {
        let root = temp_root("msg-atomic");
        let token = mint_token(&root.join("token")).unwrap();
        let (path, _) = write_msg(&root, "beta", "alpha", &token, "atomic body", None).unwrap();
        assert!(verify_msg(&path, &token).unwrap());
        // The scratch name is gone: only the final .msg (plus the token)
        // remains, and no non-.msg name lingers for a read to trip on.
        let leftovers: Vec<String> = std::fs::read_dir(&root)
            .unwrap()
            .filter_map(|e| e.ok())
            .map(|e| e.file_name().to_string_lossy().to_string())
            .filter(|n| !n.ends_with(".msg") && n != "token")
            .collect();
        assert!(
            leftovers.is_empty(),
            "leftover scratch files: {leftovers:?}"
        );
    }

    fn check_filename(name: &str) -> bool {
        // 8 date + 'T' + 6 time + '.' + 6 micros + '-' + 8 hex + ".msg"
        let bytes = name.as_bytes();
        if bytes.len() != 8 + 1 + 6 + 1 + 6 + 1 + 8 + 4 {
            return false;
        }
        if &name[8..9] != "T"
            || &name[15..16] != "."
            || &name[22..23] != "-"
            || &name[31..] != ".msg"
        {
            return false;
        }
        name[..8].bytes().all(|b| b.is_ascii_digit())
            && name[9..15].bytes().all(|b| b.is_ascii_digit())
            && name[16..22].bytes().all(|b| b.is_ascii_digit())
            && name[23..31].bytes().all(|b| b.is_ascii_hexdigit())
    }

    #[test]
    fn dest_mismatch_does_not_verify() {
        let token = hex::encode([7u8; 16]);
        let mut h = head("beta", "alpha", "id1", "ts1", None);
        h.hmac = compute_hmac(&token, &h, b"hi").unwrap();
        assert!(verify_hmac(&token, &h, b"hi", None).unwrap());
        let mut other_dest = h.clone();
        other_dest.dest = "gamma".to_string();
        assert!(!verify_hmac(&token, &other_dest, b"hi", None).unwrap());
        // Wrong key also fails.
        let other = hex::encode([8u8; 16]);
        assert!(!verify_hmac(&other, &h, b"hi", None).unwrap());
    }

    #[test]
    fn bom_in_body_does_not_break_verify() {
        let root = temp_root("msg-bom");
        let token = mint_token(&root.join("token")).unwrap();
        let body = "\u{feff}hello".to_string();
        let (path, _) = write_msg(&root, "beta", "alpha", &token, &body, None).unwrap();
        assert!(verify_msg(&path, &token).unwrap());
        // Direct: MAC of stripped body verifies against BOM'd body and vice versa.
        let mut h = head("b", "a", "i", "t", None);
        h.hmac = compute_hmac(&token, &h, "\u{feff}x".as_bytes()).unwrap();
        assert!(verify_hmac(&token, &h, b"x", None).unwrap());
        assert!(strip_bom(BOM) == b"".as_slice());
    }

    #[test]
    fn truncated_16_hex_mac_is_rejected() {
        let token = hex::encode([1u8; 16]);
        let mut h = head("beta", "alpha", "id9", "ts9", None);
        h.hmac = compute_hmac(&token, &h, b"body").unwrap();
        assert_eq!(h.hmac.len(), 64);
        let mut claim = h.clone();
        claim.hmac = h.hmac[..16].to_string();
        assert!(!verify_hmac(&token, &claim, b"body", None).unwrap());
        // Any 16-hex claim is too short to verify.
        claim.hmac = "a".repeat(16);
        assert!(!verify_hmac(&token, &claim, b"body", None).unwrap());
    }

    #[test]
    fn tampered_body_does_not_verify() {
        let root = temp_root("msg-tamper");
        let token = mint_token(&root.join("token")).unwrap();
        let (path, _) = write_msg(&root, "beta", "alpha", &token, "original", None).unwrap();
        let raw = std::fs::read_to_string(&path).unwrap();
        std::fs::write(&path, raw.replace("original", "tampered")).unwrap();
        assert!(!verify_msg(&path, &token).unwrap());
    }

    #[test]
    fn token_is_32_hex_mode_0600_and_exclusive() {
        let root = temp_root("msg-token");
        let tpath = root.join("token");
        let token = mint_token(&tpath).unwrap();
        assert_eq!(token.len(), TOKEN_HEX_LEN);
        assert!(token.chars().all(|c| c.is_ascii_hexdigit()));
        let mode = std::fs::metadata(&tpath).unwrap().permissions().mode();
        assert_eq!(mode & 0o777, 0o600);
        // O_EXCL: a second mint must fail, and must not clobber.
        assert!(mint_token(&tpath).is_err());
        assert_eq!(read_token(&tpath).unwrap(), token);
        // Bad token hex is a named error, not a panic.
        assert!(matches!(
            compute_hmac("nothex", &head("b", "a", "i", "t", None), b"x"),
            Err(SeatError::BadToken(_))
        ));
    }

    #[test]
    fn corrupt_header_is_named_error() {
        let root = temp_root("msg-corrupt");
        let p = root.join("x.msg");
        std::fs::write(&p, "not json\n\nbody").unwrap();
        assert!(matches!(read_msg(&p), Err(SeatError::CorruptMsg { .. })));
        std::fs::write(&p, "{\"dest\":\"a\"}").unwrap();
        assert!(matches!(read_msg(&p), Err(SeatError::BadBody { .. })));
    }

    #[test]
    fn session_header_is_written_covered_by_mac_and_readable() {
        let root = temp_root("msg-session");
        let token = mint_token(&root.join("token")).unwrap();
        let (path, header) = write_msg(
            &root,
            "beta",
            "alpha",
            &token,
            "with session",
            Some("sess-42"),
        )
        .unwrap();
        assert_eq!(header.session.as_deref(), Some("sess-42"));
        // read_msg exposes it.
        let (back, body) = read_msg(&path).unwrap();
        assert_eq!(back.session.as_deref(), Some("sess-42"));
        assert_eq!(body, "with session");
        // The raw header line carries the field.
        let raw = std::fs::read_to_string(&path).unwrap();
        assert!(raw.contains("\"session\":\"sess-42\""), "{raw}");
        // It verifies — the MAC covered the session value.
        assert!(verify_msg(&path, &token).unwrap());

        // Tampering the session value breaks the MAC.
        std::fs::write(&path, raw.replace("sess-42", "sess-99")).unwrap();
        assert!(!verify_msg(&path, &token).unwrap());
    }

    /// The session cannot be moved into the body (or back) without
    /// breaking the MAC: it is MAC'd inside the id slot, and an id can
    /// never contain `:`. Feeding the session after the body let a body ending in `|X` collide with
    /// `session = X`, because a body may contain `|`.
    #[test]
    fn session_cannot_be_stripped_into_the_body_or_added_back() {
        let token = hex::encode([3u8; 16]);
        let token = token.as_str();

        // Attack, strip direction: a real message with `session = X`
        // and body `plain`; the attacker rewrites it without a session
        // header, splicing `|X` onto the body, and keeps the MAC.
        let mut honest = head(
            "beta",
            "alpha",
            "ab12cd34",
            "20261019T000000.000000",
            Some("sess-9"),
        );
        honest.hmac = compute_hmac(token, &honest, b"plain").unwrap();
        assert!(
            !verify_hmac(token, &honest, b"plain|sess-9", None).unwrap(),
            "a stripped session must not verify"
        );

        // Attack, add direction: a message with no session whose body
        // happens to end in `|X`; the attacker adds `session = X` and
        // trims the body. The forged header carries the session and
        // the old MAC claim.
        let mut plain = head("beta", "alpha", "ab12cd34", "20261019T000000.000000", None);
        plain.hmac = compute_hmac(token, &plain, b"plain|sess-9").unwrap();
        let mut forged = plain.clone();
        forged.session = Some("sess-9".to_string());
        assert!(
            !verify_hmac(token, &forged, b"plain", forged.session.as_deref()).unwrap(),
            "an added session must not verify"
        );

        // The honest forms still verify, and differ from each other.
        assert!(verify_hmac(token, &honest, b"plain", honest.session.as_deref()).unwrap());
        assert!(verify_hmac(token, &plain, b"plain|sess-9", plain.session.as_deref()).unwrap());
        assert_ne!(honest.hmac, plain.hmac);
    }

    /// A header with an id that is not exactly 8 lowercase hex, or a
    /// session outside `[A-Za-z0-9-]{1,64}`, is unreadable: read_msg
    /// refuses it with the named error.
    #[test]
    fn header_with_bad_id_or_session_is_refused() {
        let root = temp_root("msg-badheader");
        let write_raw = |head: &str| {
            let p = root.join("x.msg");
            std::fs::write(&p, format!("{head}\n\nbody")).unwrap();
            p
        };
        for bad_id in ["ab12cd3", "ab12cd345", "AB12CD34", "ab12cd3g", "ab:2cd34"] {
            let p = write_raw(&format!(
                "{{\"dest\":\"b\",\"from\":\"a\",\"id\":\"{bad_id}\",\"ts\":\"t\",\"hmac\":\"h\"}}"
            ));
            assert!(
                matches!(read_msg(&p), Err(SeatError::BadHeader(_))),
                "id {bad_id:?} must be refused"
            );
        }
        for bad_session in ["", &"s".repeat(65), "bad_session", "séat"] {
            let p = write_raw(&format!(
                "{{\"dest\":\"b\",\"from\":\"a\",\"id\":\"ab12cd34\",\"ts\":\"t\",\"hmac\":\"h\",\"session\":\"{bad_session}\"}}"
            ));
            assert!(
                matches!(read_msg(&p), Err(SeatError::BadHeader(_))),
                "session {bad_session:?} must be refused"
            );
        }
        // The valid shapes parse.
        let ok = write_raw(
            "{\"dest\":\"b\",\"from\":\"a\",\"id\":\"ab12cd34\",\"ts\":\"t\",\"hmac\":\"h\",\"session\":\"Good-Id2\"}",
        );
        assert!(read_msg(&ok).is_ok());
    }

    /// A malformed session value is refused at write time, so a bad
    /// `HAPI_SESSION_ID` is never published and then quarantined.
    #[test]
    fn write_refuses_a_malformed_session() {
        let root = temp_root("msg-write-session");
        let token = mint_token(&root.join("token")).unwrap();
        for bad in ["", &"s".repeat(65), "bad_session"] {
            assert!(matches!(
                write_msg(&root, "beta", "alpha", &token, "body", Some(bad)),
                Err(SeatError::BadHeader(_))
            ));
        }
        // Nothing was published.
        assert!(list_msg_dir(&root).unwrap().is_empty());

        // A valid one is.
        let (path, _) = write_msg(&root, "beta", "alpha", &token, "body", Some("ok-1")).unwrap();
        assert!(verify_msg(&path, &token).unwrap());
    }

    #[test]
    fn absent_session_omits_the_field_and_matches_the_old_mac_input() {
        let root = temp_root("msg-no-session");
        let token = mint_token(&root.join("token")).unwrap();
        let (path, header) = write_msg(&root, "beta", "alpha", &token, "plain body", None).unwrap();
        assert_eq!(header.session, None);
        let raw = std::fs::read_to_string(&path).unwrap();
        assert!(!raw.contains("\"session\""), "{raw}");
        assert!(verify_msg(&path, &token).unwrap());
    }

    /// A message written before the identity rule — no `session` key in
    /// the header, MAC over exactly `dest|from|id|ts|body` — still
    /// parses and verifies.
    #[test]
    fn legacy_message_without_session_still_verifies() {
        let root = temp_root("msg-legacy");
        let token = hex::encode([9u8; 16]);
        let (dest, from, id, ts) = ("beta", "alpha", "deadbeef", "20260101T000000.000000");
        let body = "written before sessions existed";
        let mut h = head(dest, from, id, ts, None);
        h.hmac = compute_hmac(&token, &h, body.as_bytes()).unwrap();
        // Hand-write the old wire format: exactly the five old fields.
        let legacy = format!(
            "{{\"dest\":\"{dest}\",\"from\":\"{from}\",\"id\":\"{id}\",\"ts\":\"{ts}\",\"hmac\":\"{}\"}}\n\n{body}",
            h.hmac
        );
        let p = root.join("20260101T000000.000000-deadbeef.msg");
        std::fs::write(&p, legacy).unwrap();
        let (header, body_back) = read_msg(&p).unwrap();
        assert_eq!(header.session, None, "old header parses with no session");
        assert_eq!(body_back, body);
        assert!(verify_msg(&p, &token).unwrap());
    }

    /// The MAC wire format, pinned by digests computed outside this
    /// crate (python3 `hmac`, key = 16 bytes of 0x07) — not by
    /// `compute_hmac`, which could drift with the code it checks:
    /// `dest|from|id|ts|body`, body BOM-stripped, the optional
    /// session inside the id slot (`dest|from|<id>:<session>|ts|body`).
    #[test]
    fn mac_wire_format_is_pinned_by_external_digests() {
        let root = temp_root("msg-pin");
        let token = hex::encode([7u8; 16]);
        const NO_SESSION: &str = "3753db4aa733894f07dd2d03b8c6014d42877557da946b0530f42abdae368597";
        const WITH_SESSION: &str =
            "70bf683884ce4356ba5561d35b0ce46b91870fe90af64c7e2257457efc32ea88";
        let write = |hmac: &str, session: Option<&str>, body: &str| {
            let p = root.join("pin.msg");
            let sess = session
                .map(|s| format!(",\"session\":\"{s}\""))
                .unwrap_or_default();
            std::fs::write(
                &p,
                format!(
                    "{{\"dest\":\"beta\",\"from\":\"alpha\",\"id\":\"ab12cd34\",\"ts\":\"20261112T000000.000000\",\"hmac\":\"{hmac}\"{sess}}}\n\n{body}"
                ),
            )
            .unwrap();
            p
        };
        // Absent session, plain body — the exact digest verifies.
        assert!(
            verify_msg(&write(NO_SESSION, None, "hello board"), &token).unwrap(),
            "the externally computed no-session digest must verify"
        );
        // Absent session, BOM'd body: the MAC covers the stripped
        // body, so the very same digest verifies.
        assert!(
            verify_msg(&write(NO_SESSION, None, "\u{feff}hello board"), &token).unwrap(),
            "the BOM is stripped from the MAC input"
        );
        // Present session: the digest with the session in the id slot.
        assert!(verify_msg(&write(WITH_SESSION, Some("sess-42"), "hello board"), &token).unwrap());
        // The digests are exact and non-interchangeable: one nibble
        // off fails, and neither claim verifies for the other header.
        let flipped = format!("2{}", &NO_SESSION[1..]);
        assert!(!verify_msg(&write(&flipped, None, "hello board"), &token).unwrap());
        assert!(
            !verify_msg(&write(NO_SESSION, Some("sess-42"), "hello board"), &token).unwrap(),
            "a no-session claim does not cover a header that now carries a session"
        );
        assert!(
            !verify_msg(&write(WITH_SESSION, None, "hello board"), &token).unwrap(),
            "a session claim does not cover a sessionless header"
        );
        // Signing, not just verification: `compute_hmac`'s complete
        // output is exactly the external digests — the published
        // bytes, not a round trip or a shape — for the absent session
        // (plain and BOM'd body alike) and the present session.
        let sessionless = head("beta", "alpha", "ab12cd34", "20261112T000000.000000", None);
        assert_eq!(
            compute_hmac(&token, &sessionless, b"hello board").unwrap(),
            NO_SESSION
        );
        assert_eq!(
            compute_hmac(&token, &sessionless, "\u{feff}hello board".as_bytes()).unwrap(),
            NO_SESSION,
            "the BOM is stripped from the signing input"
        );
        assert_eq!(
            compute_hmac(
                &token,
                &head(
                    "beta",
                    "alpha",
                    "ab12cd34",
                    "20261112T000000.000000",
                    Some("sess-42")
                ),
                b"hello board"
            )
            .unwrap(),
            WITH_SESSION
        );
    }

    /// A malformed MAC claim is decided before the sender token is
    /// decoded: `Ok(false)` whatever the token, never a token error —
    /// while a well-formed claim with an undecodable token is the
    /// `BadToken` error.
    #[test]
    fn malformed_claim_precedes_token_decoding() {
        let root = temp_root("msg-precedence");
        let p = root.join("x.msg");
        let write_claim = |hmac: &str| {
            std::fs::write(
                &p,
                format!(
                    "{{\"dest\":\"b\",\"from\":\"a\",\"id\":\"ab12cd34\",\"ts\":\"t\",\"hmac\":\"{hmac}\"}}\n\nbody"
                ),
            )
            .unwrap();
        };
        write_claim("not-hex!");
        assert!(matches!(verify_msg(&p, "nothex"), Ok(false)));
        assert!(matches!(verify_msg(&p, &hex::encode([7u8; 16])), Ok(false)));
        write_claim(&"ab".repeat(32));
        assert!(matches!(
            verify_msg(&p, "nothex"),
            Err(SeatError::BadToken(_))
        ));
    }
}
