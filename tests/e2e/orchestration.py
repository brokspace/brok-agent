#!/usr/bin/env python3
"""The whole path of an orchestrated question: `brok ask` -> brok -> brok-agent
-> model servers, which are local fakes here (brokspace/brok#167).

Usage: orchestration.py <brok binary> <brok-agent binary>
Needs no network, key or model. Unix only.
"""

import json, os, re, select, shutil, signal, socket, subprocess, sys, tempfile, threading, time
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer

BROK, AGENT = (os.path.abspath(p) for p in sys.argv[1:3])
CALLS = []  # (model, event): "asked" or "closed" (the caller hung up while waiting)
BEHAVIOUR = {}  # model -> "ok" (default), "fail" or "hang"


class Model(BaseHTTPRequestHandler):
    def log_message(self, *args):
        pass

    def do_POST(self):
        body = json.loads(self.rfile.read(int(self.headers["content-length"])))
        model = body["model"]
        CALLS.append((model, "asked"))
        behaviour = BEHAVIOUR.get(model, "ok")
        if behaviour == "hang":
            deadline = time.time() + 60
            while time.time() < deadline:
                if select.select([self.connection], [], [], 0.1)[0] and not self.connection.recv(1, socket.MSG_PEEK):
                    CALLS.append((model, "closed"))
                    break
            self.close_connection = True
            return
        if behaviour == "fail":
            self.send_error(500)
            return
        text = f"answer of {model}"
        if body.get("stream"):
            chunk = json.dumps({"choices": [{"delta": {"content": text}}]})
            data, kind = f"data: {chunk}\n\ndata: [DONE]\n\n", "text/event-stream"
        else:
            data, kind = json.dumps({"choices": [{"message": {"content": text}}]}), "application/json"
        self.send_response(200)
        self.send_header("content-type", kind)
        self.send_header("content-length", str(len(data)))
        self.end_headers()
        self.wfile.write(data.encode())


def asked():
    return [model for model, event in CALLS if event == "asked"]


def wait_for(condition, what, seconds=20):
    deadline = time.time() + seconds
    while not condition():
        assert time.time() < deadline, f"timed out waiting for {what}: {CALLS}"
        time.sleep(0.05)


