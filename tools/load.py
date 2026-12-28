"""Bounded client for the public TaskForge API. Never execute fixture code here."""
import argparse
import collections
import concurrent.futures as futures
import datetime as dt
import gzip
import hashlib
from http.client import HTTPException
import json
import math
import os
import random
import threading
import time
import urllib.error
import urllib.request
import uuid
from pathlib import Path

PROBLEM = "sum-two-integers-v2"
FIXTURES = Path("fixtures/submissions")
OUTCOMES = {"sum_two_accepted": "accepted", "cpu": "accepted", "sum_two_wrong": "wrong_answer",
            "exception": "runtime_error", "sleeping": "time_limit_exceeded",
            "memory_pressure": "memory_limit_exceeded", "stdout_flood": "output_limit_exceeded"}
MIXES = {"short": ["sum_two_accepted"], "cpu": ["cpu"],
         "mixed": [name for name in OUTCOMES if name != "cpu"]}
CPU_STEPS = 1_500_000
clock = time.monotonic


def source(name):
    if name == "cpu":
        return f"sum(i * i for i in range({CPU_STEPS}))\n" + source("sum_two_accepted")
    return (FIXTURES / (name + ".py")).read_text()


def distribution(values):
    ordered = sorted(v for v in values if v is not None)
    n = len(ordered)
    return {"n": n, "exploratory_p99": n < 1000,
            **{f"p{p}": round(ordered[math.ceil(n * p / 100)-1], 4) if n else None
               for p in (50, 95, 99)}}


def write(path, data):
    with gzip.open(path, "xt", compresslevel=6) as out:
        json.dump(data, out, allow_nan=False, separators=(",", ":"))


def read(path):
    with gzip.open(path, "rt") as data:
        return json.load(data)


class NoRedirect(urllib.request.HTTPRedirectHandler):
    def redirect_request(self, *args):
        return None


def http(url, deadline, payload=None):
    remaining = deadline-clock()
    if remaining <= 0:
        return 0, {"error": {"code": "deadline"}}
    try:
        body = None if payload is None else json.dumps(payload).encode()
        req = urllib.request.Request(url, body, {"Content-Type": "application/json"})
        try:
            response = urllib.request.build_opener(NoRedirect).open(req, timeout=min(4., remaining))
        except urllib.error.HTTPError as error:
            response = error
        with response:
            result = json.loads(response.read(65536))
            if not isinstance(result, dict):
                raise ValueError("invalid response")
            return response.status, result
    except (OSError, ValueError, urllib.error.URLError, HTTPException) as error:
        return 0, {"error": {"code": type(error).__name__}}


def error_code(body):
    error = body.get("error")
    return error.get("code") if isinstance(error, dict) else None


def post_result(status, body):
    if status == 202:
        try:
            key = str(uuid.UUID(body["id"]))
            if body["status_url"] == "/submissions/" + key:
                return "accepted", key
        except (ValueError, KeyError, TypeError, AttributeError):
            pass
    code = error_code(body)
    if status == 503 and code == "capacity":
        return "capacity", None
    if status in (400, 404, 413, 415, 422):
        return "size" if status == 413 else "validation", None
    # A lost commit acknowledgement can also surface as a 503.
    return "ambiguous", None


def host(pids):
    cpu = list(map(int, Path("/proc/stat").read_text().splitlines()[0].split()[1:9]))
    mem = dict((s[0][:-1], int(s[1])) for s in map(str.split, Path("/proc/meminfo").read_text().splitlines()))
    processes = {}
    for name, pid in list(pids.items()):
        try:
            fields = Path(f"/proc/{pid}/stat").read_text().rsplit(")", 1)[1].split()
            processes[name] = {"cpu_ticks": int(fields[11])+int(fields[12]),
                               "rss_bytes": int(fields[21])*os.sysconf("SC_PAGE_SIZE")}
        except (FileNotFoundError, ProcessLookupError):
            pass
    return {"ticks": sum(cpu), "idle": cpu[3]+cpu[4], "available_kib": mem["MemAvailable"],
            "processes": processes}


