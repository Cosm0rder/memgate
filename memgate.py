#!/usr/bin/env python3
"""memgate — Mac heavy-job memory admission control.

Single-file Python 3 standard-library-only tool for Mac Studio (64GB).
Manages only jobs launched via memgate itself.
"""

from __future__ import annotations

import argparse
import contextlib
import fcntl
import json
import math
import os
import re
import secrets
import signal
import subprocess
import sys
import time
from datetime import datetime
from pathlib import Path
from typing import Any, Dict, Iterator, List, Optional, Set, Tuple

SCRIPT_PATH = Path(__file__).resolve()
BASE_DIR = SCRIPT_PATH.parent
CONFIG_PATH = BASE_DIR / "config.json"
STATE_DIR = BASE_DIR / "state"
QUEUE_DIR = STATE_DIR / "queue"
RUNNING_DIR = STATE_DIR / "running"
DONE_DIR = STATE_DIR / "done"
LOCK_PATH = STATE_DIR / ".lock"
LOGS_DIR = BASE_DIR / "logs"
LEDGER_PATH = BASE_DIR / "ledger.jsonl"
ALERTS_LOG_PATH = BASE_DIR / "alerts.log"
_ALERT_HOOK = os.environ.get("MEMGATE_ALERT_HOOK", "").strip()
ALERT_HOOK_PATH = Path(_ALERT_HOOK) if _ALERT_HOOK else None

GIB = 1024 ** 3
ALERT_COOLDOWN_SEC = 600.0

_TOP_MEM_UNITS: Dict[str, int] = {
    "B": 1,
    "K": 1024,
    "M": 1024 ** 2,
    "G": 1024 ** 3,
    "T": 1024 ** 4,
    "P": 1024 ** 5,
    "E": 1024 ** 6,
}

_TOP_MEM_RE = re.compile(
    r"^\s*(\d+(?:\.\d+)?)\s*(?:([KMGTPE])(?:i?B)?|B)?[+-]?\s*$",
    re.IGNORECASE,
)

DEFAULT_CONFIG: Dict[str, float] = {
    "budget_gib": 50.0,
    "ceiling_gib": 60.0,
    "runaway_gib": 30.0,
    "est_blowout_factor": 2.0,
    "est_blowout_slack_gib": 4.0,
}

ENV_CONFIG_MAP: Dict[str, str] = {
    "budget_gib": "MEMGATE_BUDGET_GIB",
    "ceiling_gib": "MEMGATE_CEILING_GIB",
    "runaway_gib": "MEMGATE_RUNAWAY_GIB",
    "est_blowout_factor": "MEMGATE_EST_BLOWOUT_FACTOR",
    "est_blowout_slack_gib": "MEMGATE_EST_BLOWOUT_SLACK_GIB",
}


def now_epoch() -> float:
    return time.time()


def iso_timestamp(epoch: Optional[float] = None) -> str:
    dt = datetime.fromtimestamp(epoch if epoch is not None else now_epoch()).astimezone()
    return dt.isoformat(timespec="seconds")


def ensure_dirs() -> None:
    for d in (STATE_DIR, QUEUE_DIR, RUNNING_DIR, DONE_DIR, LOGS_DIR):
        d.mkdir(parents=True, exist_ok=True)


def atomic_write_text(path: Path, text: str) -> None:
    path.parent.mkdir(parents=True, exist_ok=True)
    tmp_path = path.parent / f".{path.name}.tmp.{os.getpid()}.{secrets.token_hex(4)}"
    try:
        with open(tmp_path, "w", encoding="utf-8") as fh:
            fh.write(text)
            fh.flush()
            os.fsync(fh.fileno())
        os.replace(tmp_path, path)
    except Exception:
        try:
            if tmp_path.exists():
                tmp_path.unlink()
        except OSError:
            pass
        raise


def atomic_write_json(path: Path, data: Dict[str, Any]) -> None:
    atomic_write_text(path, json.dumps(data, ensure_ascii=False, indent=2) + "\n")


def read_json(path: Path) -> Dict[str, Any]:
    with open(path, "r", encoding="utf-8") as fh:
        return json.load(fh)


@contextlib.contextmanager
def state_lock(exclusive: bool = True) -> Iterator[None]:
    ensure_dirs()
    fh = open(LOCK_PATH, "a+", encoding="utf-8")
    try:
        fcntl.flock(fh.fileno(), fcntl.LOCK_EX if exclusive else fcntl.LOCK_SH)
        yield
    finally:
        try:
            fcntl.flock(fh.fileno(), fcntl.LOCK_UN)
        finally:
            fh.close()


def load_config() -> Dict[str, float]:
    cfg: Dict[str, float] = dict(DEFAULT_CONFIG)
    if CONFIG_PATH.is_file():
        raw = read_json(CONFIG_PATH)
        for key in DEFAULT_CONFIG:
            if key in raw:
                cfg[key] = float(raw[key])
    for key, env_name in ENV_CONFIG_MAP.items():
        val = os.environ.get(env_name)
        if val is not None and val.strip() != "":
            try:
                parsed = float(val)
            except ValueError as exc:
                raise ValueError(f"Invalid float for {env_name}={val!r}") from exc
            if not math.isfinite(parsed):
                raise ValueError(f"Non-finite value for {env_name}={val!r}")
            cfg[key] = parsed
    return cfg


