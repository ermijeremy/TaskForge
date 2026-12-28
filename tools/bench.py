"""Run a disposable, native one-host comparison or a private fault demonstration."""
import argparse
import contextlib
import json
import os
import platform
import secrets
import subprocess
import tempfile
import time
from pathlib import Path

import load
from verify_worker import clean, loopback, request, service, wait_for

IMAGE = "postgres:17.12-alpine@sha256:84962f84a57fd2e6333de040999ad81cb6497e10bbf428579955fec06c5db325"
MATRIX = [(1, 1), (1, 2), (2, 1), (2, 2)]


def command(*args, timeout=30, **kwargs):
    return subprocess.check_output(args, text=True, timeout=timeout, **kwargs).strip()


@contextlib.contextmanager
def database():
    password = secrets.token_hex(24)
    container = command("docker","run","--rm","-d","-p","127.0.0.1::5432","-e",
                        "POSTGRES_PASSWORD",IMAGE,env={**os.environ,"POSTGRES_PASSWORD":password},
                        timeout=120)
    try:
        port = command("docker","port",container,"5432/tcp").split(":")[-1]
        os.environ["DATABASE_URL"] = f"postgres://postgres:{password}@127.0.0.1:{port}/postgres"

        def sql(query):
            return command("docker","exec",container,"psql","-U","postgres","-d","postgres",
                           "-XAt","-v","ON_ERROR_STOP=1","-c",query,timeout=10)

        def ready():
            return subprocess.run(["docker","exec",container,"pg_isready","-U","postgres",
                                   "-h","127.0.0.1"], stdout=subprocess.DEVNULL,timeout=5).returncode == 0

        wait_for(ready,30)
        for action in ("migrate","seed"):
            command("target/debug/taskforge-db",action)
        yield sql
    finally:
        command("docker","stop","--time","5",container)


def host_info(sql):
    cpu = Path("/proc/cpuinfo").read_text().splitlines()
    return dict(cpu=next(x.split(":",1)[1].strip() for x in cpu if x.startswith("model name")),
                logical_cpus=os.cpu_count(), available_cpus=len(os.sched_getaffinity(0)),
                mem_kib=int(Path("/proc/meminfo").read_text().split()[1]), kernel=platform.release(),
                os=platform.freedesktop_os_release()["PRETTY_NAME"], rust=command("rustc","--version"),
                python=platform.python_version(), docker=command("docker","--version"),
                isolate=command("/usr/local/bin/isolate","--version").splitlines()[0],
                postgres=json.loads(sql("SELECT json_object_agg(name,current_setting(name)) FROM pg_settings "
                             "WHERE name IN ('server_version','synchronous_commit','fsync','shared_buffers','max_connections')")),
                image=IMAGE,revision=command("git","rev-parse","HEAD"),
                recorded_utc=load.dt.datetime.now(load.dt.timezone.utc).isoformat())


