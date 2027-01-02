"""seat-hub-wait readiness controls and seat-sit's supervised launch against a real tmux.

The hub wait points only at ports the test owns (a live listener and a port
nothing listens on); seat-sit runs inside a real pane of a private tmux server
under a temp root, with its own SEAT_RUNTIMES tree, its own SEAT_ROOT, a stub
harness, and a stub `dkt` and `seat` first on PATH — no host seat, no host seat
map, no host mail, no host port, no network.
"""
import json
import os
from pathlib import Path
import shlex
import shutil
import socket
import stat
import subprocess
import sys
import tempfile
import textwrap
import time
import unittest


ROOT = Path(__file__).resolve().parents[1]
WAIT = ROOT / "scripts" / "seat-hub-wait"
SIT = ROOT / "scripts" / "seat-sit"
SUPERVISE = ROOT / "scripts" / "seat-supervise"
REAL_TMUX = shutil.which("tmux")


def write_exec(path: Path, body: str) -> None:
    path.write_text(textwrap.dedent(body))
    path.chmod(path.stat().st_mode | stat.S_IEXEC)


def free_port() -> int:
    """A loopback port nothing listens on (bound to be chosen, then released)."""
    with socket.socket() as probe:
        probe.bind(("127.0.0.1", 0))
        return probe.getsockname()[1]


class HubWaitTest(unittest.TestCase):
    def run_wait(self, env):
        return subprocess.run([str(WAIT)], check=False, capture_output=True,
                              text=True, env=env, timeout=30)

    def test_open_port_returns_at_once(self):
        with socket.socket() as listener:
            listener.setsockopt(socket.SOL_SOCKET, socket.SO_REUSEADDR, 1)
            listener.bind(("127.0.0.1", 0))
            listener.listen(1)
            env = dict(os.environ, SEAT_HUB_PORT=str(listener.getsockname()[1]))
            started = time.monotonic()
            done = self.run_wait(env)
            elapsed = time.monotonic() - started
        self.assertEqual(done.returncode, 0, done.stderr)
        self.assertEqual(done.stderr, "")
        self.assertLess(elapsed, 1.0)

    def test_closed_port_expires_at_its_ceiling_and_says_so(self):
        env = dict(os.environ, SEAT_HUB_PORT=str(free_port()), SEAT_HUB_WAIT_TIMEOUT="1")
        started = time.monotonic()
        done = self.run_wait(env)
        elapsed = time.monotonic() - started
        self.assertEqual(done.returncode, 0, done.stderr)
        self.assertIn("did not answer", done.stderr)
        self.assertIn("1 s", done.stderr)
        self.assertGreaterEqual(elapsed, 1.0)
        self.assertLess(elapsed, 10.0)


