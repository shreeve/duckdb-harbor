#!/usr/bin/env python3
"""cancel.py — stopping a statement that has already started.

Runs its own server, because most of what is below needs a query that takes
seconds and a pool small enough to saturate on purpose.

  test/scripts/cancel.py [--keep]

A statement inside DuckDB does not come back until it is done, so a runaway
query is not a slow request — it is a connection permanently out of service.
Three things can stop one: the client by name, a deadline, and the reaper
taking back a lease that has outlived its TTL. What is worth testing is less
"does it stop" than everything around it: that the connection is usable
afterwards, that a cancel aimed at one statement cannot land on another, and
that the accounting still balances when clients cancel things at random.
"""

import argparse
import http.client
import json
import os
import random
import shutil
import signal
import socket
import subprocess
import sys
import tempfile
import threading
import time
import urllib.error
import urllib.parse
import urllib.request


# Every berth a test starts registers under $HARBOR_HOME. Run through the
# suite, check.sh sets it; run directly — which the usage line above invites —
# nothing did, so sockets and logs landed in the operator's real
# runtime directory and each run left a dead name behind. `setdefault` keeps
# the harness in charge when there is one.
#
# Short, and under /tmp deliberately: a macOS unix socket path must fit in
# SUN_LEN (104 bytes), and the per-user $TMPDIR alone is most of that.
def _isolate_fleet():
    import tempfile
    if not os.environ.get("HARBOR_HOME"):
        os.environ["HARBOR_HOME"] = tempfile.mkdtemp(prefix="hb-", dir="/tmp")


_isolate_fleet()


HERE = os.path.dirname(os.path.dirname(os.path.dirname(os.path.abspath(__file__))))
# Long enough to cancel by hand, short enough that a test which fails to cancel
# finishes rather than hanging the suite. Measured at roughly five seconds on an
# M-series laptop; the assertions below check elapsed time against a fraction of
# it rather than against an absolute, so a slower machine does not fail them.
LONG = "SELECT count(DISTINCT i) FROM range(300000000) t(i)"

passed = 0
failed = []


def ok(name, detail=""):
    global passed
    passed += 1
    print(f"  \033[32m✓\033[0m {name}" + (f" \033[2m{detail}\033[0m" if detail else ""))


def bad(name, detail):
    failed.append(name)
    print(f"  \033[31m✗\033[0m {name}\n     \033[2m{detail}\033[0m")


def eq(name, expected, actual):
    if expected == actual:
        ok(name)
    else:
        bad(name, f"expected [{expected}], got [{actual}]")


def yes(name, cond, detail=""):
    if cond:
        ok(name, detail)
    else:
        bad(name, detail or "expected true")


def until(fn, want, tries=50, delay=0.1):
    """Poll fn() until it equals want, up to tries*delay seconds. A connection
    cancelled by its deadline comes back on the reaper's next tick, so recovery
    is quick but not instantaneous — a slow runner needs a beat before the next
    query lands on a reset worker. Returns the last value either way, so a
    genuine failure to recover still fails the assertion."""
    last = fn()
    for _ in range(tries):
        if last == want:
            return last
        time.sleep(delay)
        last = fn()
    return last


def section(title):
    print(f"\n\033[1m{title}\033[0m")


class Harbor:
    def __init__(self, base):
        self.base = base

    def call(self, method, path, body=None, timeout=120):
        data = json.dumps(body).encode() if body is not None else None
        req = urllib.request.Request(
            self.base + path,
            data=data,
            method=method,
            headers={
                "Accept": "application/json",
                "Content-Type": "application/json",
            },
        )
        try:
            with urllib.request.urlopen(req, timeout=timeout) as r:
                raw = r.read()
                return r.status, (json.loads(raw) if raw else {}), dict(r.headers)
        except urllib.error.HTTPError as e:
            raw = e.read()
            return e.code, (json.loads(raw) if raw else {}), dict(e.headers)

    def sql(self, statement, session=None, query=None, timeout_ms=None, timeout=120, params=None):
        body = {"sql": statement}
        if params is not None:
            body["params"] = params
        if session:
            body["sessionId"] = session
        if query:
            body["queryId"] = query
        if timeout_ms is not None:
            body["timeoutMs"] = timeout_ms
        return self.call("POST", "/sql", body, timeout=timeout)

    def value(self, statement, session=None):
        st, doc, _ = self.sql(statement, session)
        if st != 200 or not doc.get("data"):
            return None
        return doc["data"][0][0]

    def open(self, ttl_ms=None):
        body = {} if ttl_ms is None else {"ttlMs": ttl_ms}
        return self.call("POST", "/sql/sessions", body)

    def release(self, sid):
        return self.call("DELETE", "/sql/sessions/" + sid)

    def cancel(self, qid):
        return self.call("DELETE", "/sql/queries/" + qid)

    def connections(self):
        return self.call("GET", "/sql/sessions")[1]["connections"]


