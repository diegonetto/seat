"""seat-new against seat-move's stand-ins: what it refuses, what one new seat is made of, what goes when it does not come up."""
import contextlib
import importlib.machinery
import importlib.util
import io
import json
import os
import unittest
from pathlib import Path
from unittest.mock import patch

import seat_move_test as base

PATH = Path(__file__).resolve().parents[1] / "scripts/seat-new"
LOADER = importlib.machinery.SourceFileLoader("seat_new", str(PATH))
NEW = importlib.util.module_from_spec(importlib.util.spec_from_loader("seat_new", LOADER))
LOADER.exec_module(NEW)
# One seat-move for both, so the stand-ins hold here too.
NEW.MOVE, NEW.ROLE, NEW.Refused, NEW.say = base.MOVE, base.ROLE, base.MOVE.Refused, base.MOVE.say


class SeatNewTest(unittest.TestCase):
    pane, rows, noted, mails = (getattr(base.SeatMoveTest, name) for name in ("pane", "rows", "noted", "mails"))
    run_command = base.SeatMoveTest.run_command

    def setUp(self):
        base.SeatMoveTest.setUp(self)
        self.before = self.map.read_bytes()
        self.runtime = self.root / "runtimes" / "new-main"

    def link(self, chat):
        (self.state / "hapi-sessions.json").write_text(json.dumps({"seats": {"new-main": {"url": base.URL + chat}}}))

    def start_down(self, wake, wrapped, deadline):
        (self.runtime / "wake-target.json").write_text('{"pane_pid": 7, "pane": "%1"}')
        base.SeatMoveTest.start_down(self, wake, wrapped, deadline)

    def new(self, *flags, seat="new-main", code=0):
        words = {"--cwd": str(self.folder), "--account": "one", "--model": "m2"}
        words.update(zip(flags[::2], flags[1::2]) if "--go" not in flags else zip(flags[:-1:2], flags[1:-1:2]))
        args = [seat, *(word for pair in words.items() for word in pair), *(["--go"] if "--go" in flags else [])]
        self.login, real, environ = None, Path.read_bytes, f"/proc/{os.getpid()}/environ"
        read = lambda path: (f"LOGIN={self.login}\0" if self.login else "A=b\0").encode() if str(path) == environ else real(path)
        out = io.StringIO()
        with patch.object(Path, "read_bytes", read), contextlib.redirect_stdout(out), contextlib.redirect_stderr(out):
            self.assertEqual(NEW.main(args), code, out.getvalue())
        return out.getvalue()

    def test_one_command_makes_the_whole_seat(self):
        self.assertIn("nothing was done", self.new())
        self.assertEqual((self.map.read_bytes(), self.starts, self.runtime.exists()), (self.before, [], False))
        self.assertIn("made: new-main, claude, one, m2, high", self.new("--name", "New One", "--from", "boss", "--go"))
        row = {"tenant": "internal", "account": "one", "model": "m2", "name": "New One", "harness": "claude",
               "effort": "high", "cwd": str(self.folder)}
        self.assertEqual(self.rows(), {**json.loads(self.before)["seats"], "new-main": row})
        self.assertEqual(self.starts, [("one", "m2", [])])
        register = next(call for call in self.calls if call[:2] == ("seat", "register"))
        self.assertEqual(register[2:8], ("--seat", "new-main", "--cwd", str(self.folder), "--mail-limit", "8760h"))
        self.assertEqual(register[-2:], (str(PATH.parent / "seat-sit"), "new-main"))
        made = json.loads((self.runtime / "harness.json").read_text())
        self.assertEqual(made["argv"], ["/h/hapi", "claude", "--model", "m2", "--effort", "high"])
        self.assertEqual([to for to, _ in self.mails()], ["new-main", "watcher"])
        self.assertFalse((self.runtime / NEW.HALF).exists())
        (noted,) = self.noted()
        self.assertEqual((noted["seat"], noted["name"], noted["account"]), ("new-main", "New One", "one"))

    def test_what_is_refused_changes_nothing(self):
        for flags, seat, says in (((), "crew-main", "in the seat map already"), ((), "New Seat", "no name for a seat"),
                                  ((), "new.main", "no name for a seat"), ((), "root", "no name for a seat"),
                                  (("--cwd", "/not/there"), "new-main", "is not there"), (("--cwd", "here"), "new-main", "whole path"),
                                  (("--account", "three"), "new-main", "no account three"),
                                  (("--account", "two", "--model", "big-1"), "new-main", "not in this plan")):
            with self.subTest(says):
                self.assertIn(says, self.new(*flags, "--go", seat=seat, code=2))
        self.assertEqual((self.map.read_bytes(), self.starts, self.runtime.exists()), (self.before, [], False))
        self.assertNotIn(("seat", "register"), [call[:2] for call in self.calls])

    def test_a_seat_that_does_not_come_up_leaves_no_row(self):
        for what in ("start", "model"):
            with self.subTest(what):
                self.comes_up = lambda row: what != "start"
                wrong = patch.object(base.MOVE.Move, "proof", lambda move, row: "its chat says m0, not m2")
                with wrong if what == "model" else contextlib.nullcontext():
                    self.assertIn("NOT MADE: ", self.new("--go", code=1))
                self.assertEqual(self.rows(), json.loads(self.before)["seats"])
                # One stop is the start's own; the other takes the half-made seat away, and then its page goes.
                self.assertEqual(self.calls.count(("seat", "down", "new-main")), 2)
                self.assertEqual(self.calls[-2:], [("seat", "down", "new-main"), ("systemctl", "--user", "reload", "--no-block", "pane-door.service")])
                self.calls.clear()
        self.assertEqual((self.noted(), self.mails()), ([], []))
        self.comes_up = lambda row: True
        self.new("--go")
        self.assertIn("new-main", self.rows())

    def test_a_name_the_board_or_a_runtime_folder_has_is_not_taken_over(self):
        mailbox = self.state / "seats/new-main"
        mailbox.mkdir(parents=True)
        self.assertIn("is not new", self.new("--go", code=2))
        mailbox.rmdir()
        self.runtime.mkdir()
        (self.runtime / "harness.json").write_text('{"own": ["kept"]}')
        self.assertIn("is not new", self.new("--go", code=2))
        self.assertEqual((self.runtime / "harness.json").read_text(), '{"own": ["kept"]}')
        self.assertEqual((self.map.read_bytes(), self.starts), (self.before, []))

    def test_a_second_command_that_waited_leaves_the_finished_seat_alone(self):
        def meanwhile(account):
            doc = json.loads(self.before)
            doc["seats"]["new-main"] = {"model": "the first one's"}
            self.map.write_text(json.dumps(doc))
            return ""
        with patch.object(base.MOVE, "meter", meanwhile):
            self.assertIn("in the seat map already", self.new("--go", code=2))
        self.assertEqual((self.rows()["new-main"], self.starts), ({"model": "the first one's"}, []))

    def test_no_signal_cuts_it_in_two(self):
        ignored = []
        with patch.object(NEW.signal, "signal", lambda name, what: ignored.append((name, what, self.map.read_bytes() == self.before))):
            self.new("--go")
        signals = NEW.signal
        self.assertEqual(ignored, [(name, signals.SIG_IGN, True) for name in (signals.SIGHUP, signals.SIGTERM, signals.SIGINT)])

    def test_what_could_not_be_taken_back_is_said(self):
        self.comes_up, real = lambda row: False, self.run_command
        def stuck(*argv, **kw):
            done = real(*argv, **kw)
            if argv[0] == "systemctl" or argv[:2] == ("seat", "down") and self.calls.count(argv) > 1:
                done.returncode = 1
            return done
        with patch.object(base.MOVE, "run", stuck):
            said = self.new("--go", code=1)
        self.assertIn("LEFT OVER: its pane may still run", said)
        self.assertIn("its page may still be open", said)
        self.assertNotIn("new-main", self.rows())


if __name__ == "__main__":
    unittest.main()