@unittest.skipUnless(REAL_TMUX, "real tmux is required to run seat-sit in a pane")
class PaneCase(unittest.TestCase):
    """seat-sit in a pane of a private tmux server; every host command it calls is a stub."""
    SEAT = "dying-seat"

    def setUp(self):
        self.tmp = tempfile.TemporaryDirectory()
        self.addCleanup(self.tmp.cleanup)
        self.root = Path(self.tmp.name)
        self.runtimes = self.root / "runtimes"
        self.bin = self.root / "bin"
        self.runtimes.mkdir()
        self.bin.mkdir()
        self.runtime = self.runtimes / self.SEAT
        self.runtime.mkdir()
        self.board = self.root / "board"
        self.board.mkdir()
        (self.board / "alarm-seat").write_text("alarm\n")
        self.mails = self.root / "mails.log"
        self.map = self.root / "map.json"
        self.map.write_text('{"seats": {}}')
        write_exec(self.bin / "dkt", f"""\
            #!/bin/sh
            [ "$*" = "seats --json" ] || exit 9
            exec cat {self.map}
            """)
        self.stub_seat("exit 0")
        self.sock = str(self.root / "tmux.sock")
        self.tmux = [REAL_TMUX, "-S", self.sock, "-f", "/dev/null"]
        self.addCleanup(subprocess.run, [REAL_TMUX, "-S", self.sock, "kill-server"],
                        capture_output=True)

    def stub_seat(self, then):
        """A `seat` that logs its session and its words, then runs `then`."""
        write_exec(self.bin / "seat", f"""\
            #!/bin/sh
            echo "[$HAPI_SESSION_ID] $*" >>{self.mails}
            {then}
            """)

    def harness(self, argv, cwd, kind="codex"):
        (self.runtime / "harness.json").write_text(json.dumps({
            "harness": kind, "argv": argv, "cwd": cwd, "expect_cmds": ["hapi"],
        }))

    def sit(self, extra_env=""):
        path = shlex.quote(f"{self.bin}:{os.environ['PATH']}")
        command = (f"env PATH={path} SEAT_ROOT={self.board} SEAT_RUNTIMES={self.runtimes} "
                   f"{extra_env} {SIT} {self.SEAT}")
        done = subprocess.run(self.tmux + ["new-session", "-d", "-s", "swarm", "-P", "-F",
                                           "#{pane_id} #{pane_pid}", command],
                              check=True, capture_output=True, text=True)
        pane, pid = done.stdout.split()
        self.addCleanup(subprocess.run, self.tmux + ["kill-session", "-t", "swarm"],
                        capture_output=True)
        return pane, int(pid)

    def pane_alive(self, pane):
        done = subprocess.run(self.tmux + ["list-panes", "-a", "-F", "#{pane_id}"],
                              capture_output=True, text=True)
        return done.returncode == 0 and pane in done.stdout.split()

    def wait_for(self, predicate, timeout=60):
        deadline = time.monotonic() + timeout
        while time.monotonic() < deadline:
            if predicate():
                return True
            time.sleep(0.1)
        return False

    def pane_text(self, pane):
        """What the pane shows, with wrapped lines joined."""
        return subprocess.run(self.tmux + ["capture-pane", "-p", "-J", "-t", pane],
                              capture_output=True, text=True).stdout

    def stop(self, pane):
        subprocess.run(self.tmux + ["kill-session", "-t", "swarm"], capture_output=True)
        self.assertTrue(self.wait_for(lambda: not self.pane_alive(pane)), "the pane stayed")


