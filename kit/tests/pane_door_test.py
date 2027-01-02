"""pane-door argv, map refusal, Shift+Enter bytes, and the root grid. No live seat, no network."""

import base64
import importlib.machinery
import importlib.util
import contextlib
import fcntl
from datetime import datetime, timedelta
import io
import json
import os
from pathlib import Path
import re
import stat
import subprocess
import tempfile
import textwrap
import threading
import unittest
from http.server import BaseHTTPRequestHandler, HTTPServer

import yaml


ROOT = Path(__file__).resolve().parents[1]
_LOADER = importlib.machinery.SourceFileLoader("pane_door", str(ROOT / "scripts" / "pane-door"))
_SPEC = importlib.util.spec_from_loader("pane_door", _LOADER)
DOOR = importlib.util.module_from_spec(_SPEC)
_LOADER.exec_module(DOOR)


def write_exec(path: Path, body: str) -> None:
    path.write_text(textwrap.dedent(body))
    path.chmod(path.stat().st_mode | stat.S_IEXEC)


class PaneDoorTest(unittest.TestCase):
    def setUp(self):
        self.tmp = tempfile.TemporaryDirectory()
        self.addCleanup(self.tmp.cleanup)
        self.root = Path(self.tmp.name)
        self.state = self.root / "state"
        self.runtimes = self.root / "runtimes"
        self.bin = self.root / "bin"
        self.state.mkdir()
        self.runtimes.mkdir()
        self.bin.mkdir()
        self.argv_log = self.root / "argv.jsonl"
        write_exec(self.bin / "ttyd", """\
            #!/usr/bin/env python3
            import json, os, sys, time
            with open(os.environ["STUB_LOG"], "a") as handle:
                handle.write(json.dumps(sys.argv) + chr(10))
            time.sleep(60)
        """)
        self.seats("glm-main", "grok-main")
        write_exec(self.bin / "tmux", """\
            #!/bin/sh
            printf '%s\\n' '%7'
            exit 0
        """)
        self.env = os.environ.copy()
        self.env.update({
            "PANE_DOOR_STATE": str(self.state),
            "PANE_DOOR_RUNTIMES": str(self.runtimes),
            "PANE_DOOR_DKT": str(self.bin / "dkt"),
            "PANE_DOOR_TMUX": str(self.bin / "tmux"),
            "PANE_DOOR_TTYD": str(self.bin / "ttyd"),
            "STUB_LOG": str(self.argv_log),
            # Nothing listens there, so a full up never reads this machine's tunnels.
            "PANE_DOOR_TUNNEL_CONFIGS": "http://127.0.0.1:1/config",
            # And no token, so none changes one.
            "PANE_DOOR_API_TOKEN": str(self.root / "api-token"),
            "PANE_DOOR_TUNNEL_ENV": str(self.root / "tunnel.env"),
            "PANE_DOOR_CLOUDFLARE": "http://127.0.0.1:1",
        })
        self.target("glm-main", "claude")
        self.target("grok-main", "grok")

    def seats(self, *names):
        write_exec(self.bin / "dkt", f"""\
            #!/bin/sh
            if [ "$1" = "seats" ] && [ "$2" = "--names" ]; then
              printf '%s\\n' {" ".join(names)}
              exit 0
            fi
            echo unexpected >&2
            exit 3
        """)

    def tunnel(self, *docs):
        """Serve each document as one cloudflared /config, in the order the door reads them."""
        urls = []
        for doc in docs:
            body = json.dumps(doc).encode()

            class Handler(BaseHTTPRequestHandler):
                def do_GET(self, body=body):
                    self.send_response(200)
                    self.send_header("Content-Length", str(len(body)))
                    self.end_headers()
                    self.wfile.write(body)

                def log_message(self, fmt, *args):
                    return

            server = HTTPServer(("127.0.0.1", 0), Handler)
            self.addCleanup(server.server_close)
            self.addCleanup(server.shutdown)
            threading.Thread(target=server.serve_forever, daemon=True).start()
            urls.append(f"http://127.0.0.1:{server.server_port}/config")
        self.env["PANE_DOOR_TUNNEL_CONFIGS"] = " ".join(urls)

    @staticmethod
    def routes(**ports):
        rules = [{"hostname": "tmux.bll.dev", "path": f"^/{seat.replace('_', '-')}($|/)",
                  "service": f"http://127.0.0.1:{port}"} for seat, port in ports.items()]
        rules.append({"hostname": "tmux.bll.dev", "path": "^/$", "service": "http://127.0.0.1:7700"})
        rules.append({"hostname": "", "path": None, "service": "http_status:404"})
        return {"version": 3, "config": {"ingress": rules}}

    def target(self, seat, harness, pane="%7", socket="/tmp/tmux-test/default"):
        runtime = self.runtimes / seat
        runtime.mkdir(exist_ok=True)
        (runtime / "wake-target.json").write_text(json.dumps({
            "seat": seat,
            "socket": socket,
            "pane": pane,
            "harness": harness,
        }))

    def run_door(self, *args):
        return subprocess.run(
            [str(ROOT / "scripts" / "pane-door"), *args],
            check=False, capture_output=True, text=True, env=self.env,
        )

    def test_newline_bytes(self):
        for harness in ("claude", "codex", "agy", "opencode", "glm"):
            self.assertEqual(DOOR.newline_for(harness)[0], (10,))
        self.assertEqual(DOOR.newline_for("grok"), ((27, 13), "alt-enter"))
        self.assertEqual(DOOR.newline_for("hermes")[0], (10,))

    def test_ttyd_argv_shape(self):
        argv = DOOR.ttyd_argv(
            Path("/usr/local/bin/ttyd"), 7704, "grok-main",
            Path("/var/page.html"), "/tmp/tmux-1/default", "%12", "/grok-main",
        )
        split = argv.index("--")
        flags = argv[:split]
        self.assertEqual(flags[:3], ["/usr/local/bin/ttyd", "-i", "127.0.0.1"])
        for flag in ("-W", "-O", "-m", "-P", "-I"):
            self.assertIn(flag, flags)
        self.assertEqual(flags[flags.index("-m") + 1], "1")
        self.assertEqual(flags[flags.index("-P") + 1], "5")
        self.assertEqual(flags[flags.index("-b") + 1], "/grok-main")
        for banned in ("-a", "-c", "-S"):
            self.assertNotIn(banned, flags)
        self.assertEqual(argv[split + 1:split + 3], ["sh", "-c"])
        script = argv[split + 3]
        self.assertEqual(script, "exec tmux -S /tmp/tmux-1/default attach -t door-grok-main")
        for gone in ("sleep", "resize-pane", "if-shell", ";"):
            self.assertNotIn(gone, script)
        with contextlib.redirect_stderr(io.StringIO()), self.assertRaises(SystemExit):
            DOOR.attach_script("tmux", "/tmp/tmux-1/default", "grok-main", "swarm:gallery")

    def test_off_map_starts_nothing(self):
        result = self.run_door("up", "not-a-seat")
        self.assertEqual(result.returncode, 2, result.stderr)
        self.assertIn("not on the seat map", result.stderr)
        self.assertFalse(self.argv_log.exists())

    def test_up_records_argv_and_down_stops_it(self):
        result = self.run_door("up")
        self.assertEqual(result.returncode, 0, result.stderr)
        self.assertIn("http://127.0.0.1:7701/glm-main/", result.stdout)
        self.assertIn("shift+enter=ctrl-j", result.stdout)
        self.assertIn("http://127.0.0.1:7704/grok-main/", result.stdout)
        self.assertIn("shift+enter=alt-enter", result.stdout)
        self.assertIn("root  http://127.0.0.1:7700/  grid", result.stdout)
        recorded = [json.loads(line) for line in self.argv_log.read_text().splitlines()]
        self.assertEqual(len(recorded), 2)
        for argv in recorded:
            split = argv.index("--")
            flags = argv[:split]
            self.assertIn("-i", flags)
            self.assertEqual(flags[flags.index("-i") + 1], "127.0.0.1")
            self.assertNotIn("-a", flags)
            self.assertNotIn("-c", flags)
            self.assertNotIn("-S", flags)
        grok_page = (self.state / "pages" / "grok-main.html").read_text()
        self.assertIn("new Uint8Array([27, 13])", grok_page)
        self.assertIn('ev.key !== "Enter"', grok_page)
        glm_page = (self.state / "pages" / "glm-main.html").read_text()
        self.assertIn("new Uint8Array([10])", glm_page)
        self.assertNotIn("__NEWLINE__", grok_page)
        again = self.run_door("up")
        self.assertEqual(again.returncode, 0, again.stderr)
        recorded_again = [json.loads(line) for line in self.argv_log.read_text().splitlines()]
        self.assertEqual(len(recorded_again), 2)
        down = self.run_door("down")
        self.assertEqual(down.returncode, 0, down.stderr)
        self.assertIn("glm-main  stopped", down.stdout)
        self.assertIn("grok-main  stopped", down.stdout)
        self.assertEqual(json.loads((self.state / "pids.json").read_text()), {})

    def test_missing_pane_is_skipped(self):
        self.target("grok-main", "grok", pane="%9")
        result = self.run_door("up", "grok-main")
        self.assertNotEqual(result.returncode, 0)
        self.assertIn("pane is not in tmux", result.stderr)
        self.assertFalse(self.argv_log.exists())

    def test_root_grid_page_is_one_iframe_per_seat(self):
        result = self.run_door("up")
        self.assertEqual(result.returncode, 0, result.stderr)
        page = (self.state / "pages" / "root.html").read_text()
        self.assertIn('<iframe src="/glm-main/" title="glm-main"></iframe>', page)
        self.assertIn('<iframe src="/grok-main/" title="grok-main"></iframe>', page)
        self.assertLess(page.index('src="/glm-main/"'), page.index('src="/grok-main/"'))
        self.assertNotIn("figcaption", page)
        self.assertNotIn("<figure", page)
        self.assertIn("overflow:hidden", page)
        self.assertIn("minmax(0,1fr)", page)
        self.assertIn('<button type="button" aria-label="Expand glm-main">', page)
        self.assertIn('<button type="button" aria-label="Expand grok-main">', page)
        self.assertIn('<path d="M16 4l4 0l0 4"/>', page)
        self.assertIn('<path d="M5 9l4 0l0 -4"/>', page)
        self.assertIn("border:0", page)
        self.assertNotIn("\u2922", page)
        self.assertIn(".tile.full{position:fixed;inset:0;z-index:10;}", page)
        self.assertEqual(page.count("<script"), 1)
        self.assertNotIn("<script src", page)
        self.assertNotIn("Escape", page)
        self.assertNotIn("keydown", page)
        self.assertNotIn("drag", page)
        # The iframe stays where it was: no node moves, no src rewrite.
        for moved in ("appendChild", "insertBefore", "replaceChild", "append(", "prepend(", ".src", "removeChild"):
            self.assertNotIn(moved, page)
        self.assertIn("contentWindow.focus()", page)
        self.assertNotIn("<link", page)
        self.assertNotIn("WebSocket", page)
        self.assertNotIn("http://", page)
        # The one address is the origin whose ping the page answers.
        self.assertEqual(re.findall(r"https://[^\"]*", page), ["https://hq.bll.dev"])
        self.assertIsNone(re.search(r"\byou(?:r)?\b", page))
        self.assertNotIn("\u2014", page)
        self.assertIn('src="/a.b/"', DOOR.build_grid(["a.b"]))
        self.assertFalse((self.state / "pages" / "terminals.html").exists())
        pids = json.loads((self.state / "pids.json").read_text())
        self.assertNotIn("terminals", pids)
        self.assertNotIn("root", pids)

    def test_root_spans_seats_on_different_sockets(self):
        self.target("grok-main", "grok", socket="/tmp/tmux-other/default")
        result = self.run_door("up")
        self.assertEqual(result.returncode, 0, result.stderr)
        self.assertIn("root  http://127.0.0.1:7700/  grid", result.stdout)
        recorded = [json.loads(line) for line in self.argv_log.read_text().splitlines()]
        bases = sorted(a[a.index("-b") + 1] for a in recorded)
        self.assertEqual(bases, ["/glm-main", "/grok-main"])
        page = (self.state / "pages" / "root.html").read_text()
        self.assertIn('src="/glm-main/"', page)
        self.assertIn('src="/grok-main/"', page)
        pids = json.loads((self.state / "pids.json").read_text())
        self.assertNotIn("terminals", pids)

    def test_named_up_leaves_the_root_alone(self):
        first = self.run_door("up")
        self.assertEqual(first.returncode, 0, first.stderr)
        self.argv_log.unlink()
        result = self.run_door("up", "glm-main")
        self.assertEqual(result.returncode, 0, result.stderr)
        self.assertNotIn("root", result.stdout)
        self.assertNotIn("grok-main", result.stdout)
        self.assertFalse(self.argv_log.exists())
        pids = json.loads((self.state / "pids.json").read_text())
        self.assertIn("glm-main", pids)
        self.assertIn("grok-main", pids)

    def test_generated_xterm_stays_valid_javascript(self):
        vendor = DOOR.require_vendor()
        page = DOOR.build_page("glm-main", (10,), "ctrl-j", vendor)
        start = page.find("<script>\n") + len("<script>\n")
        script = page[start:page.find("</script>")]
        path = self.root / "xterm-check.js"
        path.write_text(script)
        result = subprocess.run(["node", "--check", str(path)], capture_output=True, text=True)
        self.assertEqual(result.returncode, 0, result.stderr[-400:])

    def test_seat_page_gives_the_scrollbar_width_back_to_the_terminal(self):
        vendor = DOOR.require_vendor()
        page = DOOR.build_page("glm-main", (10,), "ctrl-j", vendor)
        self.assertIn(".xterm .xterm-viewport{overflow-y:hidden;scrollbar-width:none}", page)
        self.assertIn("#term{position:absolute;inset:0;overflow:hidden;}", page)
        self.assertIn("0.05", page)
        body = page[page.find("function fitTerm"):page.find("term.open(")]
        cleared = body.find("scrollBarWidth = 0")
        fitted = body.find("fit.fit()")
        stretched = body.find("scaleX(")
        self.assertGreaterEqual(cleared, 0)
        self.assertLess(cleared, fitted)
        self.assertLess(fitted, stretched)
        self.assertGreater(page.find("fitTerm();", page.find("term.open(")), page.find("term.open("))

    def test_resize_waits_until_the_window_settles(self):
        vendor = DOOR.require_vendor()
        page = DOOR.build_page("glm-main", (10,), "ctrl-j", vendor)
        self.assertIn("const RESIZE_WAIT = 100;", page)
        listener = page[page.find('window.addEventListener("resize"'):]
        timeout_at = listener.find("window.setTimeout")
        self.assertGreater(listener.find("window.clearTimeout"), -1)
        self.assertLess(listener.find("window.clearTimeout"), timeout_at)
        self.assertGreater(listener.find("fitTerm();", timeout_at), timeout_at)
        self.assertGreater(listener.find("sendSize(", timeout_at), timeout_at)
        self.assertLess(page.find("\nfitTerm();\n"), page.find('window.addEventListener("resize"'))

    def test_grid_script_stays_valid_javascript(self):
        page = DOOR.build_grid(["glm-main", "grok-main"])
        start = page.find("<script>\n") + len("<script>\n")
        path = self.root / "grid-check.js"
        path.write_text(page[start:page.find("</script>")])
        result = subprocess.run(["node", "--check", str(path)], capture_output=True, text=True)
        self.assertEqual(result.returncode, 0, result.stderr[-400:])

    def ping(self, page, setup=""):
        """Run the page's own ping listener in node; return what each message got back."""
        start = page.index('window.addEventListener("message"')
        listener = page[start:re.compile(r"^ *\}\);$", re.M).search(page, start).end()]
        path = self.root / "ping.js"
        path.write_text(textwrap.dedent("""\
            const WebSocket = { OPEN: 1 };
            let handler = null;
            const window = { addEventListener: (_name, fn) => { handler = fn; } };
            %s
            %s
            const HQ = "https://hq.bll.dev", PING = { type: "bll-door-ping" };
            const got = [[HQ, PING], ["https://hq.bll.dev.evil.example", PING], ["http://hq.bll.dev", PING],
              [HQ, { type: "other" }], [HQ, "bll-door-ping"], [HQ, null], [HQ, undefined]].map(([origin, data]) => {
              const sent = [];
              handler({ origin, data, source: { postMessage: (...args) => sent.push(args) } });
              return sent;
            });
            handler({ origin: HQ, data: PING, source: null });
            console.log(JSON.stringify(got));
        """) % (setup, listener))
        result = subprocess.run(["node", str(path)], capture_output=True, text=True)
        self.assertEqual(result.returncode, 0, result.stderr[-400:])
        first, *others = json.loads(result.stdout)
        self.assertEqual(others, [[]] * 6)
        return first

    def test_both_pages_answer_hqs_ping_and_nobody_elses(self):
        seat = DOOR.build_page("glm-main", (10,), "ctrl-j", DOOR.require_vendor())
        grid = DOOR.build_grid(["glm-main"])
        for page in (seat, grid):
            for text in ('"https://hq.bll.dev"', '"bll-door-ping"', '"bll-door"'):
                self.assertIn(text, page)
        for socket, live in (("null", False), ("{ readyState: 0 }", False),
                             ("{ readyState: 1 }", True), ("{ readyState: 3 }", False)):
            sent = self.ping(seat, f'const SEAT = "glm-main"; const socket = {socket};')
            self.assertEqual(
                sent, [[{"type": "bll-door", "seat": "glm-main", "live": live}, "https://hq.bll.dev"]], socket)
        self.assertEqual(
            self.ping(grid), [[{"type": "bll-door", "seat": "gallery", "live": True}, "https://hq.bll.dev"]])

    def test_ingress_prints_and_applies_nothing(self):
        self.seats("grok-main", "a.b", "glm-main")
        result = self.run_door("ingress")
        self.assertEqual(result.returncode, 0, result.stderr)
        self.assertIn("not applied", result.stdout)
        self.assertNotIn("pane.bll.dev", result.stdout)
        doc = yaml.safe_load(result.stdout)
        rules = doc["ingress"]
        # Port order, not list order; a.b is new, so it has the next number.
        seats = {"glm-main": 7701, "grok-main": 7704, "a.b": max(DOOR.DOOR_PORTS.values()) + 1}
        seat_rules, tail, fallback = rules[:len(seats)], rules[len(seats):-1], rules[-1]
        self.assertEqual(len(seat_rules), len(seats))
        for rule, seat in zip(seat_rules, seats):
            self.assertEqual(rule["hostname"], "tmux.bll.dev")
            self.assertEqual(rule["service"], f"http://127.0.0.1:{seats[seat]}")
            pattern = re.compile(rule["path"])
            self.assertIsNotNone(pattern.search(f"/{seat}/"))
            self.assertIsNotNone(pattern.search(f"/{seat}/ws"))
            self.assertIsNone(pattern.search(f"/{seat}x/"))
        self.assertEqual(tail, [
            {"hostname": "tmux.bll.dev", "path": "^/$", "service": "http://127.0.0.1:7700"},
        ])
        self.assertEqual(fallback, {"service": "http_status:404"})
        self.assertNotIn("^/terminals", result.stdout)
        self.assertNotIn("7707", result.stdout)
        self.assertNotIn("^/token$", result.stdout)
        self.assertNotIn("^/ws$", result.stdout)
        self.assertFalse(self.argv_log.exists())

    def test_ingress_path_escapes_a_dotted_name(self):
        path = DOOR.ingress_path("a.b")
        self.assertEqual(path, "^/a\\.b($|/)")
        self.assertIsNotNone(re.search(path, "/a.b/"))
        self.assertIsNone(re.search(path, "/axb/"))

    def test_no_port_is_given_to_two_seats(self):
        ports = list(DOOR.DOOR_PORTS.values())
        self.assertEqual(len(ports), len(set(ports)))
        self.assertNotIn(DOOR.ROOT_PORT, ports)

    def test_a_seat_leaving_the_list_moves_no_other_port(self):
        def ports():
            rules = yaml.safe_load(self.run_door("ingress").stdout)["ingress"]
            served = {rule["path"]: rule["service"] for rule in rules if "path" in rule}
            for line in self.run_door("plan").stdout.splitlines():
                name, url = line.split()[:2]
                served[name] = url
            return served

        everyone = ["glm-main", "opus-main", "codex-main", "grok-main", "gemini-main", "fable-main", "grok-rob",
                    "artist"]
        for seat in everyone:
            self.target(seat, "claude")
        self.seats(*everyone)
        before = ports()
        for port, seat in enumerate(everyone, 7701):
            self.assertEqual(before[seat], f"http://127.0.0.1:{port}/{seat}/")
            self.assertEqual(before[DOOR.ingress_path(seat)], f"http://127.0.0.1:{port}")
        for gone in everyone:
            self.seats(*(seat for seat in everyone if seat != gone))
            want = {key: value for key, value in before.items()
                    if key not in (gone, DOOR.ingress_path(gone))}
            self.assertEqual(ports(), want, gone)

    def test_a_new_seat_gets_the_next_port_and_keeps_it(self):
        first = max(DOOR.DOOR_PORTS.values()) + 1
        for seat in ("one-new", "two-new"):
            self.target(seat, "claude")
        self.seats("glm-main", "one-new", "two-new")
        result = self.run_door("up")
        self.assertEqual(result.returncode, 0, result.stderr)
        for port, seat in enumerate(("one-new", "two-new"), first):
            self.assertIn(f"http://127.0.0.1:{port}/{seat}/", result.stdout)
            self.assertIn(f'src="/{seat}/"', (self.state / "pages" / "root.html").read_text())
        # The first one leaves: nobody takes its number, and back again it has it.
        self.seats("three-new", "two-new")
        self.target("three-new", "claude")
        self.assertIn(f":{first + 2}/three-new/", self.run_door("up").stdout)
        self.seats("one-new", "two-new", "three-new")
        plan = self.run_door("plan").stdout
        for port, seat in enumerate(("one-new", "two-new", "three-new"), first):
            self.assertIn(f":{port}/{seat}/", plan)
        self.assertEqual(self.run_door("down").returncode, 0)

    def test_the_door_of_a_seat_that_left_the_map_is_closed(self):
        calls = self.root / "tmux.log"
        write_exec(self.bin / "tmux", f"""\
            #!/bin/sh
            printf '%s ' "$@" >> {calls}; echo >> {calls}
            printf '%s\\n' '%7'
        """)
        self.run_door("up")
        pids = json.loads((self.state / "pids.json").read_text())
        self.seats("glm-main")
        calls.write_text("")
        self.assertEqual(self.run_door("up", "glm-main").returncode, 0)
        self.assertNotIn("kill-session", calls.read_text())  # one seat's `up` looks at that seat
        result = self.run_door("up")
        self.assertEqual(result.returncode, 0, result.stderr)
        self.assertIn("grok-main  stopped: it is not on the seat map", result.stderr)
        self.assertIn("kill-session -t =door-grok-main", calls.read_text())
        self.assertNotIn("kill-session -t =door-glm-main", calls.read_text())
        self.assertFalse(DOOR.pid_is_door(pids["grok-main"]["pid"], "grok-main"))
        left = json.loads((self.state / "pids.json").read_text())
        self.assertEqual((set(left) - {"root"}, left["glm-main"]), ({"glm-main"}, pids["glm-main"]))
        self.assertEqual(self.run_door("down").returncode, 0)

    def test_a_second_up_waits_for_the_first(self):
        with (self.state / "up.lock").open("a") as lock:
            fcntl.flock(lock, fcntl.LOCK_EX)
            second = subprocess.Popen([str(ROOT / "scripts" / "pane-door"), "up"], env=self.env,
                                      stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL)
            with self.assertRaises(subprocess.TimeoutExpired):
                second.wait(1.5)
            self.assertFalse((self.state / "pids.json").exists())
        self.assertEqual(second.wait(20), 0)
        self.assertEqual(self.run_door("down").returncode, 0)

    def test_a_broken_port_file_stops_before_a_number_is_given_twice(self):
        for text in ("{", "[]", '{"glm-main": "7701"}'):
            (self.state / "ports.json").write_text(text)
            result = self.run_door("up")
            self.assertEqual(result.returncode, 1, text)
            self.assertIn("cannot read", result.stderr)
            self.assertEqual((self.state / "ports.json").read_text(), text)

    def cloud(self, rules):
        """A Cloudflare and the cloudflared that follows it, over one list of rules; returns what was put."""
        live, puts = {"config": {"ingress": rules, "warp-routing": {"enabled": False}}}, []

        class Handler(BaseHTTPRequestHandler):
            def answer(self, doc):
                body = json.dumps(doc).encode()
                self.send_response(200)
                self.send_header("Content-Length", str(len(body)))
                self.end_headers()
                self.wfile.write(body)

            def do_GET(self):
                self.answer(live if self.path == "/config" else {"success": True, "result": live})

            def do_PUT(self):
                body = json.loads(self.rfile.read(int(self.headers["Content-Length"])))
                puts.append((self.path, self.headers["Authorization"], body))
                live["config"] = body["config"]
                self.answer({"success": True, "result": live})

            def log_message(self, fmt, *args):
                return

        server = HTTPServer(("127.0.0.1", 0), Handler)
        self.addCleanup(server.server_close)
        self.addCleanup(server.shutdown)
        threading.Thread(target=server.serve_forever, daemon=True).start()
        base = f"http://127.0.0.1:{server.server_port}"
        self.env.update(PANE_DOOR_CLOUDFLARE=base, PANE_DOOR_TUNNEL_CONFIGS=base + "/config")
        named = base64.b64encode(json.dumps({"a": "acc", "t": "tun", "s": "x"}).encode()).decode().rstrip("=")
        (self.root / "tunnel.env").write_text(f"TUNNEL_TOKEN={named}\n")
        return puts

    def test_up_adds_the_route_a_seat_has_not(self):
        rules = self.routes(glm_main=7701)["config"]["ingress"]
        rules[1]["originRequest"] = {"access": {"required": True}}
        puts = self.cloud(rules)
        result = self.run_door("up")
        self.assertIn("grok-main: /grok-main/ has no tunnel route", result.stderr)
        self.assertEqual(puts, [], "no token, no change")
        (self.root / "api-token").write_text("secret\n")
        result = self.run_door("up")
        self.assertEqual(result.returncode, 0, result.stderr)
        self.assertIn("^/grok-main($|/) has a tunnel route now", result.stderr)
        [(path, sent, body)] = puts
        self.assertEqual((path, sent), ("/accounts/acc/cfd_tunnel/tun/configurations", "Bearer secret"))
        self.assertEqual(body["config"]["ingress"], [rules[0], {
            "hostname": "tmux.bll.dev", "path": "^/grok-main($|/)", "service": "http://127.0.0.1:7704",
            "originRequest": {"access": {"required": True}}}, *rules[1:]])
        self.assertEqual(body["config"]["warp-routing"], {"enabled": False})
        doors = json.loads((self.state / "doors.json").read_text())["doors"]
        self.assertEqual(doors["grok-main"]["route"], "ok")
        self.run_door("up")
        self.assertEqual(len(puts), 1, "nothing to add, nothing put")
        # A seat with no pane has no door to lead to.
        self.seats("glm-main", "grok-main", "opus-main")
        self.assertIn("opus-main: /opus-main/ has no tunnel route", self.run_door("up").stderr)
        self.assertEqual(len(puts), 1)
        self.assertEqual(self.run_door("down").returncode, 0)

    def test_a_token_file_with_more_in_it_is_never_quoted(self):
        puts = self.cloud(self.routes(glm_main=7701)["config"]["ingress"])
        (self.root / "api-token").write_text("# mine\nsecret123\n")
        result = self.run_door("up")
        self.assertEqual((result.returncode, puts), (0, []))
        self.assertIn("is not one token", result.stderr)
        self.assertNotIn("secret123", result.stdout + result.stderr)
        self.assertEqual(self.run_door("down").returncode, 0)

    def test_the_unit_reloads_by_up(self):
        unit = (ROOT / "systemd" / "pane-door.service").read_text()
        self.assertRegex(unit, r"(?m)^ExecReload=\S+/pane-door up$")

    def test_check_passes_when_the_routes_match(self):
        # Another tunnel's config answers first; a retired seat's route is no fault.
        other = {"config": {"ingress": [{"hostname": "other.example", "path": None, "service": "http://127.0.0.1:1"}]}}
        self.seats("opus-main", "grok-main")
        self.tunnel(other, self.routes(glm_main=7701, opus_main=7702, grok_main=7704))
        result = self.run_door("check")
        self.assertEqual((result.returncode, result.stdout), (0, "tunnel routes match the doors\n"), result.stderr)

    def test_check_names_a_wrong_and_a_missing_route(self):
        self.seats("opus-main", "codex-main", "grok-main")
        self.tunnel(self.routes(opus_main=7702, codex_main=7702))
        result = self.run_door("check")
        self.assertEqual(result.returncode, 1, result.stderr)
        self.assertEqual(result.stdout.splitlines(), [
            "codex-main: /codex-main/ goes to http://127.0.0.1:7702, want http://127.0.0.1:7703",
            "grok-main: /grok-main/ has no tunnel route, want http://127.0.0.1:7704",
        ])

    def test_check_says_when_it_cannot_read_a_config(self):
        result = self.run_door("check")
        self.assertEqual(result.returncode, 2)
        self.assertIn("could not read a tunnel config", result.stderr)
        self.tunnel(["not a config"], {"config": {"ingress": None}})
        self.assertEqual(self.run_door("check").returncode, 2)

    def test_a_full_up_reports_the_check_and_still_succeeds(self):
        result = self.run_door("up")
        self.assertEqual(result.returncode, 0, result.stderr)
        self.assertIn("could not read a tunnel config", result.stderr)
        self.tunnel(self.routes(glm_main=7701))
        result = self.run_door("up")
        self.assertEqual(result.returncode, 0, result.stderr)
        self.assertIn("pane-door: grok-main: /grok-main/ has no tunnel route", result.stderr)
        self.assertNotIn("tunnel", result.stdout)
        named = self.run_door("up", "glm-main")
        self.assertEqual((named.returncode, named.stderr), (0, ""))
        self.assertEqual(self.run_door("down").returncode, 0)

    def doors(self):
        """Read doors.json and remove it, so each command is seen to write its own."""
        path = self.state / "doors.json"
        doc = json.loads(path.read_text())
        path.unlink()
        self.assertEqual(list(self.state.glob("*.tmp")), [])
        self.assertEqual(set(doc), {"schema_version", "at", "doors"})
        self.assertEqual(doc["schema_version"], 1)
        self.assertEqual(datetime.fromisoformat(doc["at"]).utcoffset(), timedelta(0))
        return doc["doors"]

    def test_up_and_check_record_the_served_doors(self):
        # fable-main has no wake-target, and gemini-main's pane is gone.
        self.seats("opus-main", "codex-main", "grok-main", "fable-main", "gemini-main")
        for seat in ("opus-main", "codex-main"):
            self.target(seat, "claude")
        self.target("gemini-main", "agy", pane="%9")
        self.addCleanup(self.run_door, "down")
        ports = {"opus-main": 7702, "codex-main": 7703, "grok-main": 7704}
        unknown = {seat: {"port": port, "route": "unknown"} for seat, port in ports.items()}
        for command, code in (("up", 0), ("check", 2)):
            self.assertEqual(self.run_door(command).returncode, code)
            self.assertEqual(self.doors(), unknown, command)
        self.tunnel(self.routes(opus_main=7702, codex_main=7702))
        for command, code in (("up", 0), ("check", 1)):
            self.assertEqual(self.run_door(command).returncode, code)
            self.assertEqual(self.doors(), {
                "opus-main": {"port": 7702, "route": "ok"},
                "codex-main": {"port": 7703, "route": "wrong"},
                "grok-main": {"port": 7704, "route": "missing"},
            }, command)
        # An up for one seat reads no routes, so it leaves the record alone.
        self.assertEqual(self.run_door("up", "opus-main").returncode, 0)
        self.assertFalse((self.state / "doors.json").exists())

    @unittest.skipIf(os.geteuid() == 0, "root writes to a read-only directory")
    def test_a_failed_record_changes_neither_command(self):
        def outcome(command):
            result = self.run_door(command)
            return result.returncode, result.stdout, result.stderr

        self.addCleanup(self.run_door, "down")
        self.tunnel(self.routes(glm_main=7701))
        self.run_door("up")
        before = {command: outcome(command) for command in ("up", "check")}
        self.assertEqual([before["up"][0], before["check"][0]], [0, 1])
        self.doors()
        self.addCleanup(self.state.chmod, 0o700)
        self.state.chmod(0o500)
        for command, want in before.items():
            self.assertEqual(outcome(command), want, command)
        self.assertFalse((self.state / "doors.json").exists())

    def test_check_hides_a_failure_to_read_the_seats(self):
        self.tunnel(self.routes(glm_main=7701, grok_main=7704))
        self.env["PANE_DOOR_TMUX"] = str(self.bin / "no-tmux")
        result = self.run_door("check")
        self.assertEqual((result.returncode, result.stdout, result.stderr),
                         (0, "tunnel routes match the doors\n", ""))
        self.assertFalse((self.state / "doors.json").exists())