class Background:
    """A statement running on its own thread, so the test can act while it runs."""

    def __init__(self, harbor, **kwargs):
        self.result = None
        self.seconds = None
        started = time.monotonic()

        def run():
            try:
                self.result = harbor.sql(**kwargs)
            except Exception as e:  # a socket error is a result too
                self.result = (0, {"message": str(e)}, {})
            self.seconds = time.monotonic() - started

        self.thread = threading.Thread(target=run, daemon=True)
        self.thread.start()

    def wait(self, timeout=120):
        self.thread.join(timeout)
        return self.result

    @property
    def status(self):
        return self.result[0] if self.result else None

    @property
    def code(self):
        return (self.result[1] or {}).get("code") if self.result else None


def free_port():
    s = socket.socket()
    s.bind(("127.0.0.1", 0))
    port = s.getsockname()[1]
    s.close()
    return port


def start_server(db, pool_size, workers, port, env_extra=None):
    env = dict(os.environ, HARBOR_POOL_SIZE=str(pool_size))
    env.update(env_extra or {})
    log = open(db + ".log", "w")
    proc = subprocess.Popen(
        [
            *os.environ.get("HARBOR_LAUNCHER", os.path.join(HERE, "target", "release", "harbor")).split(), db, "start",
            "--port", str(port), "--workers", str(workers),
        ],
        stdout=log, stderr=log, stdin=subprocess.DEVNULL, env=env,
    )
    base = f"http://127.0.0.1:{port}"
    for _ in range(120):
        try:
            urllib.request.urlopen(base + "/ready", timeout=1).read()
            return proc, Harbor(base), log
        except Exception:
            if proc.poll() is not None:
                break
            time.sleep(0.25)
    log.flush()
    print(open(db + ".log").read(), file=sys.stderr)
    raise SystemExit("cancel: the server never came up")


def stop_server(proc):
    if proc.poll() is None:
        proc.terminate()
        try:
            proc.wait(timeout=20)
        except subprocess.TimeoutExpired:
            proc.kill()
            proc.wait(timeout=10)


def main():
    ap = argparse.ArgumentParser()
    ap.add_argument("--keep", action="store_true")
    args = ap.parse_args()

    work = tempfile.mkdtemp(prefix="harbor-cancel-")
    db = os.path.join(work, "cancel.duckdb")

    # Eight connections: four workers, four leases. Small enough that the
    # saturation test can block every worker without running eight slow
    # queries.
    proc, h, log = start_server(db, pool_size=8, workers=4, port=free_port())
    try:
        h.sql("CREATE TABLE IF NOT EXISTS marks(n INTEGER)")
        run_tests(h, db, proc)
    finally:
        stop_server(proc)
        log.close()
        if not args.keep:
            shutil.rmtree(work, ignore_errors=True)

    print()
    if failed:
        print(f"\033[31m{passed} passed, {len(failed)} failed\033[0m")
        for name in failed:
            print(f"  - {name}")
        return 1
    print(f"\033[32m{passed} passed, 0 failed\033[0m")
    return 0