def snapshot(cfg, start, until, pids):
    def metrics(base):
        code, body = http(base.rstrip("/") + "/metrics", until)
        return body if code == 200 else None
    return {"s": clock()-start, "host": host(pids), "api": metrics(cfg["url"]),
            "workers": [metrics(url) for url in cfg["workers"]]}


def measure(cfg, pids=None, resume=None):
    """Bound each pool to concurrency. Steady arrivals skip missed slots instead of queueing."""
    cfg = dict(cfg)
    if pids is None:
        pids = {}
    pids["load"] = os.getpid()
    mode = cfg["mode"]
    n = cfg["batch"] if mode != "steady" else math.ceil(cfg["duration"]*cfg["rate"])
    if not 1 <= n <= 100000 or not 1 <= cfg["concurrency"] <= 128:
        raise ValueError("expected 1..100000 arrivals and 1..128 clients per pool")
    if not all(math.isfinite(cfg[k]) and cfg[k] > 0 for k in ("deadline","duration","rate","poll","sample")):
        raise ValueError("expected positive finite durations and rates")
    if mode != "burst" and cfg["duration"] > cfg["deadline"]:
        raise ValueError("measurement window exceeds deadline")
    mix = MIXES[cfg["mix"]]
    fixtures = {f: source(f) for f in mix}
    cfg.update(problem=PROBLEM, cpu_steps=CPU_STEPS, ticks_per_second=os.sysconf("SC_CLK_TCK"),
               sources={f: hashlib.sha256(v.encode()).hexdigest() for f,v in fixtures.items()},
               scheduled=n)
    names = [mix[i % len(mix)] for i in range(n)]
    random.Random(cfg["seed"]).shuffle(names)
    posts, polls, snapshots, terminal = [], [], [], {}
    pending = collections.deque()
    sending, polling = {}, {}
    index = throttled = 0
    stop = threading.Event()
    start = clock()
    base = cfg["url"].rstrip("/")

    def sample():
        while not stop.is_set() and clock() < until:
            snapshots.append(snapshot(cfg, start, until, pids))
            stop.wait(cfg["sample"])

    def submit(i):
        name = names[i]
        t = clock()
        payload = {"problem_id": PROBLEM, "language": "python", "source": fixtures[name]}
        code, body = http(base+"/submissions", until, payload)
        end = clock()
        result, key = post_result(code, body)
        return {"index": i, "fixture": name, "start_s": t-start, "end_s": end-start,
                "ms": (end-t)*1000, "status": code, "outcome": result, "id": key,
                "error": error_code(body)}

    def poll(key):
        t = clock()
        code, body = http(base+"/submissions/"+key, until)
        end = clock()
        state = body.get("state") if code == 200 and body.get("id") == key else None
        return {"id": key, "s": end-start, "ms": (end-t)*1000, "status": code, "state": state}, body

    def collect():
        for task in [t for t in sending if t.done()]:
            sending.pop(task)
            row = task.result()
            posts.append(row)
            if row["id"]:
                pending.append((0., row["id"]))
        for task in [t for t in polling if t.done()]:
            key = polling.pop(task)
            row, body = task.result()
            polls.append(row)
            if row["state"] in ("completed", "failed"):
                terminal[key] = {**body, "observed_s": row["s"]}
            else:
                pending.append((clock()+cfg["poll"], key))

    count = cfg["concurrency"]
    resumed = False
    # First snapshot precedes submissions, allowing occupancy deltas across short runs.
    snapshots.append(snapshot(cfg, start, start+4, pids))
    start = clock()
    snapshots[0]["s"] = 0.
    until = start + cfg["deadline"]
    window = until if mode == "burst" else start + cfg["duration"]
    with futures.ThreadPoolExecutor(count) as writers, futures.ThreadPoolExecutor(count) as readers, \
            futures.ThreadPoolExecutor(1) as sampler:
        tracking = sampler.submit(sample)
        try:
            while clock() < until:
                collect()
                now = clock()
                while index < n and now < window:
                    if mode == "steady":
                        if now < start + index/cfg["rate"]:
                            break
                        if len(sending) >= count or now >= start + (index+1)/cfg["rate"]:
                            throttled += 1
                            index += 1
                            continue
                    elif len(sending) >= count:
                        break
                    sending[writers.submit(submit, index)] = index
                    index += 1
                sent = (index == n or now >= window) and not sending
                if mode == "capacity" and now >= window and not resumed:
                    if resume:
                        resume()
                    resumed = True
                if mode == "steady" or sent:
                    while pending and len(polling) < count and pending[0][0] <= clock():
                        _, key = pending.popleft()
                        polling[readers.submit(poll, key)] = key
                if sent and not pending and not polling and (mode == "burst" or now >= window):
                    break
                time.sleep(.002)
        finally:
            stop.set()
        futures.wait([*sending,*polling])
        collect()
        tracking.result()
    elapsed = clock()-start
    snapshots.append(snapshot(cfg,start,until+2,pids))
    cfg["workers"] = list(cfg["workers"])
    data = dict(config=cfg, posts=posts, polls=polls, terminal=terminal, snapshots=snapshots,
                throttled=throttled, unsent=n-index, elapsed_s=elapsed,
                window_s=min(elapsed,window-start) if mode == "burst" else window-start)
    data["summary"] = summarize(data)
    return data


