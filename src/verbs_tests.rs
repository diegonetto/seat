//! The verb check cases: register's meta and token, the duplicate
//! register that keeps token, mail and omitted launch fields, the
//! refused register that writes nothing, reset, and the
//! identity-rule sends (a bound session sends as its seat; an
//! unbound omitted `--from` sends as `inbox` to a factory seat).
//! A sender token with no meta.json, or with corrupt meta, publishes
//! nothing; a last-seen stamp that fails after a published message
//! still returns Ok.
use crate::error::SeatError;
use crate::testutil::temp_board;
use crate::verbs::{
    cmd_register, cmd_reset, cmd_send, cmd_send_with, send, send_with, sender_token,
    touch_last_seen,
};
use crate::{drain, msg, seat};

fn setup() -> std::path::PathBuf {
    temp_board("verbs")
}

#[test]
fn register_writes_meta_and_token() {
    let root = setup();
    cmd_register(
        &root,
        "alpha",
        "sb",
        Some("glm".into()),
        None,
        Vec::new(),
        None,
        None,
    )
    .unwrap();
    let dir = seat::seat_dir(&root, "alpha");
    let meta = seat::read_meta(&dir).unwrap();
    assert_eq!(meta.harness, "sb");
    assert_eq!(meta.model.as_deref(), Some("glm"));
    assert!(meta.last_seen.is_some());
    assert!(seat::token_path(&dir).is_file());
}

/// A token file with no meta.json is not a finished seat. After the
/// bad-cwd and bad-duration checks, register creates the layout, writes
/// a new meta from this call, leaves the token bytes alone, and returns
/// Ok. No launch field was passed, so cwd, command, idle-after, and
/// mail-limit stay unset.
#[test]
fn register_with_only_a_token_file_still_writes_meta() {
    let root = setup();
    let dir = seat::create(&root, "alpha").unwrap();
    msg::mint_token(&seat::token_path(&dir)).unwrap();
    assert!(!seat::meta_path(&dir).exists());
    let token_before = std::fs::read(seat::token_path(&dir)).unwrap();

    cmd_register(
        &root,
        "alpha",
        "sb",
        Some("glm".into()),
        None,
        Vec::new(),
        None,
        None,
    )
    .unwrap();

    let meta = seat::read_meta(&dir).unwrap();
    assert_eq!(meta.harness, "sb");
    assert_eq!(meta.model.as_deref(), Some("glm"));
    assert!(meta.last_seen.is_some());
    assert_eq!(meta.cwd, None);
    assert_eq!(meta.cmd, None);
    assert_eq!(meta.idle_after, None);
    assert_eq!(meta.mail_limit, None);
    assert_eq!(
        std::fs::read(seat::token_path(&dir)).unwrap(),
        token_before,
        "token bytes unchanged"
    );
}

/// The same unfinished seat, with a launch on the retry. The write
/// stores the passed absolute cwd, command, idle-after, and mail-limit,
/// and the call returns Ok rather than GhostSeat. Token bytes stay the
/// bytes already in the file.
#[test]
fn register_with_only_a_token_file_and_a_launch_flag_writes_meta() {
    let root = setup();
    let dir = seat::create(&root, "alpha").unwrap();
    msg::mint_token(&seat::token_path(&dir)).unwrap();
    assert!(!seat::meta_path(&dir).exists());
    let token_before = std::fs::read(seat::token_path(&dir)).unwrap();
    let cwd = root.display().to_string();

    cmd_register(
        &root,
        "alpha",
        "sb",
        Some("glm".into()),
        Some(cwd.clone()),
        vec!["/bin/sleep".into(), "5".into()],
        Some("30m".into()),
        Some("90m".into()),
    )
    .unwrap();

    let meta = seat::read_meta(&dir).unwrap();
    assert_eq!(meta.harness, "sb");
    assert_eq!(meta.model.as_deref(), Some("glm"));
    assert!(meta.last_seen.is_some());
    assert_eq!(meta.cwd.as_deref(), Some(cwd.as_str()));
    assert_eq!(
        meta.cmd.as_deref(),
        Some(&["/bin/sleep".to_string(), "5".to_string()][..])
    );
    assert_eq!(meta.idle_after.as_deref(), Some("30m"));
    assert_eq!(meta.mail_limit.as_deref(), Some("90m"));
    assert_eq!(
        std::fs::read(seat::token_path(&dir)).unwrap(),
        token_before,
        "token bytes unchanged"
    );
}

#[test]
fn duplicate_register_keeps_token_and_inbox() {
    let root = setup();
    cmd_register(&root, "alpha", "sb", None, None, Vec::new(), None, None).unwrap();
    cmd_register(&root, "beta", "sb", None, None, Vec::new(), None, None).unwrap();
    cmd_send(&root, Some("beta"), "alpha", "keep my mail", None).unwrap();
    let dir = seat::seat_dir(&root, "alpha");
    let token_before = std::fs::read_to_string(seat::token_path(&dir)).unwrap();
    let inbox_before = msg::list_msg_dir(&dir.join("inbox")).unwrap();

    // Duplicate register succeeds and touches nothing.
    cmd_register(
        &root,
        "alpha",
        "other-harness",
        None,
        None,
        Vec::new(),
        None,
        None,
    )
    .unwrap();

    assert_eq!(
        std::fs::read_to_string(seat::token_path(&dir)).unwrap(),
        token_before,
        "token kept"
    );
    assert_eq!(
        msg::list_msg_dir(&dir.join("inbox")).unwrap(),
        inbox_before,
        "inbox kept"
    );
    let meta = seat::read_meta(&dir).unwrap();
    assert_eq!(meta.harness, "sb", "meta kept");
}

