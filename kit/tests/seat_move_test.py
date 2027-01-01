"""seat-move against stand-ins for docket, the seat command, the hub and the agent: what is refused, what one move writes,
what comes back when the seat does not come up as the map says."""
import contextlib
import importlib.machinery
import importlib.util
import io
import json
import os
import sys
import tempfile
import unittest
from pathlib import Path
from unittest.mock import patch

sys.dont_write_bytecode = True
PATH = Path(__file__).resolve().parents[1] / "scripts/seat-move"
LOADER = importlib.machinery.SourceFileLoader("seat_move", str(PATH))
SPEC = importlib.util.spec_from_loader("seat_move", LOADER)
MOVE = importlib.util.module_from_spec(SPEC)
LOADER.exec_module(MOVE)
ROLE = MOVE.ROLE
SEAT = "crew-main"
CHAT = "11111111-2222-4333-8444-555555555555"
NEW_CHAT = "aaaaaaaa-bbbb-4ccc-8ddd-eeeeeeeeeeee"
URL = "https://hapi.bll.dev/sessions/"
KNOWN = {
    "harnesses": {"claude": {"argv": ["/h/hapi", "claude", "--model", "{model}", "--effort", "{effort}"], "expect_cmds": ["hapi"]},
                  "codex": {"argv": ["/h/hapi", "codex", "--model", "{model}"], "expect_cmds": ["hapi"]}},
    "accounts": {"one": {"harness": "claude", "proof": {"LOGIN": None}}, "gpt": {"harness": "codex"},
                 "two": {"harness": "claude", "proof": {"LOGIN": "second"}, "refuses": {"big": "not in this plan"}}}}


