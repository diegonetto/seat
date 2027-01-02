mod alarm;
mod backoff;
mod board;
mod dispatch;
#[cfg(test)]
mod dispatch_tests;
mod drain;
mod dstate;
mod error;
mod hub;
mod identity;
mod incident;
mod msg;
mod seat;
mod session;
mod settle;
mod sleep;
#[cfg(test)]
mod testutil;
mod verbs;
#[cfg(test)]
mod verbs_tests;
mod webhook;
#[cfg(test)]
mod webhook_tests;

use clap::{CommandFactory, Parser, Subcommand};
use std::path::Path;

#[derive(Parser)]
#[command(
    name = "seat",
    version,
    about = "One operator binary for the seat board"
)]
struct Cli {
    /// Board root (overrides SEAT_ROOT; default ~/.local/share/seat)
    #[arg(long, global = true)]
    root: Option<String>,

    #[command(subcommand)]
    command: Option<Command>,
}

#[derive(Subcommand)]
enum Command {
    /// Create the board root and write its marker (idempotent)
    Init,
    /// Register a seat and mint its one-time token
    Register(RegisterArgs),
    /// Send a message from one seat to another. `--from` is fixed by
    /// the identity rule when omitted (a bound session sends as its
    /// seat; anyone else must name one). `inbox` is the owner's own:
    /// only hq's bridge sends as it.
    Send {
        #[arg(long)]
        from: Option<String>,
        /// Destination seat
        to: String,
        body: String,
    },
    /// Print a seat's unread inbox. Plain read prints and archives;
    /// `--lease` prints and leases the mail in `draining/` for 30
    /// minutes instead of archiving, and `--done <ID>...` is
    /// `seat done`: the ids are found board-wide.
    Read {
        #[arg(long)]
        seat: String,
        /// Print the mail but lease it (in `draining/` for 30
        /// minutes) instead of archiving it
        #[arg(long)]
        lease: bool,
        /// `seat done <ID>...`: archive these message ids, found
        /// anywhere on the board (each id 8 lowercase hex characters)
        #[arg(long, value_name = "ID", num_args = 1.., conflicts_with = "lease")]
        done: Vec<String>,
    },
    /// Report a failure to the seat named in `alarm-seat`, as `sb-watch`.
    /// The first is mailed at once; those that follow it closely go in
    /// one later mail
    Alarm { text: String },
    /// Take your own question off the owner's unread mail: he answered it
    /// in your chat. Only mail you sent to `inbox` is moved, and it stays
    /// where it was in the chat
    Settle {
        /// The ids `seat send` printed
        #[arg(required = true, value_name = "ID")]
        ids: Vec<String>,
        /// As in `send`: needed only outside a seat's own session
        #[arg(long)]
        from: Option<String>,
    },
    /// Archive leased messages by id, found anywhere on the board: each
    /// id 8 lowercase hex, and each id settles on its own — a refused
    /// id (unread, quarantined, ambiguous, unknown) never blocks the
    /// others, and any refusal exits nonzero
    Done {
        /// Message ids to archive (each 8 lowercase hex characters)
        #[arg(value_name = "ID", num_args = 1.., required = true)]
        ids: Vec<String>,
    },
    /// Deliver every routed seat's mail (hapi session or webhook;
    /// `--once` runs one scan pass; unrouted seats are pull)
    Dispatch {
        /// Run one scan pass and wait for its workers
        #[arg(long)]
        once: bool,
    },
    /// Bring registered seats into the one swarm session (second call
    /// does not duplicate)
    Up {
        /// Registered seats to bring up (default: every registered seat)
        names: Vec<String>,
    },
    /// Stop seats by killing their panes; prints nothing, reads nothing
    Down {
        /// Registered seats to stop (default: every registered seat)
        names: Vec<String>,
    },
    /// Print the running seats, tile them into one window, then attach
    Gallery,
    /// One row per registered seat: `<name> pane|asleep|awake|unattended mail=<N>`
    Status,
    /// Remove the board under the root (marker, seats/, leftover rooms/)
    Reset,
}