class SeatSitTest(PaneCase):
    def test_harness_env_is_exported_to_the_launch(self):
        stub = self.bin / "print-env"
        out = self.root / "env.out"
        write_exec(stub, f"""\
            #!/bin/sh
            echo "GROK_HOME=$GROK_HOME" > {out}
            exit 1
            """)
        (self.runtime / "harness.json").write_text(json.dumps({
            "harness": "grok", "argv": [str(stub)], "cwd": str(self.root),
            "expect_cmds": ["hapi"], "env": {"GROK_HOME": "/tmp/seat-test-grok-home"},
        }))
        self.sit()
        self.assertTrue(self.wait_for(out.exists), "the harness never ran")
        self.assertEqual(out.read_text().strip(), "GROK_HOME=/tmp/seat-test-grok-home")

    def test_bad_harness_env_refuses_the_launch(self):
        (self.runtime / "harness.json").write_text(json.dumps({
            "harness": "grok", "argv": ["/bin/true"], "cwd": str(self.root),
            "expect_cmds": ["hapi"], "env": {"bad name": "x"},
        }))
        pane, _ = self.sit()
        self.assertTrue(self.wait_for(lambda: not self.pane_alive(pane)), "a bad env still launched")
        self.assertFalse((self.runtime / "harness-exit.log").exists())

    def test_harness_dying_at_launch_leaves_the_trace(self):
        stub = self.bin / "die-at-launch"
        write_exec(stub, """\
            #!/bin/sh
            echo "stub: hub unreachable, giving up"
            echo "stub: last words"
            exit 1
            """)
        self.harness([str(stub)], str(self.root))
        pane, pid = self.sit()
        trace = self.runtime / "harness-exit.log"
        self.assertTrue(self.wait_for(trace.exists), "harness-exit.log never appeared")
        self.assertTrue(self.wait_for(lambda: not self.pane_alive(pane)),
                        "the pane never closed after the harness died")
        body = trace.read_text()
        self.assertIn("seat: " + self.SEAT, body)
        self.assertIn("argv: " + str(stub), body)
        self.assertIn("exit: 1", body)
        self.assertIn("stub: hub unreachable, giving up", body)
        self.assertIn("stub: last words", body)
        target = json.loads((self.runtime / "wake-target.json").read_text())
        self.assertEqual(target["pane_pid"], pid)
        self.assertEqual((self.runtime / "pane.pid").read_text().strip(), str(pid))

    def test_wrapped_harness_dying_on_a_closed_hub_port_is_retried(self):
        runs = self.root / "runs.log"
        stub = self.bin / "hapi"
        write_exec(stub, """\
            #!/bin/sh
            echo run >>"$RUNS_LOG"
            echo "hapi: cannot reach the hub"
            exit 3
            """)
        self.harness([str(stub)], str(self.root))
        pane, _ = self.sit(extra_env=(
            f"RUNS_LOG={runs} SEAT_HUB_PORT={free_port()} "
            "SEAT_HUB_WAIT_TIMEOUT=1 SEAT_RETRY_GAP=0.5"))
        trace = self.runtime / "harness-exit.log"
        self.assertTrue(self.wait_for(trace.exists), "harness-exit.log never appeared")
        self.assertTrue(self.wait_for(lambda: not self.pane_alive(pane)),
                        "the pane never closed after the retries ran out")
        self.assertEqual(runs.read_text(), "run\n" * 4)  # one launch, three retries
        body = trace.read_text()
        self.assertIn("exit: 3", body)
        self.assertIn("hapi: cannot reach the hub", body)

    def test_hapi_chrome_wrapper_runs_the_readiness_wait_and_retries(self):
        # claude under the phone link launches through the hapi-chrome wrapper; the supervisor treats it as
        # HAPI-wrapped, so the hub readiness wait runs before the launch and a launch death on a closed hub
        # port is retried, exactly as for `hapi` itself.
        runs = self.root / "runs.log"
        stub = self.bin / "hapi-chrome"
        write_exec(stub, """\
            #!/bin/sh
            echo run >>"$RUNS_LOG"
            echo "hapi-chrome: cannot reach the hub"
            exit 3
            """)
        self.harness([str(stub), "claude", "--model", "claude-fable-5-1"], str(self.root), kind="claude")
        pane, _ = self.sit(extra_env=(
            f"RUNS_LOG={runs} SEAT_HUB_PORT={free_port()} "
            "SEAT_HUB_WAIT_TIMEOUT=1 SEAT_RETRY_GAP=0.5"))
        trace = self.runtime / "harness-exit.log"
        self.assertTrue(self.wait_for(trace.exists), "harness-exit.log never appeared")
        self.assertTrue(self.wait_for(lambda: not self.pane_alive(pane)),
                        "the pane never closed after the retries ran out")
        self.assertEqual(runs.read_text(), "run\n" * 4)  # one launch, three readiness-waited retries
        body = trace.read_text()
        self.assertIn("argv: " + str(stub) + " claude --model claude-fable-5-1", body)
        self.assertIn("exit: 3", body)
        self.assertIn("hapi-chrome: cannot reach the hub", body)