class Stack:
    def __init__(self, directory, sql, capacity):
        self.directory = Path(directory)
        self.sql = sql
        self.capacity = capacity
        path = Path(os.environ["TASKFORGE_REAL_CONFIG"]).resolve()
        self.config = json.loads(path.read_text())
        self.first = self.config["sandbox"]["box_id_start"]
        for section,key in [("sandbox","lock_directory"),("runtime","isolate_path"),("runtime","python_path")]:
            if key in self.config[section]:
                self.config[section][key] = str(path.parent / self.config[section][key])
        self.workers = []
        self.urls = []
        self.pids = {}

    def reset_workers(self):
        self.workers.clear()
        self.urls.clear()
        self.pids = {"api": self.pids["api"]}

    def history(self, ids):
        return attempts(self.sql, ids)

    def start_api(self, stack):
        bind = loopback()
        self.base = "http://"+bind
        log = stack.enter_context(tempfile.TemporaryFile())
        api = stack.enter_context(service("api",log,TASKFORGE_BIND=bind,
                                         TASKFORGE_ADMISSION_LIMIT=str(self.capacity)))
        wait_for(lambda: request(self.base,"/health/ready")[0]==200, 15)
        assert api.poll() is None
        self.pids["api"] = api.pid

    def worker(self, stack, slots, **extra):
        index = len(self.workers)
        first = self.first + index*slots
        last = first+slots-1
        assert last <= self.config["sandbox"]["box_id_end"], "Insufficient idle sandbox IDs"
        config = self.directory/f"worker-{index}.json"
        config.write_text(json.dumps({**self.config, "sandbox":{**self.config["sandbox"],
                          "box_id_start":first,"box_id_end":last}}))
        bind = loopback()
        log = self.directory/f"worker-{index}.log"
        handle = stack.enter_context(log.open("w"))
        process = stack.enter_context(service("worker",handle,TASKFORGE_REAL_CONFIG=str(config),
                                              TASKFORGE_METRICS_BIND=bind,TASKFORGE_SLOTS=str(slots),**extra))
        url = "http://"+bind
        wait_for(lambda: request(url,"/metrics")[2]["slots"]==slots,15)
        assert process.poll() is None
        self.urls.append(url)
        self.workers.append((process,log))
        self.pids["worker"+str(index)] = process.pid
        return process,log

    def run(self, out, name, workers, slots, resume=None, **opts):
        assert self.sql("SELECT count(*) FROM jobs WHERE state IN ('running','queued')") == "0"
        # Let the API cache expire after the previous configuration drained.
        time.sleep(.26)
        cfg = {**load.defaults(),**opts,"url":self.base,"workers":self.urls,"slots":slots,
               "worker_count":workers,"capacity":self.capacity,"poll_ms_worker":100,
               "box_start":self.first,"limits":request(self.base,"/problems/"+load.PROBLEM)[2]["limits"]}
        data = load.measure(cfg, self.pids, resume)
        data["attempts"] = attempts(self.sql, [r["id"] for r in data["posts"] if r["id"]])
        load.write(out/(name+".json.gz"), data)
        s = data["summary"]
        print(name, s["outcomes"], "completed", s["measured"], "drain",s["drained"],
              "terminal/s", round(s["terminal_rps"],3), "evaluation ms",
              s["timings"]["evaluation_wall_ms"]["p50"],flush=True)
        check(data)


def attempts(sql, ids):
    if not ids:
        return []
    keys = ",".join("'"+str(load.uuid.UUID(key))+"'" for key in ids)
    return json.loads(sql(f"""SELECT json_agg(t) FROM (
        SELECT j.submission_id, j.state, j.attempt_count, s.verdict, j.accepted_at,
               j.first_started_at, j.terminal_at, a.worker_id, a.attempt_number,
               a.started_at, a.ended_at, a.outcome, a.error_code, a.evaluation_wall_ms,
               a.test_cpu_ms, a.test_wall_ms, a.peak_memory_bytes
        FROM jobs j JOIN submissions s ON j.submission_id=s.id JOIN job_attempts a ON j.id=a.job_id
        WHERE j.submission_id IN ({keys}) ORDER BY j.accepted_at,a.attempt_number) t"""))


def check(data):
    cfg = data["config"]
    s = load.summarize(data)
    assert s == data["summary"] and not s["unfinished"] and not s["failed"]
    assert not s["unsent"] and s["poll_errors"] == 0
    if cfg["mode"]=="capacity":
        assert s["outcomes"] == {"accepted":cfg["capacity"],"capacity":s["sent"]-cfg["capacity"]}
        assert s["drained"] == cfg["capacity"] and not s["measured"]
    else:
        assert s["outcomes"] == {"accepted":s["sent"]}
    expected = {r["id"]:load.OUTCOMES[r["fixture"]] for r in data["posts"] if r["id"]}
    assert len(data["attempts"]) == len(expected)
    assert {r["submission_id"] for r in data["attempts"]} == expected.keys()
    for row in data["attempts"]:
        status = data["terminal"][row["submission_id"]]
        assert expected[row["submission_id"]] == row["verdict"] == status["result"]["verdict"]
        assert row["attempt_number"]==1 and row["outcome"]=="completed"
        for key in ("evaluation_wall_ms","test_cpu_ms","test_wall_ms"):
            assert row[key]==status["result"][key]
        for key in ("accepted_at","first_started_at","terminal_at"):
            assert load.dt.datetime.fromisoformat(row[key])==load.dt.datetime.fromisoformat(status[key])
    for point in data["snapshots"]:
        queue = point["api"]["queue"]
        assert queue["owned"] <= cfg["worker_count"]*cfg["slots"]
        assert queue["owned"]+queue["expired"]+queue["queued"] <= cfg["capacity"]
        assert all(0 <= w["active"] <= w["slots"] == cfg["slots"] for w in point["workers"])
    if cfg["mode"] != "capacity":
        samples = data["snapshots"]
        start, end = samples[0]["workers"], samples[-1]["workers"]
        assert len(start) == len(end) == cfg["worker_count"]
        # Worker histograms include warmups. Compare deltas with just this batch.
        for name, field in [("evaluation_ms", "evaluation_wall_ms"),
                            ("test_cpu_ms", "test_cpu_ms"), ("test_wall_ms", "test_wall_ms")]:
            delta = sum(b["counts"][name]["sum_ms"] - a["counts"][name]["sum_ms"]
                        for a,b in zip(start,end))
            stored = sum(row[field] or 0 for row in data["attempts"])
            # evaluation_wall_ms is truncated to integer milliseconds per attempt.
            assert -.001 <= delta-stored < len(expected)+.001, (name,delta,stored)