#[derive(clap::Args)]
struct RegisterArgs {
    #[arg(long)]
    seat: String,
    /// Taken and not kept: what a seat runs on is docket's seat map's to say
    #[arg(long)]
    harness: Option<String>,
    /// As `--harness`
    #[arg(long)]
    model: Option<String>,
    /// Absolute working directory the seat's command runs in
    #[arg(long)]
    cwd: Option<String>,
    /// Command words after `--` (may start with `-`); none stores no
    /// command and clears none
    #[arg(last = true)]
    cmd: Vec<String>,
    /// Idle threshold before the dispatcher sleeps this seat's pane
    /// (e.g. 30m, 2h); omitting means never, and a later register
    /// that omits it keeps the stored value
    #[arg(long, value_name = "DURATION")]
    idle_after: Option<String>,
    /// How long mail may sit owed to this seat before the mail
    /// watchdog reports it (e.g. 30m, 2h); omitting means the
    /// watchdog's default, and a later register that omits it keeps
    /// the stored value
    #[arg(long, value_name = "DURATION")]
    mail_limit: Option<String>,
}

/// The caller's session id, read once at the CLI edge (empty means
/// none) and passed into the verbs — library code never reads the
/// environment for this, so tests never race on it.
fn env_session_id() -> Option<String> {
    std::env::var("HAPI_SESSION_ID")
        .ok()
        .filter(|s| !s.is_empty())
}

fn dispatch(root: &Path, cmd: Command, session: Option<&str>) -> error::Result<()> {
    match cmd {
        Command::Init => verbs::cmd_init(root),
        Command::Register(args) => {
            verbs::cmd_register(
                root,
                &args.seat,
                args.cwd,
                args.cmd,
                args.idle_after,
                args.mail_limit,
            )?;
            if args.harness.is_some() || args.model.is_some() {
                println!("--harness and --model are not kept: docket's seat map says them");
            }
            Ok(())
        }
        Command::Send { from, to, body } => {
            let cgroup = std::fs::read_to_string("/proc/self/cgroup").unwrap_or_default();
            let door = std::env::var(identity::SENDER_ENV).ok();
            let from = identity::named_by_door(root, from, session, door);
            identity::owner_only(from.as_deref(), &cgroup)?;
            verbs::cmd_send(root, from.as_deref(), &to, &body, session)
        }
        Command::Read { seat, lease, done } => {
            if lease {
                let mut out = std::io::stdout().lock();
                drain::hold(root, &seat, &mut out)
            } else if !done.is_empty() {
                // `--done` is `seat done`: the `--seat` is still
                // checked (an unknown or corrupt seat keeps its named
                // error), and its name rides the ack's trace line.
                board::ensure_board(root)?;
                seat::read_meta(&seat::seat_dir(root, &seat))?;
                let mut err = std::io::stderr();
                drain::done(root, Some(&seat), &done, &mut err)
            } else {
                let mut out = std::io::stdout().lock();
                drain::drain(root, &seat, &mut out)
            }
        }
        Command::Alarm { text } => incident::cmd_alarm(root, &text, session),
        Command::Settle { ids, from } => {
            let door = std::env::var(identity::SENDER_ENV).ok();
            let from = identity::named_by_door(root, from, session, door);
            settle::cmd_settle(root, from.as_deref(), session, &ids)
        }
        Command::Done { ids } => {
            let mut err = std::io::stderr();
            drain::done(root, None, &ids, &mut err)
        }
        Command::Dispatch { once } => dispatch::cmd_dispatch(root, once),
        Command::Up { names } => session::cmd_up(root, &names),
        Command::Down { names } => session::cmd_down(root, &names),
        Command::Gallery => session::cmd_gallery(root),
        Command::Status => session::cmd_status(root),
        Command::Reset => verbs::cmd_reset(root),
    }
}