class MapCase(PaneCase):
    """A seat whose harness records its words, and a seat map to start it by."""

    def setUp(self):
        super().setUp()
        self.out = self.root / "argv.out"
        self.stub = self.bin / "record-argv"
        write_exec(self.stub, f"""\
            #!/bin/sh
            printf '%s\\0' "$@" >{self.out}.tmp
            mv {self.out}.tmp {self.out}
            exec sleep 60
            """)

    def store(self, words):
        """harness.json in a layout of its own, so an untouched file is told from a rewritten one."""
        self.stored = {"harness": "codex", "argv": [str(self.stub), *words], "cwd": str(self.root),
                       "expect_cmds": ["hapi"], "env": {"SOME_NAME": "caf\u00e9"}, "extra": {"n": [1, 2.5, None]}}
        (self.runtime / "harness.json").write_text(json.dumps(self.stored, indent=3))
        return (self.runtime / "harness.json").read_bytes()

    def launch(self, extra_env=""):
        """(the words the harness got, what the pane showed) for one start."""
        self.out.unlink(missing_ok=True)
        (self.runtime / "starts.json").unlink(missing_ok=True)  # the hold has its own tests
        pane, _ = self.sit(extra_env)
        self.assertTrue(self.wait_for(self.out.exists), "the harness never ran")
        words, text = self.out.read_text().split("\0")[:-1], self.pane_text(pane)
        self.stop(pane)
        return words, text

    def name_model(self, model):
        self.map.write_text(json.dumps({"seats": {self.SEAT: {"harness": "codex", "model": model}}}))

    def unchanged(self, words, says, extra_env=""):
        saved = self.store(words)
        got, text = self.launch(extra_env)
        self.assertEqual(got, words)
        self.assertEqual((self.runtime / "harness.json").read_bytes(), saved)
        lines = [row for row in text.splitlines() if row.startswith("seat-sit:")]
        self.assertEqual(len(lines), 1 if says else 0, text)
        if says:
            self.assertIn(says, lines[0])


class MapModelTest(MapCase):
    """The seat map's model wins over the one harness.json states."""

    def test_the_maps_model_replaces_each_spelling_once(self):
        self.name_model("new-model")
        for before, after in ((["--model", "old-model"], ["--model", "new-model"]),
                              (["--model=old-model"], ["--model=new-model"]),
                              (["-m", "old-model"], ["-m", "new-model"])):
            with self.subTest(before=before):
                self.store(["first word", *before, "old-model", ""])
                want = ["first word", *after, "old-model", ""]
                words, text = self.launch()
                self.assertEqual(words, want)
                line = [row for row in text.splitlines() if "old-model" in row]
                self.assertEqual(len(line), 1, text)
                self.assertIn("new-model", line[0])
                path = self.runtime / "harness.json"
                self.assertEqual(json.loads(path.read_text()), {**self.stored, "argv": [str(self.stub), *want]})
                self.assertEqual([p.name for p in self.runtime.glob("harness.json*")], ["harness.json"])
                saved, inode = path.read_bytes(), path.stat().st_ino
                words, text = self.launch()
                self.assertEqual(words, want)
                self.assertNotIn("seat-sit:", text)
                self.assertEqual((path.read_bytes(), path.stat().st_ino), (saved, inode))

    def test_a_claude_seat_is_launched_with_the_maps_effort(self):
        row = {"harness": "claude", "model": "new-model", "effort": "high"}
        self.map.write_text(json.dumps({"seats": {self.SEAT: row}}))
        for before, after, says in (
                (["--model", "old-model", "--chrome"], ["--model", "new-model", "--effort", "high", "--chrome"],
                 "model new-model and effort high replaces old-model and none"),
                (["--model=new-model"], ["--model=new-model", "--effort", "high"], "effort high replaces none"),
                (["--effort=low", "-m", "new-model"], ["--effort=high", "-m", "new-model"], "effort high replaces low"),
                (["-m", "new-model", "--effort", "high"], ["-m", "new-model", "--effort", "high"], None)):
            with self.subTest(before=before):
                self.store(before)
                self.stored["harness"] = "claude"
                (self.runtime / "harness.json").write_text(json.dumps(self.stored))
                words, text = self.launch()
                self.assertEqual(words, after)
                self.assertEqual(json.loads((self.runtime / "harness.json").read_text())["argv"][1:], after)
                shown = " ".join(text.split())
                self.assertIn(says, shown) if says else self.assertNotIn("seat-sit:", shown)
        row["harness"] = "codex"  # another CLI spells it its own way: its launch is left alone
        self.map.write_text(json.dumps({"seats": {self.SEAT: row}}))
        self.unchanged(["--model", "new-model"], None)

    def test_the_launch_file_is_used_when_the_map_gives_no_other_model(self):
        words = ["--model", "old-model", "a b"]
        self.name_model("old-model")
        self.unchanged(words, None)
        self.name_model("new-model")
        self.unchanged(["--verbose", "a b"], None)  # states no model
        for model in (None, "", 7):
            with self.subTest(model=model):
                self.name_model(model)
                self.unchanged(words, "names no model")
        self.map.write_text('{"seats": {"other": {"model": "new-model"}}}')
        self.unchanged(words, "does not know " + self.SEAT)

    def test_the_launch_file_is_used_when_the_map_cannot_be_read(self):
        words = ["-m", "old-model"]
        self.map.write_text("not json")
        self.unchanged(words, "could not be read")
        self.map.write_bytes(b"\xff\xfe")
        self.unchanged(words, "could not be checked")
        write_exec(self.bin / "dkt", """\
            #!/bin/sh
            echo "docket: no map" >&2
            echo "second line" >&2
            exit 1
            """)
        self.unchanged(words, "docket: no map second line")
        write_exec(self.bin / "dkt", """\
            #!/bin/sh
            sleep 60
            """)
        started = time.monotonic()
        self.unchanged(words, "could not be read", "SEAT_MAP_TIMEOUT=0.5")
        self.assertLess(time.monotonic() - started, 20)

    def test_a_number_in_the_launch_file_never_stops_it(self):
        self.store(["--port", 3, "--model", "old"])
        self.stored["harness"] = "claude"
        (self.runtime / "harness.json").write_text(json.dumps(self.stored))
        self.map.write_text(json.dumps({"seats": {self.SEAT: {"harness": "claude", "model": "new", "effort": "high"}}}))
        words, text = self.launch()
        self.assertEqual(words, ["--port", "3", "--model", "old"])
        self.assertIn("could not be put in", " ".join(text.split()))


