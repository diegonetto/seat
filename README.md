# seat

One command for a local board of named seats. Each seat has an inbox of
HMAC-signed messages. `read` prints the inbox and empties it. `up`
starts the command stored on a seat inside one tmux session named
`swarm`.

```sh
cargo install seat
```

## Try it

The default board is `$HOME/.local/share/seat`. Pass `--root` to use
another directory. `init` is the only command that creates a board.

```sh
ROOT=$(mktemp -d)
seat --root "$ROOT" init
seat --root "$ROOT" register --seat alice
seat --root "$ROOT" register --seat bob
seat --root "$ROOT" send --from alice bob hello
seat --root "$ROOT" read --seat bob
```

`read` prints `hello`. A second `read` prints nothing.

## Start a command

`register` stores an absolute directory and an argv. The words after `--`
are the command, not a shell line. `up` starts that command. A seat that
is already running keeps its process until `down` and `up`.

```sh
seat --root "$ROOT" register --seat worker --cwd "$ROOT" -- /bin/sleep 30
seat --root "$ROOT" up worker
seat --root "$ROOT" status
seat --root "$ROOT" down worker
```

`up` with no name starts every registered seat that has a command.
`down` with no name stops every registered seat. Neither command reads
the inbox.

## Verbs

`init`, `register`, `send`, `read`, `done`, `dispatch`, `up`, `down`,
`gallery`, `status`, `reset`. An unknown verb exits 2 with
`error: unrecognized subcommand '<verb>'` and a usage line.

```
seat init
seat register --seat <name> [--cwd ABS] [--idle-after DUR] [--mail-limit DUR] [-- CMD...]
seat send [--from <from>] <to> <body>
seat read --seat <name> [--lease | --done <ID>...]
seat done <ID>...
seat settle [--from <from>] <ID>...
seat alarm <text>
seat dispatch [--once]
seat up [name...]
seat down [name...]
seat gallery
seat status
seat reset
```

`--idle-after` takes a duration (`30m`, `2h` — one integer plus
`s`/`m`/`h`). Omitted on a first register it means never; a later
register that omits it keeps the stored value, and a passed value
updates it even when the launch fields are omitted. `--mail-limit`
takes the same grammar and follows the same rule: how long mail may
sit owed to this seat (in `inbox/` or unleased in `draining/`) before
the mail watchdog reports it — omitted means the watchdog's 15 minute
default for hapi and webhook seats and no check for pull seats, and a
set limit is checked whatever the route.

`gallery` prints the names that have a live pane in `swarm`, joins those
panes into one window named `gallery`, tiles it, and attaches. Each
tile's border shows that pane's `@seat` name. Mouse is on. A zoomed pane
stays full screen across a resize. It does not list a seat that is not
running, and it does not move any other pane.

`read` takes a per-seat lock (`<seat>/lock`) for its whole run: a
second read of the same seat waits, and gives up after 30 seconds with
an error naming the seat. Reads of other seats never wait. `--lease`
and `--done` take the same lock the same way. A message that cannot be
read stays in `draining/`, is named on stderr, and is retried on the
next read, unless its in-flight key is `posted` or `working` and the
hub reports it invoked, in which case the file is archived without
being read and is not paged.

### Lease, then done

A bot that acts on its mail before it can safely say it used it — a
Grok bot run that dies after reading its mail — leases instead of
archiving. The bot's loop: `read --lease`, act, `seat done` the ids it
finished.

`read --lease` receives exactly as `read` does, sets each staged
file's mtime to the lease deadline (`now + 30 minutes`), prints the
mail exactly as `read` prints it, and archives nothing. Order per
file: staged, deadline set, logged, printed; a file whose deadline
cannot be set is not printed and the command fails naming it; a file
whose print fails gets its old mtime back, is not leased, and the
command fails with that error, so the next read prints it (mail
printed before the failure stays leased; `dispatch.log` gains a
`lease-cleared` line). Each leased file appends one line before its
print to `dispatch.log` — `leased seat=<seat> id=<id>
until=<deadline> pid=<pid> ppid=<ppid> parent=<parent's name>`, so a
lease left unsettled names the process that took it; a line that
cannot be written never fails the read. A lease stamps
`last_drained` on every call that prints without error — including
one that printed nothing: a reader that only leases still reads.

