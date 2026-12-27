#!/usr/bin/env python3
"""Live portal persistence/reconnect battery for wayland-mcp (opt-in KDE PersistMode).

Usage: portal_persistence.py [binary] [--mode reconnects|workers|release|denied|all] [--output FILE]
Requires an already-approved restore token and a live KDE Wayland session. Does
NOT approve dialogs itself.
"""
import argparse, hashlib, json, os, select, subprocess, sys, threading, time

REPO = os.path.dirname(os.path.dirname(os.path.abspath(__file__)))
DEFAULT_BIN = os.path.join(REPO, "target", "release", "wayland-mcp")
TOKEN_DEFAULT = os.path.expanduser("~/.local/state/wayland-mcp/portal-restore-token")

def base_env():
    env = dict(os.environ)
    env.setdefault("HOME", "/home/kln")
    env.setdefault("XDG_RUNTIME_DIR", "/run/user/1000")
    env.setdefault("WAYLAND_DISPLAY", "wayland-0")
    env.setdefault("XDG_SESSION_TYPE", "wayland")
    env.setdefault("XDG_CURRENT_DESKTOP", "KDE")
    env.setdefault("DBUS_SESSION_BUS_ADDRESS", "unix:path=/run/user/1000/bus")
    return env

def token_state(path):
    try:
        st = os.stat(path)
    except FileNotFoundError:
        return {"exists": False}
    data = open(path, "rb").read()
    try:
        parsed = json.loads(data)
        tok = parsed.get("token")
    except Exception:
        tok = None
    return {"exists": True, "mode": oct(st.st_mode & 0o777), "size": st.st_size,
            "mtime_ns": st.st_mtime_ns, "sha256": hashlib.sha256(data).hexdigest(),
            "updated_at_unix": parsed.get("updated_at_unix") if isinstance(parsed, dict) else None,
            "token_suffix": (tok[-6:] if isinstance(tok, str) else None)}

def portal_leaf_sessions():
    env = base_env()
    out = subprocess.run(["busctl", "--user", "tree", "org.freedesktop.portal.Desktop"],
                         capture_output=True, text=True, env=env, timeout=5).stdout
    leaves = []
    for line in out.splitlines():
        # leaf paths appear as "└─ /org/.../session/<sender>/<id>"
        parts = line.split(" /")
        if len(parts) == 2 and parts[1].startswith("org/freedesktop/portal/desktop/session/"):
            p = "/" + parts[1].strip()
            if p.count("/") == 7:
                leaves.append(p)
    return leaves

def pw_capture_nodes():
    env = base_env()
    try:
        out = subprocess.run(["pw-dump"], capture_output=True, text=True, env=env, timeout=8).stdout
        return out.count("wayland-mcp-capture")
    except Exception:
        return -1

class Conn:
    def __init__(self, binary, args, env=None, name="c"):
        self.binary, self.args, self.name = binary, args, name
        self.err_path = f"/tmp/opencode/portal_test/{name}.stderr"
        self.errf = open(self.err_path, "w")
        self.p = subprocess.Popen([binary] + args, stdin=subprocess.PIPE, stdout=subprocess.PIPE,
                                  stderr=self.errf, text=True, bufsize=1, env=env or base_env())
        self.i = 0
    def send(self, obj):
        self.p.stdin.write(json.dumps(obj) + "\n"); self.p.stdin.flush()
    def recv(self, timeout=30.0):
        r, _, _ = select.select([self.p.stdout], [], [], timeout)
        if not r: raise TimeoutError(f"{self.name}: no MCP response in {timeout}s")
        line = self.p.stdout.readline()
        if not line: raise RuntimeError(f"{self.name}: EOF; stderr=" + open(self.err_path).read()[-1000:])
        return json.loads(line)
    def init(self):
        self.send({"jsonrpc":"2.0","id":1,"method":"initialize","params":{"protocolVersion":"2025-03-26","capabilities":{},"clientInfo":{"name":self.name,"version":"0"}}})
        msg = self.recv(15)
        if "error" in msg: raise RuntimeError(f"{self.name}: init error {msg['error']}")
        self.send({"jsonrpc":"2.0","method":"notifications/initialized"})
        self.i = 10
    def call(self, name, args=None, timeout=30.0):
        self.i += 1
        self.send({"jsonrpc":"2.0","id":self.i,"method":"tools/call","params":{"name":name,"arguments":args or {}}})
        res = self.recv(timeout)
        if "error" in res: return {"_error": res["error"].get("message", str(res["error"]))}
        out = res["result"]
        texts = [c.get("text", "") for c in out.get("content", []) if c.get("type") == "text"]
        imgs = [c for c in out.get("content", []) if c.get("type") == "image"]
        try: d = json.loads(texts[0]) if texts else {}
        except Exception: d = {"_raw": texts}
        if not isinstance(d, dict): d = {"_value": d}
        d["_images"] = len(imgs)
        if out.get("isError"): d["_is_error"] = True
        return d

    def close(self, sig=None):
        t0 = time.monotonic()
        try:
            if sig is not None:
                self.p.send_signal(sig)
            else:
                self.p.stdin.close()
        except Exception:
            pass
        try:
            rc = self.p.wait(timeout=8)
        except subprocess.TimeoutExpired:
            self.p.kill(); rc = "killed"
        try: self.errf.close()
        except Exception: pass
        return rc, round(time.monotonic() - t0, 3), open(self.err_path).read()[-1200:]