class MadeLaunchTest(MapCase):
    """With launches.json the whole launch is the map's: harness, account, model and effort."""

    def setUp(self):
        super().setUp()
        self.env = self.root / "env.out"
        write_exec(self.stub, f"""\
            #!/bin/sh
            env >{self.env}
            printf '%s\\0' "$@" >{self.out}.tmp
            mv {self.out}.tmp {self.out}
            exec sleep 60
            """)
        self.known = {
            "harnesses": {
                "claude": {"argv": [str(self.stub), "claude", "--model", "{model}", "--effort", "{effort}", "--on"],
                           "expect_cmds": ["claude", "hapi"], "env": {"WINDOW": "800", "PCT": "80"}},
                "codex": {"argv": [str(self.stub), "codex", "--model", "{model}", "-c", "effort={effort}"],
                          "expect_cmds": ["codex"], "codex_bin": "/bin/codex"}},
            "accounts": {"one": {"harness": "claude"}, "gpt": {"harness": "codex"},
                         "two": {"harness": "claude", "env": {"LOGIN": "second"}, "expect_cmds": ["second"]}}}
        self.launches = self.runtimes / "launches.json"
        self.launches.write_text(json.dumps(self.known))

    def row(self, **over):
        row = {"harness": "claude", "account": "one", "model": "m1", "effort": "high", **over}
        self.map.write_text(json.dumps({"seats": {self.SEAT: row}}))

    def kept(self):
        return json.loads((self.runtime / "harness.json").read_text())

    def test_a_move_is_the_maps_row_and_a_start(self):
        self.store(["--model", "old"])  # a codex seat of before
        self.row()
        words, text = self.launch()
        self.assertEqual(words, ["claude", "--model", "m1", "--effort", "high", "--on"])
        self.assertIn("made anew from the seat map: claude, one, m1", " ".join(text.split()))
        self.assertEqual(self.kept(), {
            "made": True, "harness": "claude", "cwd": str(self.root), "argv": [str(self.stub), *words],
            "expect_cmds": ["claude", "hapi"], "env": {"WINDOW": "800", "PCT": "80", "SEAT": self.SEAT}})
        self.assertEqual(json.loads((self.runtime / "wake-target.json").read_text())["harness"], "claude")
        saved = (self.runtime / "harness.json").stat().st_ino
        self.assertNotIn("seat-sit:", self.launch()[1])
        self.assertEqual((self.runtime / "harness.json").stat().st_ino, saved, "nothing moved, nothing written")
        self.row(account="two", model="m2", effort=None)
        self.assertEqual(self.launch()[0], ["claude", "--model", "m2", "--on"], "no effort, no flag")
        self.assertIn("LOGIN=second", self.env.read_text().splitlines())
        self.assertEqual(self.kept()["expect_cmds"], ["claude", "hapi", "second"])
        self.row(harness="codex", account="gpt")
        self.assertEqual(self.launch()[0], ["codex", "--model", "m1", "-c", "effort=high"])
        self.assertNotIn("LOGIN=second", self.env.read_text().splitlines())
        self.assertEqual(self.kept()["codex_bin"], "/bin/codex")

    def test_what_the_seat_states_for_itself_wins_and_stays(self):
        self.store([])
        own = {"env": {"PCT": "40"}}
        (self.runtime / "harness.json").write_text(json.dumps({**self.stored, "own": own}))
        self.row()
        for _ in range(2):
            self.launch()
            self.assertEqual(self.kept()["own"], own)
            self.assertEqual(self.kept()["env"], {"WINDOW": "800", "PCT": "40", "SEAT": self.SEAT})
        self.known["harnesses"]["claude"]["env"]["WINDOW"] = "400"  # one edit for every seat
        self.launches.write_text(json.dumps(self.known))
        self.launch()
        self.assertEqual(self.kept()["env"]["WINDOW"], "400")

    def test_one_start_takes_its_chat_along(self):
        self.store([])
        self.row()
        once = self.runtime / "resume-once.json"
        once.write_text(json.dumps({"argv": ["--resume", "a b"], "at": time.time()}))
        words, text = self.launch()
        self.assertEqual(words[-2:], ["--resume", "a b"])
        self.assertIn("goes on in its own chat", " ".join(text.split()))
        self.assertNotIn("--resume", self.kept()["argv"])
        self.assertNotIn("--resume", self.launch()[0], "one start only")
        for old in (json.dumps({"argv": ["--resume", "x"], "at": time.time() - 700}), "{torn", "[]"):
            with self.subTest(old):
                once.write_text(old)
                self.assertNotIn("--resume", self.launch()[0])

    def test_an_account_the_file_does_not_name_never_opens_on_another_login(self):
        for over in ({"account": "three"}, {"account": "gpt"}, {"account": None}):
            with self.subTest(over):
                self.row(**over)
                self.unchanged(["--model", "old", "--effort", "low"], "launches.json has no account")

    def test_a_launch_that_cannot_work_never_replaces_the_one_that_did(self):
        for over, says in (({"cwd": "~/x"}, "folder ~/x is not there"), ({"cwd": "/nowhere"}, "folder /nowhere")):
            with self.subTest(over):
                self.row(**over)
                self.unchanged(["--model", "old"], says)
        self.row()
        for bad in (True, None, ["x"]):
            with self.subTest(bad):
                self.known["harnesses"]["claude"]["env"]["WINDOW"] = bad
                self.launches.write_text(json.dumps(self.known))
                self.unchanged(["--model", "old"], "something other than text")
        self.known["harnesses"]["claude"]["env"]["WINDOW"] = 400000  # a number is meant as its digits
        self.launches.write_text(json.dumps(self.known))
        old = self.store(["--model", "old"])
        self.launch()
        self.assertEqual(self.kept()["env"]["WINDOW"], "400000")
        before = self.runtime / "harness.json.before-the-map"
        self.assertEqual(json.loads(before.read_text()), json.loads(old))
        self.row(model="m2")
        self.launch()
        self.assertEqual(json.loads(before.read_text()), json.loads(old), "a made one never takes its place")
        by_hand = self.store(["--model", "by-hand"])
        self.launch()
        self.assertEqual(json.loads(before.read_text()), json.loads(by_hand), "the last one by hand is kept")
        self.known["harnesses"]["claude"]["env"]["http_proxy"] = "x"
        self.launches.write_text(json.dumps(self.known))
        self.unchanged(["--model", "old"], "a name that is not NAME")

    def test_without_an_effort_only_its_own_words_go(self):
        self.known["harnesses"]["claude"]["argv"] = [str(self.stub), "--model", "{model}", "--effort={effort}", "--on"]
        self.launches.write_text(json.dumps(self.known))
        self.store([])
        self.row(effort=None)
        self.assertEqual(self.launch()[0], ["--model", "m1", "--on"])

    def test_a_harness_the_file_does_not_hold_starts_from_its_own_file(self):
        self.row(harness="other")
        self.unchanged(["--model", "old"], "does not say how other is started")
        self.launches.write_text("{torn")
        self.row()
        self.unchanged(["--verbose"], "could not be")