def measure_system_gib() -> float:
    vm_stat_bin = "/usr/bin/vm_stat" if Path("/usr/bin/vm_stat").exists() else "vm_stat"
    res = subprocess.run(
        [vm_stat_bin],
        check=True,
        stdout=subprocess.PIPE,
        stderr=subprocess.PIPE,
        text=True,
    )
    lines = res.stdout.splitlines()
    if not lines:
        raise RuntimeError("vm_stat produced empty output")

    page_size: Optional[int] = None
    header_match = re.search(r"page size of (\d+) bytes", lines[0])
    if header_match:
        page_size = int(header_match.group(1))
    else:
        for line in lines:
            m = re.search(r"page size of (\d+) bytes", line)
            if m:
                page_size = int(m.group(1))
                break
    if page_size is None:
        raise RuntimeError(f"Could not parse page size from vm_stat header: {lines[0]!r}")

    stats: Dict[str, int] = {}
    for line in lines[1:]:
        m = re.match(r"^([^:]+):\s+(\d+)\.?\s*$", line.strip())
        if m:
            stats[m.group(1).strip()] = int(m.group(2))

    required_keys = (
        "Pages active",
        "Pages wired down",
        "Pages occupied by compressor",
    )
    missing = [k for k in required_keys if k not in stats]
    if missing:
        raise RuntimeError(f"Missing vm_stat fields: {', '.join(missing)}")

    total_pages = (
        stats["Pages active"]
        + stats["Pages wired down"]
        + stats["Pages occupied by compressor"]
    )
    return (total_pages * page_size) / float(GIB)


def parse_top_mem_bytes(text: str) -> Optional[int]:
    """Parse macOS `top` MEM size string (e.g. 4007M, 512K, 1.2G, 0B) into bytes."""
    m = _TOP_MEM_RE.match(text)
    if not m:
        return None
    try:
        value = float(m.group(1))
    except ValueError:
        return None
    if not math.isfinite(value) or value < 0:
        return None
    unit = (m.group(2) or "B").upper()
    return int(round(value * _TOP_MEM_UNITS[unit]))


def take_top_mem_snapshot(timeout_sec: float = 10.0) -> Dict[int, int]:
    """Return pid -> phys_footprint bytes from `top -l 1 -n 5000 -stats pid,mem`."""
    top_bin = "/usr/bin/top" if Path("/usr/bin/top").exists() else "top"
    res = subprocess.run(
        [top_bin, "-l", "1", "-n", "5000", "-stats", "pid,mem"],
        check=True,
        stdout=subprocess.PIPE,
        stderr=subprocess.PIPE,
        text=True,
        timeout=timeout_sec,
    )
    mem_bytes: Dict[int, int] = {}
    in_table = False
    for line in res.stdout.splitlines():
        stripped = line.strip()
        if not stripped:
            continue
        parts = stripped.split()
        if not in_table:
            if len(parts) >= 2 and parts[0].upper() == "PID" and parts[1].upper() == "MEM":
                in_table = True
            continue
        if len(parts) < 2:
            continue
        pid_str = parts[0].rstrip("+-*")
        if not pid_str.isdigit():
            continue
        parsed = parse_top_mem_bytes(parts[1])
        if parsed is None:
            continue
        mem_bytes[int(pid_str)] = parsed
    if not in_table or not mem_bytes:
        raise RuntimeError("Failed to parse PID/MEM table from top output")
    return mem_bytes


def take_ps_snapshot() -> Tuple[Dict[int, List[int]], Dict[int, int]]:
    """Return (children_by_ppid, rss_kb_by_pid) from `ps -Ao pid,ppid,rss`."""
    ps_bin = "/bin/ps" if Path("/bin/ps").exists() else "ps"
    res = subprocess.run(
        [ps_bin, "-Ao", "pid,ppid,rss"],
        check=True,
        stdout=subprocess.PIPE,
        stderr=subprocess.PIPE,
        text=True,
    )
    children: Dict[int, List[int]] = {}
    rss_kb: Dict[int, int] = {}
    for line in res.stdout.splitlines()[1:]:
        parts = line.strip().split()
        if len(parts) < 3:
            continue
        try:
            pid = int(parts[0])
            ppid = int(parts[1])
            rss = int(parts[2])
        except ValueError:
            continue
        rss_kb[pid] = rss
        children.setdefault(ppid, []).append(pid)
    return children, rss_kb