#[test]
fn register_refuses_bad_names() {
    let root = setup();
    assert!(matches!(
        cmd_register(&root, "../evil", "sb", None, None, Vec::new(), None, None),
        Err(SeatError::BadName(_))
    ));
    assert!(matches!(
        cmd_register(&root, "a b", "sb", None, None, Vec::new(), None, None),
        Err(SeatError::BadName(_))
    ));
}

#[test]
fn send_requires_both_seats_and_updates_last_seen() {
    let root = setup();
    cmd_register(&root, "alpha", "sb", None, None, Vec::new(), None, None).unwrap();
    cmd_register(&root, "beta", "sb", None, None, Vec::new(), None, None).unwrap();

    assert!(matches!(
        cmd_send(&root, Some("ghost"), "beta", "hi", None),
        Err(SeatError::GhostSeat(_))
    ));
    assert!(matches!(
        cmd_send(&root, Some("alpha"), "ghost", "hi", None),
        Err(SeatError::UnknownSeat(_))
    ));

    cmd_send(&root, Some("alpha"), "beta", "hello verbs", None).unwrap();
    let inbox = seat::seat_dir(&root, "beta").join("inbox");
    assert_eq!(msg::list_msg_dir(&inbox).unwrap().len(), 1);
    let meta = seat::read_meta(&seat::seat_dir(&root, "alpha")).unwrap();
    assert!(meta.last_seen.is_some());
}

#[test]
fn reset_removes_the_board() {
    let root = setup();
    cmd_register(&root, "alpha", "sb", None, None, Vec::new(), None, None).unwrap();
    cmd_reset(&root).unwrap();
    assert!(!root.exists());
}

#[test]
fn register_stores_launch_fields_new_seat() {
    let root = setup();
    let cwd = root.display().to_string();
    cmd_register(
        &root,
        "runner",
        "sb",
        None,
        Some(cwd.clone()),
        vec!["/bin/sh".into(), "-c".into(), "sleep 30".into()],
        None,
        None,
    )
    .unwrap();
    let meta = seat::read_meta(&seat::seat_dir(&root, "runner")).unwrap();
    assert_eq!(meta.cwd.as_deref(), Some(cwd.as_str()));
    assert_eq!(
        meta.cmd.as_deref(),
        Some(
            &[
                "/bin/sh".to_string(),
                "-c".to_string(),
                "sleep 30".to_string()
            ][..]
        )
    );
    // A mail-only seat stores neither field.
    cmd_register(&root, "mailbox", "sb", None, None, Vec::new(), None, None).unwrap();
    let meta = seat::read_meta(&seat::seat_dir(&root, "mailbox")).unwrap();
    assert_eq!(meta.cwd, None);
    assert_eq!(meta.cmd, None);
    let raw = std::fs::read_to_string(seat::meta_path(&seat::seat_dir(&root, "mailbox"))).unwrap();
    assert!(!raw.contains("\"cwd\""), "{raw}");
    assert!(!raw.contains("\"cmd\""), "{raw}");
}

#[test]
fn relative_or_empty_cwd_writes_nothing() {
    let root = setup();
    // A new name is not created, command words in the same call
    // notwithstanding (contract: register, refused row).
    for bad in ["relative/path", ""] {
        assert!(matches!(
            cmd_register(
                &root,
                "new",
                "sb",
                None,
                Some(bad.to_string()),
                vec!["/bin/sleep".into(), "1".into()],
                None,
                None
            ),
            Err(SeatError::BadCwd(_))
        ));
    }
    assert!(
        !seat::seat_dir(&root, "new").exists(),
        "refused register created nothing"
    );

    // An existing seat keeps its stored launch, byte for byte.
    let cwd = root.display().to_string();
    cmd_register(
        &root,
        "alpha",
        "sb",
        None,
        Some(cwd.clone()),
        vec!["/bin/sleep".into(), "30".into()],
        None,
        None,
    )
    .unwrap();
    let dir = seat::seat_dir(&root, "alpha");
    let before = std::fs::read_to_string(seat::meta_path(&dir)).unwrap();
    let token = std::fs::read_to_string(seat::token_path(&dir)).unwrap();
    assert!(matches!(
        cmd_register(
            &root,
            "alpha",
            "sb",
            None,
            Some("relative/path".to_string()),
            vec!["/bin/sleep".into(), "9".into()],
            None,
            None
        ),
        Err(SeatError::BadCwd(_))
    ));
    assert_eq!(
        std::fs::read_to_string(seat::meta_path(&dir)).unwrap(),
        before,
        "refused register wrote no meta.json"
    );
    assert_eq!(
        std::fs::read_to_string(seat::token_path(&dir)).unwrap(),
        token
    );
}