class HoldTest(PaneCase):
    """A seat started over and over waits before it starts again."""

    def setUp(self):
        super().setUp()
        self.runs = self.root / "runs.log"
        stub = self.bin / "exit-at-once"
        write_exec(stub, f"""\
            #!/bin/sh
            echo run >>{self.runs}
            exit 1
            """)
        self.harness([str(stub)], str(self.root))
        self.starts = self.runtime / "starts.json"

    def count(self):
        return self.runs.read_text().count("run") if self.runs.exists() else 0

    def sent(self):
        return self.mails.read_text().splitlines() if self.mails.exists() else []

    def seed(self, *ages):
        self.starts.write_text(json.dumps([time.time() - age for age in ages]))

    def runs_through(self, extra_env="SEAT_HOLD_WAIT=300"):
        """One start that launches and ends by itself; returns how long it took."""
        before, started = self.count(), time.monotonic()
        pane, _ = self.sit(extra_env)
        self.assertTrue(self.wait_for(lambda: not self.pane_alive(pane)), "the start was held")
        self.assertEqual(self.count(), before + 1)
        return time.monotonic() - started

    def held(self, extra_env="SEAT_HOLD_WAIT=300"):
        pane, _ = self.sit(extra_env)
        held = self.wait_for(lambda: "Press Enter" in self.pane_text(pane) or not self.pane_alive(pane))
        shown = self.pane_text(pane)
        self.assertIn("Press Enter", shown, f"no hold (waited: {held}, alive: {self.pane_alive(pane)}, "
                      f"runs: {self.count()}, starts: {self.starts.read_text() if self.starts.exists() else None}, "
                      f"now: {time.time()})")
        return pane

    def test_a_start_moves_the_seats_door(self):
        log = self.root / "systemctl.log"
        write_exec(self.bin / "systemctl", f"""\
            #!/bin/sh
            echo "$*" >>{log}
            exit 1
            """)
        self.runs_through()
        self.assertFalse(log.exists())
        self.runs_through("SEAT_DOOR_UNIT=pane-door.service")
        self.assertEqual(log.read_text(), "--user reload --no-block pane-door.service\n")

    def test_ten_starts_run_five_times_and_send_one_mail(self):
        for _ in range(5):
            self.runs_through()
        self.assertEqual(self.sent(), [])
        for number in range(6, 11):
            pane = self.held("SEAT_HOLD_WAIT=300 HAPI_SESSION_ID=the-seats-own")
            self.assertIn(f"{self.SEAT} was started {number} times in 30 minutes", self.pane_text(pane))
            self.assertTrue(self.wait_for(self.sent), "no mail")
            time.sleep(0.5)
            self.assertTrue(self.pane_alive(pane), "the held pane did not stand")
            self.stop(pane)
        self.assertEqual(self.count(), 5)
        self.assertEqual(len(json.loads(self.starts.read_text())), 10)
        mails = self.sent()
        self.assertEqual(len(mails), 1, mails)
        self.assertTrue(mails[0].startswith(f"[] alarm Seat {self.SEAT} "), mails[0])
        self.assertRegex(mails[0], r"started 6 times in 30 minutes.* is held until \d+:\d\d [AP]M .*Enter")

    def test_starts_older_than_the_window_are_forgotten(self):
        for _ in range(5):
            self.runs_through()
        self.starts.write_text(json.dumps([t - 1800 for t in json.loads(self.starts.read_text())]))
        self.runs_through()
        self.assertEqual(len(json.loads(self.starts.read_text())), 1)

    def test_a_clock_gone_back_or_an_unreadable_file_holds_nothing(self):
        self.seed(*[-3600] * 9)
        self.runs_through()
        for body in (b"not json", b"\xff", b'{"a": 1}', b'["x", null, true, [1], NaN, "y"]'):
            with self.subTest(body=body):
                self.starts.write_bytes(body)
                self.runs_through()
                self.assertEqual(len(json.loads(self.starts.read_text())), 1)

    def test_a_clock_set_back_a_little_forgets_no_start(self):
        self.seed(3, 2, 1, -20, -40)
        self.held()
        self.assertEqual(len(json.loads(self.starts.read_text())), 6)

    def test_a_start_far_ahead_of_the_clock_holds_nobody(self):
        self.seed(-300, -300, -900, -1500, -1500)
        self.runs_through()
        self.assertEqual(len(json.loads(self.starts.read_text())), 1)

    def test_a_held_pane_launches_when_the_wait_ends(self):
        self.seed(5, 4, 3, 2, 1)
        self.assertGreaterEqual(self.runs_through("SEAT_HOLD_WAIT=3"), 3)

    def test_enter_launches_a_held_pane_at_once(self):
        self.seed(5, 4, 3, 2, 1)
        pane = self.held()
        self.assertEqual(self.count(), 0)
        subprocess.run(self.tmux + ["send-keys", "-t", pane, "Enter"], check=True)
        self.assertTrue(self.wait_for(lambda: not self.pane_alive(pane), 20), "Enter did not launch")
        self.assertEqual(self.count(), 1)

    def test_a_wait_with_no_input_is_waited_out(self):
        code = ("import importlib.machinery, importlib.util, sys, time\n"
                "sys.dont_write_bytecode = True\n"
                "loader = importlib.machinery.SourceFileLoader('supervise', sys.argv[1])\n"
                "module = importlib.util.module_from_spec(importlib.util.spec_from_loader('supervise', loader))\n"
                "loader.exec_module(module)\n"
                "start = time.monotonic()\n"
                "entered = module.wait_or_enter(start + 1)\n"
                "print(entered, time.monotonic() - start >= 1)\n")
        done = subprocess.run([sys.executable, "-c", code, str(SUPERVISE)], stdin=subprocess.DEVNULL,
                              capture_output=True, text=True, timeout=30)
        self.assertEqual(done.stdout.strip(), "False True", done.stderr)

    def test_a_mail_that_fails_or_hangs_never_stops_the_launch(self):
        record = self.runtime / "hold-mail.json"
        for then, kept in (("exit 1", False), ("sleep 60", True)):
            with self.subTest(then=then):
                self.stub_seat(then)
                self.seed(5, 4, 3, 2, 1)
                before = len(self.sent())
                took = self.runs_through("SEAT_HOLD_WAIT=1 SEAT_HOLD_MAIL_TIMEOUT=2")
                self.assertLess(took, 20)
                self.assertEqual(len(self.sent()), before + 1)
                self.assertEqual(record.exists(), kept)  # a known failure is tried again at the next hold

    def test_one_mail_in_six_hours_and_none_without_an_alarm_seat(self):
        record = self.runtime / "hold-mail.json"
        for age, mails in ((6 * 3600 - 60, 0), (6 * 3600 + 60, 1)):
            record.write_text(json.dumps([time.time() - age]))
            self.seed(5, 4, 3, 2, 1)
            self.runs_through("SEAT_HOLD_WAIT=0.5")
            self.assertEqual(len(self.sent()), mails)
        record.unlink()
        (self.board / "alarm-seat").unlink()
        self.seed(5, 4, 3, 2, 1)
        self.runs_through("SEAT_HOLD_WAIT=0.5")
        self.assertEqual(len(self.sent()), 1)


if __name__ == "__main__":
    unittest.main()