`seat settle <ID>...` is the sender's: a question a seat sent to the
owner's `inbox` and that he answered in the seat's own chat goes from
his unread mail to `archive/`, so hq counts it no more. Only the
caller's own verified mail to `inbox` is moved; one he has read already
is success.

`seat done <ID>...` (and `read --seat X --done <ID>...`, the same
command — the seat is still checked) archives each id's mail found
anywhere on the board, so an ack under the wrong `--seat` or a
mistyped id can never succeed silently. Each id settles on its own: a
refused id never blocks the others, every id that can be archived is
archived, and the command exits nonzero when any id was refused — each
refusal reported exactly once, in one error line. Each id is 8
lowercase hex, else that id is refused. Per id, every seat is searched
for `*-<id>.msg` in `draining/`, `inbox/`, `archive/` and
`quarantine/`: two or more matches in `draining/` is refused naming
both; exactly one is the pick, leased or not; two or more matches in
`inbox/` is refused naming every `<seat>/inbox/<file>` (`id {id}
matches multiple inbox files`); exactly one match in `inbox/` is
archived only for a `webhook.payload` seat whose
`<seat>/webhook-delivered.json` records the id (payload mode's
delivered mail) — any other inbox match is refused (`read it first`);
a match already in `archive/` is success (nothing moves) only when
`draining/` and `inbox/` are empty; a match in `quarantine/` is
refused (never delivered), and an `archive/` match still outranks it;
an id the board cannot account for anywhere is refused
(`not on this board`). The pick and the rename happen under
the owning seat's lock, where the id's folder is re-resolved — an id a
read or lease moved to `draining/` by then is archived from there, so
a settle never exits 0 with the mail still leased — and `last_drained`
is stamped on each seat a file was archived for. Each archived id
appends one line to `<root>/dispatch.log`: `done seat=<seat> id=<id>
by=<--seat if given, else "unknown">`; when the caller's `--seat` is a
different seat, one stderr line names both. Done prints nothing on
stdout.

Leased mail stays leased: a plain `read`, a second `--lease` and the hapi
pass all leave it alone until its deadline passes, and no ring, no
scan worker and no `undelivered` alarm count it as owed — the 2 s
scan starts a worker and the ring fires the moment the deadline
passes, with no new mail. A bot run that dies after its lease loses no
mail: the mail is rung and printed again after the 30 minutes, under
the redelivery line first:

```
[redelivery] check whether you already did this; if so, only run: seat done <id>
```

`read` and `read --lease` print that line (with the real id) before
any message that was already in `draining/` when they ran — an
expired lease, a crashed read, or mail the dispatcher staged and
pushed — so mail a read or lease showed twice never looks like new
mail. The exception is mail a payload-mode seat was already shown in
the webhook body: its file was never in `draining/` before, so a later
lease stages and prints it fresh, without the redelivery line — retire
such mail with `seat done <id>` rather than leasing it twice. A
duplicate after a clock jump is possible and a loss is not. The lease
clock is the file's mtime; the alarm's is the header `ts`.

`status` counts `inbox/` only, so leased mail in `draining/` is not
counted. A payload-mode seat marks hq mail done by id after acting on
the payload — the payload carries each message's id, and
`seat done <that id>` retires it: the file is still in `inbox/`, and
the id's record in `<seat>/webhook-delivered.json` is what the ack
archives it by (an id with no record is unread and stays refused).

## Deliver to a hub session