/// Duplicate register: recording a launch on a seat that already has mail keeps
/// the token byte-for-byte, leaves the inbox drainable, and never
/// touches launch fields the call omitted.
#[test]
fn duplicate_register_keeps_token_mail_and_omitted_launch() {
    let root = setup();
    let cwd = root.display().to_string();
    cmd_register(
        &root,
        "run",
        "sb",
        None,
        Some(cwd.clone()),
        vec!["/bin/sleep".into(), "30".into()],
        None,
        None,
    )
    .unwrap();
    cmd_register(&root, "box", "sb", None, None, Vec::new(), None, None).unwrap();
    cmd_send(&root, Some("run"), "box", "kept", None).unwrap();
    let dir = seat::seat_dir(&root, "box");
    let token_before = std::fs::read(seat::token_path(&dir)).unwrap();

    // A launch recorded on a seat that already has mail.
    cmd_register(
        &root,
        "box",
        "sb",
        None,
        Some(cwd.clone()),
        vec!["/bin/sleep".into(), "5".into()],
        None,
        None,
    )
    .unwrap();
    assert_eq!(
        std::fs::read(seat::token_path(&dir)).unwrap(),
        token_before,
        "token bytes unchanged"
    );
    let meta = seat::read_meta(&dir).unwrap();
    assert_eq!(meta.cwd.as_deref(), Some(cwd.as_str()));
    assert_eq!(
        meta.cmd.as_deref(),
        Some(&["/bin/sleep".to_string(), "5".to_string()][..])
    );

    // The inbox still drains after the re-register.
    let mut buf = Vec::new();
    drain::drain(&root, "box", &mut buf).unwrap();
    assert!(String::from_utf8(buf).unwrap().contains("kept"));

    // Omitted launch fields stay as stored: a cmd-only pass keeps
    // the directory; a pass with neither keeps both.
    cmd_register(
        &root,
        "box",
        "sb",
        None,
        None,
        vec!["/bin/sleep".into(), "9".into()],
        None,
        None,
    )
    .unwrap();
    cmd_register(&root, "box", "sb", None, None, Vec::new(), None, None).unwrap();
    let meta = seat::read_meta(&dir).unwrap();
    assert_eq!(
        meta.cwd.as_deref(),
        Some(cwd.as_str()),
        "cwd omitted: unchanged"
    );
    assert_eq!(
        meta.cmd.as_deref(),
        Some(&["/bin/sleep".to_string(), "9".to_string()][..]),
        "no fields passed: launch unchanged"
    );

    // The mail drained exactly once: a second drain finds nothing.
    let mut buf = Vec::new();
    drain::drain(&root, "box", &mut buf).unwrap();
    assert_eq!(String::from_utf8(buf).unwrap(), "", "mail not duplicated");
}

#[test]
fn reregister_changes_only_passed_launch_fields() {
    let root = setup();
    let cwd = root.display().to_string();
    cmd_register(
        &root,
        "alpha",
        "sb",
        None,
        Some(cwd.clone()),
        vec!["/bin/sleep".into(), "5".into()],
        None,
        None,
    )
    .unwrap();
    let dir = seat::seat_dir(&root, "alpha");

    // Zero words after `--` is an omission, not a clear.
    cmd_register(&root, "alpha", "sb", None, None, Vec::new(), None, None).unwrap();
    let meta = seat::read_meta(&dir).unwrap();
    assert_eq!(
        meta.cmd.as_deref(),
        Some(&["/bin/sleep".to_string(), "5".to_string()][..])
    );

    // Only the command passed: the directory stays.
    cmd_register(
        &root,
        "alpha",
        "sb",
        None,
        None,
        vec!["/bin/sleep".into(), "9".into()],
        None,
        None,
    )
    .unwrap();
    let meta = seat::read_meta(&dir).unwrap();
    assert_eq!(meta.cwd.as_deref(), Some(cwd.as_str()));
    assert_eq!(
        meta.cmd.as_deref(),
        Some(&["/bin/sleep".to_string(), "9".to_string()][..])
    );

    // Only the directory passed: the command stays.
    let other = root.join("elsewhere").display().to_string();
    std::fs::create_dir_all(&other).unwrap();
    cmd_register(
        &root,
        "alpha",
        "sb",
        None,
        Some(other.clone()),
        Vec::new(),
        None,
        None,
    )
    .unwrap();
    let meta = seat::read_meta(&dir).unwrap();
    assert_eq!(meta.cwd.as_deref(), Some(other.as_str()));
    assert_eq!(
        meta.cmd.as_deref(),
        Some(&["/bin/sleep".to_string(), "9".to_string()][..])
    );
}

/// `--idle-after`: stored on meta.json, kept when a later
/// register omits it, updated when passed — even with cwd and
/// command both omitted, the path that used to return early — and
/// an unreadable duration writes nothing.
#[test]
fn register_stores_keeps_and_updates_idle_after() {
    let root = setup();
    cmd_register(&root, "alpha", "sb", None, None, Vec::new(), None, None).unwrap();
    let dir = seat::seat_dir(&root, "alpha");
    assert_eq!(
        seat::read_meta(&dir).unwrap().idle_after,
        None,
        "a first register without it means never"
    );
    let raw = std::fs::read_to_string(seat::meta_path(&dir)).unwrap();
    assert!(!raw.contains("idle_after"), "{raw}");

    // A passed flag stores it; a later register that omits it keeps it.
    cmd_register(
        &root,
        "alpha",
        "sb",
        None,
        None,
        Vec::new(),
        Some("30m".into()),
        None,
    )
    .unwrap();
    assert_eq!(
        seat::read_meta(&dir).unwrap().idle_after.as_deref(),
        Some("30m")
    );
    cmd_register(
        &root,
        "alpha",
        "sb",
        None,
        None,
        vec!["/bin/sleep".into(), "9".into()],
        None,
        None,
    )
    .unwrap();
    assert_eq!(
        seat::read_meta(&dir).unwrap().idle_after.as_deref(),
        Some("30m"),
        "an omitted flag keeps the stored value"
    );

    // A passed flag updates it even when cwd and command are omitted.
    cmd_register(
        &root,
        "alpha",
        "sb",
        None,
        None,
        Vec::new(),
        Some("2h".into()),
        None,
    )
    .unwrap();
    assert_eq!(
        seat::read_meta(&dir).unwrap().idle_after.as_deref(),
        Some("2h")
    );

    // An unreadable duration is refused and writes nothing. The
    // last one parses as u64 but its seconds overflow (9.2e18
    // minutes): refused the same way, never wrapped to a zero
    // threshold.
    let before = std::fs::read_to_string(seat::meta_path(&dir)).unwrap();
    for bad in [
        "30",
        "m",
        "30x",
        "1h30m",
        "9223372036854775808m",
        "18446744073709551616s",
    ] {
        assert!(
            matches!(
                cmd_register(
                    &root,
                    "alpha",
                    "sb",
                    None,
                    None,
                    Vec::new(),
                    Some(bad.into()),
                    None
                ),
                Err(SeatError::BadIdleAfter(_))
            ),
            "{bad} must be refused"
        );
        assert!(
            matches!(
                cmd_register(
                    &root,
                    "fresh",
                    "sb",
                    None,
                    None,
                    Vec::new(),
                    Some(bad.into()),
                    None
                ),
                Err(SeatError::BadIdleAfter(_))
            ),
            "{bad} refused for a new seat too"
        );
    }
    assert!(
        !seat::seat_dir(&root, "fresh").exists(),
        "a refused register created nothing"
    );
    assert_eq!(
        std::fs::read_to_string(seat::meta_path(&dir)).unwrap(),
        before,
        "a refused register wrote no meta.json"
    );
}