class SeatMoveTest(unittest.TestCase):
    def setUp(self):
        temp = tempfile.TemporaryDirectory()
        self.addCleanup(temp.cleanup)
        self.root = Path(temp.name)
        self.folder = self.root / "folder"
        self.folder.mkdir()
        (self.folder / "AGENTS.md").write_text("You run on m1.\n")
        self.runtime = self.root / "runtimes" / SEAT
        self.runtime.mkdir(parents=True)
        (self.runtime.parent / "launches.json").write_text(json.dumps(KNOWN))
        (self.runtime / "harness.json").write_text('{"harness": "claude", "argv": ["old"], "cwd": "%s", "expect_cmds": ["hapi"]}' % self.folder)
        (self.runtime / "wake-target.json").write_text('{"pane_pid": 7, "pane": "%1"}')
        self.state = self.root / ".local/share/seat"
        self.state.mkdir(parents=True)
        (self.state / "alarm-seat").write_text("watcher\n")
        self.map = self.root / "docket/seats.json"
        self.map.parent.mkdir()
        self.row = {"harness": "claude", "account": "one", "model": "m1", "effort": "high", "name": "Crew", "cwd": str(self.folder)}
        self.map.write_text(json.dumps({"schema_version": 1, "seats": {SEAT: self.row, "other": {"model": "x"}}}))
        self.link(CHAT)
        self.session = {"id": CHAT, "active": True, "model": "m1", "metadata": {"flavor": "claude", "claudeSessionId": "native"}}
        self.shown, self.keys = "", []
        self.calls, self.env, self.starts, self.comes_up = [], {}, [], lambda row: True
        for patcher in (
                patch.dict(os.environ, {"SEAT_ROLE_HOME": str(self.root), "SEAT_RUNTIMES": str(self.runtime.parent),
                                        "DOCKET_HOME": str(self.map.parent), "HOME": str(self.root), "SEAT_ROOT": str(self.state)}),
                patch.object(ROLE, "seat_map", lambda timeout=15: json.loads(self.map.read_text())["seats"]),
                patch.object(ROLE, "_agent_pid", lambda pid: os.getpid()),
                patch.object(ROLE.Wake, "connect_hub", lambda wake, deadline: None),
                patch.object(ROLE.Wake, "hub", lambda wake, path, deadline: {"session": self.session}),
                patch.object(ROLE.Wake, "tmux", lambda wake, target, *args, **kw: self.pane(*args)),
                patch.object(ROLE.Wake, "memory_guard", lambda wake: None),
                patch.object(ROLE.Wake, "swarm_confirms_down", lambda wake: True),
                patch.object(ROLE.Wake, "start_down", lambda *args: self.start_down(*args)), patch.object(MOVE, "run", self.run_command),
                patch.object(MOVE.signal, "signal", lambda *args: None), patch.object(MOVE, "WAIT_S", 0.2), patch.object(MOVE.time, "sleep", lambda s: None)):
            patcher.start()
            self.addCleanup(patcher.stop)
        os.environ.pop("SEAT", None)

    def pane(self, verb, *args):
        if verb == "send-keys":
            self.keys.append(args[-2:])
            self.shown = ""
        return self.shown

    def link(self, chat):
        (self.state / "hapi-sessions.json").write_text(json.dumps({"schema_version": 1, "seats": {SEAT: {"url": URL + chat}}}))

    def start_down(self, wake, wrapped, deadline):
        """The seat comes up as the map's row says, in the chat resume-once.json names, or in a new one."""
        row, once = wake.record, self.runtime / "resume-once.json"
        words = json.loads(once.read_text())["argv"] if once.exists() else []
        once.unlink(missing_ok=True)
        self.starts.append((row["account"], row["model"], words))
        if not self.comes_up(row):
            raise ROLE.Result("failed", "no phone session appeared")
        self.session = {"id": CHAT if words else NEW_CHAT, "active": True, "model": row["model"],
                        "metadata": {"flavor": row["harness"], "claudeSessionId": "native"}}
        self.link(self.session["id"])
        self.login = KNOWN["accounts"][row["account"]].get("proof", {}).get("LOGIN")
        raise ROLE.Result("awake", url=URL + self.session["id"])

    def run_command(self, *argv, timeout=60):
        self.calls.append(argv)
        out = ""
        if argv[:2] == ("dkt", "quota"):
            out = json.dumps({"rows": [{"account": "two", "windows": [
                {"label": "5h", "left_pct": 0, "reset": "2027-01-02T01:00:00Z"}, {"label": "week", "left_pct": 41.5}]}]})
        if argv[0].endswith("seat-chat-export"):
            Path(argv[2]).write_text("words")
        return MOVE.subprocess.CompletedProcess(argv, 0, out, "")

    def move(self, *flags, code=0):
        """(what it printed, what it refused); the agent's environment is the one its account gives."""
        self.login = None
        real = Path.read_bytes
        environ = f"/proc/{os.getpid()}/environ"
        read = lambda path: (f"LOGIN={self.login}\0" if self.login else "A=b\0").encode() if str(path) == environ else real(path)
        out, err = io.StringIO(), io.StringIO()
        with patch.object(Path, "read_bytes", read), contextlib.redirect_stdout(out), contextlib.redirect_stderr(err):
            self.assertEqual(MOVE.main([SEAT, *flags]), code, out.getvalue() + err.getvalue())
        return out.getvalue(), err.getvalue()

    def rows(self):
        return json.loads(self.map.read_text())["seats"]

    def noted(self):
        log = self.state / "moves.jsonl"
        return [json.loads(words) for words in log.read_text().splitlines()] if log.exists() else []

    def mails(self):
        return [(c[-2], c[-1]) for c in self.calls if c[:2] == ("seat", "send")]

    def test_without_go_nothing_is_done(self):
        before = self.map.read_bytes()
        out, _ = self.move("--account", "two", "--model", "m2")
        self.assertIn("crew-main then: claude, two, m2, high", out)
        self.assertIn("two: 5h 0% left, SPENT, back 2027-01-02 01:00 UTC, week 42% left", out)
        self.assertIn("nothing was done", out)
        self.assertEqual((self.map.read_bytes(), self.starts), (before, []))
        self.assertEqual([p.name for p in self.map.parent.iterdir()], ["seats.json"])

    def test_claude_to_another_plan_keeps_its_chat(self):
        out, _ = self.move("--account", "two", "--model", "m2", "--go")
        self.assertEqual(self.starts, [("two", "m2", ["--resume", "native", "--existing-session-id", CHAT])])
        self.assertEqual(self.rows(), {SEAT: {**self.row, "account": "two", "model": "m2"}, "other": {"model": "x"}})
        self.assertIn(f"still says it: {self.folder}/AGENTS.md:1: You run on m1.", out)
        self.assertEqual([to for to, _ in self.mails()], ["watcher"])
        self.assertEqual(len(list(self.map.parent.glob("seats.json.bak-*"))), 1)
        (noted,) = self.noted()
        self.assertRegex(noted.pop("at"), r"^\d{4}-\d\d-\d\dT\d\d:\d\d:\d\dZ$")
        self.assertEqual(noted, {"seat": SEAT, "name": "Crew", "account": "two", "harness": "claude", "model": "m2", "effort": "high"})

    def test_a_log_that_cannot_be_written_does_not_stop_a_move(self):
        (self.state / "moves.jsonl").mkdir()
        self.assertIn("moves.jsonl could not be written", self.move("--account", "two", "--go")[0])
        self.assertEqual(self.rows()[SEAT]["account"], "two")

    def test_a_login_that_never_saw_the_folder_is_told_to_trust_it(self):
        self.shown = " Trust this folder?\n /x\n ❯ No, exit\n   Yes, I trust this folder\n"
        out, _ = self.move("--account", "two", "--go")
        self.assertEqual(self.keys, [("Down", "Enter")])
        self.assertIn("trusts it now", out)

    def test_with_nothing_given_the_seat_starts_again_in_its_chat(self):
        before = self.map.read_bytes()
        self.move("--go")
        self.assertEqual(self.starts, [("one", "m1", ["--resume", "native", "--existing-session-id", CHAT])])
        self.assertEqual((self.map.read_bytes(), self.noted()), (before, []))

    def test_another_harness_is_a_new_chat_with_the_old_words_saved(self):
        out, _ = self.move("--harness", "codex", "--account", "gpt", "--model", "g1", "--go", "--from", "boss")
        self.assertEqual(self.starts, [("gpt", "g1", [])])
        saved = next(self.runtime.glob("chat-before-*.md"))
        to, words = self.mails()[0]
        self.assertEqual(to, SEAT)
        self.assertIn(str(saved), words)
        self.assertIn(f'[projects."{self.folder}"]', (self.root / ".codex/config.toml").read_text())
        self.assertIn(("seat", "send", "--from", "boss"), [c[:4] for c in self.calls])

    def test_what_is_refused_changes_nothing(self):
        before = self.map.read_bytes()
        for flags, says in ((("--account", "three"), "no account three"), (("--account", "gpt"), "no account gpt for claude"),
                            (("--account", "two", "--model", "big-1"), "two does not serve big-1: not in this plan"),
                            (("--harness", "codex"), "say both"),
                            (("--harness", "other", "--account", "x", "--model", "y"), "does not say how other is started")):
            with self.subTest(flags):
                self.assertIn(says, self.move(*flags, "--go", code=2)[1])
        self.session["thinking"] = True
        self.assertIn("middle of a turn", self.move("--model", "m2", "--go", code=2)[1])
        with patch.dict(os.environ, {"SEAT": SEAT}):
            self.assertIn("cannot move itself", self.move("--model", "m2", "--go", code=2)[1])
        self.assertEqual((self.map.read_bytes(), self.starts), (before, []))
        self.move("--model", "m2", "--go", "--now")
        self.assertEqual(self.rows()[SEAT]["model"], "m2")

    def test_a_seat_that_does_not_come_up_goes_back(self):
        self.comes_up = lambda row: row["account"] == "one"
        out, _ = self.move("--account", "two", "--go", code=1)
        self.assertIn("NOT MOVED: no phone session appeared", out)
        self.assertIn("runs as before, in its own chat", out)
        self.assertEqual(self.rows()[SEAT], self.row)
        self.assertEqual([s[0] for s in self.starts], ["two", "one"])
        self.assertEqual([n["account"] for n in self.noted()], ["two", "one"])
        self.assertEqual(self.starts[1][2][:2], ["--resume", "native"])

    def test_a_seat_on_the_wrong_login_or_model_goes_back(self):
        start = self.start_down
        for what, says in (("login", "does not run on two"), ("model", "its chat says m0, not m2")):
            with self.subTest(what):
                def wrong(wake, wrapped, deadline):
                    try:
                        start(wake, wrapped, deadline)
                    finally:
                        if what == "login":
                            self.login = None
                        elif wake.record["model"] == "m2":
                            self.session["model"] = "m0"
                with patch.object(ROLE.Wake, "start_down", wrong):
                    out, _ = self.move("--account", "two", "--model", "m2", "--go", code=1)
                self.assertIn(says, out)
                self.assertEqual(self.rows()[SEAT], self.row)


    def test_a_failed_change_of_harness_comes_back_in_the_old_chat(self):
        self.comes_up = lambda row: row["account"] == "one"
        out, _ = self.move("--harness", "codex", "--account", "gpt", "--model", "g1", "--go", code=1)
        self.assertEqual(self.starts[1], ("one", "m1", ["--resume", "native", "--existing-session-id", CHAT]))
        self.assertIn("in its own chat", out)
        self.assertEqual([to for to, _ in self.mails()], ["watcher"])

    def test_back_in_a_new_chat_is_said_to_the_seat(self):
        self.row = {"harness": "codex", "account": "gpt", "model": "g1", "cwd": str(self.folder)}
        self.map.write_text(json.dumps({"seats": {SEAT: self.row}}))
        self.session["metadata"] = {"flavor": "codex"}
        self.comes_up = lambda row: row["account"] == "gpt"
        out, _ = self.move("--harness", "claude", "--account", "one", "--model", "m1", "--go", code=1)
        self.assertIn("in a new chat; the old one's words are in", out)
        self.assertEqual([to for to, _ in self.mails()], [SEAT, "watcher"])

    def test_docket_refusing_the_row_touches_nothing_and_a_slow_hub_is_asked_again(self):
        seats = ROLE.seat_map

        def strict(timeout=15):
            rows = seats(timeout)
            if rows[SEAT].get("effort") == "hgih":
                ROLE.fail("the seat map: effort hgih")
            return rows
        with patch.object(ROLE, "seat_map", strict):
            self.assertIn("effort hgih", self.move("--effort", "hgih", "--go", code=2)[1])
        self.assertEqual((self.rows()[SEAT], self.starts, self.noted()), (self.row, [], []))  # the seat was not touched
        hub, asked = ROLE.Wake.hub, []

        def flaky(wake, path, deadline):
            asked.append(path)
            if len(asked) == 3:  # once, while the new one is looked at
                ROLE.fail("the phone hub is slow")
            return hub(wake, path, deadline)
        with patch.object(ROLE.Wake, "hub", flaky), patch.object(MOVE, "WAIT_S", 5):
            self.move("--model", "m2", "--go")
        self.assertGreaterEqual(len(asked), 4)
        self.assertEqual(self.rows()[SEAT]["model"], "m2")

    def test_a_sleeping_seat_keeps_its_chat_and_its_words(self):
        self.session["active"] = False
        self.move("--model", "m2", "--go")
        self.assertEqual(self.starts[0][2][:2], ["--resume", "native"])
        self.session["active"] = False
        self.move("--harness", "codex", "--account", "gpt", "--model", "g1", "--go")
        self.assertEqual(len(list(self.runtime.glob("chat-before-*.md"))), 1)

    def test_a_turn_that_begins_meanwhile_is_not_cut(self):
        real = self.run_command

        def slow(*argv, timeout=60):
            if argv[0] == "dkt":
                self.session["thinking"] = True  # a mail came in while the limits were read
            return real(*argv, timeout=timeout)
        with patch.object(MOVE, "run", slow):
            self.assertIn("middle of a turn", self.move("--model", "m2", "--go", code=2)[1])
        self.assertEqual((self.rows()[SEAT], self.starts), (self.row, []))


if __name__ == "__main__":
    unittest.main()