`dispatch` is the one service that delivers the board's mail. Run it
long-running; `--once` runs a single scan pass. It takes an exclusive,
non-blocking lock on `<root>/dispatch.lock` for its whole life (`--once`
included): one dispatcher per board, and a second dispatcher exits
nonzero at once with one line naming the lock. Every 2 s it scans the
seats and routes each one by configuration alone: a seat bound in
`<root>/hapi-sessions.json` is `hapi` (even if it also holds webhook
files), else a seat directory holding `webhook.url` is `webhook`, else
pull — no push and no receive, that seat reads when it chooses. A
slow hub delays only its own seat, every HTTP request is bounded at
10 s, and SIGTERM exits cleanly. Each hapi item is tracked by a stable
key recorded in `<seat>/dispatch.json` atomically before anything is
POSTed, so a crash resumes and a retry re-POSTs the same key. An item
commits only when the hub reports it invoked while its session is
still active; a pass that finds the session inactive with items in
flight moves them to fresh delivery keys and re-sends them once the
session is active again (the hub marks queued messages invoked at
session end, and a resume can keep the same session id — mail nobody
read is never archived). One line per delivery and one per failure
land in `<root>/dispatch.log`.

### Sleep and wake

A hapi seat registered with `--idle-after` sleeps when it has been
idle that long: its inbox empty and nothing in flight, its idle clock
(the first pass the dispatcher saw its pane, or the later of that and
a delivery to its currently bound session) past the threshold, the
bound session's `thinking` flag explicitly false (a missing, mistyped,
or unreadable answer — and a session that is gone — never counts as
quiet), the seat a record in the docket seat map (`dkt seats
--json`; a map that cannot be read counts as missing), because the
wake looks the seat up there by name, and the dispatcher's board being
the very board the wake script writes
(`<SEAT_ROLE_HOME|$HOME>/.local/share/seat`; seat-role fixes its
binding file there and calls `seat up` with no `--root`, so a
dispatcher on any other `--root` never sleeps a seat — its wake could
never rewrite this board's bindings). The clock belongs to one pane —
the fact in `dispatch.json` names the pane's id — so a pane that just
started (`seat up`, the gallery, a down-and-up inside one 2 s scan)
starts the clock over and is never killed on the previous pane's
timestamp. Only the pane the fact names goes down — a dead-but-listed
pane never shields it, and a different live pane under the same seat
name cancels the sleep instead of dying — and mail is looked for one
last time (`inbox/` and `draining/`, the pass's own owed set)
immediately before the record and again before any recovery kill, so
a seat holding mail is never put down. The pane goes down through the
same `down` path one pane already uses, `dispatch.json` records
`asleep: {at, reason}`, and `hapi-sessions.json` is left exactly as
the wake's own script wrote it — this crate never writes that file.

A sleep whose kill never landed (the dispatcher died between the
record and the kill) is settled on the next pass, and only when
everything the decision used still holds: the recorded pane id is
still the seat's live pane, the bound session's `thinking` reads
exactly `false` again, the binding stands, and nothing is owed. The
same quiet pane is killed; a pane that is already gone only clears
the fact. A decided miss — a replacement pane, a session that resumed
work or no longer reads quiet (a missing flag, a 404), no binding, or
owed mail — cancels the sleep: the mark and the pane fact clear
together, so the pane stands and the next pane fact starts a fresh
clock. A GET error is no decision: the mark, the fact, and the clock
all stay, and the next pass asks again. A pane brought back after a
completed sleep (the fact already clear) ends the sleep — the mark
clears and that pane starts a fresh clock; it is never killed for the
old decision.

Mail reverses it in the pass that sees it. The scan starts a worker
for an asleep seat whose inbox holds mail — even when the binding file
no longer names the seat, and even when a leftover `webhook.url` would
otherwise route it to the hook — and for an asleep seat whose mark
sits beside a pane fact, a pending kill, whether or not a binding or
mail waits: a restart's leftover mark is settled by the first scan
that sees it. The mail worker's first act is the wake: it runs the kit's own `kit/scripts/seat-role wake <seat>` (found at
`$SEAT_KIT`, else the kit beside the binary, else PATH), waits for the
script to run to its own deadlines, and only a JSON `awake` answer
plus a binding on the re-read delivers in that pass, clearing the mark
and recording `woken: {at, key}`. Any other answer (`busy` from the
shared `role-wake.lock`, `refused`, `failed`, or no binding after an `awake`)
leaves the seat asleep with the item in the inbox, one failure line
naming the script's reason, and the next scan retries. The script's
`up` answer is a hold, not a retry: a pane runs with no phone
session — `up` means stop calling, and a resume-style pane holds the
script's shared `role-wake.lock` through its idle watch — so the wake is not
attempted again until that pane is verifiably gone.

### The webhook adapter

The Grok bots read the board themselves, so the webhook adapter never
runs `receive` and never archives — it rings, and re-rings until every
rung message has left `inbox/` and `draining/` (backoff from 1 min
doubling to 1 h). A webhook worker rechecks its route before each pass
and during its waits, and steps aside when its seat becomes
hapi-bound; it also re-reads the seat's webhook files before each
pass, so a corrected file takes effect at the next ring. Each
successful signal ring writes one line to `<root>/dispatch.log`:
`rung seat=<seat> id=<id>[,<id>...]`, the ids of the files that ring
newly covers (present minus the previous rung set), or of every
present file when a re-ring found nothing new. Two modes,
byte for byte against the scripts they replace:

- **signal** (`wake-grokbot`): `webhook.url` (must start `https://`),
  `bridge.key`, optional `webhook.auth` (one line; an `Authorization:`
  prefix is stripped). The POST body is exactly
  `{"schema_version":1,"seat":<seat>,"ts":<UTC ts>,"nonce":<32 hex>}`
  with `X-Memo-Signature: sha256=<HMAC-SHA256 of the body with
  bridge.key>` — never a message body.
- **payload mode** (kotek-grokbot; enabled by a marker file
  `<seat>/webhook.payload`; the contract came from the retired
  `grok-doorbell.py`): verified direct mail from the
  `inbox` seat rides in the body at most once per message id, with its
  attempted/delivered records kept in the seat directory as
  `<seat>/webhook-attempted.json` and `<seat>/webhook-delivered.json`
  (moved from the retired script's `--runtime` directory; moving
  kotek's config files on Slix is the cutover, not this code). Everything
  else — other senders, mail over 8 KiB, mail whose MAC does
  not verify — gets the signal, and while an attempted hq message is
  still unread nothing at all is sent. When the seat directory also
  holds a marker file `<seat>/webhook.hq-ack`, each successful
  payload delivery is followed by one best-effort receipt POST to hq:
  `{"seat", "message_id"}` to `https://hq.bll.dev/ingest/seat-delivery`
  with the Cloudflare Access headers (`CF-Access-Client-Id` /
  `CF-Access-Client-Secret`) read from `~/.config/bll-ingest/env`,
  User-Agent `bll-seat-mail/1 (Slix)`, 5 s timeout. A missing env
  file or failed receipt is dropped — never resent — and the payload
  delivery stands; the secret values are never logged.

### Staging a Grok bot seat

A Grok bot seat is a webhook seat: the bot reads the board itself, so
delivery rings its webhook instead of posting to a hub session. Stage
the files, register the seat, and leave the dispatcher running:

```sh
seat --root "$ROOT" register --seat matter-grokbot
printf 'https://panel.example/hook\n' > "$ROOT/seats/matter-grokbot/webhook.url"
printf 'bridge-hmac-secret\n'       > "$ROOT/seats/matter-grokbot/bridge.key"
printf 'Bearer bot-token\n'         > "$ROOT/seats/matter-grokbot/webhook.auth"
```

- `webhook.url` — one line, must start `https://`: where each ring is
  POSTed.
- `bridge.key` — one line, the HMAC secret behind `X-Memo-Signature`.
- `webhook.auth` — one line, the `Authorization` value sent verbatim
  (`Bearer <token>`). Without it a receiver that checks auth answers
  401 or 403, and every failed ring's line in `dispatch.log` ends
  with `(check webhook.auth: one line, "Bearer <token>")`.

A mailbox nobody reads any more is closed by a file `closed` in its
seat directory: `seat send` to it is refused with what the file says
(`mail NAME instead`). Remove the file to open it.

`seat dispatch` must be running on the machine that holds the board
(the `seat-dispatch` user service). Ring results land in
`<root>/dispatch.log`: one `failure` line per failed ring — a
corrected `webhook.url`, `bridge.key` or `webhook.auth` takes effect
at the next ring — and the `webhook-failing` alarm fires once until a
ring succeeds.

### Alarms

Five causes, each latched once (one line in `<root>/dispatch.log` and
one direct message from seat `sb-watch` to the seat named in
`<root>/alarm-seat` — one line; when that file is absent or empty the
alarm is the log line only) until the condition clears and returns:
`undelivered` (an item of that seat older than 15 minutes still
undelivered, by the age of its mail file in `inbox/` or `draining/`;
on the hapi pass the bound session is read first: such a file in
flight as `posted` on an active session reporting `thinking: true` is
`working` — the record gets that phase with the time of the read, and
every pass re-reads while any item is stored `working`, old files or
not — and such a file the hub reports invoked on
an active session is delivered, not paged, however long the turn;
every other old file still pages, a hub error pages with the error
named, and the page names what the pass saw — `posted, session idle
for 16 min` only for an explicit `false`, else `thinking unknown` or
`session not active` for what the read said; a `working` message more
than 20 minutes old never pages, but its sender gets one direct message
from `sb-watch` saying it waits on that turn, once per message, with a
`working-notice` line in `dispatch.log`),
`session-inactive` (the bound session is 404 or not
active), `no-answer` (the hub does not answer for that seat's
session), `hub-auth` (the hub refuses auth — board-wide), and
`webhook-failing` (3 failed rings in a row). The fired set persists
in `<root>/dispatch-alarms.json`; a successful hub response clears
`no-answer` and `hub-auth` even when it reports the session inactive.

One incident is one mail. The first alarm is mailed at once; those that
follow it are held, and one mail names them all when ten minutes brought
no new one, with the causes that still stand. While they keep coming it
goes every fifteen minutes, and the last one says that it ended. An
alarm that stays alone gets no second mail. The dispatcher sends these
mails; while it is down they wait for it. `seat alarm TEXT` brings a failure of anything else on the machine
into the same mail, as `unit-failed` does; a held one keeps its first
line, and `<root>/dispatch.log` has every alarm.

### The mail watchdog

Alarms ride the dispatcher they watch, so a hung dispatcher says
nothing. `kit/scripts/seat-mail-watchdog.py` (the
`seat-mail-watchdog.service`/`.timer` user units run it every 2
minutes) reads the board's files only — it never opens a `.msg` file,
takes no lock, runs no `seat` verb and calls no hub — and each
dispatcher pass writes `<root>/dispatch-heartbeat` (one timestamp per
pass; a write that fails is not logged, the stale file is the report).
It checks four things:

- **heartbeat** — absent or its mtime older than 60 s. The first stale
  pass restarts `seat-dispatch.service` once (`systemctl --user`,
  120 s timeout, output private; the incident and its exit land in
  `<root>/watchdog-state.json`) and reports nothing that run when the
  restart exits 0; if the next pass is still stale the problem is
  reported, naming the restart, with no second restart. A fresh
  heartbeat clears the incident.
- **bindings** — `hapi-sessions.json` present but not schema 1 with
  `seats` of objects holding a string `url` (a bad file silently
  drops every binding, so every bound seat goes undelivered).
- **overdue mail** — per seat routed as the dispatcher routes it
  (hapi when bound or asleep, webhook when `webhook.url` exists, else
  pull): owed mail is `inbox/*.msg` plus unleased `draining/*.msg`,
  aged by the name's `ts` (else its mtime — a name without one is
  still counted). The limit is the seat's `--mail-limit`, else 15
  minutes for hapi and webhook seats; pull seats are not checked
  without a set limit.
- **quarantine** — any file in `seats/<name>/quarantine/` is a
  problem while it stays (nothing reads that directory, and a rename
  keeps the send-time mtime, so "new since last run" cannot be told).

One status file, `<root>/watchdog-status.json` (atomic, mode 0600):
`{checked_at, ok, problems: [{key, seat, kind, since, detail}]}`
sorted by key — `heartbeat`, `bindings`, `overdue:<seat>`,
`quarantine:<seat>`; details carry counts, ages, routes, limits and
file names only, never a body, header, token or clock time. One
stdout line ends each pass (`seat mail watchdog pass ok: N problems`),
so the journal stays greppable. Stopping the dispatcher on purpose
means stopping the timer first.

### The identity rule on `--from`

`send` accepts an optional `--from`. Who the message is from is
decided like this:

- Sessions are bound to seats by `<root>/hapi-sessions.json` (written by
  seat-role; a missing or unreadable file means no bindings). When the
  caller's `HAPI_SESSION_ID` is bound to seat X, the message is from X:
  an omitted `--from` means X, and any other `--from` is refused with a
  line naming both seats.
- Without a binding (services, bridges, an ad-hoc terminal), an explicit
  `--from` behaves exactly as `--from` always did.
- Without a binding, an omitted `--from` on `send` is refused: a script
  has to name the seat it speaks for. A door that lets in sessions of no
  seat (a command sent here from another machine) sets `SEAT_SENDER` to a
  registered seat's name, and such a send goes out as that seat.
- `inbox` is the owner, as he writes in hq. On the command line only
  hq's bridge sends as it, known by its systemd unit,
  `seat-mail-bridge.service`; anyone else is refused.
- An unbound sender that has a `HAPI_SESSION_ID` writes it as an
  optional `session` field in the message header, covered by the
  message HMAC like the other header fields: the MAC input is
  `dest|from|<id>:<session>|ts|body` when the field is present and
  `dest|from|id|ts|body` when absent (a message id is exactly 8
  lowercase hex characters and can never contain `:`, so the two forms
  cannot collide, and the session cannot be moved into or out of the
  body without breaking the MAC). A header whose `id` is not exactly 8
  lowercase hex characters, or whose `session` is not 1-64 characters
  of `[A-Za-z0-9-]`, is refused as unreadable. Messages written before
  this field existed still verify.

This rule prevents mistakes on one Unix user, not a deliberate forgery.

`status` prints one row per registered seat, sorted by name:

```
<name> <presence> mail=<N>
```

Presence is `pane`, `asleep`, `awake`, or `unattended`, in that
precedence. `pane` is a live pane in `swarm` tagged `@seat`. `asleep`
is no live pane and the dispatcher's own sleep mark in
`<seat>/dispatch.json` (`asleep: {at, reason}` from `--idle-after`);
it outranks a delivery inside the awake window. `awake` is no pane and
no mark, with a delivery the dispatcher recorded for this seat's bound
session within the last 10 minutes (read from
`<seat>/dispatch.json`; status never asks the hub). `unattended` is
everything else. `mail=<N>` is the number of files in that seat's
inbox — leased mail sitting in `draining/` under a `--lease` deadline is
not counted. It is printed on every row. Mail does not change
presence.

`seat reset` removes the marker, `seats/`, and any leftover `rooms/`.
It removes the root directory only when that leaves the directory
empty.

## Board

```
<root>/marker                 the literal seat
<root>/seats/<name>/          meta.json, token, inbox/, draining/, archive/
<root>/alarm-seat             the seat alarms are mailed to (one line;
                              absent or empty: the log line only)
<root>/dispatch.lock          one dispatcher per board (non-blocking)
<root>/dispatch.log           one line per delivery, failure, alarm, rung,
                              done (the ack trace: done seat=<seat>
                              id=<id> by=<--seat or unknown>)
<root>/dispatch-alarms.json   the latched alarm causes
<root>/alarm-incident.json    the open incident: its last mail, its last
                              alarm, and the alarms held since
<root>/hapi-sessions.json     seat → hapi session bindings (seat-role)
<root>/dispatch-heartbeat     one timestamp per dispatcher pass (watchdog fact)
<root>/watchdog-state.json    the watchdog's restart record for the one
                              stale-heartbeat incident it is handling
<root>/watchdog-status.json   the watchdog's last pass: checked_at, ok,
                              problems sorted by key
```

A command other than `init` refuses a directory it does not recognize
and names the path.

## Kit

`kit/` is the home of the seat's host scripts, moved unchanged in
behaviour from the agent-skills library. One line each:

- `kit/scripts/seat-role` — wake one seat by its seat name
  (`seat-role wake <seat>`; any other word is refused) and link its
  phone (HAPI) session, answering one JSON result, or report why it
  cannot;
  `seat-role pins` reports each seat's model and effort drift from the
  seat map. A stated model that drifts is corrected at the seat's next
  start; a wrapper's own model and the effort are only reported.
- `kit/scripts/seat-sit` — the stored pane command for a gallery seat:
  it settles the launch, records the pane target, then replaces itself
  with seat-supervise. With `launches.json` in the folder that holds the
  seats' runtime folders, the launch is made whole from the seat map's row
  (`harness`, `account`, `model`, `effort`, `cwd`), so a seat moves by an
  edit of its row and a start:

  ```json
  {"harnesses": {"claude": {"argv": ["/path/hapi", "claude", "--model", "{model}", "--effort", "{effort}"],
                            "expect_cmds": ["claude", "hapi"], "env": {"NAME": "for every claude seat"}}},
   "accounts": {"second-login": {"harness": "claude", "env": {"NAME": "what this login needs"}}}}
  ```

  `harness.json` is then the record of the last launch; `own.env` in it is
  the seat's own and wins. An account the file does not name for that
  harness is refused (the last launch written by hand stays beside it as
  `harness.json.before-the-map`), and a harness it does not hold is none of its
  business: those seats start from `harness.json`, as follows. A seat's model is set in one place, the docket seat
  map (`seats.<seat>.model` in `dkt seats --json`). When the `argv` in the
  seat's `harness.json` states another (`--model X`, `--model=X` or
  `-m X`), the launch uses the map's and `harness.json` is rewritten with
  it. A claude seat's effort (`seats.<seat>.effort`) goes in the same way,
  as `--effort`: put in place of a stated one, or behind the model when
  none is stated, for then the CLI opens at its own default. The copy in `harness.json` is used only when the map cannot be read
  within 15 seconds, does not know the seat or names no model, and the pane
  says which. An `argv` that states no model is left alone. A running seat
  takes a new model at its next start.
- `kit/scripts/seat-new SEAT --cwd FOLDER --account A --model M [--name N]
  [--harness H] [--effort E] [--go]` — one new seat, from nothing to its
  first mail: its place on the board, its runtime folder, its row in
  docket's map, its pane and chat, proved as a move is. Without `--go` it
  only says what it would do. It refuses a name the board has already. A
  seat that does not come up is stopped and leaves no row.
- `kit/scripts/seat-move SEAT [--harness H] [--account A] [--model M]
  [--effort E] [--now] [--go]` — moves one seat, every record with it, or
  with nothing given starts it again in its own chat. Without `--go` it
  only says what it would do. Claude to claude keeps the chat on any
  account; any other change opens a new one, after the old one's words were
  saved (`seat-chat-export`). It refuses an account or a harness
  `launches.json` does not hold, a model the account `refuses`, a seat in
  the middle of a turn unless `--now`, and a seat moving itself. When the
  seat does not come up as the map's row says (the process's own
  environment against the account's `proof`, the hub's word for the model),
  the old row comes back and the seat starts as it was. A change of one of
  the four adds a line to `moves.jsonl` in the seat folder: what the seat
  is from that moment on.