def main():
    server = ThreadingHTTPServer(("127.0.0.1", 0), Model)
    server.daemon_threads = True
    threading.Thread(target=server.serve_forever, daemon=True).start()
    url = f"http://127.0.0.1:{server.server_port}/v1"

    root = tempfile.mkdtemp(prefix="brok-e2e-")
    bin_dir, work = os.path.join(root, "bin"), os.path.join(root, "ws")
    os.makedirs(bin_dir)
    os.makedirs(work)
    shutil.copy(BROK, os.path.join(bin_dir, "brok"))
    shutil.copy(AGENT, os.path.join(bin_dir, "brok-agent"))
    env = dict(os.environ, HOME=root, BROKSPACE_HOME=os.path.join(root, "state"),
               PATH=bin_dir + os.pathsep + os.environ["PATH"])

    def brok(*args, check=False):
        done = subprocess.run(["brok", *args], cwd=work, env=env, capture_output=True, text=True, timeout=90)
        assert not check or done.returncode == 0, f"brok {args}: {done.stdout}{done.stderr}"
        return done

    with open(os.path.join(work, "main.py"), "w") as f:
        f.write("def main():\n    pass\n")
    brok("init", "--yes", "--skip-model", "--no-llm", "--no-integrations", check=True)
    config = os.path.join(work, ".brokspace", "brok.yml")
    with open(config) as f:
        original = f.read()

    def configure(orchestration=None, hosted_reviewer=False):
        """A brok.yml with one fake model per role, and a restart."""
        brok("stop")
        text = re.sub(r"(?m)^embeddings:\n  enabled: true", "embeddings:\n  enabled: false", original)
        providers = {name: url for name in ("main", "drafter", "planner", "reviewer", "merger")}
        if hosted_reviewer:
            providers["reviewer"] = "https://llm.example.invalid/v1"
        llm = {
            "default": "main",
            "providers": {n: {"base_url": u, "model": n} for n, u in providers.items()},
            "roles": {"primary": "drafter", "planner": "planner", "reviewer": "reviewer", "synthesizer": "merger"},
        }
        # The generated file has one top level `llm:` block: replace it (JSON is YAML).
        text, found = re.subn(r"(?ms)^llm:\n.*?(?=^[^ \n]|\Z)", f"llm: {json.dumps(llm)}\n", text)
        assert found == 1, "no llm block in brok.yml"
        if orchestration is not None:
            text, found = re.subn(r"(?m)^( +)watch_interval_secs: .*$",
                                  lambda m: f"{m[0]}\n{m[1]}orchestration: {json.dumps(orchestration)}", text)
            assert found == 1, "no agent settings in brok.yml"
        with open(config, "w") as f:
            f.write(text)
        brok("start", check=True)
        wait_for(lambda: "brok-agent ready" in brok("logs").stdout.split("brok stop")[-1], "the agent")
        CALLS.clear()
        BEHAVIOUR.clear()

    def ask(*args):
        CALLS.clear()
        done = brok("ask", "--json", *args, "what does main do?")
        events = [json.loads(line) for line in done.stdout.splitlines() if line.startswith("{")]
        text = "".join(e["text"] for e in events if e["type"] == "chunk")
        final = next((e for e in events if e["type"] == "done"), None)
        return done, text, final

    def steps(final):
        return [(s["role"], s["provider"], s["ok"]) for s in final["steps"]]

    def passed(name):
        print(f"ok   {name}", flush=True)

    try:
        configure()
        done, text, final = ask()
        assert done.returncode == 0 and asked() == ["main"] and text == "answer of main", done.stderr
        assert "steps" not in final
        passed("without orchestration, one call to llm.default")
        done, _, _ = ask("--workflow", "review")
        assert done.returncode != 0 and "orchestration is off" in done.stderr and not asked(), done.stderr
        passed("without orchestration, a workflow is refused before any call")

        configure({"enabled": True, "timeout_seconds": 2})
        done, text, final = ask("--workflow", "review")
        assert asked() == ["drafter", "reviewer"] and text == "answer of reviewer", done.stderr
        assert steps(final) == [("primary", "drafter", True), ("reviewer", "reviewer", True)]
        passed("review: draft, then review")
        done, text, _ = ask("--provider", "main")
        assert asked() == ["main"] and text == "answer of main", done.stderr
        passed("an explicit provider wins")
        BEHAVIOUR["planner"] = "fail"
        done, text, final = ask("--workflow", "panel")
        assert text == "answer of merger" and ("planner", "planner", False) in steps(final), done.stderr
        passed("panel: a failed member is left out")
        BEHAVIOUR.clear()
        BEHAVIOUR["drafter"] = "hang"
        done, _, _ = ask("--workflow", "review")
        assert done.returncode != 0 and "did not answer within 2 s" in done.stderr, done.stderr
        assert asked() == ["drafter"]
        passed("a draft that never comes ends the run")

        configure({"enabled": True, "timeout_seconds": 60})
        BEHAVIOUR.update(drafter="hang", planner="hang")
        client = subprocess.Popen(["brok", "ask", "--workflow", "panel", "q"], cwd=work, env=env,
                                  stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL)
        wait_for(lambda: sorted(asked()) == ["drafter", "planner"], "both panel members")
        client.send_signal(signal.SIGINT)
        client.wait(timeout=20)
        wait_for(lambda: {m for m, e in CALLS if e == "closed"} == {"drafter", "planner"}, "the calls to be dropped")
        time.sleep(1)
        assert "merger" not in asked(), CALLS
        BEHAVIOUR.clear()
        done, text, _ = ask()
        assert text == "answer of drafter" or text == "answer of main", done.stderr
        passed("cancelling a panel drops its calls, never merges, and the agent answers again")

        configure({"enabled": True, "local_only_roles": ["reviewer"]}, hosted_reviewer=True)
        done, _, _ = ask("--workflow", "review")
        assert done.returncode != 0 and "local only" in done.stderr and not asked(), done.stderr
        passed("a local only role is never sent to a hosted provider")

        configure({"enabled": True, "classifier": {"enabled": True, "model_dir": "no-such-folder"}})
        done, text, _ = ask()
        assert done.returncode == 0 and asked() == ["main"], done.stderr
        passed("a classifier that cannot load changes nothing")
    except BaseException:
        print(brok("logs").stdout[-6000:], file=sys.stderr)
        raise
    finally:
        brok("stop")
        shutil.rmtree(root, ignore_errors=True)


main()