def compare(stack, out, args):
    mixes = ["short","cpu"]
    if args.action=="pilot":
        for mix in mixes:
            stack.run(out,"pilot-"+mix,1,1,mix=mix,batch=3)
        return
    if args.action=="matrix":
        for i in range(3):
            for n, slots in MATRIX[i:]+MATRIX[:i]:
                with contextlib.ExitStack() as services:
                    for _ in range(n):
                        stack.worker(services,slots)
                    key=f"r{i+1}-{n}x{slots}"
                    for mix in mixes:
                        for kind, batch in [("warmup",args.warmup),("burst",args.batch)]:
                            stack.run(out,f"{kind}-{mix}-{key}",n,slots,mix=mix,batch=batch,
                                      deadline=args.deadline,seed=41+i)
                stack.reset_workers()
        return
    stack.run(out,"mixed",1,1,mix="mixed",batch=6)
    stack.run(out,"steady",1,1,mode="steady",rate=3.,duration=4.)


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("action",choices=["pilot","matrix","examples","capacity","faults"])
    parser.add_argument("--output",required=True,type=Path)
    parser.add_argument("--batch",type=int,default=16)
    parser.add_argument("--warmup",type=int,default=2)
    parser.add_argument("--deadline",type=float,default=120.)
    args=parser.parse_args()
    if not (1 <= args.warmup <= 1000 and 1 <= args.batch <= 1000):
        parser.error("warmup and batch must fit the 1000-job queue")
    if not __debug__:
        raise SystemExit("Run with assertions enabled")
    args.output.mkdir(parents=True)
    os.environ.update(TASKFORGE_DB_MAX_CONNECTIONS="5",TASKFORGE_DB_ACQUIRE_MS="3000",
                      TASKFORGE_LEASE_MS="15000", TASKFORGE_HEARTBEAT_MS="3000",
                      TASKFORGE_SCAN_MS="1000", TASKFORGE_ATTEMPT_MS="60000",
                      TASKFORGE_POLL_MS="100",TASKFORGE_DRAIN_MS="5000")
    os.environ.pop("TASKFORGE_DEMO_GATE", None)
    clean()
    with database() as sql, tempfile.TemporaryDirectory() as tmp, contextlib.ExitStack() as services:
        stack=Stack(tmp,sql,3 if args.action=="capacity" else 1000)
        metadata = dict(host=host_info(sql), plan={k:v for k,v in vars(args).items() if k!="output"}, config=stack.config["limits"])
        (args.output/"run.json").write_text(json.dumps(metadata,default=str,indent=2)+"\n")
        stack.start_api(services)
        if args.action=="capacity":
            stack.run(args.output,"capacity",1,1,mode="capacity",batch=12,duration=2.,
                      resume=lambda:stack.worker(services,1))
        elif args.action=="faults":
            from faults import demonstrate
            demonstrate(stack,services,args.output)
        else:
            if args.action!="matrix":
                stack.worker(services,1)
            compare(stack,args.output,args)
    clean()


if __name__=="__main__":
    main()
