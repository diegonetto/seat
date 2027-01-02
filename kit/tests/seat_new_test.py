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
        (noted,) = self.noted()
        self.assertEqual((noted["seat"], noted["name"], noted["account"]), ("new-main", "New One", "one"))

    def test_what_is_refused_changes_nothing(self):
        for flags, seat, says in (((), "crew-main", "in the seat map already"), ((), "New Seat", "no name for a seat"),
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
                self.assertEqual(self.calls[-1], ("seat", "down", "new-main"))
        self.assertEqual((self.noted(), self.mails()), ([], []))
        self.comes_up = lambda row: True
        self.new("--go")
        self.assertIn("new-main", self.rows())


if __name__ == "__main__":
    unittest.main()
