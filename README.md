# memgate

Memory admission control for heavy jobs on a shared Mac.

`memgate` keeps the combined memory footprint of managed jobs inside a budget
you set. Jobs declare an estimated footprint up front; a periodic `tick`
(recommended: launchd every 30 s) reaps finished jobs, drains the queue FIFO,
and raises alerts when a single process balloons far beyond its estimate.

Pure Python 3 standard library. A Rust port is in progress in `rust/`.

## How it works

A job is admitted only when **both** gates pass:

1. Sum of running managed jobs' measured footprints + the new job's estimate
   stays within `budget_gib`.
2. Whole-system memory use (excluding file cache) + the estimate stays within
   `ceiling_gib`.

Jobs that do not fit wait in a FIFO queue. `tick` promotes them as room frees
up. A job whose real footprint exceeds its estimate by more than
`est_blowout_factor` (plus `est_blowout_slack_gib`) or passes `runaway_gib`
triggers an alert (alerts are warnings only — memgate never kills a job).

## Usage

```sh
# submit a job (runs immediately if it fits, otherwise queued)
python3 memgate.py submit --name train --est-gib 12 -- python train.py

# show system usage, running and queued jobs
python3 memgate.py status

# periodic maintenance (run from launchd/cron every 30 s)
python3 memgate.py tick

# cancel a queued or running job
python3 memgate.py cancel --name train

# bypass the gate (still recorded)
python3 memgate.py submit --name hotfix --est-gib 4 --force -- ./fix.sh
# or: MEMGATE_BYPASS=1 python3 memgate.py submit ...
```

## Configuration

`config.json` next to the script:

```json
{
  "budget_gib": 50,
  "ceiling_gib": 60,
  "runaway_gib": 30,
  "est_blowout_factor": 2.0,
  "est_blowout_slack_gib": 4
}
```

Optional alert hook: set `MEMGATE_ALERT_HOOK` to an executable script path.
On an alert it is called as:

```sh
$MEMGATE_ALERT_HOOK system NOTE memgate "<message>"
```

## launchd

See `com.example.memgate.plist` for a template LaunchAgent that runs
`tick` every 30 seconds.

## State

Runtime state lives next to the script and is **not** part of the source
distribution: `state/` (queue/running/done + lock), `ledger.jsonl`
(append-only job ledger), `alerts.log`, `logs/`.

## Tests

`tests/hog.py` and `tests/hog_active.py` are small memory hogs used to
exercise admission, queueing, and runaway alerts.

## License

MIT — see [LICENSE](LICENSE).
