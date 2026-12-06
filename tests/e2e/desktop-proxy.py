"""End-to-end check of the desktop proxy (docs/specs/2026-10-24-cc-rotate.md section 24.7): the
real Claude Code, headless and started the way the desktop app starts a Code session, runs in a
profile cc-rotate does not manage, with the app's own login. `cc-rotate-ctl desktop --proxy on`
puts this checkout's relay into that profile's settings as its HTTPS proxy, and the relay puts
the active pool account's login on the session's model requests.

Everything lives in a scratch folder: a cc-rotate store and profile with three made-up accounts
(a, the account the "app" is signed in to, b and c; examples/e2e_stage.rs --made-up), and a
second profile that stands in for `~/.claude` (CC_ROTATE_APP_PROFILE). The relay is a build with
the `relay-test-upstream` feature, pointed at the fake Messages API (fake-api.mjs), so what
Claude Code sends to api.anthropic.com ends there: no request reaches Anthropic and no quota is
spent. No real login is read or used, the relay's service is never installed, and the installed
cc-rotate, its store, its profile and `~/.claude` are not touched. Runs on Windows too.

Scenarios:
- settings_on: `desktop --proxy on` adds the proxy and the certificate to the app profile's
  settings and keeps what was there.
- pool_account: with b active, a desktop session's model requests are served on b, although the
  session holds a's login; after `swap --to c`, on c.
- other_sessions: Claude Code started any other way in that profile keeps its own login (a).
- settings_off: `desktop --proxy off` puts the settings back, and a session then needs no relay.

Usage:  python3 tests/e2e/desktop-proxy.py [--claude <path to claude>]
"""

import argparse
import json
import os
import shutil
import socket
import subprocess
import sys
import tempfile
import threading
import time

parser = argparse.ArgumentParser()
parser.add_argument("--claude", default=shutil.which("claude"))
opts = parser.parse_args()
if not opts.claude:
    sys.exit("claude not found: pass --claude <path>")
claude = os.path.realpath(opts.claude)

repo = os.path.dirname(os.path.dirname(os.path.dirname(os.path.abspath(__file__))))
exe = ".exe" if os.name == "nt" else ""
t0 = time.time()


def log(*parts):
    print(f"[{time.time() - t0:6.1f}s]", *parts, flush=True)


children = []
results = []


class Failed(Exception):
    pass


def fail(why):
    raise Failed(why)


def tail(path, n=1500):
    try:
        return open(path, encoding="utf-8", errors="replace").read()[-n:]
    except OSError:
        return ""


def cleanup():
    for c in children:
        try:
            c.kill()
            c.wait(timeout=5)
        except Exception:
            pass
    for _ in range(20):
        shutil.rmtree(scratch, ignore_errors=True)
        if not os.path.exists(scratch):
            break
        time.sleep(0.25)


# ---- build and stage ---------------------------------------------------------------------------

subprocess.run(["cargo", "build", "-q", "-p", "ccr-cli", "--features", "relay-test-upstream"], cwd=repo, check=True)
subprocess.run(["cargo", "build", "-q", "-p", "ccr-core", "--example", "e2e_stage"], cwd=repo, check=True)
target = os.environ.get("CARGO_TARGET_DIR") or os.path.join(repo, "target")
stager = os.path.join(target, "debug", "examples", f"e2e_stage{exe}")
scratch = os.path.realpath(tempfile.mkdtemp(prefix="ccr-proxy-e2e-"))

bin_dir = os.path.join(scratch, "bin")
os.makedirs(bin_dir)
shutil.copy2(os.path.join(target, "debug", "cc-rotate-ctl" + exe), bin_dir)
ctl_exe = os.path.join(bin_dir, "cc-rotate-ctl" + exe)

data, profile, app, template, work = (os.path.join(scratch, d) for d in ("data", "profile", "app", "template", "work"))
token_map = os.path.join(scratch, "tokens.json")
for d in (app, template, work):
    os.makedirs(d)
with open(os.path.join(template, "settings.json"), "w") as f:
    f.write("{}")
app_settings = os.path.join(app, "settings.json")
ORIGINAL = {"env": {"KEEP_ME": "1"}, "includeCoAuthoredBy": False}
with open(app_settings, "w", encoding="utf-8") as f:
    json.dump(ORIGINAL, f)
with open(os.path.join(app, ".claude.json"), "w", encoding="utf-8") as f:
    json.dump(
        {
            "hasCompletedOnboarding": True,
            "projects": {os.path.realpath(work).replace("\\", "/"): {"hasTrustDialogAccepted": True, "hasCompletedProjectOnboarding": True}},
        },
        f,
    )