def take_process_snapshot() -> Tuple[Dict[int, List[int]], Dict[int, int]]:
    """Return (children_by_ppid, mem_bytes_by_pid).

    Uses `ps -Ao pid,ppid,rss` for the process tree and `top -l 1 -n 5000 -stats pid,mem`
    (`phys_footprint`, including compressed pages) for per-process memory bytes.
    Falls back to `ps` RSS bytes if `top` fails or omits a PID.
    """
    children, rss_kb = take_ps_snapshot()
    try:
        top_mem_bytes = take_top_mem_snapshot()
    except Exception:
        top_mem_bytes = {}

    mem_bytes: Dict[int, int] = {
        pid: top_mem_bytes.get(pid, kb * 1024)
        for pid, kb in rss_kb.items()
    }
    for pid, b in top_mem_bytes.items():
        if pid not in mem_bytes:
            mem_bytes[pid] = b
    return children, mem_bytes


def tree_footprint_gib(
    root_pids: List[int],
    children: Dict[int, List[int]],
    mem_bytes: Dict[int, int],
) -> float:
    visited: Set[int] = set()
    stack: List[int] = []
    for pid in root_pids:
        if (pid in mem_bytes or pid in children) and pid not in visited:
            visited.add(pid)
            stack.append(pid)

    total_bytes = 0
    while stack:
        cur = stack.pop()
        total_bytes += mem_bytes.get(cur, 0)
        for child in children.get(cur, ()):
            if child not in visited:
                visited.add(child)
                stack.append(child)
    return total_bytes / float(GIB)


def job_root_pids(job: Dict[str, Any]) -> List[int]:
    pids: List[int] = []
    for key in ("wrapper_pid", "child_pid"):
        val = job.get(key)
        if isinstance(val, int) and val > 0 and val not in pids:
            pids.append(val)
    return pids


def list_jobs(directory: Path) -> List[Dict[str, Any]]:
    jobs: List[Dict[str, Any]] = []
    if not directory.is_dir():
        return jobs
    for entry in sorted(directory.iterdir()):
        if entry.suffix != ".json" or entry.name.startswith("."):
            continue
        try:
            jobs.append(read_json(entry))
        except (OSError, json.JSONDecodeError):
            continue
    jobs.sort(key=lambda j: (float(j.get("submitted_at", 0.0)), str(j.get("job_id", ""))))
    return jobs


def measure_tracked_gib(
    running_jobs: List[Dict[str, Any]],
    children: Dict[int, List[int]],
    mem_bytes: Dict[int, int],
) -> Tuple[float, Dict[str, float]]:
    per_job: Dict[str, float] = {}
    total = 0.0
    for job in running_jobs:
        jid = str(job["job_id"])
        footprint = tree_footprint_gib(job_root_pids(job), children, mem_bytes)
        per_job[jid] = footprint
        total += footprint
    return total, per_job


def pid_alive(pid: Optional[int]) -> bool:
    if not isinstance(pid, int) or pid <= 0:
        return False
    try:
        os.kill(pid, 0)
        return True
    except ProcessLookupError:
        return False
    except PermissionError:
        return True


def append_ledger(
    event: str,
    job: Dict[str, Any],
    tracked_gib: float,
    system_gib: float,
    extra: Optional[Dict[str, Any]] = None,
) -> None:
    now = now_epoch()
    record: Dict[str, Any] = {
        "ts": iso_timestamp(now),
        "epoch": round(now, 3),
        "event": event,
        "job_id": job.get("job_id"),
        "name": job.get("name"),
        "est_gib": job.get("est_gib"),
        "tracked_gib": round(tracked_gib, 4),
        "system_gib": round(system_gib, 4),
    }
    if extra:
        record.update(extra)
    LEDGER_PATH.parent.mkdir(parents=True, exist_ok=True)
    with open(LEDGER_PATH, "a", encoding="utf-8") as fh:
        fh.write(json.dumps(record, ensure_ascii=False) + "\n")
        fh.flush()


def generate_job_id(name: str, epoch: float) -> str:
    ts = datetime.fromtimestamp(epoch).astimezone().strftime("%Y%m%d-%H%M%S")
    us = int((epoch - int(epoch)) * 1_000_000) % 1_000_000
    slug = re.sub(r"[^A-Za-z0-9_-]+", "-", name).strip("-")[:20]
    if not slug:
        slug = "job"
    rand = secrets.token_hex(2)
    return f"{ts}-{us:06d}-{rand}-{slug}"


def format_duration(seconds: float) -> str:
    sec = max(0, int(seconds))
    hours, rem = divmod(sec, 3600)
    minutes, secs = divmod(rem, 60)
    if hours > 0:
        return f"{hours}h{minutes:02d}m{secs:02d}s"
    if minutes > 0:
        return f"{minutes}m{secs:02d}s"
    return f"{secs}s"


def can_admit(
    est_gib: float,
    tracked_gib: float,
    system_gib: float,
    cfg: Dict[str, float],
) -> bool:
    return (
        tracked_gib + est_gib <= cfg["budget_gib"]
        and system_gib + est_gib <= cfg["ceiling_gib"]
    )


