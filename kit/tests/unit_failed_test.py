"""unit-failed: the mail, its cooldown, and the drop-ins it places. The
script runs as systemd runs it, with stub `seat`, `systemctl` and
`journalctl` on PATH, a throwaway HOME and a fixture unit directory."""

import datetime as dt
import json
import os
from pathlib import Path
import subprocess
import sys
import tempfile
import unittest


ROOT = Path(__file__).resolve().parents[1]
SCRIPT = ROOT / "scripts" / "unit-failed"
TEMPLATE = ROOT / "systemd" / "unit-failed@.service"
UNIT = "matter-nightly-suite.service"
TOKEN = "sk-" + "Ab3_" * 12

# Each stub records its argv, prints its canned output and exits its code.
STUB = f"""#!{sys.executable}
import json, os, sys
from pathlib import Path
here = Path(__file__).resolve()
with open(here.parent / "calls.jsonl", "a") as log:
    log.write(json.dumps([here.name, *sys.argv[1:]]) + chr(10))
canned = json.loads(os.environ["STUBS"])
words = [here.name, *sys.argv[1:3]]
out, code = canned.get(" ".join(words)) or canned.get(" ".join(words[:2])) or ["", 0]
print(out)
sys.exit(code)
"""


class UnitFailedTest(unittest.TestCase):
    def setUp(self):
        tmp = tempfile.TemporaryDirectory()
        self.addCleanup(tmp.cleanup)
        self.home = Path(tmp.name)
        self.bin = self.home / "bin"
        self.bin.mkdir()
        for name in ("seat", "systemctl", "journalctl"):
            (self.bin / name).write_text(STUB)
            (self.bin / name).chmod(0o755)
        self.alarm = self.home / ".local/share/seat/alarm-seat"
        self.alarm.parent.mkdir(parents=True)
        self.alarm.write_text("fable-main\n")
        self.state = self.home / ".local/state/unit-failed" / UNIT
        self.units = self.home / "units"
        self.units.mkdir()
        self.stubs = {
            "systemctl --user is-system-running": ["running", 0],
            "systemctl --user show": ["exit-code", 0],
            "journalctl --user -u": [
                "\n".join(f"line {n}" for n in range(1, 14))
                + f"\nauth {TOKEN} refused\n" + "long word " * 40, 0],
        }

    def run_script(self, *args):
        env = {k: v for k, v in os.environ.items() if k != "SEAT_ROOT"}
        env.update(HOME=str(self.home), PATH=f"{self.bin}:{os.environ['PATH']}",
                   STUBS=json.dumps(self.stubs))
        done = subprocess.run([str(SCRIPT), *args], capture_output=True, text=True, env=env)
        self.assertEqual(done.returncode, 0, done.stderr)
        return done.stdout

    def calls(self, name):
        log = self.bin / "calls.jsonl"
        rows = map(json.loads, log.read_text().splitlines()) if log.exists() else ()
        return [row for row in rows if row[0] == name]

    # notify

    def test_a_failure_mails_the_alarm_seat_once(self):
        self.run_script("notify", UNIT)
        [mail] = self.calls("seat")
        self.assertEqual(mail[:-1], ["seat", "alarm"])
        head, *lines, more = mail[-1].split("\n")
        self.assertRegex(
            head, rf"^{UNIT} failed \(exit-code\) at (1[0-2]|[1-9]):[0-5]\d [AP]M$")
        self.assertEqual(lines[:13], [f"    line {n}" for n in range(1, 14)])
        self.assertEqual(lines[13], "    auth <redacted> refused")
        self.assertEqual(lines[14], "    " + ("long word " * 40)[:200])
        self.assertEqual(more, f"More: journalctl --user -u {UNIT}")
        self.assertEqual(
            self.calls("journalctl"),
            [["journalctl", "--user", "-u", UNIT, "-n", "15", "-o", "cat"]])

    def test_a_token_across_the_cut_leaves_no_part(self):
        self.stubs["journalctl --user -u"] = ["x " * 95 + TOKEN, 0]
        self.run_script("notify", UNIT)
        [mail] = self.calls("seat")
        self.assertNotIn("sk-", mail[-1])

    def test_no_alarm_seat_mails_nothing(self):
        for text in ("", "\nfable-main\n", None):
            with self.subTest(text=text):
                if text is None:
                    self.alarm.unlink()
                else:
                    self.alarm.write_text(text)
                self.assertIn("no alarm-seat", self.run_script("notify", UNIT))
                self.assertEqual(self.calls("seat"), [])
                self.assertFalse(self.state.exists())

    def test_one_mail_per_unit_per_six_hours(self):
        self.run_script("notify", UNIT)
        self.assertIn("within 6 hours", self.run_script("notify", UNIT))
        self.assertEqual(len(self.calls("seat")), 1)
        self.run_script("notify", "collector.service")
        self.assertEqual(len(self.calls("seat")), 2, "the window is per unit")

        def age(**ago):
            last = dt.datetime.now(dt.timezone.utc) - dt.timedelta(**ago)
            self.state.write_text(last.isoformat())
            return self.state.read_text()

        aged = age(hours=5, minutes=58)
        self.run_script("notify", UNIT)
        self.assertEqual(len(self.calls("seat")), 2)
        self.assertEqual(self.state.read_text(), aged, "a held mail must not extend the window")
        age(hours=6, minutes=1)
        self.run_script("notify", UNIT)
        self.assertEqual(len(self.calls("seat")), 3)

    def test_a_stopping_host_mails_nothing_and_a_degraded_one_mails(self):
        self.stubs["systemctl --user is-system-running"] = ["stopping", 1]
        self.run_script("notify", UNIT)
        self.assertEqual(self.calls("seat"), [])
        self.stubs["systemctl --user is-system-running"] = ["degraded", 1]
        self.run_script("notify", UNIT)
        self.assertEqual(len(self.calls("seat")), 1)

    def test_a_failed_send_exits_0_and_opens_no_window(self):
        self.stubs["seat alarm"] = ["", 1]
        self.assertIn("seat alarm exited 1", self.run_script("notify", UNIT))
        self.assertFalse(self.state.exists())

    def test_an_error_inside_the_handler_exits_0(self):
        (self.home / ".local/state").write_text("a file where the directory goes")
        self.assertIn("could not finish", self.run_script("notify", UNIT))

    # install, uninstall

    def fixture(self):
        for name, text in {
            "nightly.timer": "[Timer]\nOnCalendar=daily\nUnit=suite.service\n",
            "suite.service": "[Service]\nType=oneshot\nExecStart=/bin/true\n",
            "snapshot.path": "[Path]\nPathChanged=/tmp/x\n",
            "snapshot.service": "[Service]\nType=oneshot\nExecStart=/bin/true\n",
            "daemon.timer": "[Timer]\nOnCalendar=daily\n",
            "daemon.service": "[Service]\nType=simple\nExecStart=/bin/true\n",
            "untimed.service": "[Service]\nType=oneshot\nExecStart=/bin/true\n",
            "gone.timer": "[Timer]\nOnCalendar=daily\n",
            "self.timer": "[Timer]\nUnit=unit-failed@.service\n",
            "unit-failed@.service": "[Service]\nType=oneshot\nExecStart=/bin/old\n",
        }.items():
            (self.units / name).write_text(text)
        (self.units / "suite.service.d").mkdir()
        (self.units / "suite.service.d/10-other.conf").write_text("[Service]\nNice=5\n")

    def tree(self):
        return {str(p.relative_to(self.units)): p.read_text() if p.is_file() else None
                for p in self.units.rglob("*")}

    def place(self, *args):
        return self.run_script(args[0], "--unit-dir", str(self.units), *args[1:])

    def test_dry_run_names_the_covered_oneshots_and_writes_nothing(self):
        self.fixture()
        before = self.tree()
        out = self.place("install", "--dry-run")
        self.assertIn(TEMPLATE.read_text(), out)
        self.assertEqual(out.split("would cover 2 services:\n")[1],
                         "  snapshot.service\n  suite.service\n")
        self.assertEqual(self.tree(), before)
        self.assertEqual(self.calls("systemctl"), [])

    def test_install_twice_then_uninstall(self):
        self.fixture()
        before = self.tree()
        self.place("install")
        placed = self.tree()
        drop_in = "[Unit]\nOnFailure=unit-failed@%n.service\n"
        self.assertEqual(placed, before | {
            "unit-failed@.service": TEMPLATE.read_text(),
            "suite.service.d/50-unit-failed.conf": drop_in,
            "snapshot.service.d": None,
            "snapshot.service.d/50-unit-failed.conf": drop_in,
        })
        self.place("install")
        self.assertEqual(self.tree(), placed)
        # A service that lost its timer still loses its drop-in.
        (self.units / "nightly.timer").unlink()
        self.place("uninstall")
        del before["unit-failed@.service"], before["nightly.timer"]
        self.assertEqual(self.tree(), before)
        self.assertEqual(self.calls("systemctl"),
                         [["systemctl", "--user", "daemon-reload"]] * 3)

    def test_the_template_runs_notify_with_the_raw_instance(self):
        lines = TEMPLATE.read_text().splitlines()
        self.assertIn("ExecStart=%h/Projects/seat/kit/scripts/unit-failed notify %i", lines)
        self.assertNotIn("[Install]", lines)
        self.assertFalse([line for line in lines if line.startswith("OnFailure")])


if __name__ == "__main__":
    unittest.main()