/// Characterization of the new-seat path, written before the
/// launch-field applicator was extracted and unchanged across
/// it: for every combination of passed launch fields, the
/// complete meta.json a first register writes — every field
/// against a fully expected record, and the raw bytes on disk
/// against that record's exact serialization.
#[test]
fn first_register_pins_complete_meta_on_every_combination() {
    let root = setup();
    let cwd = root.display().to_string();
    let cmd = vec!["/bin/sleep".to_string(), "5".to_string()];
    let cases: [(&str, bool, bool, bool, bool); 16] = [
        ("none", false, false, false, false),
        ("cwd", true, false, false, false),
        ("cmd", false, true, false, false),
        ("idle", false, false, true, false),
        ("limit", false, false, false, true),
        ("cwd-cmd", true, true, false, false),
        ("cwd-idle", true, false, true, false),
        ("cwd-limit", true, false, false, true),
        ("cmd-idle", false, true, true, false),
        ("cmd-limit", false, true, false, true),
        ("idle-limit", false, false, true, true),
        ("cwd-cmd-idle", true, true, true, false),
        ("cwd-cmd-limit", true, true, false, true),
        ("cwd-idle-limit", true, false, true, true),
        ("cmd-idle-limit", false, true, true, true),
        ("all", true, true, true, true),
    ];
    for (tag, pass_cwd, pass_cmd, pass_idle, pass_limit) in cases {
        let name = format!("fresh-{tag}");
        cmd_register(
            &root,
            &name,
            "sb",
            Some("glm".into()),
            pass_cwd.then(|| cwd.clone()),
            if pass_cmd { cmd.clone() } else { Vec::new() },
            pass_idle.then(|| "30m".to_string()),
            pass_limit.then(|| "90m".to_string()),
        )
        .unwrap();
        let dir = seat::seat_dir(&root, &name);
        let meta = seat::read_meta(&dir).unwrap();
        assert!(meta.last_seen.is_some(), "{tag}: stamped at birth");
        let expected = seat::Meta {
            harness: "sb".into(),
            model: Some("glm".into()),
            last_seen: meta.last_seen.clone(),
            last_drained: None,
            cwd: pass_cwd.then(|| cwd.clone()),
            cmd: pass_cmd.then(|| cmd.clone()),
            idle_after: pass_idle.then(|| "30m".to_string()),
            mail_limit: pass_limit.then(|| "90m".to_string()),
        };
        let canon = serde_json::to_string_pretty(&expected).unwrap();
        assert_eq!(
            serde_json::to_string_pretty(&meta).unwrap(),
            canon,
            "{tag}: the complete record, every field"
        );
        let raw = std::fs::read_to_string(seat::meta_path(&dir)).unwrap();
        assert_eq!(raw, format!("{canon}\n"), "{tag}: the exact bytes");
    }
}