base_env = {
    k: v
    for k, v in os.environ.items()
    if not k.upper().startswith(("CC_ROTATE_", "CLAUDE_", "ANTHROPIC_", "_CLAUDE_", "HTTPS_PROXY", "HTTP_PROXY", "NODE_EXTRA_CA_CERTS"))
}
ctl_env = {
    **base_env,
    "CC_ROTATE_DATA_DIR": data,
    "CC_ROTATE_PROFILE": profile,
    "CC_ROTATE_APP_PROFILE": app,
    "CC_ROTATE_NO_SERVICE": "1",
}
staged = subprocess.run([stager, "--made-up", data, profile, token_map, "a", "b", "c"], env=ctl_env, capture_output=True, text=True)
if staged.returncode != 0:
    shutil.rmtree(scratch, ignore_errors=True)
    sys.exit(f"staging the made-up accounts failed: {staged.stderr.strip()}")
log(staged.stdout.strip())


def ctl(*args, ok=True, env=None):
    out = subprocess.run([ctl_exe, *args], env=env or ctl_env, capture_output=True, text=True, timeout=120)
    if ok and out.returncode != 0:
        fail(f"cc-rotate-ctl {' '.join(args)} failed: {out.stderr.strip()}")
    return out.stdout.strip()


# ---- the fake API and the relay ----------------------------------------------------------------

served = []
served_lock = threading.Lock()


def start_fake():
    api = subprocess.Popen(["node", os.path.join(repo, "tests", "e2e", "fake-api.mjs"), token_map, "-"], stdout=subprocess.PIPE, text=True)
    children.append(api)
    port = json.loads(api.stdout.readline())["port"]

    def read():
        for line in api.stdout:
            try:
                entry = json.loads(line)
            except ValueError:
                continue
            with served_lock:
                served.append(entry)
            log(f"  api: {entry.get('status')} {entry.get('path')} for account {entry.get('who')}")

    threading.Thread(target=read, daemon=True).start()
    return port


def mark():
    with served_lock:
        return len(served)


def messages_since(m):
    with served_lock:
        return [e for e in served[m:] if e.get("path") == "/v1/messages"]


def answers(port):
    try:
        socket.create_connection(("127.0.0.1", port), timeout=0.2).close()
        return True
    except OSError:
        return False


def start_relay():
    relay = subprocess.Popen([ctl_exe, "relay", "run"], env=relay_env, cwd=data, stdin=subprocess.DEVNULL, stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL)
    children.append(relay)
    deadline = time.time() + 20
    while not answers(relay_port):
        if relay.poll() is not None:
            fail(f"the relay exited with {relay.returncode}: {tail(os.path.join(data, 'logs', 'relay.log'))}")
        if time.time() > deadline:
            fail("the relay never answered")
        time.sleep(0.05)
    log(f"relay serving on 127.0.0.1:{relay_port}")
    return relay


def session(name, desktop=True, extra=None, timeout=240):
    """One headless turn of Claude Code in the app's profile, with the app's login (a's)."""
    env = {
        **base_env,
        "CLAUDE_CONFIG_DIR": app,
        "CLAUDE_CODE_OAUTH_TOKEN": app_token,
        "DISABLE_AUTOUPDATER": "1",
        "DISABLE_TELEMETRY": "1",
        "DISABLE_ERROR_REPORTING": "1",
        "CLAUDE_CODE_DISABLE_NONESSENTIAL_TRAFFIC": "1",
        "CLAUDE_CODE_MAX_RETRIES": "1",
    }
    if desktop:
        # What the desktop app gives the Claude Code it starts (seen with 18.35363 on Windows).
        env.update(
            CLAUDE_CODE_ENTRYPOINT="claude-desktop",
            CLAUDE_CODE_DESKTOP_APP_VERSION="18.35363.2",
            CLAUDE_CODE_SDK_HAS_HOST_AUTH_REFRESH="1",
            ANTHROPIC_BASE_URL="https://api.anthropic.com",
        )
    env.update(extra or {})
    cmd = [claude, "-p", "say pong", "--model", "haiku", "--output-format", "json"]
    try:
        out = subprocess.run(cmd, cwd=work, env=env, stdin=subprocess.DEVNULL, capture_output=True, text=True, timeout=timeout)
    except subprocess.TimeoutExpired as e:
        fail(f"{name}: the turn did not finish within {timeout} s (stderr: {(e.stderr or '')[-400:]!r})")
    result = None
    for line in out.stdout.splitlines():
        try:
            parsed = json.loads(line)
        except ValueError:
            continue
        if isinstance(parsed, dict) and parsed.get("type") == "result":
            result = parsed
    log(f"  {name}: exit {out.returncode}, is_error={result and result.get('is_error')}, result={str(result and result.get('result'))[:100]!r}")
    return result, out.stdout, out.stderr


