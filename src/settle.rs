//! `seat settle ID...`: a seat takes its own question off the owner's
//! unread mail, because he answered it in the seat's chat.

use crate::error::{Result, SeatError};
use crate::identity::{self, INBOX};
use crate::{board, drain, msg, seat};
use std::path::Path;

/// Move each message this caller sent to the owner's `inbox` seat from
/// `inbox/` or `draining/` to `archive/`: hq shows it as read from then
/// on. One the owner has read already is success. The caller is who
/// `send` would send as, and only its own verified mail is moved. Each
/// id settles on its own; any refusal fails the command, all named.
pub fn cmd_settle(
    root: &Path,
    from: Option<&str>,
    session: Option<&str>,
    ids: &[String],
) -> Result<()> {
    board::ensure_board(root)?;
    let who = identity::resolve_for_send(root, from, session)?.from;
    seat::read_meta_named(root, &who)?;
    let dir = seat::seat_dir(root, INBOX);
    seat::read_meta(&dir)?;
    let _lock = seat::Flock::seat(&dir, INBOX)?;
    let refused: Vec<String> = ids
        .iter()
        .filter_map(|id| match settle_one(root, &dir, &who, id) {
            Ok(why) => why,
            Err(e) => Some(format!("id {id}: {e}")),
        })
        .collect();
    if refused.is_empty() {
        return Ok(());
    }
    Err(SeatError::Settle(refused.join("; ")))
}

/// Why `id` was refused, or `None` when it stands in `archive/`.
fn settle_one(root: &Path, dir: &Path, who: &str, id: &str) -> Result<Option<String>> {
    for stage in ["draining", "inbox", "archive"] {
        let suffix = format!("-{id}.msg");
        let found = msg::list_msg_dir(&dir.join(stage))?
            .into_iter()
            .find(|p| p.to_str().is_some_and(|name| name.ends_with(&suffix)));
        let Some(path) = found.filter(|_| id.len() == 8) else {
            continue;
        };
        if stage == "archive" {
            return Ok(None);
        }
        match drain::verified_header(root, INBOX, &path) {
            Some(header) if header.from == who => {}
            _ => return Ok(Some(format!("id {id} is no message of {who}'s"))),
        }
        let archive = dir.join("archive");
        std::fs::create_dir_all(&archive)?;
        std::fs::rename(&path, archive.join(path.file_name().unwrap_or_default()))?;
        return Ok(None);
    }
    Ok(Some(format!("id {id} is not in the owner's mail")))
}