/// Characterization of the duplicate path, likewise written
/// before the extraction and unchanged across it: every
/// combination of passed launch fields against a fully expected
/// record — kept values for the omitted fields, updates for the
/// passed ones, the stored harness, model and last_seen
/// untouched by the duplicate's own harness and model — and the
/// raw bytes on disk exactly that record's serialization.
#[test]
fn duplicate_register_pins_the_complete_rewrite_on_every_combination() {
    let root = setup();
    let cwd0 = root.display().to_string();
    let cwd1 = root.join("elsewhere").display().to_string();
    let cmd0 = vec!["/bin/sleep".to_string(), "5".to_string()];
    let cmd1 = vec!["/bin/sleep".to_string(), "9".to_string()];
    let cases: [(&str, bool, bool, bool, bool); 16] = [
        ("none", false, false, false, false),
        ("cwd", true, false, false, false),
        ("cmd", false, true, false, false),
        ("idle", false, false, true, false),
        ("limit", false, false, false, true),
        ("cwd-cmd", true, true, false, false),
        ("cwd-idle", true, false, true, false),
        ("cwd-limit", true, false, false, true),
        ("cmd-idle", false, true, true, false),
        ("cmd-limit", false, true, false, true),
        ("idle-limit", false, false, true, true),
        ("cwd-cmd-idle", true, true, true, false),
        ("cwd-cmd-limit", true, true, false, true),
        ("cwd-idle-limit", true, false, true, true),
        ("cmd-idle-limit", false, true, true, true),
        ("all", true, true, true, true),
    ];
    for (tag, pass_cwd, pass_cmd, pass_idle, pass_limit) in cases {
        let name = format!("dup-{tag}");
        cmd_register(
            &root,
            &name,
            "sb",
            Some("glm".into()),
            Some(cwd0.clone()),
            cmd0.clone(),
            Some("30m".to_string()),
            Some("90m".to_string()),
        )
        .unwrap();
        let dir = seat::seat_dir(&root, &name);
        let meta0 = seat::read_meta(&dir).unwrap();
        let raw0 = std::fs::read_to_string(seat::meta_path(&dir)).unwrap();

        // The duplicate: its harness and model are ignored; only
        // the launch fields it passes change anything.
        cmd_register(
            &root,
            &name,
            "other-harness",
            Some("other-model".into()),
            pass_cwd.then(|| cwd1.clone()),
            if pass_cmd { cmd1.clone() } else { Vec::new() },
            pass_idle.then(|| "2h".to_string()),
            pass_limit.then(|| "45m".to_string()),
        )
        .unwrap();
        let meta1 = seat::read_meta(&dir).unwrap();
        let expected = seat::Meta {
            harness: "sb".into(),
            model: Some("glm".into()),
            last_seen: meta0.last_seen.clone(),
            last_drained: None,
            cwd: Some(if pass_cwd { cwd1.clone() } else { cwd0.clone() }),
            cmd: Some(if pass_cmd { cmd1.clone() } else { cmd0.clone() }),
            idle_after: Some(if pass_idle { "2h" } else { "30m" }.to_string()),
            mail_limit: Some(if pass_limit { "45m" } else { "90m" }.to_string()),
        };
        let canon = serde_json::to_string_pretty(&expected).unwrap();
        assert_eq!(
            serde_json::to_string_pretty(&meta1).unwrap(),
            canon,
            "{tag}: the complete record, every field"
        );
        let raw1 = std::fs::read_to_string(seat::meta_path(&dir)).unwrap();
        assert_eq!(raw1, format!("{canon}\n"), "{tag}: the exact bytes");
        if !pass_cwd && !pass_cmd && !pass_idle && !pass_limit {
            assert_eq!(raw1, raw0, "{tag}: nothing passed wrote nothing");
        }
    }
}

/// The identity-rule board: inbox, a bound seat, and an ordinary
/// seat, with bindings tying the bound seat to a session id.
fn identity_setup() -> std::path::PathBuf {
    let root = temp_board("verbs-identity");
    for name in ["alpha", "inbox", "opus-main", "bll-factory"] {
        cmd_register(&root, name, "sb", None, None, Vec::new(), None, None).unwrap();
    }
    crate::testutil::write_bindings(
        &root,
        &[("opus-main", "sid-opus"), ("bll-factory", "sid-factory")],
    );
    root
}

fn one_inbox_message(root: &std::path::Path, to: &str) -> std::path::PathBuf {
    let inbox = seat::seat_dir(root, to).join("inbox");
    let messages = msg::list_msg_dir(&inbox).unwrap();
    assert_eq!(messages.len(), 1);
    messages[0].clone()
}

#[test]
fn bound_session_sends_as_itself() {
    let root = identity_setup();
    cmd_send(
        &root,
        None,
        "alpha",
        "from the bound seat",
        Some("sid-opus"),
    )
    .unwrap();
    let p = one_inbox_message(&root, "alpha");
    let (header, body) = msg::read_msg(&p).unwrap();
    assert_eq!(header.from, "opus-main");
    assert_eq!(
        header.session, None,
        "bound senders write no session header"
    );
    assert_eq!(body, "from the bound seat");
    let token = sender_token(&root, "opus-main").unwrap();
    assert!(msg::verify_msg(&p, &token).unwrap());
    // Explicit and matching --from is the same send.
    cmd_send(
        &root,
        Some("opus-main"),
        "alpha",
        "explicit match",
        Some("sid-opus"),
    )
    .unwrap();
    assert_eq!(
        msg::list_msg_dir(&seat::seat_dir(&root, "alpha").join("inbox"))
            .unwrap()
            .len(),
        2
    );
}

#[test]
fn bound_session_sending_as_another_seat_is_refused() {
    let root = identity_setup();
    let err = cmd_send(
        &root,
        Some("bll-factory"),
        "alpha",
        "nope",
        Some("sid-opus"),
    )
    .unwrap_err();
    assert!(
        err.to_string().contains("bound to opus-main")
            && err.to_string().contains("cannot send as bll-factory"),
        "{err}"
    );
    assert!(matches!(err, SeatError::Identity(_)));
    // Nothing was sent.
    assert!(
        msg::list_msg_dir(&seat::seat_dir(&root, "alpha").join("inbox"))
            .unwrap()
            .is_empty()
    );
}

#[test]
fn unbound_explicit_from_is_unchanged() {
    let root = identity_setup();
    // No session id at all: exactly today's send.
    cmd_send(&root, Some("alpha"), "bll-factory", "plain send", None).unwrap();
    let p = one_inbox_message(&root, "bll-factory");
    let (header, _) = msg::read_msg(&p).unwrap();
    assert_eq!(header.from, "alpha");
    assert_eq!(header.session, None);

    // An unbound session id with an explicit --from: same sender,
    // plus the session header, covered by the HMAC.
    cmd_send(
        &root,
        Some("alpha"),
        "bll-factory",
        "with session",
        Some("sid-adhoc"),
    )
    .unwrap();
    let messages = msg::list_msg_dir(&seat::seat_dir(&root, "bll-factory").join("inbox")).unwrap();
    assert_eq!(messages.len(), 2);
    let (header, _) = msg::read_msg(messages.last().unwrap()).unwrap();
    assert_eq!(header.from, "alpha");
    assert_eq!(header.session.as_deref(), Some("sid-adhoc"));
    let token = sender_token(&root, "alpha").unwrap();
    assert!(msg::verify_msg(messages.last().unwrap(), &token).unwrap());
}

