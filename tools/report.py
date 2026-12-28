"""Reconcile Phase 4 results and render charts and CSV tables from raw observations."""
import argparse
import csv
import hashlib
import json
import statistics
from pathlib import Path

import bench
import load


def aggregate(batches):
    # Pool individual observations. Rates use the sum of their respective windows.
    posts = [row for b in batches for row in b["posts"]]
    jobs = [j for b in batches for j in b["attempts"]]
    assert len(jobs) == len(posts)
    assert all(b["summary"]["measured"] == len(b["attempts"]) for b in batches)
    points = [p for b in batches for p in b["snapshots"]]
    edges = [(b["snapshots"][0], b["snapshots"][-1]) for b in batches]
    elapsed = sum(b["window_s"] for b in batches)
    submit_s = sum(b["summary"]["submission_s"] for b in batches)

    def latency(j, field):
        parse = load.dt.datetime.fromisoformat
        return (parse(j[field])-parse(j["accepted_at"])).total_seconds()*1000

    def delta(key):
        return sum(last["host"][key]-first["host"][key] for first,last in edges)

    def process_cpu(name):
        return sum((b["snapshots"][-1]["host"]["processes"][name]["cpu_ticks"]
                   -b["snapshots"][0]["host"]["processes"][name]["cpu_ticks"])
                   / b["config"]["ticks_per_second"] for b in batches)/elapsed

    def rss(name):
        return max(p["host"]["processes"][name]["rss_bytes"] for p in points)/2**20

    busy = available = 0.
    for first,last in edges:
        for a,b in zip(first["workers"],last["workers"],strict=True):
            busy += b["busy_slot_seconds"] - a["busy_slot_seconds"]
            available += b["slots"]*(b["uptime_seconds"]-a["uptime_seconds"])
    assert 0 <= busy <= available
    row = dict(n=len(jobs), seconds=elapsed, submit_seconds=submit_s,
               accepted_per_s=len(jobs)/submit_s, terminal_per_s=len(jobs)/elapsed,
               polls=sum(len(b["polls"]) for b in batches), utilization_pct=100*busy/available,
               host_busy_pct=100*(1-delta("idle")/delta("ticks")),
               min_available_gib=min(p["host"]["available_kib"] for p in points)/2**20,
               client_cores=process_cpu("load"), api_cores=process_cpu("api"),
               client_peak_mib=rss("load"), api_peak_mib=rss("api"),
               worker_peak_mib=max(rss(f"worker{i}") for i in range(batches[0]["config"]["worker_count"])),
               max_queue=max(p["api"]["queue"]["queued"] for p in points),
               max_owned=max(p["api"]["queue"]["owned"] for p in points),
               mean_non_test_ms=statistics.mean(j["evaluation_wall_ms"]-j["test_wall_ms"] for j in jobs))
    timings = {"accept":[r["ms"] for r in posts], "queue":[latency(j,"first_started_at") for j in jobs],
               "e2e":[latency(j,"terminal_at") for j in jobs],
               "evaluation":[j["evaluation_wall_ms"] for j in jobs],
               "cpu":[j["test_cpu_ms"] for j in jobs], "wall":[j["test_wall_ms"] for j in jobs]}
    for name, values in timings.items():
        summary = load.distribution(values)
        assert summary["n"] == len(jobs)
        for rank in ("p50","p95","p99"):
            row[f"{name}_{rank}_ms"] = summary[rank]
    return {key:round(v,4) if type(v) is float else v for key,v in row.items()}


def chart(path, title, subtitle, groups, keys, labels, unit):
    colors = ["#04786e","#5463bc"]
    longest = max(row[key] for _,row in groups for key in keys)
    height = 144+len(groups)*79
    parts = [f'<svg xmlns="http://www.w3.org/2000/svg" viewBox="0 0 880 {height}" role="img">',
             f'<title>{title}</title><desc>{subtitle}</desc>',
             '<rect width="100%" height="100%" rx="12" fill="#f6f8fb"/>',
             '<g font-family="system-ui, sans-serif" fill="#15253c">',
             f'<text x="28" y="39" font-size="24" font-weight="bold">{title}</text>',
             f'<text x="28" y="66" font-size="15">{subtitle}</text>']
    for i,label in enumerate(labels):
        x = 28+i*245
        parts.append(f'<rect x="{x}" y="87" width="16" height="16" rx="3" fill="{colors[i]}"/>')
        parts.append(f'<text x="{x+25}" y="100" font-size="15">{label}</text>')
    for index,(name,row) in enumerate(groups):
        y = 125 + index*79
        parts.append(f'<text x="28" y="{y+30}" font-size="16" font-weight="600">{name}</text>')
        for i,key in enumerate(keys):
            width = 525*row[key]/longest
            top = y+26*i
            parts.append(f'<rect x="195" y="{top}" width="{width:.1f}" height="21" rx="3" fill="{colors[i]}"/>')
            value = f"{row[key]:,.2f}" if unit=="jobs/s" else f"{row[key]:,.0f}"
            parts.append(f'<text x="{205+width:.1f}" y="{top+16}" font-size="15">{value} {unit}</text>')
    path.write_text("\n".join(parts+["</g></svg>"])+"\n")