if __name__ == "__main__":
    unittest.main()


class DoorSessionTest(unittest.TestCase):
    """ensure_door_session against a scripted tmux: the fake answers display/has-session from a
    small table and records every mutating call, so group selection and recreation are checked."""

    def run_with(self, table):
        import tempfile, textwrap, json as _json
        root = Path(tempfile.mkdtemp())
        log = root / "calls.jsonl"
        fake = root / "tmux"
        fake.write_text(textwrap.dedent(f"""\
            #!/usr/bin/env python3
            import json, sys
            table = {table!r}
            args = sys.argv[1:]
            with open({str(log)!r}, "a") as f: f.write(json.dumps(args) + "\\n")
            if "display" in args:
                key = (args[args.index("-t") + 1], args[-1]); print(table.get(key, "")); sys.exit(0 if key in table else 1)
            if "has-session" in args:
                sys.exit(0 if args[-1] in table.get("sessions", ()) else 1)
            if "select-window" in args:
                sys.exit(0 if args[-1].split(":")[-1] in table.get("windows", ()) else 1)
            sys.exit(0)
            """))
        fake.chmod(0o755)
        os.environ["PANE_DOOR_TMUX"] = str(fake)
        try:
            DOOR.ensure_door_session("/tmp/tmux-1/default", "grok-main", "%8")
        finally:
            os.environ.pop("PANE_DOOR_TMUX", None)
        return [_json.loads(l) for l in log.read_text().splitlines()]

    def test_new_door_joins_the_panes_group_and_selects_its_window(self):
        calls = self.run_with({("%8", "#{session_group}"): "swarm", ("%8", "#{session_name}"): "swarm",
                               ("%8", "#{window_id}"): "@3", "windows": ("@3",)})
        kinds = [c[2] for c in calls]
        self.assertIn("new-session", kinds)
        self.assertNotIn("kill-session", kinds)
        self.assertEqual(calls[-1][2:], ["select-window", "-t", "door-grok-main:@3"])

    def test_door_in_another_group_is_recreated(self):
        calls = self.run_with({("%8", "#{session_group}"): "swarm", ("%8", "#{session_name}"): "swarm",
                               ("%8", "#{window_id}"): "@3", ("=door-grok-main", "#{session_group}"): "other",
                               "sessions": ("=door-grok-main",), "windows": ("@3",)})
        kinds = [c[2] for c in calls]
        self.assertIn("kill-session", kinds)
        self.assertIn("new-session", kinds)

    def test_ungrouped_pane_recreates_a_surviving_door(self):
        calls = self.run_with({("%8", "#{session_group}"): "", ("%8", "#{session_name}"): "swarm",
                               ("%8", "#{window_id}"): "@3", ("=door-grok-main", "#{session_group}"): "stale",
                               "sessions": ("=door-grok-main",), "windows": ("@3",)})
        kinds = [c[2] for c in calls]
        self.assertIn("kill-session", kinds)
        self.assertIn("new-session", kinds)

    def test_failed_window_select_fails_the_up(self):
        with contextlib.redirect_stderr(io.StringIO()), self.assertRaises(SystemExit):
            self.run_with({("%8", "#{session_group}"): "swarm", ("%8", "#{session_name}"): "swarm",
                           ("%8", "#{window_id}"): "@3", "windows": ()})