def launch_job(
    job: Dict[str, Any],
    from_queue: bool,
    tracked_gib: float,
    system_gib: float,
) -> bool:
    """Move job to state/running and spawn `_run <job-id>` wrapper.

    Returns True if the wrapper process was spawned, False if launch failed.
    """
    job_id = str(job["job_id"])
    now = now_epoch()
    log_path = LOGS_DIR / f"{job_id}.log"
    running_json = RUNNING_DIR / f"{job_id}.json"
    queue_json = QUEUE_DIR / f"{job_id}.json"

    job["status"] = "running"
    job["started_at"] = now
    job["started_at_iso"] = iso_timestamp(now)
    job["log_path"] = str(log_path)
    job.setdefault("last_alerts", {})

    atomic_write_json(running_json, job)
    if from_queue and queue_json.exists():
        try:
            queue_json.unlink()
        except OSError:
            pass

    python_bin = sys.executable or "/usr/bin/python3"
    cwd = str(job.get("cwd") or str(BASE_DIR))
    try:
        log_fh = open(log_path, "ab")
    except OSError as exc:
        # Fallback: record failure as immediate exit
        _fail_launch(job, running_json, 127, str(exc), tracked_gib, system_gib)
        return False

    try:
        proc = subprocess.Popen(
            [python_bin, str(SCRIPT_PATH), "_run", job_id],
            stdin=subprocess.DEVNULL,
            stdout=log_fh,
            stderr=log_fh,
            cwd=cwd if os.path.isdir(cwd) else str(BASE_DIR),
            start_new_session=True,
            close_fds=True,
        )
    except OSError as exc:
        try:
            log_fh.write(f"[memgate] failed to spawn wrapper: {exc}\n".encode("utf-8", errors="replace"))
            log_fh.flush()
        finally:
            log_fh.close()
        _fail_launch(job, running_json, 127, str(exc), tracked_gib, system_gib)
        return False
    else:
        log_fh.close()

    job["wrapper_pid"] = proc.pid
    job["pgid"] = proc.pid
    atomic_write_json(running_json, job)

    append_ledger(
        "start",
        job,
        tracked_gib,
        system_gib,
        extra={"wrapper_pid": proc.pid, "pgid": proc.pid, "log_path": str(log_path)},
    )
    return True


def _fail_launch(
    job: Dict[str, Any],
    running_json: Path,
    exit_code: int,
    error_msg: str,
    tracked_gib: float,
    system_gib: float,
) -> None:
    job_id = str(job["job_id"])
    now = now_epoch()
    job["status"] = "done"
    job["exit_code"] = exit_code
    job["ended_at"] = now
    job["ended_at_iso"] = iso_timestamp(now)
    job["launch_error"] = error_msg
    done_json = DONE_DIR / f"{job_id}.json"
    atomic_write_json(done_json, job)
    if running_json.exists():
        try:
            running_json.unlink()
        except OSError:
            pass
    append_ledger(
        "exit",
        job,
        tracked_gib,
        system_gib,
        extra={"exit_code": exit_code, "launch_error": error_msg},
    )


def reap_finished_jobs(system_gib: float) -> int:
    """Move finished running jobs to state/done and record exit events."""
    running_jobs = list_jobs(RUNNING_DIR)
    if not running_jobs:
        return 0

    reaped: List[Tuple[Dict[str, Any], Optional[int], bool]] = []
    for job in running_jobs:
        job_id = str(job["job_id"])
        exit_file = RUNNING_DIR / f"{job_id}.exit"
        wrapper_pid = job.get("wrapper_pid")

        finished = False
        exit_code: Optional[int] = None
        wrapper_gone = False

        if exit_file.is_file():
            finished = True
            exit_code = _read_exit_code(exit_file)
        elif not pid_alive(wrapper_pid):
            # Re-check .exit in case wrapper wrote it right before exiting
            if exit_file.is_file():
                finished = True
                exit_code = _read_exit_code(exit_file)
            else:
                finished = True
                wrapper_gone = True
                exit_code = None

        if finished:
            now = now_epoch()
            job["exit_code"] = exit_code
            job["ended_at"] = now
            job["ended_at_iso"] = iso_timestamp(now)
            job["status"] = "cancelled" if job.get("cancel_requested") else "done"
            if wrapper_gone:
                job["wrapper_gone"] = True

            running_json = RUNNING_DIR / f"{job_id}.json"
            done_json = DONE_DIR / f"{job_id}.json"
            atomic_write_json(done_json, job)
            if running_json.exists():
                try:
                    running_json.unlink()
                except OSError:
                    pass
            if exit_file.exists():
                try:
                    exit_file.unlink()
                except OSError:
                    pass
            reaped.append((job, exit_code, wrapper_gone))

    if reaped:
        still_running = list_jobs(RUNNING_DIR)
        children, mem_bytes = take_process_snapshot()
        tracked_gib, _ = measure_tracked_gib(still_running, children, mem_bytes)
        for job, exit_code, wrapper_gone in reaped:
            extra: Dict[str, Any] = {"exit_code": exit_code}
            if wrapper_gone:
                extra["wrapper_gone"] = True
            append_ledger("exit", job, tracked_gib, system_gib, extra=extra)

    return len(reaped)