def make_xterm(echo_path):
    env = base_env()
    open(echo_path, "w").close()
    env.setdefault("DISPLAY", ":0")
    env.setdefault("XAUTHORITY", "/run/user/1000/xauth_mIvPFq")
    p = subprocess.Popen(["xterm", "-title", "portal-test-target", "-geometry", "40x10+20+20",
                          "-e", "sh", "-c", f"cat >> {echo_path}"],
                         stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL, env=env)
    time.sleep(1.0)
    return p

def do_one(binary, token_file, echo_path, idx, mode):
    args = ["--portal", "--portal-persist", "--portal-token-file", token_file,
            "--profile", "game", "--no-indicator"]
    before_tok = token_state(token_file)
    before_echo = os.path.getsize(echo_path) if os.path.exists(echo_path) else 0
    before_sessions = portal_leaf_sessions()
    before_pw = pw_capture_nodes()
    t0 = time.monotonic()
    c = Conn(binary, args, name=f"{mode}-{idx}")
    init_s = None
    try:
        c.init()
        shot = c.call("screenshot", {"format": "jpeg", "max_dimension": 640, "fresh_wait_ms": 25})
        click = c.call("click", {"x": 150, "y": 100, "space": "logical"})
        key = c.call("keycode", {"codes": [30, 28], "tap_ms": 50})
        metrics = c.call("metrics")
        active_sessions = portal_leaf_sessions()
        active_pw = pw_capture_nodes()
        init_s = round(time.monotonic() - t0, 3)
        rc, close_s, stderr = c.close()
        # wait briefly for portal session release
        deadline = time.monotonic() + 3.0
        while time.monotonic() < deadline and len(portal_leaf_sessions()) > len(before_sessions):
            time.sleep(0.05)
        after_sessions = portal_leaf_sessions()
        after_pw = pw_capture_nodes()
        time.sleep(0.1)
        after_echo = os.path.getsize(echo_path) if os.path.exists(echo_path) else 0
        after_tok = token_state(token_file)
        pm = shot.get("portal_metrics", {}) or (metrics.get("portal", {}) if isinstance(metrics, dict) else {})
        ok = (shot.get("_images") == 1 and click.get("dispatched") is True and key.get("dispatched") is True
              and rc == 0 and after_echo > before_echo and after_tok.get("exists") and after_tok.get("mode") == "0o600"
              and len(after_sessions) <= len(before_sessions))
        return {"mode": mode, "index": idx, "ok": bool(ok), "elapsed_s": init_s,
                "shutdown_s": close_s, "rc": rc,
                "startup_ms": pm.get("last_start_ms"), "restore_attempts": pm.get("restore_attempts"),
                "restore_tokens_returned": pm.get("restore_tokens_returned"),
                "sessions_created": pm.get("sessions_created"),
                "pipewire_streams_created": pm.get("pipewire_streams_created"),
                "active_portal_sessions": len(active_sessions), "baseline_portal_sessions": len(before_sessions),
                "after_portal_sessions": len(after_sessions),
                "pw_nodes_active": active_pw, "pw_nodes_before": before_pw, "pw_nodes_after": after_pw,
                "echo_delta": after_echo - before_echo,
                "token_before": before_tok, "token_after": after_tok,
                "stderr_tail": stderr.splitlines()[-3:]}
    except Exception as e:
        try: c.close()
        except Exception: pass
        return {"mode": mode, "index": idx, "ok": False, "error": str(e)}

def workers(binary, token_file, echo_path, n):
    results = []
    threads = []
    def run(i):
        results.append(do_one(binary, token_file, echo_path, i, f"worker{i}"))
    # Start all workers so their portal establishment overlaps and exercises the token lock.
    barrier = threading.Barrier(n)
    def wait_run(i):
        barrier.wait()
        run(i)
    for i in range(n):
        t = threading.Thread(target=wait_run, args=(i,)); t.start(); threads.append(t)
    for t in threads: t.join()
    return sorted(results, key=lambda r: r["index"])