fn main() {
    let cli = Cli::parse();
    let root = board::resolve_root(cli.root.as_deref());
    let code = match cli.command {
        None => match Cli::command().print_help() {
            Ok(()) => 0,
            Err(e) => {
                eprintln!("seat: {e}");
                1
            }
        },
        Some(cmd) => {
            let session = env_session_id();
            match dispatch(&root, cmd, session.as_deref()) {
                Ok(()) => 0,
                Err(e) => {
                    eprintln!("seat: {e}");
                    1
                }
            }
        }
    };
    std::process::exit(code);
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The read flags parse exactly as the verb is spelled: `--lease`
    /// alone, `--done` with one or many ids; `--lease` and `--done`
    /// together are refused by the parser, and `--done` with no id is
    /// a parse error, not an empty done. `seat done` parses with one
    /// or many ids, and none is a parse error too. `drain` and
    /// `--hold` are not aliases: clap's ordinary error rejects them.
    #[test]
    fn read_lease_and_done_flags_parse_as_spelled() {
        let parsed = |args: &[&str]| {
            Cli::try_parse_from(std::iter::once("seat").chain(args.iter().copied()))
        };
        let ok = |args: &[&str]| parsed(args).is_ok();
        assert!(ok(&["read", "--seat", "a", "--lease"]));
        assert!(ok(&["read", "--seat", "a", "--done", "ab12cd34"]));
        assert!(ok(&[
            "read", "--seat", "a", "--done", "ab12cd34", "ef567890"
        ]));
        assert!(
            !ok(&["read", "--seat", "a", "--lease", "--done", "ab12cd34"]),
            "--lease and --done together must be refused by the parser"
        );
        assert!(
            !ok(&["read", "--seat", "a", "--done"]),
            "--done with no id is a parse error"
        );
        assert!(ok(&["done", "ab12cd34"]));
        assert!(ok(&["done", "ab12cd34", "ef567890"]));
        assert!(!ok(&["done"]), "done with no id is a parse error");

        let drained = match parsed(&["drain", "--seat", "a"]) {
            Ok(_) => panic!("seat drain parsed"),
            Err(e) => e.to_string(),
        };
        assert!(
            drained.contains("unrecognized subcommand 'drain'"),
            "{drained}"
        );
        let held = match parsed(&["read", "--seat", "a", "--hold"]) {
            Ok(_) => panic!("seat read --hold parsed"),
            Err(e) => e.to_string(),
        };
        assert!(held.contains("unexpected argument '--hold'"), "{held}");
    }

    /// `read --seat X --done` is `seat done`: the seat is checked
    /// (an unknown seat keeps its named error), then the id is found
    /// board-wide — an ack under the wrong seat archives the right
    /// file.
    #[test]
    fn read_done_acks_board_wide_after_checking_the_seat() {
        use crate::msg;
        use crate::seat;
        use crate::testutil::temp_board;
        use crate::verbs;
        let root = temp_board("main-drain-done");
        verbs::cmd_register(&root, "alpha", None, Vec::new(), None, None).unwrap();
        verbs::cmd_register(&root, "beta", None, Vec::new(), None, None).unwrap();
        verbs::cmd_send(&root, Some("alpha"), "beta", "wrong seat ack", None).unwrap();
        let mut out = Vec::new();
        drain::hold(&root, "beta", &mut out).unwrap();
        let staged = msg::list_msg_dir(&seat::seat_dir(&root, "beta").join("draining")).unwrap();
        assert_eq!(staged.len(), 1);
        let name = staged[0].file_name().unwrap().to_str().unwrap().to_string();
        let id = name
            .strip_suffix(".msg")
            .unwrap()
            .rsplit_once('-')
            .unwrap()
            .1
            .to_string();

        dispatch(
            &root,
            Command::Read {
                seat: "alpha".into(),
                lease: false,
                done: vec![id],
            },
            None,
        )
        .unwrap();
        assert!(
            msg::list_msg_dir(&seat::seat_dir(&root, "beta").join("draining"))
                .unwrap()
                .is_empty()
        );
        assert_eq!(
            msg::list_msg_dir(&seat::seat_dir(&root, "beta").join("archive"))
                .unwrap()
                .len(),
            1
        );

        // An unknown --seat keeps its named error.
        let err = dispatch(
            &root,
            Command::Read {
                seat: "ghost".into(),
                lease: false,
                done: vec!["ab12cd34".into()],
            },
            None,
        )
        .unwrap_err();
        assert!(err.to_string().contains("ghost"), "{err}");
    }
}