#[test]
fn unbound_omitted_from_sends_as_inbox_to_a_factory_seat() {
    let root = identity_setup();
    cmd_send(&root, None, "bll-factory", "hq mail", None).unwrap();
    let p = one_inbox_message(&root, "bll-factory");
    let (header, body) = msg::read_msg(&p).unwrap();
    assert_eq!(header.from, "inbox");
    assert_eq!(body, "hq mail");
    assert_eq!(header.session, None);
    let token = sender_token(&root, "inbox").unwrap();
    assert!(msg::verify_msg(&p, &token).unwrap());
    // last_seen was stamped on the acting seat (inbox).
    let meta = seat::read_meta(&seat::seat_dir(&root, "inbox")).unwrap();
    assert!(meta.last_seen.is_some());
}

#[test]
fn unbound_omitted_from_to_a_non_factory_seat_is_refused() {
    let root = identity_setup();
    let err = cmd_send(&root, None, "alpha", "no diego here", None).unwrap_err();
    assert!(matches!(err, SeatError::Identity(_)), "{err}");
    assert!(err.to_string().contains("inbox"), "{err}");
    assert!(err.to_string().contains("alpha"), "{err}");
    assert!(
        msg::list_msg_dir(&seat::seat_dir(&root, "alpha").join("inbox"))
            .unwrap()
            .is_empty()
    );

    // An unbound session id fares the same, and writes nothing.
    let err = cmd_send(&root, None, "alpha", "no diego here", Some("sid-adhoc")).unwrap_err();
    assert!(matches!(err, SeatError::Identity(_)), "{err}");
    // No bindings file at all: no seat is a factory seat.
    let bare = temp_board("verbs-identity-bare");
    for name in ["alpha", "inbox"] {
        cmd_register(&bare, name, "sb", None, None, Vec::new(), None, None).unwrap();
    }
    assert!(cmd_send(&bare, None, "alpha", "no file", None).is_err());
}

/// The send error wordings, pinned in full: a sender whose token
/// is missing is GhostSeat; a destination whose meta is missing is
/// UnknownSeat — the same name, two different named errors.
#[test]
fn send_names_a_ghost_sender_and_an_unknown_destination_in_full() {
    let root = setup();
    cmd_register(&root, "alpha", "sb", None, None, Vec::new(), None, None).unwrap();
    assert_eq!(
        cmd_send(&root, Some("ghost"), "alpha", "hi", None)
            .unwrap_err()
            .to_string(),
        "seat ghost has no token on this board"
    );
    assert_eq!(
        cmd_send(&root, Some("alpha"), "ghost", "hi", None)
            .unwrap_err()
            .to_string(),
        "seat ghost is not registered on this board"
    );
}

/// A sender that has a token but no readable meta.json is refused
/// before publish. No meta.json is GhostSeat (`seat {name} has no
/// token on this board`); corrupt JSON is CorruptMeta. Either way
/// `to/inbox/` stays empty.
#[test]
fn send_refuses_corrupt_or_missing_sender_meta_without_publishing() {
    let root = setup();
    cmd_register(&root, "beta", "sb", None, None, Vec::new(), None, None).unwrap();
    let sender = seat::create(&root, "alpha").unwrap();
    msg::mint_token(&seat::token_path(&sender)).unwrap();
    assert!(seat::token_path(&sender).is_file());
    assert!(!seat::meta_path(&sender).exists());

    let inbox = seat::seat_dir(&root, "beta").join("inbox");
    let err = send(&root, Some("alpha"), "beta", "no meta", None).unwrap_err();
    assert!(
        matches!(err, SeatError::GhostSeat(ref name) if name == "alpha"),
        "{err}"
    );
    assert_eq!(err.to_string(), "seat alpha has no token on this board");
    assert!(
        msg::list_msg_dir(&inbox).unwrap().is_empty(),
        "missing sender meta publishes nothing"
    );

    std::fs::write(seat::meta_path(&sender), "{").unwrap();
    let err = send(&root, Some("alpha"), "beta", "corrupt meta", None).unwrap_err();
    assert!(matches!(err, SeatError::CorruptMeta { .. }), "{err}");
    assert_eq!(
        err.to_string(),
        format!(
            "corrupt seat meta at {}",
            seat::meta_path(&sender).display()
        )
    );
    assert!(
        msg::list_msg_dir(&inbox).unwrap().is_empty(),
        "corrupt sender meta publishes nothing"
    );
}

/// Puts `seats/alpha` back to the mode it had before the test made
/// it 0555, including when an assertion panics.
struct DirModeGuard {
    path: std::path::PathBuf,
    prev: u32,
}

impl Drop for DirModeGuard {
    fn drop(&mut self) {
        use std::os::unix::fs::PermissionsExt;
        let _ = std::fs::set_permissions(&self.path, std::fs::Permissions::from_mode(self.prev));
    }
}

