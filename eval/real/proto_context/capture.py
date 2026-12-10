"""PROTOTYPE (throwaway, #context-spike): capture the exact correctness-axis
prompt quorum sends for each eval/real case, without changing quorum.

quorum is pointed at a local server that records every request body and
answers "no findings". Output: captured/<case-id>.json, one entry per
request (the model, the messages, the file it was about).
usage: python3 capture.py [--quorum BIN]
"""
import json, os, subprocess, sys, tempfile, threading
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer
from pathlib import Path

HERE = Path(__file__).resolve().parent
sys.path.insert(0, str(HERE.parent))
import run_cases  # noqa: E402  prepare() builds the worktree and the diff

CAPTURED = []
EMPTY = {"id": "x", "object": "chat.completion", "created": 0, "model": "m",
         "choices": [{"index": 0, "message": {"role": "assistant", "content": "{\"findings\": []}"},
                      "finish_reason": "stop"}],
         "usage": {"prompt_tokens": 1, "completion_tokens": 1, "total_tokens": 2}}


class H(BaseHTTPRequestHandler):
    def do_POST(self):
        body = json.loads(self.rfile.read(int(self.headers["Content-Length"])))
        CAPTURED.append({"path": self.path, "body": body})
        out = json.dumps(EMPTY).encode()
        self.send_response(200)
        self.send_header("Content-Type", "application/json")
        self.send_header("Content-Length", str(len(out)))
        self.end_headers()
        self.wfile.write(out)

    def log_message(self, *a):
        pass


def main():
    quorum = sys.argv[sys.argv.index("--quorum") + 1] if "--quorum" in sys.argv else "quorum"
    srv = ThreadingHTTPServer(("127.0.0.1", 0), H)
    threading.Thread(target=srv.serve_forever, daemon=True).start()
    base = f"http://127.0.0.1:{srv.server_address[1]}"
    out_dir = HERE / "captured"
    out_dir.mkdir(exist_ok=True)
    cases = json.load(open(HERE.parent / "cases.json"))
    for case in cases:
        wt, patch, files = run_cases.prepare(case)
        must = list(dict.fromkeys(d["path"] for d in case["defects"]))
        home = Path(tempfile.mkdtemp(prefix="qcap-"))
        env = dict(os.environ, HOME=str(home), QUORUM_HOME=str(home / ".quorum"),
                   QUORUM_DISABLE_EMBEDDINGS="1", QUORUM_BASE_URL=base,
                   QUORUM_ALLOW_PRIVATE_BASE_URL="1", QUORUM_API_KEY="sk-capture-not-real")
        CAPTURED.clear()
        cmd = [quorum, "review", *must, "--diff-file", str(patch), "--json", "--no-cache",
               "--skip-context7", "--axes", "correctness", "--model", "gpt-6.1-terra"]
        p = subprocess.run(cmd, cwd=wt, capture_output=True, text=True, env=env, timeout=600)
        reqs = list(CAPTURED)
        json.dump({"case": case["id"], "worktree": str(wt), "patch": str(patch), "files": must,
                   "exit": p.returncode, "requests": reqs}, open(out_dir / f"{case['id']}.json", "w"))
        print(f"{case['id']:32} exit {p.returncode}  requests {len(reqs)}  files {len(must)}")


if __name__ == "__main__":
    main()