def served_on(name, m, label):
    result, stdout, stderr = session_results[name]
    if result is None or result.get("is_error"):
        fail(f"{name}: the turn failed: {stdout[-600:]!r} {stderr[-600:]!r}")
    lines = messages_since(m)
    if not lines:
        fail(f"{name}: no model request reached the fake API")
    wrong = [(e.get("who"), e.get("status")) for e in lines if e.get("who") != label or e.get("status") != 200]
    if wrong:
        fail(f"{name}: every model request should be served on {label}, the fake API saw {wrong}")


session_results = {}


def run(name, label, **kw):
    m = mark()
    session_results[name] = session(name, **kw)
    served_on(name, m, label)


def prepare():
    global relay_port, relay_env, app_token
    api_port = start_fake()
    relay_env = {**ctl_env, "CC_ROTATE_RELAY_TEST_UPSTREAM": f"http://127.0.0.1:{api_port}"}
    ctl("setup", "--from", template)
    ctl("config", "claude_path", claude)
    log(ctl("swap", "--to", "a"))
    log(ctl("app-account", "a", "--no-service"))
    creds = json.load(open(os.path.join(profile, ".credentials.json"), encoding="utf-8"))
    app_token = creds["claudeAiOauth"]["accessToken"]
    relay_port = json.load(open(os.path.join(data, "relay.json"), encoding="utf-8"))["port"]
    log(ctl("swap", "--to", "b"))
    log(ctl("pause", "a"))
    start_relay()


# ---- the scenarios -----------------------------------------------------------------------------


def settings_on():
    log(ctl("desktop", "--proxy", "on", env=relay_env))
    settings = json.load(open(app_settings, encoding="utf-8"))
    env = settings.get("env", {})
    if not env.get("HTTPS_PROXY", "").endswith(f"@127.0.0.1:{relay_port}"):
        fail(f"the app profile's settings should name the relay as HTTPS_PROXY: {sorted(env)}")
    ca = env.get("NODE_EXTRA_CA_CERTS", "")
    if not os.path.isfile(ca):
        fail(f"NODE_EXTRA_CA_CERTS should name the certificate file, it is {ca!r}")
    if env.get("KEEP_ME") != "1" or settings.get("includeCoAuthoredBy") is not False:
        fail(f"the settings that were there should be kept: {settings}")
    doctor = json.loads(ctl("doctor", "--json", ok=False, env=relay_env))
    checks = doctor.get("checks", doctor) if isinstance(doctor, dict) else doctor
    line = next((c for c in checks if c.get("name") == "Desktop app"), None)
    if line is None or line.get("status") != "ok" or "local proxy" not in line.get("detail", ""):
        fail(f"doctor's Desktop app line should report the local proxy: {line}")
    log(f"doctor: Desktop app {line['status']}: {line['detail'][:140]}")


def pool_account():
    run("desktop session, b active", "b")
    log(ctl("swap", "--to", "c"))
    run("desktop session, c active", "c")
    log("a desktop session's model requests follow the active account")


def other_sessions():
    run("claude from a terminal", "a", desktop=False, extra={"CLAUDE_CODE_ENTRYPOINT": "cli"})
    log("Claude Code started another way keeps its own login")


def settings_off():
    log(ctl("desktop", "--proxy", "off", env=relay_env))
    settings = json.load(open(app_settings, encoding="utf-8"))
    if settings != ORIGINAL:
        fail(f"the settings should be as they were, they are {settings}")
    log("the app profile's settings are as they were")


def report_failure(e):
    log("FAIL:", e)
    log("relay log tail:", tail(os.path.join(data, "logs", "relay.log")))
    log("cc-rotate log tail:", tail(os.path.join(data, "logs", "cc-rotate.log")))


scenarios = [settings_on, pool_account, other_sessions, settings_off]
failed = False
try:
    try:
        prepare()
    except Failed as e:
        report_failure(e)
        scenarios = []
        failed = True
    for scenario in scenarios:
        log(f"== {scenario.__name__}")
        try:
            scenario()
            results.append((scenario.__name__, "PASS", ""))
        except Failed as e:
            failed = True
            results.append((scenario.__name__, "FAIL", str(e)))
            report_failure(e)
            break
except BaseException:
    cleanup()
    raise
cleanup()
for name, outcome, why in results:
    print(f"{outcome}  {name}{'  ' + why if why else ''}")
for scenario in scenarios[len(results):]:
    print(f"SKIP  {scenario.__name__}")
print("FAIL" if failed or len(results) < len(scenarios) else "PASS")
sys.exit(1 if failed else 0)