/// Register alpha and beta, then set `seats/alpha` to mode 0555.
/// `meta.json` stays readable and `update_meta` cannot create
/// `meta.lock` (a first register does not create that file). Returns
/// alpha's `last_seen` — register stores `Some` — and a guard that
/// restores the directory mode. `None` when running as root, which
/// ignores the mode.
fn registered_readonly_sender() -> Option<(std::path::PathBuf, String, DirModeGuard)> {
    use std::os::unix::fs::PermissionsExt;
    if unsafe { libc::geteuid() } == 0 {
        eprintln!("skipped: root writes a mode 0555 directory");
        return None;
    }
    let root = setup();
    cmd_register(&root, "alpha", "sb", None, None, Vec::new(), None, None).unwrap();
    cmd_register(&root, "beta", "sb", None, None, Vec::new(), None, None).unwrap();
    let dir = seat::seat_dir(&root, "alpha");
    assert!(
        !seat::meta_lock_path(&dir).exists(),
        "a first register does not create meta.lock"
    );
    let last_seen = seat::read_meta(&dir)
        .unwrap()
        .last_seen
        .expect("register stores last_seen");
    let prev = std::fs::metadata(&dir).unwrap().permissions().mode() & 0o777;
    let guard = DirModeGuard {
        path: dir.clone(),
        prev,
    };
    std::fs::set_permissions(&dir, std::fs::Permissions::from_mode(0o555)).unwrap();
    assert_eq!(
        std::fs::metadata(&dir).unwrap().permissions().mode() & 0o777,
        0o555
    );
    Some((root, last_seen, guard))
}

/// After the message is in `to/inbox/`, a `last_seen` stamp that
/// cannot take `meta.lock` does not fail the send. Stderr is the one
/// warning line; alpha's `last_seen` stays the value register stored.
#[test]
fn send_succeeds_when_last_seen_update_fails_after_publish() {
    let Some((root, last_seen, _mode)) = registered_readonly_sender() else {
        return;
    };
    let mut err = Vec::new();
    let header = send_with(
        &root,
        Some("alpha"),
        "beta",
        "published anyway",
        None,
        &mut err,
    )
    .unwrap();
    let stamp = touch_last_seen(&root, "alpha").unwrap_err();
    assert_eq!(
        String::from_utf8(err).unwrap(),
        format!(
            "seat: last_seen for alpha ({}) not updated: {stamp}\n",
            header.id
        )
    );
    let inbox = seat::seat_dir(&root, "beta").join("inbox");
    let messages = msg::list_msg_dir(&inbox).unwrap();
    assert_eq!(messages.len(), 1);
    let (got, body) = msg::read_msg(&messages[0]).unwrap();
    assert_eq!(got.id, header.id);
    assert_eq!(got.from, "alpha");
    assert_eq!(body, "published anyway");
    let meta = seat::read_meta(&seat::seat_dir(&root, "alpha")).unwrap();
    assert_eq!(meta.last_seen.as_deref(), Some(last_seen.as_str()));
    assert!(
        !seat::meta_lock_path(&seat::seat_dir(&root, "alpha")).exists(),
        "update_meta did not create meta.lock"
    );
}

/// The same read-only sender: `cmd_send` returns `Ok(())`, the result
/// `main` exits 0 on, the destination inbox holds the one `.msg`,
/// stderr is `seat: last_seen for {from} ({id}) not updated: {error}`,
/// and stdout is `sent {id} from {from} to {to}`.
#[test]
fn cmd_send_returns_ok_when_last_seen_update_fails_after_publish() {
    let Some((root, last_seen, _mode)) = registered_readonly_sender() else {
        return;
    };
    let mut err = Vec::new();
    let mut out = Vec::new();
    cmd_send_with(
        &root,
        Some("alpha"),
        "beta",
        "stamp fails, send ok",
        None,
        &mut err,
        &mut out,
    )
    .unwrap();
    let inbox = seat::seat_dir(&root, "beta").join("inbox");
    let messages = msg::list_msg_dir(&inbox).unwrap();
    assert_eq!(messages.len(), 1);
    let (header, body) = msg::read_msg(&messages[0]).unwrap();
    assert_eq!(body, "stamp fails, send ok");
    assert_eq!(header.dest, "beta");
    assert_eq!(header.from, "alpha");
    let stamp = touch_last_seen(&root, "alpha").unwrap_err();
    assert_eq!(
        String::from_utf8(err).unwrap(),
        format!(
            "seat: last_seen for alpha ({}) not updated: {stamp}\n",
            header.id
        )
    );
    assert_eq!(
        String::from_utf8(out).unwrap(),
        format!("sent {} from alpha to beta\n", header.id)
    );
    let meta = seat::read_meta(&seat::seat_dir(&root, "alpha")).unwrap();
    assert_eq!(meta.last_seen.as_deref(), Some(last_seen.as_str()));
}