def run_tests(h, db, proc):
    # -----------------------------------------------------------------------
    section("Cancelling a query by the name the client gave it")

    # How long the query takes when nobody stops it. Every timing assertion
    # below is relative to this, so the suite does not encode one laptop's
    # speed.
    started = time.monotonic()
    st, _, _ = h.sql(LONG)
    baseline = time.monotonic() - started
    eq("the long query succeeds when left alone", 200, st)
    yes("it is long enough to be worth cancelling", baseline > 1.0, f"{baseline:.1f}s")

    job = Background(h, statement=LONG, query="q1")
    time.sleep(0.5)
    st, doc, _ = h.cancel("q1")
    eq("the cancel is accepted", 200, st)
    eq("and says it cancelled something", True, doc.get("cancelled"))
    job.wait()
    eq("the query fails with 499", 499, job.status)
    eq("and a code that says why", "cancelled", job.code)
    yes(
        "it stopped early rather than running to completion",
        job.seconds < baseline / 2,
        f"{job.seconds:.1f}s of a {baseline:.1f}s query",
    )

    # The failure this whole design exists to prevent. Without a statement id,
    # "cancel that connection" would fire on whatever is running by the time
    # the interrupt lands.
    st, doc, _ = h.cancel("q1")
    eq("cancelling it again cancels nothing", False, doc.get("cancelled"))
    eq("and is not an error", 200, st)
    eq("cancelling a name nobody used is the same", False, h.cancel("never")[1].get("cancelled"))

    # A name is chosen freely and travels in the path percent-encoded, as
    # encodeURIComponent writes it; the server cancels by the name itself.
    job = Background(h, statement=LONG, query="q 2/é?")
    time.sleep(0.5)
    st, doc, _ = h.cancel(urllib.parse.quote("q 2/é?", safe=""))
    eq("a name with reserved characters is cancelled by its encoding", True, doc.get("cancelled"))
    job.wait()
    eq("and its query fails with 499", 499, job.status)

    eq("the server still answers", 1, h.value("SELECT 1"))
    eq("and can still write", 200, h.sql("INSERT INTO marks VALUES (1)")[0])

    # -----------------------------------------------------------------------
    section("The connection comes back clean")

    # A worker's connection is reused by the next request to land on it. If a
    # cancelled statement left the interrupt flag set or a transaction open,
    # the damage shows up here rather than in the cancelled request.
    for i in range(12):
        st, doc, _ = h.sql(f"SELECT {i} AS n")
        if st != 200 or doc["data"][0][0] != i:
            bad("every worker answers correctly after a cancellation", f"query {i}: {st} {doc}")
            break
    else:
        ok("every worker answers correctly after a cancellation", "12 queries")

    two = h.value("SELECT count(*) AS n FROM marks")
    yes("writes made after the cancellation are all there", two >= 1, f"{two} rows")

    # -----------------------------------------------------------------------
    section("A deadline the client asked for")

    started = time.monotonic()
    st, doc, _ = h.sql(LONG, timeout_ms=800)
    elapsed = time.monotonic() - started
    eq("a statement past its deadline is cancelled", 499, st)
    eq("with the same code as any other cancellation", "cancelled", doc.get("code"))
    yes(
        "close to the deadline, within the reaper's tick",
        elapsed < 800 / 1000 + 1.5,
        f"{elapsed:.2f}s for an 0.8s deadline",
    )

    st, _, _ = h.sql("SELECT 1", timeout_ms=30_000)
    eq("a statement inside its deadline is untouched", 200, st)
    st, _, _ = h.sql("SELECT 1", timeout_ms=0)
    eq("zero means no limit rather than instant death", 200, st)
    eq("a nonsense timeout is a clean 400", 400, h.sql("SELECT 1", timeout_ms=-1)[0])

    # -----------------------------------------------------------------------
    section("A deadline works when nothing else can")

    # The case cancellation exists for and the case an HTTP cancel cannot
    # reach: every worker is blocked inside a query, so there is no thread left
    # to accept a DELETE. The reaper has its own thread and never touches HTTP,
    # which is what makes the deadline the backstop rather than a convenience.
    jobs = [Background(h, statement=LONG, timeout_ms=1500) for _ in range(4)]
    time.sleep(0.5)
    started = time.monotonic()
    for job in jobs:
        job.wait()
    elapsed = time.monotonic() - started
    eq("all four saturating queries were stopped", [499] * 4, [j.status for j in jobs])
    yes("by the deadline, not by finishing", elapsed < baseline, f"{elapsed:.1f}s")
    eq("and the server is serving again", 1, until(lambda: h.value("SELECT 1"), 1))

    # -----------------------------------------------------------------------
    section("Cancelling a statement inside a transaction")

    st, doc, _ = h.open()
    sid = doc["sessionId"]
    eq("BEGIN", 200, h.sql("BEGIN", session=sid)[0])
    eq("a write inside the transaction", 200, h.sql("INSERT INTO marks VALUES (99)", session=sid)[0])

    job = Background(h, statement=LONG, session=sid, query="tx1")
    time.sleep(0.5)
    eq("the transaction's statement can be cancelled", True, h.cancel("tx1")[1].get("cancelled"))
    job.wait()
    eq("it reports cancelled", 499, job.status)

    # DuckDB leaves the transaction in an aborted state, exactly as Postgres
    # does, and harbor deliberately does not paper over it: silently rolling
    # back would let the next statement commit in autocommit under a client
    # that still believed it was in a transaction.
    st, doc, _ = h.sql("SELECT 1", session=sid)
    eq("the transaction is aborted, not silently continued", 400, st)
    yes(
        "and says so",
        "abort" in (doc.get("message") or "").lower(),
        doc.get("message", "")[:80],
    )
    eq("ROLLBACK is accepted", 200, h.sql("ROLLBACK", session=sid)[0])
    eq("and the session works again", 1, h.value("SELECT 1", session=sid))
    eq("the cancelled write did not land", None, h.value("SELECT n FROM marks WHERE n = 99"))
    eq("release", True, h.release(sid)[1].get("released"))

    # -----------------------------------------------------------------------
    section("A cancel that lands while the params are being built")

    # An object param aimed at a VARIANT is cast to the document before the
    # statement runs, and the engine drops an interrupt that lands during the
    # cast. A 7 MB document makes that stretch a third of a second on an
    # M-series laptop — from about a twentieth to two fifths of the way through
    # a trivial statement that binds it — so a cancel a fifth of the way in
    # lands inside it. The statement has to notice once the values are built,
    # or it runs to its deadline having answered the cancel with a yes.
    big = {"k": list(range(900_000))}
    endless = "SELECT count(*) FROM range(100000000000) r(i) WHERE i::VARIANT = ?"
    started = time.monotonic()
    st, doc, _ = h.sql("SELECT variant_typeof(coalesce(NULL::VARIANT, ?)) AS t", params=[big])
    whole = time.monotonic() - started
    eq("a 7 MB object param binds as the document", (200, "OBJECT(k)"), (st, (doc.get("data") or [[None]])[0][0]))

    def cancel_during_cast(job, qid):
        """Cancel a fifth of the way into the bind; the seconds until accepted."""
        started = time.monotonic()
        time.sleep(whole * 0.2)
        while job.thread.is_alive() and time.monotonic() - started < 5:
            if h.cancel(qid)[1].get("cancelled"):
                return time.monotonic() - started
        return None

    job = Background(h, statement=endless, params=[big], query="bind1", timeout_ms=8000)
    accepted = cancel_during_cast(job, "bind1")
    job.wait()
    yes("the cancel is accepted while the document is being cast", accepted is not None,
        f"{accepted or 0:.2f}s")
    eq("the statement reports cancelled", 499, job.status)
    yes("when its values are built, not at its deadline", job.seconds < 4.0, f"{job.seconds:.2f}s")

    # Nothing ran, and the transaction is over all the same: a 499 inside a
    # transaction means one thing, whenever the cancel landed. A client that
    # carried on and committed would otherwise commit a transaction with a
    # statement missing.
    st, doc, _ = h.open()
    sid = doc["sessionId"]
    eq("BEGIN", 200, h.sql("BEGIN", session=sid)[0])
    eq("a write inside the transaction", 200, h.sql("INSERT INTO marks VALUES (98)", session=sid)[0])
    job = Background(h, statement=endless, params=[big], session=sid, query="bind2", timeout_ms=8000)
    cancel_during_cast(job, "bind2")
    job.wait()
    eq("cancelled before it began, inside a transaction", 499, job.status)
    yes("when its values are built, not at its deadline", job.seconds < 4.0, f"{job.seconds:.2f}s")
    st, doc, _ = h.sql("SELECT n FROM marks WHERE n = 98", session=sid)
    eq("the transaction is aborted, as by a cancel that lands later", 400, st)
    yes(
        "and says so",
        "current transaction is aborted" in (doc.get("message") or "").lower(),
        doc.get("message", "")[:80],
    )
    eq("a write is refused too", 400, h.sql("INSERT INTO marks VALUES (97)", session=sid)[0])
    eq("ROLLBACK is accepted", 200, h.sql("ROLLBACK", session=sid)[0])
    eq("and the session works again", 1, h.value("SELECT 1", session=sid))
    eq("the write before the cancel is gone", None, h.value("SELECT n FROM marks WHERE n = 98"))
    eq("release", True, h.release(sid)[1].get("released"))

    # The client this rule is for: it ignores the 499 and commits. Nothing
    # partial lands, and the COMMIT is not answered as if something had: the
    # engine alone would roll back and say success.
    st, doc, _ = h.open()
    sid = doc["sessionId"]
    eq("BEGIN", 200, h.sql("BEGIN", session=sid)[0])
    eq("a write inside the transaction", 200, h.sql("INSERT INTO marks VALUES (95)", session=sid)[0])
    job = Background(h, statement=endless, params=[big], session=sid, query="bind4", timeout_ms=8000)
    cancel_during_cast(job, "bind4")
    job.wait()
    eq("cancelled before it began", 499, job.status)
    st, doc, _ = h.sql("COMMIT", session=sid)
    eq("a COMMIT that ignores it is refused", 400, st)
    yes("and told it was rolled back", "rolled back" in (doc.get("message") or ""), doc.get("message", "")[:80])
    eq("it commits nothing", None, h.value("SELECT n FROM marks WHERE n = 95"))
    eq("and leaves no transaction open behind it", 1, h.value("SELECT 1", session=sid))
    eq("release", True, h.release(sid)[1].get("released"))

    # Outside a transaction the same cancel leaves the session as it was.
    st, doc, _ = h.open()
    sid = doc["sessionId"]
    job = Background(h, statement=endless, params=[big], session=sid, query="bind3", timeout_ms=8000)
    cancel_during_cast(job, "bind3")
    job.wait()
    eq("cancelled before it began, in autocommit", 499, job.status)
    eq("the next statement runs", 200, h.sql("INSERT INTO marks VALUES (96)", session=sid)[0])
    eq("and commits by itself", 96, h.value("SELECT n FROM marks WHERE n = 96"))
    eq("release", True, h.release(sid)[1].get("released"))

    # -----------------------------------------------------------------------
    section("Releasing a session that is running something")

    before = h.connections()
    st, doc, _ = h.open()
    sid = doc["sessionId"]
    job = Background(h, statement=LONG, session=sid)
    time.sleep(0.5)
    st, doc, _ = h.release(sid)
    eq("the release is accepted", 200, st)
    eq("but the connection is not back yet", False, doc.get("released"))
    eq("because the statement is being stopped", True, doc.get("cancelling"))
    job.wait()
    eq("the statement reports cancelled", 499, job.status)

    for _ in range(40):
        now = h.connections()
        if now["free"] == before["free"] and now["live"] == 0:
            break
        time.sleep(0.25)
    eq("the reaper returns the connection", before["free"], h.connections()["free"])
    eq("and the books balance", True, h.connections()["balanced"])
    eq("releasing it again is a no-op", False, h.release(sid)[1].get("released"))

    # -----------------------------------------------------------------------
    section("A lease that runs past its deadline is taken back")

    # The lease that most needs reclaiming is the one wedged inside a runaway
    # statement.
    before = h.connections()
    st, doc, _ = h.open(ttl_ms=1000)
    sid = doc["sessionId"]
    job = Background(h, statement=LONG, session=sid)
    job.wait()
    eq("the statement is cancelled when the lease expires", 499, job.status)
    for _ in range(40):
        if h.connections()["free"] == before["free"]:
            break
        time.sleep(0.25)
    eq("and the connection comes back", before["free"], h.connections()["free"])
    eq("the books balance", True, h.connections()["balanced"])

    # -----------------------------------------------------------------------
    section("Two names cannot mean one statement")

    job = Background(h, statement=LONG, query="dup")
    time.sleep(0.4)
    st, doc, _ = h.sql("SELECT 1", query="dup")
    eq("a queryId already in flight is refused", 409, st)
    eq("with a code that says which", "query_id_in_use", doc.get("code"))
    h.cancel("dup")
    job.wait()
    # And the name is free again the moment the statement ends, so a console
    # that reuses one id per tab is not slowly poisoned.
    eq("the name is reusable once the statement is over", 200, h.sql("SELECT 1", query="dup")[0])
    eq("an over-long queryId is a clean 400", 400, h.sql("SELECT 1", query="x" * 129)[0])

    # -----------------------------------------------------------------------
    section("A cancel of a statement waiting its turn stops nothing")

    # The statement is pipelined behind one of the client's own, and has not
    # begun when the cancel lands: it runs in its turn, once the answer ahead
    # of it is written. The cancel stopped nothing, so it says so, and every
    # answer arrives whole.
    def post(body, last=False):
        close = "Connection: close\r\n" if last else ""
        return (f"POST /sql HTTP/1.1\r\nHost: 127.0.0.1\r\nContent-Type: application/json\r\n"
                f"Accept: application/json\r\n{close}Content-Length: {len(body)}\r\n\r\n{body}").encode()

    def answers(data):
        """(status, document) of each response on a connection."""
        out = []
        while data:
            head, _, data = data.partition(b"\r\n\r\n")
            lines = head.split(b"\r\n")
            fields = dict(line.lower().split(b": ", 1) for line in lines[1:])
            if b"content-length" in fields:
                length = int(fields[b"content-length"])
                body, data = data[:length], data[length:]
            else:
                body = b""
                while True:
                    size, _, data = data.partition(b"\r\n")
                    length = int(size, 16)
                    body, data = body + data[:length], data[length + 2:]
                    if length == 0:
                        break
            out.append((int(lines[0].split()[1]), json.loads(body)))
        return out

    told, drawn = [], []
    for attempt in range(10):
        s = socket.create_connection(("127.0.0.1", int(h.base.rsplit(":", 1)[1])), timeout=30)
        s.sendall(post(json.dumps({"sql": LONG, "queryId": f"ahead{attempt}"}))
                  + post(json.dumps({"sql": "SELECT range FROM range(6000)", "queryId": f"late{attempt}"}), last=True))
        time.sleep(0.5)
        told.append(h.cancel(f"late{attempt}")[1].get("cancelled"))
        h.cancel(f"ahead{attempt}")
        data = b""
        while chunk := s.recv(65536):
            data += chunk
        s.close()
        drawn.append([(status, doc.get("rowCount")) for status, doc in answers(data)])
    eq("the cancel says it stopped nothing", [False] * 10, told)
    eq("and every answer arrives whole", [[(499, None), (200, 6000)]] * 10, drawn)

    # -----------------------------------------------------------------------
    section("A client that leaves while a request waits its turn stops its statement")

    # Nothing reads the connection while the pipelined request waits, and
    # what the client sent is read ahead for it, so its leaving is seen and
    # the statement ahead is stopped as any departed client's is.
    s = socket.create_connection(("127.0.0.1", int(h.base.rsplit(":", 1)[1])), timeout=30)
    s.sendall(post(json.dumps({"sql": LONG, "queryId": "left_ahead"}))
              + post(json.dumps({"sql": "SELECT 1", "queryId": "left_behind"})))
    time.sleep(0.5)
    s.close()
    began = time.monotonic()
    while time.monotonic() - began < baseline and h.sql("SELECT 1", query="left_ahead")[0] == 409:
        time.sleep(0.05)
    took = time.monotonic() - began
    yes("the statement ahead stops", took < baseline / 2, f"{took:.2f}s of a {baseline:.1f}s query")

    # -----------------------------------------------------------------------
    section("A cancel's answer a client does not read keeps no other's waiting")

    # One client keeps its connection and reads nothing: an answer that
    # fills its socket's buffers, then its cancel of a retained INSERT,
    # whose answer cannot be written. Another client's cancel is answered
    # meanwhile, by another of the threads that answer them.
    import glob
    sock = (glob.glob(os.path.join(os.environ["HARBOR_HOME"], "runtime", "cancel.duckdb-*.sock")) or [None])[0]
    if sock is None:
        ok("no unix socket here to fill; not checked")
    else:
        h.sql("CREATE TABLE IF NOT EXISTS unread(i BIGINT)")
        insert = "INSERT INTO unread SELECT i FROM range(400000000) r(i)"
        # How much the socket holds unread, from a long answer.
        probe = socket.socket(socket.AF_UNIX)
        probe.connect(sock)
        probe.sendall(post(json.dumps({"sql": "SELECT repeat('x', 1000000) AS v"})))
        time.sleep(1.0)
        held = len(probe.recv(1 << 22))
        probe.close()
        # An answer of a row of n characters is n plus the same bytes
        # around it at any n: measured, then sized to leave less room than
        # a cancel's answer needs.
        probe = socket.socket(socket.AF_UNIX)
        probe.connect(sock)
        probe.sendall(post(json.dumps({"sql": "SELECT repeat('x', 1000) AS v"}), last=True))
        around = b""
        while chunk := probe.recv(65536):
            around += chunk
        probe.close()
        around = len(around) - 1000
        unread_by = Background(h, statement=insert, query="unread_x")
        time.sleep(0.5)
        slow = socket.socket(socket.AF_UNIX)
        slow.connect(sock)
        slow.sendall(post(json.dumps({"sql": f"SELECT repeat('x', {held - around - 40}) AS v"}))
                     + b"DELETE /sql/queries/unread_x HTTP/1.1\r\nHost: localhost\r\n\r\n")
        time.sleep(0.5)
        other = Background(h, statement=insert, query="unread_y")
        time.sleep(0.5)
        began = time.monotonic()
        st, doc, _ = h.cancel("unread_y")
        took = time.monotonic() - began
        unread_by.wait()
        other.wait()
        slow.setblocking(False)
        try:
            waiting = slow.recv(1 << 22).count(b"HTTP/1.1 ")
        except BlockingIOError:
            waiting = 0
        slow.close()
        eq("the other client's cancel is answered", (200, True), (st, doc.get("cancelled")))
        yes("at once", took < 1.0, f"{took:.2f}s, with {waiting} answer(s) of the first client's written")

    # -----------------------------------------------------------------------
    section("A cancel says truly whether it stopped a write")

    # An autocommit INSERT has run and committed by the time its first chunk
    # comes back, its RETURNING rows included: the engine runs every
    # statement but a SELECT to its end before it hands back a row. A cancel
    # that reaches it after that, while its rows stream or as it commits,
    # stops nothing, and is answered false. Cancels are fired across the
    # whole life of each statement, on workers and on a session, and every
    # answer is checked against the table: a cancel answered true, or a
    # statement answered cancelled, kept nothing, and one answered false ran
    # to its end and kept every row. Four writers on four workers can find
    # them all held a quarter second by a slow disk, and then the server
    # refuses a statement, saying every worker is busy: that one kept nothing,
    # and the count that checks it is asked again.
    port = int(h.base.rsplit(":", 1)[1])
    h.sql("CREATE TABLE told(k INTEGER, i BIGINT)")
    size = {False: 200_000, True: 20_000}

    def insert(k, returning):
        tail = " RETURNING i" if returning else ""
        return f"INSERT INTO told SELECT {k}, i FROM range({size[returning]}) t(i){tail}"

    def stream(body):
        """(status, last NDJSON record or the refusal) of one statement, streamed."""
        c = http.client.HTTPConnection("127.0.0.1", port, timeout=60)
        try:
            c.request("POST", "/sql", json.dumps(body), {"Content-Type": "application/json"})
            r = c.getresponse()
            raw = r.read()
            if r.status == 200:
                return 200, json.loads(raw.splitlines()[-1])
            return r.status, json.loads(raw)
        finally:
            c.close()

    def length(returning):
        started = time.monotonic()
        stream({"sql": insert(-1, returning)})
        return time.monotonic() - started

    span = {r: sorted(length(r) for _ in range(5))[2] for r in (False, True)}
    h.sql("DELETE FROM told")
    runs, threads = 2000, 4
    lies, tally = [], {}

    def is_refused(st, doc):
        return (st, doc.get("code")) == (503, "unavailable") and "every worker is busy" in doc.get("message", "")

    def count(k):
        """The rows run k kept, or the refusal of a count that never got a worker."""
        for _ in range(100):
            st, doc, _ = h.sql(f"SELECT count(*) FROM told WHERE k = {k}")
            if not is_refused(st, doc):
                break
            time.sleep(0.1)
        return doc["data"][0][0] if st == 200 and doc.get("data") else f"{st} {doc.get('code')}"

    tally_lock = threading.Lock()

    def tell(k, rng, sid):
        returning = k % 2 == 1
        name = f"told{k}"
        body = {"sql": insert(k, returning), "queryId": name}
        if sid:
            body["sessionId"] = sid
        answer = {}
        shaped = rng.random() < 0.7

        def run():
            if shaped:
                answer["a"] = stream(body)
            else:
                st, doc, _ = h.call("POST", "/sql", body)
                answer["a"] = (st, doc)

        t = threading.Thread(target=run)
        t.start()
        said = []
        if rng.random() < 0.3:
            # Asked until answered, so cancels land from the very start.
            while t.is_alive() and not any(said):
                said.append(h.cancel(name)[1].get("cancelled"))
        else:
            time.sleep(rng.uniform(0, span[returning] * 1.3))
            said.append(h.cancel(name)[1].get("cancelled"))
        t.join()
        st, doc = answer["a"]
        refused = is_refused(st, doc)
        if st == 200 and doc.get("type") != "error":
            stopped = False
        elif doc.get("code") == "cancelled":
            stopped = True
        else:
            stopped = None
        kept = count(k)
        whole = size[returning]
        lie = (
            f"the rows did not count: {kept}" if isinstance(kept, str)
            else f"a partial write, {kept} of {whole}" if kept not in (0, whole)
            else "the statement was refused, and a cancel or its rows say it ran" if refused and (kept or any(said))
            else None if refused
            else f"answered {st} {doc.get('code')}" if stopped is None
            else "the cancel said true, and the rows were kept" if any(said) and kept
            else "the statement said cancelled, and the rows were kept" if stopped and kept
            else "the statement said done, and the rows are gone" if not stopped and not kept
            else "the cancel said false, and the statement was cancelled" if stopped and not any(said)
            else None
        )
        with tally_lock:
            key = ("refused" if refused else "stopped" if stopped else "ran", "returning" if returning else "insert")
            tally[key] = tally.get(key, 0) + 1
            if lie:
                lies.append((k, lie, said, st, "ndjson" if shaped else "json", "session" if sid else "worker"))

    def teller(seed):
        rng = random.Random(seed)
        st, doc, _ = h.open()
        sid = doc.get("sessionId") if st == 200 else None
        for k in range(seed, runs, threads):
            tell(k, rng, sid if rng.random() < 0.25 else None)
        if sid:
            h.release(sid)

    started = time.monotonic()
    workers = [threading.Thread(target=teller, args=(i,), daemon=True) for i in range(threads)]
    for t in workers:
        t.start()
    for t in workers:
        t.join(600)
    eq("every answer is true to the table", [], lies[:5])
    refusals = sum(n for (a, _), n in tally.items() if a == "refused")
    yes("and few statements are refused for a busy server", refusals <= runs // 20, f"{refusals} of {runs}")
    yes(
        "over every run, both answers given to both kinds of write",
        sum(tally.values()) == runs and all(tally.get((a, b), 0) > 0
            for a in ("stopped", "ran") for b in ("insert", "returning")),
        f"{runs} runs in {time.monotonic() - started:.0f}s, {len(lies)} lies, "
        + ", ".join(f"{a} {b} {n}" for (a, b), n in sorted(tally.items())),
    )

    # -----------------------------------------------------------------------
    section("A cancel waiting on the engine holds no worker")

    # A cancel of a statement the engine runs to its end first waits for the
    # engine's word, which a CHECKPOINT gives only when it is done: it checks
    # for no interrupt as it writes. The wait is answered off the thread that
    # took the DELETE, so on a berth of two workers, one in the CHECKPOINT,
    # the other answers a SELECT 1 meanwhile. A DELETE answered before it had
    # to wait proves nothing, so a few CHECKPOINTs are tried until two make
    # it wait. A berth of its own, so no transaction elsewhere keeps the
    # CHECKPOINT from running.
    side, w, side_log = start_server(os.path.join(os.path.dirname(db), "wait.duckdb"),
                                     pool_size=4, workers=2, port=free_port())
    waits = []
    try:
        w.sql("SET checkpoint_threshold = '50GB'")
        w.sql("CREATE TABLE heap AS SELECT i, i::VARCHAR || 'abcdefghijklmnopqrstuvwxyz' s FROM range(10000000) t(i)")
        for attempt in range(8):
            w.sql("UPDATE heap SET s = s || 'y'")
            point = Background(w, statement="CHECKPOINT", query=f"point{attempt}")
            time.sleep(0.03)
            asked = {}

            def ask(name=f"point{attempt}"):
                asked["said"] = w.cancel(name)[1].get("cancelled")
                asked["at"] = time.monotonic()

            sent = time.monotonic()
            canceller = threading.Thread(target=ask)
            canceller.start()
            time.sleep(0.01)
            answered = (w.sql("SELECT 1", timeout=30)[0], time.monotonic())
            canceller.join(60)
            point.wait()
            told = (asked.get("said"), point.status) in ((True, 499), (False, 200))
            if asked["at"] - sent > 0.08:
                waits.append((answered[0] == 200 and answered[1] + 0.03 < asked["at"], told))
            if len(waits) >= 2:
                break
    finally:
        stop_server(side)
        side_log.close()
    yes("a DELETE waited on a CHECKPOINT", len(waits) > 0, f"{attempt + 1} tries")
    eq("and the other worker answered meanwhile, the answer true to the CHECKPOINT",
       [(True, True)] * len(waits), waits)

    # -----------------------------------------------------------------------
    section("A session needs no free worker")

    # Every worker busy with a long scan: a session's statements, COMMIT
    # included, run on the session's own connection all the same.
    st, doc, _ = h.open()
    sid = doc["sessionId"]
    jobs = [Background(h, statement=LONG, query=f"busy{i}") for i in range(4)]
    time.sleep(0.6)
    answers = [h.sql(sql, session=sid, timeout=10)[0]
               for sql in ("BEGIN", "INSERT INTO marks VALUES (94)", "COMMIT")]
    busy = sum(job.thread.is_alive() for job in jobs)
    eq("BEGIN, a write and COMMIT answer while the workers are busy", [200, 200, 200], answers)
    eq("which they were, all four", 4, busy)
    # As many pooled requests as there are lease connections, each body
    # stalled after its first bytes: they hold the lane's readers, not the
    # seats a session's statement runs in.
    stalled = []
    for _ in range(4):
        s = socket.create_connection(("127.0.0.1", int(h.base.rsplit(":", 1)[1])))
        body = json.dumps({"sql": "SELECT 1"}).encode()
        s.sendall(b"POST /sql HTTP/1.1\r\nHost: 127.0.0.1\r\nContent-Type: application/json\r\n"
                  b"Content-Length: %d\r\n\r\n" % (len(body) + 2000) + body[:5])
        stalled.append(s)
    time.sleep(0.5)
    st = h.sql("SELECT 1", session=sid, timeout=10)[0]
    busy = sum(job.thread.is_alive() for job in jobs)
    eq("a session's statement runs beside pooled bodies that stall, the workers busy",
       (200, 4), (st, busy))
    for s in stalled:
        s.close()
    for i in range(4):
        h.cancel(f"busy{i}")
    for job in jobs:
        job.wait()
    # The probe lane may still be listening for a moment after the workers
    # free up, and sheds what it takes with the 503 that says to retry.
    until(lambda: h.sql("SELECT 1")[0], 200)
    eq("and the write is committed", 94, h.value("SELECT n FROM marks WHERE n = 94"))
    eq("release", True, h.release(sid)[1].get("released"))

    # -----------------------------------------------------------------------
    section("Chaos: cancel everything, at random, and check the books")

    # The invariant that matters is not that any one cancel worked. It is that
    # after a few hundred of them, no connection has gone out and failed to
    # come back.
    total = h.connections()["total"]
    stop_at = time.monotonic() + 10
    drift = []
    counts = {"cancelled": 0, "finished": 0, "sessions": 0}
    lock = threading.Lock()

    def watcher():
        while time.monotonic() < stop_at:
            c = h.connections()
            if c["free"] + c["live"] + c["inflight"] != c["total"] or c["total"] != total:
                with lock:
                    drift.append(c)
            time.sleep(0.05)

    def chaos(seed):
        rng = random.Random(seed)
        while time.monotonic() < stop_at:
            mode = rng.random()
            if mode < 0.45:
                qid = f"c{seed}-{rng.randrange(1_000_000)}"
                job = Background(h, statement=LONG, query=qid, timeout_ms=3000)
                time.sleep(rng.uniform(0.05, 0.5))
                h.cancel(qid)
                job.wait()
                with lock:
                    counts["cancelled" if job.status == 499 else "finished"] += 1
            elif mode < 0.7:
                # Cancel names that mean nothing, including ones that just
                # finished. Nothing may be disturbed by this.
                h.cancel(f"ghost-{rng.randrange(100)}")
            elif mode < 0.9:
                st, doc, _ = h.open(ttl_ms=rng.choice([500, 1500, 5000]))
                if st != 200:
                    continue
                sid = doc["sessionId"]
                with lock:
                    counts["sessions"] += 1
                h.sql("BEGIN", session=sid)
                job = Background(h, statement=LONG, session=sid)
                time.sleep(rng.uniform(0.05, 0.4))
                if rng.random() < 0.5:
                    h.release(sid)          # release while busy
                job.wait()
                if rng.random() < 0.7:
                    h.release(sid)          # and sometimes again
            else:
                h.sql("SELECT count(*) FROM marks")

    threads = [threading.Thread(target=watcher, daemon=True)]
    threads += [threading.Thread(target=chaos, args=(i,), daemon=True) for i in range(6)]
    for t in threads:
        t.start()
    for t in threads:
        t.join(60)

    eq("connection accounting never drifted", [], drift)
    yes(
        "and cancels were actually landing",
        counts["cancelled"] > 0,
        f"{counts['cancelled']} cancelled, {counts['finished']} finished, "
        f"{counts['sessions']} sessions",
    )

    # Everything must come home. The reaper needs a few ticks to collect the
    # leases the chaos abandoned mid-statement.
    for _ in range(80):
        c = h.connections()
        if c["free"] == c["total"] and c["live"] == 0:
            break
        time.sleep(0.25)
    c = h.connections()
    eq("every connection came back", (c["total"], 0, 0), (c["free"], c["live"], c["inflight"]))
    eq("the server still answers", 1, h.value("SELECT 1"))
    eq("and can still write", 200, h.sql("INSERT INTO marks VALUES (7)")[0])

    # -----------------------------------------------------------------------
    section("A server that is stopping says so")

    # A reader that stops reading holds its worker in a write, and the stop
    # waits on that worker, while the TCP door stays open. A request that
    # arrives then is told that nothing of it ran, not left to the exit.
    port = int(h.base.rsplit(":", 1)[1])
    stall = socket.socket()
    stall.setsockopt(socket.SOL_SOCKET, socket.SO_RCVBUF, 4096)
    stall.connect(("127.0.0.1", port))
    body = json.dumps({"sql": "SELECT i, repeat('x', 200) FROM range(2000000) t(i)"})
    stall.sendall(f"POST /sql HTTP/1.1\r\nHost: 127.0.0.1\r\nContent-Type: application/json\r\n"
                  f"Content-Length: {len(body)}\r\n\r\n{body}".encode())
    time.sleep(1.0)
    proc.send_signal(signal.SIGTERM)
    time.sleep(0.7)
    late = http.client.HTTPConnection("127.0.0.1", port, timeout=30)
    try:
        late.request("POST", "/sql", json.dumps({"sql": "SELECT 1"}), {"Content-Type": "application/json"})
        response = late.getresponse()
        answer = (response.status, json.loads(response.read()).get("message"))
    except (OSError, http.client.HTTPException) as e:
        answer = type(e).__name__
    late.close()
    stall.close()
    eq("a request that arrives as it stops is told nothing ran",
       (503, "harbor is stopping; this statement did not run"), answer)
    proc.wait(timeout=30)


if __name__ == "__main__":
    sys.exit(main())