def _read_exit_code(exit_file: Path) -> Optional[int]:
    try:
        raw = exit_file.read_text(encoding="utf-8").strip()
        return int(raw)
    except (OSError, ValueError):
        return None


def drain_queue_fifo(
    cfg: Dict[str, float],
    tracked_gib: float,
    system_gib: float,
) -> Tuple[List[str], float, float]:
    """Admit queued jobs in strict FIFO order; stop at the first blocked job."""
    queued_jobs = list_jobs(QUEUE_DIR)
    admitted_ids: List[str] = []
    eff_tracked = tracked_gib
    eff_system = system_gib

    for job in queued_jobs:
        est_gib = float(job["est_gib"])
        if can_admit(est_gib, eff_tracked, eff_system, cfg):
            append_ledger("admit", job, eff_tracked, eff_system)
            launched = launch_job(job, from_queue=True, tracked_gib=eff_tracked, system_gib=eff_system)
            admitted_ids.append(str(job["job_id"]))
            if launched:
                eff_tracked += est_gib
                eff_system += est_gib
        else:
            break

    return admitted_ids, eff_tracked, eff_system


def send_alert_best_effort(
    job: Dict[str, Any],
    alert_type: str,
    rss_gib: float,
    threshold_gib: float,
    tracked_gib: float,
    system_gib: float,
) -> None:
    """Rate-limited alert dispatch: alerts.log, ledger.jsonl, and the optional alert hook."""
    now = now_epoch()
    last_alerts = job.setdefault("last_alerts", {})
    prev_ts = last_alerts.get(alert_type)
    if isinstance(prev_ts, (int, float)) and (now - float(prev_ts)) < ALERT_COOLDOWN_SEC:
        return

    last_alerts[alert_type] = now
    running_json = RUNNING_DIR / f"{job['job_id']}.json"
    try:
        if running_json.exists():
            atomic_write_json(running_json, job)
    except Exception:
        pass

    ts = iso_timestamp(now)
    msg = (
        f"[{alert_type}] job={job['job_id']} name={job['name']} "
        f"rss={rss_gib:.2f}GiB > threshold={threshold_gib:.2f}GiB "
        f"(est={float(job['est_gib']):.2f}GiB, tracked={tracked_gib:.2f}GiB, system={system_gib:.2f}GiB)"
    )

    # 1. alerts.log
    try:
        ALERTS_LOG_PATH.parent.mkdir(parents=True, exist_ok=True)
        with open(ALERTS_LOG_PATH, "a", encoding="utf-8") as fh:
            fh.write(f"{ts} {msg}\n")
            fh.flush()
    except Exception:
        pass

    # 2. ledger.jsonl
    try:
        append_ledger(
            "alert",
            job,
            tracked_gib,
            system_gib,
            extra={
                "alert_type": alert_type,
                "rss_gib": round(rss_gib, 4),
                "threshold_gib": round(threshold_gib, 4),
                "message": msg,
            },
        )
    except Exception:
        pass

    # 3. Optional alert hook:  system NOTE memgate "<content>"
    try:
        if ALERT_HOOK_PATH is not None and ALERT_HOOK_PATH.is_file():
            if os.access(ALERT_HOOK_PATH, os.X_OK):
                cmd = [str(ALERT_HOOK_PATH), "system", "NOTE", "memgate", msg]
            else:
                cmd = ["/bin/sh", str(ALERT_HOOK_PATH), "system", "NOTE", "memgate", msg]
            subprocess.run(
                cmd,
                stdin=subprocess.DEVNULL,
                stdout=subprocess.DEVNULL,
                stderr=subprocess.DEVNULL,
                timeout=10,
                check=False,
            )
    except Exception:
        pass


def check_running_alerts(cfg: Dict[str, float]) -> None:
    running_jobs = list_jobs(RUNNING_DIR)
    if not running_jobs:
        return
    try:
        system_gib = measure_system_gib()
        children, mem_bytes = take_process_snapshot()
        tracked_gib, per_job_rss = measure_tracked_gib(running_jobs, children, mem_bytes)
    except Exception:
        return

    runaway_gib = cfg["runaway_gib"]
    factor = cfg["est_blowout_factor"]
    slack = cfg["est_blowout_slack_gib"]

    for job in running_jobs:
        jid = str(job["job_id"])
        rss_gib = per_job_rss.get(jid, 0.0)
        est_gib = float(job["est_gib"])

        if rss_gib > runaway_gib:
            send_alert_best_effort(
                job=job,
                alert_type="runaway",
                rss_gib=rss_gib,
                threshold_gib=runaway_gib,
                tracked_gib=tracked_gib,
                system_gib=system_gib,
            )

        blowout_threshold = est_gib * factor + slack
        if rss_gib > blowout_threshold:
            send_alert_best_effort(
                job=job,
                alert_type="est_blowout",
                rss_gib=rss_gib,
                threshold_gib=blowout_threshold,
                tracked_gib=tracked_gib,
                system_gib=system_gib,
            )