def table(path, rows):
    with path.open("w", newline="") as f:
        writer = csv.DictWriter(f, fieldnames=rows[0],lineterminator="\n")
        writer.writeheader()
        writer.writerows(rows)


def verify(path):
    data = load.read(path)
    bench.check(data)
    cfg = data["config"]
    assert cfg["problem"] == load.PROBLEM
    assert cfg["sources"] == {f: hashlib.sha256(load.source(f).encode()).hexdigest()
                              for f in load.MIXES[cfg["mix"]]}
    if cfg["mode"] != "capacity":
        first, last = data["snapshots"][0], data["snapshots"][-1]
        for metric, column in [("first_queue_ms","first_started_at"), ("end_to_end_ms","terminal_at")]:
            measured = sum(b["counts"][metric]["sum_ms"] - a["counts"][metric]["sum_ms"]
                           for a,b in zip(first["workers"],last["workers"],strict=True))
            parse = load.dt.datetime.fromisoformat
            stored = sum((parse(r[column])-parse(r["accepted_at"])).total_seconds()*1000
                         for r in data["attempts"])
            assert abs(measured-stored) < .001, (path,metric,measured,stored)
    return data


def report(root, out):
    plan = json.loads((root/"matrix/run.json").read_text())["plan"]
    all_runs, combined = [], []
    by_size = {}
    for n,s in bench.MATRIX:
        size = f"{n} × {s}"
        by_size[size] = {}
        for mix in ("short","cpu"):
            runs = []
            for i in range(1,4):
                for kind in ("warmup","burst"):
                    path = root/"matrix"/f"{kind}-{mix}-r{i}-{n}x{s}.json.gz"
                    data = verify(path)
                    cfg = data["config"]
                    assert (cfg["worker_count"],cfg["slots"],cfg["mix"],cfg["seed"])==(n,s,mix,40+i)
                    assert cfg["batch"] == plan["warmup" if kind=="warmup" else "batch"]
                    if kind=="burst":
                        runs.append(data)
                        all_runs.append(dict(run=path.name,**aggregate([data])))
            stats = aggregate(runs)
            combined.append(dict(workers=n,slots=s,mix=mix,**stats))
            by_size[size][mix] = stats["terminal_per_s"]
    for action, names in [("examples",["mixed","steady"]),("capacity",["capacity"]),
                          ("pilot",["pilot-short","pilot-cpu"])]:
        for name in names:
            verify(root/action/(name+".json.gz"))
    demos = json.loads((root/"faults/history.json").read_text())
    for case in ("crash", "stale"):
        demo = demos[case]
        first, last = demo["attempts"]
        assert first["worker_id"] == demo["lease"]["worker_id"] != last["worker_id"]
        assert first["outcome"] == "lease_expired" and first["evaluation_wall_ms"] is None
        assert last["outcome"] == "completed" and last["attempt_number"] == 2
        assert last["verdict"] == demo["final"]["result"]["verdict"]
        assert (load.dt.datetime.fromisoformat(last["started_at"])
                - load.dt.datetime.fromisoformat(demo["lease"]["lease_expires_at"])).total_seconds() >= 1
    assert demos["stale"]["rejection"] == "ownership"
    assert demos["stale"]["rejection_ms"] > demos["stale"]["paused_ms"]
    assert [r["error_code"] for r in demos["exhausted"]["attempts"]] == ["invalid_configuration"]*3
    assert demos["exhausted"]["final"]["result"]["verdict"] == "internal_judge_error"
    assert len(demos["runtime"]["attempts"]) == 1
    assert demos["runtime"]["final"]["result"]["verdict"] == "runtime_error"
    out.mkdir(parents=True,exist_ok=True)
    table(out/"runs.csv",all_runs)
    table(out/"summary.csv",combined)
    chart(out/"throughput.svg","How many submissions finished per second?",
          "Workers × slots per worker   /   Completions divided by total burst time across three runs",
          list(by_size.items()),["short","cpu"],["Short correct","CPU-heavy correct"],"jobs/s")
    chart(out/"latency.svg","Where did submissions spend time?",
          "Median first queue wait and evaluation duration, measured separately in each workload",
          [(f'{r["mix"].upper()}   {r["workers"]} × {r["slots"]}',r) for r in combined],
          ["queue_p50_ms","evaluation_p50_ms"],["Waiting for first claim","Runner and cleanup"],"ms")
    print(f"Verified {len(all_runs)} measured bursts and their warmups. Wrote tables and charts to {out}.")


if __name__=="__main__":
    parser=argparse.ArgumentParser(description=__doc__)
    parser.add_argument("root",type=Path)
    parser.add_argument("output",type=Path)
    args=parser.parse_args()
    if not __debug__:
        raise SystemExit("Run with assertions enabled")
    report(args.root,args.output)
