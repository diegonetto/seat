//! What the binary says when a print, a pane or a listing fails; throwaway boards, no live tmux.
use std::fs;
use std::os::unix::fs::PermissionsExt;
use std::path::PathBuf;
use std::process::{Command, Output, Stdio};

const FAKE: &str = concat!(env!("CARGO_MANIFEST_DIR"), "/tests/fake-tmux.sh");

struct Board(PathBuf);

impl Board {
    fn new(tag: &str) -> Self {
        let root = std::env::temp_dir().join(format!("seat-faults-{tag}-{}", std::process::id()));
        fs::create_dir(&root).unwrap();
        let board = Self(root);
        board.ok(&["init"]);
        board
    }

    /// `tmux`: lines of shell run before the fake answers, `$1` its verb.
    fn run(&self, args: &[&str], tmux: &str, out: Stdio) -> Output {
        let prog = self.0.join("tmux.sh");
        fs::write(&prog, format!("#!/bin/sh\n{tmux}\nexec {FAKE} \"$@\"\n")).unwrap();
        fs::set_permissions(&prog, fs::Permissions::from_mode(0o755)).unwrap();
        Command::new(env!("CARGO_BIN_EXE_seat"))
            .arg("--root")
            .arg(&self.0)
            .args(args)
            .env("SEAT_TMUX", prog)
            .env("SEAT_FAKE_STATE", self.0.join("tmux.state"))
            .env_remove("HAPI_SESSION_ID")
            .stdout(out)
            .output()
            .unwrap()
    }

    fn ok(&self, args: &[&str]) {
        let out = self.run(args, "", Stdio::piped());
        assert!(out.status.success(), "{args:?}: {out:?}");
    }

    fn panes(&self) -> usize {
        let state = fs::read_to_string(self.0.join("tmux.state")).unwrap();
        state.lines().filter(|line| line.starts_with("P|")).count()
    }

    /// Two seats, each with a pane.
    fn up(&self) {
        for seat in ["alpha", "beta"] {
            self.ok(&["register", seat, "--cwd", "/tmp", "--cmd", "/bin/sleep 30"]);
        }
        self.ok(&["up"]);
        assert_eq!(self.panes(), 2);
    }
}

impl Drop for Board {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

/// One forged message beside a good one, whose print has nowhere to go.
#[test]
fn a_refused_message_is_named_when_the_print_of_another_fails() {
    for lease in [
        &["read", "--seat", "beta"][..],
        &["read", "--seat", "beta", "--lease"],
    ] {
        let board = Board::new(&format!("named-{}", lease.len()));
        for seat in ["alpha", "beta"] {
            board.ok(&["register", seat]);
        }
        board.ok(&["send", "--from", "alpha", "beta", "a forged one"]);
        let inbox = board.0.join("seats/beta/inbox");
        let forged = fs::read_dir(&inbox)
            .unwrap()
            .next()
            .unwrap()
            .unwrap()
            .path();
        let text = fs::read_to_string(&forged).unwrap();
        fs::write(&forged, text.replace("a forged one", "another text")).unwrap();
        board.ok(&["send", "--from", "alpha", "beta", "a good one"]);

        let full = fs::OpenOptions::new()
            .write(true)
            .open("/dev/full")
            .unwrap();
        let out = board.run(lease, "", full.into());
        let said = String::from_utf8_lossy(&out.stderr);
        assert!(!out.status.success());
        assert!(
            said.contains("message from 'alpha' failed mark verification"),
            "{said}"
        );
        assert!(said.contains("No space left"), "{said}");
    }
}

#[test]
fn down_goes_on_past_a_pane_that_went_away_by_itself() {
    let board = Board::new("gone");
    board.up();
    let out = board.run(
        &["down"],
        &format!("[ \"$1\" = kill-pane ] && {FAKE} \"$@\""), // it is gone when seat's own kill comes
        Stdio::piped(),
    );
    assert!(out.status.success(), "{out:?}");
    assert_eq!(board.panes(), 0);
}

#[test]
fn down_stops_the_others_and_fails_when_one_pane_stays() {
    let board = Board::new("stays");
    board.up();
    let first = fs::read_to_string(board.0.join("tmux.state")).unwrap();
    let first = first.lines().find(|l| l.starts_with("P|")).unwrap();
    let pane = first.rsplit('|').next().unwrap().to_string();
    let refuse =
        format!("[ \"$1$3\" = 'kill-pane{pane}' ] && {{ echo 'not allowed' >&2; exit 1; }}");
    let out = board.run(&["down"], &refuse, Stdio::piped());
    assert!(!out.status.success());
    assert!(
        String::from_utf8_lossy(&out.stderr).contains("not allowed"),
        "{out:?}"
    );
    assert_eq!(board.panes(), 1);
}

#[test]
fn a_listing_that_fails_is_an_error_and_a_dead_server_is_not() {
    let board = Board::new("listing");
    board.up();
    let says = |words: &str| {
        let fail = format!("[ \"$1\" = list-panes ] && {{ echo '{words}' >&2; exit 1; }}");
        board.run(&["down"], &fail, Stdio::piped())
    };
    let out = says("protocol version mismatch");
    assert!(!out.status.success());
    assert!(String::from_utf8_lossy(&out.stderr).contains("protocol version mismatch"));
    for dead in [
        "no server running on /tmp/x",
        "error connecting to /tmp/x (No such file or directory)",
    ] {
        assert!(says(dead).status.success());
    }
}