def cmd_submit(args: argparse.Namespace) -> int:
    cfg = load_config()
    est_gib = float(args.est_gib)
    if not math.isfinite(est_gib) or est_gib < 0:
        print("Error: --est-gib must be a non-negative finite number.", file=sys.stderr)
        return 2

    cmd = list(args.command)
    if cmd and cmd[0] == "--":
        cmd = cmd[1:]
    if not cmd:
        print("Error: command is required after `--`.", file=sys.stderr)
        return 2

    cwd = os.path.abspath(args.cwd) if args.cwd else os.getcwd()
    if not os.path.isdir(cwd):
        print(f"Error: working directory does not exist: {cwd}", file=sys.stderr)
        return 2

    env_bypass = os.environ.get("MEMGATE_BYPASS", "").strip() == "1"
    force = bool(args.force)
    bypass = force or env_bypass

    if est_gib > cfg["budget_gib"] and not bypass:
        print(
            f"Error: est-gib ({est_gib:.2f} GiB) exceeds budget_gib ({cfg['budget_gib']:.2f} GiB). "
            f"Use --force or MEMGATE_BYPASS=1 to bypass.",
            file=sys.stderr,
        )
        return 1

    with state_lock(exclusive=True):
        system_gib = measure_system_gib()
        reap_finished_jobs(system_gib)

        running_jobs = list_jobs(RUNNING_DIR)
        children, mem_bytes = take_process_snapshot()
        tracked_gib, _ = measure_tracked_gib(running_jobs, children, mem_bytes)

        now = now_epoch()
        job_id = generate_job_id(args.name, now)
        job: Dict[str, Any] = {
            "job_id": job_id,
            "name": args.name,
            "est_gib": est_gib,
            "cmd": cmd,
            "cwd": cwd,
            "submitted_at": now,
            "submitted_at_iso": iso_timestamp(now),
            "bypass": bypass,
            "force": force,
            "status": "queued",
            "log_path": str(LOGS_DIR / f"{job_id}.log"),
            "wrapper_pid": None,
            "pgid": None,
            "started_at": None,
            "started_at_iso": None,
            "ended_at": None,
            "ended_at_iso": None,
            "exit_code": None,
            "last_alerts": {},
        }

        append_ledger(
            "submit",
            job,
            tracked_gib,
            system_gib,
            extra={"cmd": cmd, "cwd": cwd, "bypass": bypass},
        )

        if bypass:
            reason = "force" if force else "MEMGATE_BYPASS"
            if force and env_bypass:
                reason = "force+MEMGATE_BYPASS"
            job["bypass_reason"] = reason
            append_ledger(
                "bypass",
                job,
                tracked_gib,
                system_gib,
                extra={"reason": reason},
            )
            launch_job(job, from_queue=False, tracked_gib=tracked_gib, system_gib=system_gib)
            print(f"{job_id} ADMITTED")
            return 0

        # Place in queue first, then run strict FIFO drain so an existing
        # head-of-queue job is never starved, while an empty queue admits immediately.
        queue_json = QUEUE_DIR / f"{job_id}.json"
        atomic_write_json(queue_json, job)

        admitted_ids, eff_tracked, eff_system = drain_queue_fifo(cfg, tracked_gib, system_gib)
        if job_id in admitted_ids:
            print(f"{job_id} ADMITTED")
        else:
            append_ledger("queue", job, eff_tracked, eff_system)
            print(f"{job_id} QUEUED")
        return 0


def cmd_tick(_args: argparse.Namespace) -> int:
    cfg = load_config()
    with state_lock(exclusive=True):
        # 1. Reap finished jobs
        system_gib = measure_system_gib()
        reap_finished_jobs(system_gib)

        # 2. Strict FIFO admission from queue
        running_jobs = list_jobs(RUNNING_DIR)
        children, mem_bytes = take_process_snapshot()
        tracked_gib, _ = measure_tracked_gib(running_jobs, children, mem_bytes)
        drain_queue_fifo(cfg, tracked_gib, system_gib)

        # 3. Check running jobs for runaway / est blowout alerts
        check_running_alerts(cfg)
    return 0