- `kit/scripts/seat-supervise` — holds a seat that is started over and
  over: when five or more starts came in the 30 minutes before this one
  (`starts.json` in the seat's runtime directory; a held start counts too),
  the pane says so and waits 10 minutes, then launches. Enter in the pane
  launches at once. The seat in `<root>/alarm-seat` gets one mail from
  `sb-watch` when a hold begins, at most one per seat per 6 hours. Then it
  runs the harness as the pane's foreground
  process group: tmux still names the harness as the pane's command, a
  HAPI-wrapped harness waits for the hub first, and a harness that dies at
  launch leaves `harness-exit.log` (argv, exit code, last lines) in the
  seat's runtime directory, with up to three retries while the hub port is
  closed.
- `kit/scripts/seat-hub-wait` — wait until the HAPI hub accepts a
  connection on `127.0.0.1:3006`; an expired wait is logged and is never
  fatal. One script called from both places: the gallery unit's
  `ExecStartPre` and seat-supervise, so a boot and a hand `seat up` behave
  alike.
- `kit/scripts/seat-gallery-up` — boot: start the pane of every seat
  `dkt seats --names` prints, then link each session through the normal
  wake path, `seat-role wake <seat>`, one seat at a time.
- `kit/scripts/pane-door` — one localhost ttyd per seat pane plus the
  root grid on `127.0.0.1:7700`; its vendored xterm files are in
  `kit/assets/pane-door/`. A seat keeps its port for good: `up` gives a
  new one the next number, in `~/.local/share/pane-door/ports.json`, and
  adds its route to the tmux tunnel when `~/.config/bll-tmux/api-token`
  holds a Cloudflare token that may. Every start of a seat reloads the
  unit, so its door follows it to the new pane.
  `pane-door check` compares the tmux tunnel's live routes with that map
  (exit 1 on a difference, 2 when no tunnel config can be read), and a
  full `up` prints the same check without failing on it. Both record the
  served seats in `~/.local/share/pane-door/doors.json`: each one's port
  and its route (`ok`, `missing`, `wrong`, or `unknown` when no tunnel
  config can be read). A door page and the grid answer a
  `bll-door-ping` window message from `https://hq.bll.dev` with whether
  they are live.
- `kit/scripts/seat-mail-watchdog.py` — the board's read-only mail
  watchdog (see "The mail watchdog"): heartbeat, bindings, overdue
  mail, quarantine, one restart per stale-heartbeat incident, one
  status file.
- `kit/scripts/unit-failed` — mails the seat in `<root>/alarm-seat`, as
  `sb-watch`, when a user unit fails: at most one mail per unit per 6
  hours, none while the host stops. `unit-failed install` covers every
  oneshot service that a `.timer` or `.path` file in
  `~/.config/systemd/user` names, the host's own units included, by
  adding drop-ins only (`--dry-run` lists them); run it again after
  adding a timer. `unit-failed uninstall` removes them.
- `kit/systemd/` — the user units: `seat-gallery.service` (boot),
  `pane-door.service` (the doors),
  `seat-mail-watchdog.service`/`.timer` (the watchdog's oneshot and
  its 2-minute timer), and `unit-failed@.service` (the `OnFailure=`
  handler, placed by `unit-failed install`).
- `kit/tests/` — the kit's unittest suites; run each `*_test.py` with
  `python3`.

`kit/` is not part of the crate package. The live units and the
board's stored `seat-sit` command still point at the agent-skills copy
until the follow-up cutover repoints them here.

## Tests

`cargo test` covers the commands. `tests/smoke.sh` is a shell script and is not part of `cargo test`.

## License

MIT. See `LICENSE`.