def release_test(binary, token_file):
    args = ["--portal", "--portal-persist", "--portal-token-file", token_file,
            "--profile", "game", "--no-indicator"]
    base_sessions = portal_leaf_sessions(); base_pw = pw_capture_nodes()
    c = Conn(binary, args, name="release")
    c.init()
    shot = c.call("screenshot", {"format": "jpeg", "max_dimension": 640, "fresh_wait_ms": 25})
    active_sessions = portal_leaf_sessions(); active_pw = pw_capture_nodes()
    rc, close_s, stderr = c.close()
    deadline = time.monotonic() + 4.0
    while time.monotonic() < deadline:
        if len(portal_leaf_sessions()) <= len(base_sessions) and pw_capture_nodes() <= max(base_pw, 0):
            break
        time.sleep(0.05)
    after_sessions = portal_leaf_sessions(); after_pw = pw_capture_nodes()
    return {"ok": shot.get("_images") == 1 and rc == 0 and len(active_sessions) > len(base_sessions)
                  and active_pw > max(base_pw, 0) and len(after_sessions) <= len(base_sessions),
            "rc": rc, "shutdown_s": close_s,
            "baseline_portal_sessions": len(base_sessions), "active_portal_sessions": len(active_sessions),
            "after_portal_sessions": len(after_sessions),
            "pw_nodes_before": base_pw, "pw_nodes_active": active_pw, "pw_nodes_after": after_pw,
            "stderr_tail": stderr.splitlines()[-4:]}

def denied_test(binary, tmp_token):
    # A token UUID absent from the KDE permission store forces a fresh consent dialog;
    # a short timeout verifies the explicit no-consent error and dialog cancellation
    # without any auto-approval (the user does not click anything in this test).
    if os.path.exists(tmp_token): os.unlink(tmp_token)
    os.makedirs(os.path.dirname(tmp_token), exist_ok=True)
    import uuid
    with open(tmp_token, "w") as f:
        json.dump({"version":1, "token":str(uuid.uuid4()), "updated_at_unix":int(time.time())}, f)
    os.chmod(tmp_token, 0o600)
    args = ["--portal", "--portal-persist", "--portal-token-file", tmp_token,
            "--portal-timeout-ms", "2000", "--profile", "game", "--no-indicator"]
    t0 = time.monotonic()
    c = Conn(binary, args, name="denied")
    try:
        c.init()
        r = c.call("screenshot", {"format": "jpeg", "max_dimension": 640}, timeout=15)
        err = r.get("_error", "")
        rc, close_s, stderr = c.close()
        hit = ("portal consent was not granted" in err and "timed out after 2000 ms" in err
               and "no fallback" in err)
        return {"ok": hit and rc in (0, 1), "error": err, "elapsed_s": round(time.monotonic() - t0, 3),
                "rc": rc, "stderr_tail": stderr.splitlines()[-4:]}
    except Exception as e:
        try: c.close()
        except Exception: pass
        return {"ok": False, "exception": str(e)}

def main():
    ap = argparse.ArgumentParser()
    ap.add_argument("binary", nargs="?", default=DEFAULT_BIN)
    ap.add_argument("--mode", default="all", choices=["reconnects", "workers", "release", "denied", "all"])
    ap.add_argument("--token-file", default=TOKEN_DEFAULT)
    ap.add_argument("--workers", type=int, default=3)
    ap.add_argument("--reconnects", type=int, default=10)
    ap.add_argument("--output", default=None)
    a = ap.parse_args()
    echo_path = "/tmp/opencode/portal_test/input_echo_harness.txt"
    os.makedirs("/tmp/opencode/portal_test", exist_ok=True)
    term = make_xterm(echo_path)
    out = {"binary": a.binary, "token_file": a.token_file, "token_mode": token_state(a.token_file).get("mode"),
           "started_utc": time.strftime("%Y-%m-%dT%H:%M:%SZ", time.gmtime())}
    try:
        if a.mode in ("reconnects", "all"):
            out["reconnects"] = [do_one(a.binary, a.token_file, echo_path, i, "reconnect")
                                 for i in range(1, a.reconnects + 1)]
        if a.mode in ("workers", "all"):
            out["workers"] = workers(a.binary, a.token_file, echo_path, a.workers)
        if a.mode in ("release", "all"):
            out["release"] = release_test(a.binary, a.token_file)
        if a.mode in ("denied", "all"):
            out["denied"] = denied_test(a.binary, "/tmp/opencode/portal_test/denied-token.json")
    finally:
        try: term.terminate(); term.wait(timeout=2)
        except Exception: pass
    if a.output:
        json.dump(out, open(a.output, "w"), indent=2, ensure_ascii=False)
        print("wrote", a.output)
    # concise summary
    ok = True
    if "reconnects" in out:
        n = sum(1 for r in out["reconnects"] if r.get("ok")); print(f"reconnects: {n}/{len(out['reconnects'])} OK"); ok &= n == len(out["reconnects"])
    if "workers" in out:
        n = sum(1 for r in out["workers"] if r.get("ok")); print(f"workers: {n}/{len(out['workers'])} OK"); ok &= n == len(out["workers"])
    if "release" in out:
        print("release:", out["release"].get("ok"), out["release"]); ok &= bool(out["release"].get("ok"))
    if "denied" in out:
        print("denied:", out["denied"].get("ok"), out["denied"].get("error", out["denied"].get("exception", ""))[:200]); ok &= bool(out["denied"].get("ok"))
    sys.exit(0 if ok else 1)

if __name__ == "__main__":
    main()