def cmd_status(args: argparse.Namespace) -> int:
    cfg = load_config()
    with state_lock(exclusive=False):
        system_gib = measure_system_gib()
        running_jobs = list_jobs(RUNNING_DIR)
        queued_jobs = list_jobs(QUEUE_DIR)
        children, mem_bytes = take_process_snapshot()
        tracked_gib, per_job_rss = measure_tracked_gib(running_jobs, children, mem_bytes)

    now = now_epoch()
    if getattr(args, "json", False):
        payload = {
            "ts": iso_timestamp(now),
            "system_gib": round(system_gib, 4),
            "ceiling_gib": cfg["ceiling_gib"],
            "tracked_gib": round(tracked_gib, 4),
            "budget_gib": cfg["budget_gib"],
            "running": [
                {
                    "job_id": j["job_id"],
                    "name": j["name"],
                    "est_gib": j["est_gib"],
                    "rss_gib": round(per_job_rss.get(str(j["job_id"]), 0.0), 4),
                    "elapsed_sec": round(max(0.0, now - float(j.get("started_at") or now)), 1),
                    "wrapper_pid": j.get("wrapper_pid"),
                    "pgid": j.get("pgid"),
                    "bypass": bool(j.get("bypass")),
                }
                for j in running_jobs
            ],
            "queued": [
                {
                    "job_id": j["job_id"],
                    "name": j["name"],
                    "est_gib": j["est_gib"],
                    "wait_sec": round(max(0.0, now - float(j.get("submitted_at") or now)), 1),
                    "cmd": j.get("cmd"),
                }
                for j in queued_jobs
            ],
        }
        print(json.dumps(payload, ensure_ascii=False, indent=2))
        return 0

    print(
        f"Memory: system_gib={system_gib:.2f}/{cfg['ceiling_gib']:.2f} GiB  "
        f"tracked_gib={tracked_gib:.2f}/{cfg['budget_gib']:.2f} GiB"
    )
    print("")
    print(f"Running ({len(running_jobs)}):")
    if not running_jobs:
        print("  (none)")
    else:
        for job in running_jobs:
            jid = str(job["job_id"])
            rss = per_job_rss.get(jid, 0.0)
            elapsed = format_duration(now - float(job.get("started_at") or now))
            flags = " [bypass]" if job.get("bypass") else ""
            if job.get("cancel_requested"):
                flags += " [cancelling]"
            print(
                f"  {jid}  name={job['name']}  est={float(job['est_gib']):.2f}GiB  "
                f"rss={rss:.2f}GiB  elapsed={elapsed}  pid={job.get('wrapper_pid')}{flags}"
            )

    print("")
    print(f"Queued ({len(queued_jobs)}):")
    if not queued_jobs:
        print("  (none)")
    else:
        for idx, job in enumerate(queued_jobs, start=1):
            jid = str(job["job_id"])
            wait = format_duration(now - float(job.get("submitted_at") or now))
            print(
                f"  {idx}. {jid}  name={job['name']}  est={float(job['est_gib']):.2f}GiB  "
                f"wait={wait}"
            )
    return 0


def cmd_cancel(args: argparse.Namespace) -> int:
    job_id = str(args.job_id)
    with state_lock(exclusive=True):
        system_gib = measure_system_gib()
        reap_finished_jobs(system_gib)
        running_jobs = list_jobs(RUNNING_DIR)
        children, mem_bytes = take_process_snapshot()
        tracked_gib, _ = measure_tracked_gib(running_jobs, children, mem_bytes)

        queue_json = QUEUE_DIR / f"{job_id}.json"
        if queue_json.is_file():
            job = read_json(queue_json)
            now = now_epoch()
            job["status"] = "cancelled"
            job["ended_at"] = now
            job["ended_at_iso"] = iso_timestamp(now)
            atomic_write_json(DONE_DIR / f"{job_id}.json", job)
            queue_json.unlink()
            append_ledger(
                "cancel",
                job,
                tracked_gib,
                system_gib,
                extra={"previous_state": "queued"},
            )
            print(f"{job_id} CANCELLED (removed from queue)")
            return 0

        running_json = RUNNING_DIR / f"{job_id}.json"
        if running_json.is_file():
            job = read_json(running_json)
            pgid = job.get("pgid") or job.get("wrapper_pid")
            signaled = False
            if isinstance(pgid, int) and pgid > 1 and pgid != os.getpgrp():
                try:
                    os.killpg(pgid, signal.SIGTERM)
                    signaled = True
                except (ProcessLookupError, PermissionError):
                    signaled = False
            job["cancel_requested"] = True
            job["cancelled_at"] = now_epoch()
            job["cancelled_at_iso"] = iso_timestamp(job["cancelled_at"])
            atomic_write_json(running_json, job)
            append_ledger(
                "cancel",
                job,
                tracked_gib,
                system_gib,
                extra={
                    "previous_state": "running",
                    "pgid": pgid,
                    "signal": "SIGTERM",
                    "signaled": signaled,
                },
            )
            if signaled:
                print(f"{job_id} CANCELLED (sent SIGTERM to pgid {pgid})")
            else:
                print(f"{job_id} CANCELLED (process group already exited)")
            return 0

        done_json = DONE_DIR / f"{job_id}.json"
        if done_json.is_file():
            print(f"Error: job {job_id} has already finished.", file=sys.stderr)
            return 1

        print(f"Error: job not found: {job_id}", file=sys.stderr)
        return 1


def cmd_config(_args: argparse.Namespace) -> int:
    cfg = load_config()
    print(json.dumps(cfg, ensure_ascii=False, indent=2))
    return 0