/// `--mail-limit`: stored on meta.json beside `idle_after`, kept when
/// a later register omits it, updated when passed — even with cwd and
/// command both omitted — and an unreadable duration writes nothing
/// (the `BadMailLimit` refusal, exactly `--idle-after`'s rule).
#[test]
fn register_stores_keeps_and_updates_mail_limit() {
    let root = setup();
    cmd_register(&root, "alpha", "sb", None, None, Vec::new(), None, None).unwrap();
    let dir = seat::seat_dir(&root, "alpha");
    assert_eq!(
        seat::read_meta(&dir).unwrap().mail_limit,
        None,
        "a first register without it means the watchdog default"
    );
    let raw = std::fs::read_to_string(seat::meta_path(&dir)).unwrap();
    assert!(!raw.contains("mail_limit"), "{raw}");

    // A passed flag stores it; a later register that omits it keeps it.
    cmd_register(
        &root,
        "alpha",
        "sb",
        None,
        None,
        Vec::new(),
        None,
        Some("90m".into()),
    )
    .unwrap();
    assert_eq!(
        seat::read_meta(&dir).unwrap().mail_limit.as_deref(),
        Some("90m")
    );
    cmd_register(
        &root,
        "alpha",
        "sb",
        None,
        None,
        vec!["/bin/sleep".into(), "9".into()],
        None,
        None,
    )
    .unwrap();
    assert_eq!(
        seat::read_meta(&dir).unwrap().mail_limit.as_deref(),
        Some("90m"),
        "an omitted flag keeps the stored value"
    );
    // idle_after is untouched by a mail-limit pass.
    assert_eq!(seat::read_meta(&dir).unwrap().idle_after, None);

    // A passed flag updates it even when cwd and command are omitted.
    cmd_register(
        &root,
        "alpha",
        "sb",
        None,
        None,
        Vec::new(),
        None,
        Some("45m".into()),
    )
    .unwrap();
    assert_eq!(
        seat::read_meta(&dir).unwrap().mail_limit.as_deref(),
        Some("45m")
    );

    // An unreadable duration is refused and writes nothing, for a
    // duplicate and a new seat alike.
    let before = std::fs::read_to_string(seat::meta_path(&dir)).unwrap();
    for bad in ["30", "m", "1.5h", "10d", "9223372036854775808m"] {
        assert!(
            matches!(
                cmd_register(
                    &root,
                    "alpha",
                    "sb",
                    None,
                    None,
                    Vec::new(),
                    None,
                    Some(bad.into())
                ),
                Err(SeatError::BadMailLimit(_))
            ),
            "{bad} must be refused"
        );
        assert!(
            matches!(
                cmd_register(
                    &root,
                    "fresh",
                    "sb",
                    None,
                    None,
                    Vec::new(),
                    None,
                    Some(bad.into())
                ),
                Err(SeatError::BadMailLimit(_))
            ),
            "{bad} refused for a new seat too"
        );
    }
    assert!(
        !seat::seat_dir(&root, "fresh").exists(),
        "a refused register created nothing"
    );
    assert_eq!(
        std::fs::read_to_string(seat::meta_path(&dir)).unwrap(),
        before,
        "a refused register wrote no meta.json"
    );
}

/// `seat read` and `seat read --lease`: stdout has the deliverable
/// message, and the command exits nonzero with one line per stuck
/// file naming `<seat>/draining/<file>`. It fails if the mode-000
/// files are quarantined or the command's error is the
/// unreadable-message error.
#[test]
fn read_exits_nonzero_and_names_each_stuck_file_after_printing_the_rest() {
    use std::os::unix::fs::PermissionsExt;
    if unsafe { libc::geteuid() } == 0 {
        eprintln!("skipped: root reads a mode 000 file");
        return;
    }
    let root = setup();
    cmd_register(&root, "alpha", "sb", None, None, Vec::new(), None, None).unwrap();
    cmd_register(&root, "beta", "sb", None, None, Vec::new(), None, None).unwrap();
    cmd_send(&root, Some("alpha"), "beta", "readable body", None).unwrap();
    cmd_send(&root, Some("alpha"), "beta", "stuck one", None).unwrap();
    cmd_send(&root, Some("alpha"), "beta", "stuck two", None).unwrap();
    let inbox = seat::seat_dir(&root, "beta").join("inbox");
    let mut stuck_names = Vec::new();
    for p in msg::list_msg_dir(&inbox).unwrap() {
        let (_, body) = msg::read_msg(&p).unwrap();
        if body != "readable body" {
            std::fs::set_permissions(&p, std::fs::Permissions::from_mode(0o000)).unwrap();
            stuck_names.push(p.file_name().unwrap().to_str().unwrap().to_string());
        }
    }
    assert_eq!(stuck_names.len(), 2);

    let mut buf = Vec::new();
    let err = drain::drain(&root, "beta", &mut buf).unwrap_err();
    let text = String::from_utf8(buf).unwrap();
    assert!(text.contains("readable body"), "{text}");
    assert!(
        !text.contains("stuck one") && !text.contains("stuck two"),
        "{text}"
    );
    let err_text = err.to_string();
    let beta = seat::seat_dir(&root, "beta");
    for name in &stuck_names {
        assert!(
            err_text.contains(&format!("beta/draining/{name}")),
            "{err_text}"
        );
        assert!(
            err_text.contains("could not be read") && err_text.contains("left for the next read"),
            "{err_text}"
        );
        assert!(beta.join("draining").join(name).exists(), "{name}");
    }
    assert_eq!(
        err_text.matches("could not be read").count(),
        2,
        "{err_text}"
    );
    assert_eq!(msg::list_msg_dir(&beta.join("archive")).unwrap().len(), 1);
    assert!(msg::list_msg_dir(&beta.join("quarantine"))
        .unwrap()
        .is_empty());

    // `--lease`: one stuck file is made readable again and leased;
    // the other is still named, and it is not leased.
    let deliver = stuck_names[0].clone();
    let still = stuck_names[1].clone();
    std::fs::set_permissions(
        beta.join("draining").join(&deliver),
        std::fs::Permissions::from_mode(0o644),
    )
    .unwrap();
    let (_, body) = msg::read_msg(&beta.join("draining").join(&deliver)).unwrap();
    let mut buf = Vec::new();
    let err = drain::hold(&root, "beta", &mut buf).unwrap_err();
    let text = String::from_utf8(buf).unwrap();
    assert!(text.contains(&body), "{text}");
    let err_text = err.to_string();
    assert!(
        err_text.contains(&format!("beta/draining/{still}")),
        "{err_text}"
    );
    assert!(err_text.contains("could not be read"), "{err_text}");
    assert!(err_text.contains("left for the next read"), "{err_text}");
    assert_eq!(
        err_text.matches("could not be read").count(),
        1,
        "{err_text}"
    );
    assert!(drain::leased(&beta.join("draining").join(&deliver)));
    assert!(!drain::leased(&beta.join("draining").join(&still)));
    assert!(beta.join("draining").join(&still).exists());
    assert!(msg::list_msg_dir(&beta.join("quarantine"))
        .unwrap()
        .is_empty());
}