def summarize(data):
    cfg, window = data["config"], data["window_s"]
    posts = data["posts"]
    accepted = {r["id"]:r for r in posts if r["id"]}
    outcomes = collections.Counter(r["outcome"] for r in posts)
    results = data["terminal"]
    done = [row for row in results.values() if row["observed_s"] <= window]
    measured = [r for r in accepted.values() if r["end_s"] <= window]
    if (len(posts)+data["throttled"]+data["unsent"] != cfg["scheduled"]
            or outcomes["accepted"] != len(accepted) or not results.keys() <= accepted.keys()):
        raise ValueError("submission reconciliation failed")
    def elapsed(r, field):
        parse = dt.datetime.fromisoformat
        return (parse(r[field])-parse(r["accepted_at"])).total_seconds()*1000

    timings = {"accept_ms": distribution(r["ms"] for r in measured),
               "queue_ms": distribution(elapsed(r,"first_started_at") for r in done),
               "end_to_end_ms": distribution(elapsed(r,"terminal_at") for r in done)}
    for key in ("evaluation_wall_ms", "test_cpu_ms", "test_wall_ms"):
        timings[key] = distribution(r["result"][key] for r in done)
    submit_span = max((r["end_s"] for r in posts), default=0.)
    send_time = window if cfg["mode"] == "steady" else min(window, submit_span)
    errors = collections.Counter(r["error"] or "invalid_acknowledgement" for r in posts if not r["id"])
    return dict(sent=len(posts), errors=dict(errors), outcomes=dict(outcomes), throttled=data["throttled"],
                unsent=data["unsent"], request_rps=len(posts)/send_time if send_time else 0,
                acceptance_rps=len(measured)/send_time if send_time else 0,
                terminal_rps=len(done)/window, window_s=window, submission_s=send_time,
                measured=len(done), drained=len(results)-len(done),
                failed=sum(r["state"]=="failed" for r in results.values()),
                unfinished=sorted(accepted.keys()-results.keys()), polls=len(data["polls"]),
                poll_errors=sum(r["state"] is None for r in data["polls"]),
                verdicts=dict(collections.Counter(r["result"]["verdict"] for r in results.values())),
                timings=timings)


def defaults():
    return dict(url="http://127.0.0.1:8080", workers=[], slots=1, seed=41, batch=8,
                mix="short", mode="burst", rate=3., duration=5., concurrency=4,
                deadline=90., poll=.25, sample=.5)


if __name__ == "__main__":
    parser=argparse.ArgumentParser(description=__doc__)
    for key, value in defaults().items():
        if key == "workers":
            parser.add_argument("--worker", action="append", dest=key, default=[])
        else:
            parser.add_argument("--"+key, type=type(value), default=value,
                                choices={"mode":["burst","steady","capacity"],"mix":list(MIXES)}.get(key))
    parser.add_argument("--output", type=Path, required=True)
    args=vars(parser.parse_args())
    path=args.pop("output")
    if path.exists():
        parser.error("output already exists")
    result=measure(args)
    write(path, result)
    print(json.dumps(result["summary"], indent=2))