def cmd_internal_run(args: argparse.Namespace) -> int:
    """Internal wrapper: runs actual command and writes exit code to state/running/<job-id>.exit."""
    job_id = str(args.job_id)
    running_json = RUNNING_DIR / f"{job_id}.json"
    exit_file = RUNNING_DIR / f"{job_id}.exit"

    try:
        job = read_json(running_json)
    except Exception as exc:
        sys.stderr.write(f"[memgate _run] failed to read {running_json}: {exc}\n")
        sys.stderr.flush()
        _write_exit_code_safe(exit_file, 127)
        return 127

    cmd = job.get("cmd")
    cwd = job.get("cwd") or str(BASE_DIR)
    log_path = Path(job.get("log_path") or (LOGS_DIR / f"{job_id}.log"))

    if not isinstance(cmd, list) or not cmd:
        sys.stderr.write(f"[memgate _run] invalid command in {running_json}\n")
        sys.stderr.flush()
        _write_exit_code_safe(exit_file, 127)
        return 127

    child_box: List[Optional[subprocess.Popen]] = [None]
    terminated: List[bool] = [False]

    def _on_sigterm(_signum: int, _frame: Any) -> None:
        terminated[0] = True
        proc = child_box[0]
        if proc is not None and proc.poll() is None:
            try:
                proc.terminate()
            except OSError:
                pass

    signal.signal(signal.SIGTERM, _on_sigterm)

    rc = 127
    log_fh = None
    try:
        if terminated[0]:
            rc = -int(signal.SIGTERM)
        else:
            log_path.parent.mkdir(parents=True, exist_ok=True)
            log_fh = open(log_path, "ab")
            proc = subprocess.Popen(
                [str(c) for c in cmd],
                cwd=str(cwd),
                stdin=subprocess.DEVNULL,
                stdout=log_fh,
                stderr=log_fh,
                close_fds=True,
            )
            child_box[0] = proc
            if terminated[0] and proc.poll() is None:
                try:
                    proc.terminate()
                except OSError:
                    pass
            while True:
                try:
                    rc = proc.wait()
                    break
                except InterruptedError:
                    continue
    except OSError as exc:
        msg = f"[memgate _run] failed to execute {cmd!r}: {exc}\n"
        if log_fh is not None:
            try:
                log_fh.write(msg.encode("utf-8", errors="replace"))
                log_fh.flush()
            except OSError:
                pass
        else:
            sys.stderr.write(msg)
            sys.stderr.flush()
        rc = 127
    finally:
        if log_fh is not None:
            try:
                log_fh.close()
            except OSError:
                pass
        _write_exit_code_safe(exit_file, rc)

    return rc if rc >= 0 else 128 + abs(rc)


def _write_exit_code_safe(exit_file: Path, rc: int) -> None:
    try:
        if exit_file.parent.is_dir():
            atomic_write_text(exit_file, f"{rc}\n")
    except Exception:
        pass


def build_parser() -> argparse.ArgumentParser:
    parser = argparse.ArgumentParser(
        prog="memgate.py",
        description="Mac heavy-job memory admission control",
    )
    sub = parser.add_subparsers(dest="subcommand", required=True)

    p_submit = sub.add_parser("submit", help="Submit a job for admission control")
    p_submit.add_argument("--name", required=True, help="Human-readable job name")
    p_submit.add_argument(
        "--est-gib",
        required=True,
        type=float,
        dest="est_gib",
        help="Estimated memory footprint in GiB",
    )
    p_submit.add_argument("--cwd", default=None, help="Working directory for the command")
    p_submit.add_argument(
        "--force",
        action="store_true",
        help="Bypass admission gate (still recorded in state and ledger)",
    )
    p_submit.add_argument(
        "command",
        nargs=argparse.REMAINDER,
        help="Command to execute (pass after `--`)",
    )
    p_submit.set_defaults(func=cmd_submit)

    p_tick = sub.add_parser("tick", help="Reap finished jobs, drain queue FIFO, and check alerts")
    p_tick.set_defaults(func=cmd_tick)

    p_status = sub.add_parser("status", help="Show memory usage, running jobs, and queued jobs")
    p_status.add_argument("--json", action="store_true", help="Output status as JSON")
    p_status.set_defaults(func=cmd_status)

    p_cancel = sub.add_parser("cancel", help="Cancel a queued or running job")
    p_cancel.add_argument("job_id", help="Job ID to cancel")
    p_cancel.set_defaults(func=cmd_cancel)

    p_config = sub.add_parser("config", help="Show effective configuration values")
    p_config.set_defaults(func=cmd_config)

    p_run = sub.add_parser("_run", help=argparse.SUPPRESS)
    p_run.add_argument("job_id")
    p_run.set_defaults(func=cmd_internal_run)

    return parser


def main(argv: Optional[List[str]] = None) -> int:
    ensure_dirs()
    parser = build_parser()
    args = parser.parse_args(argv)
    return int(args.func(args))


if __name__ == "__main__":
    sys.exit(main())
