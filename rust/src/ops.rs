use crate::config::{ALERT_COOLDOWN_SEC, Config, Paths};
use crate::state::{
    Job, StateLock, append_ledger, atomic_write_json, atomic_write_text, format_duration,
    generate_job_id, iso_timestamp, job_bool, job_f64, job_i32, job_root_pids, job_str, list_jobs,
    now_epoch, read_json, round_dp,
};
use crate::sysmem::{ProcessSnapshot, measure_system_gib, pid_alive};
use serde_json::{Map, Value};
use std::collections::HashMap;
use std::env;
use std::fs::{self, OpenOptions};
use std::io::Write;
use std::os::unix::fs::PermissionsExt;
use std::os::unix::process::{CommandExt, ExitStatusExt};
use std::path::{Component, Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicBool, AtomicI32, Ordering};
use std::thread;
use std::time::{Duration, Instant};

pub fn can_admit(est_gib: f64, tracked_gib: f64, system_gib: f64, cfg: &Config) -> bool {
    tracked_gib + est_gib <= cfg.budget_gib && system_gib + est_gib <= cfg.ceiling_gib
}

fn measure_tracked_gib(running_jobs: &[Job]) -> Result<(f64, HashMap<String, f64>), String> {
    if running_jobs.is_empty() {
        return Ok((0.0, HashMap::new()));
    }
    let mut snap = ProcessSnapshot::take().unwrap_or_else(|_| ProcessSnapshot::empty());
    let mut per_job = HashMap::with_capacity(running_jobs.len());
    let mut total = 0.0;
    for job in running_jobs {
        let jid = job_str(job, "job_id").unwrap_or("").to_string();
        let footprint = snap.tree_footprint_gib(&job_root_pids(job));
        per_job.insert(jid, footprint);
        total += footprint;
    }
    Ok((total, per_job))
}

fn read_exit_code(exit_file: &Path) -> Option<i32> {
    fs::read_to_string(exit_file).ok()?.trim().parse::<i32>().ok()
}

fn fail_launch(
    paths: &Paths,
    job: &mut Job,
    running_json: &Path,
    exit_code: i32,
    error_msg: &str,
    tracked_gib: f64,
    system_gib: f64,
) {
    let job_id = job_str(job, "job_id").unwrap_or("").to_string();
    let now = now_epoch();
    job.insert("status".to_string(), Value::String("done".to_string()));
    job.insert("exit_code".to_string(), Value::from(exit_code));
    job.insert("ended_at".to_string(), Value::from(now));
    job.insert("ended_at_iso".to_string(), Value::String(iso_timestamp(now)));
    job.insert(
        "launch_error".to_string(),
        Value::String(error_msg.to_string()),
    );
    let done_json = paths.done_dir.join(format!("{job_id}.json"));
    let _ = atomic_write_json(&done_json, job);
    if running_json.exists() {
        let _ = fs::remove_file(running_json);
    }
    let mut extra = Map::new();
    extra.insert("exit_code".to_string(), Value::from(exit_code));
    extra.insert(
        "launch_error".to_string(),
        Value::String(error_msg.to_string()),
    );
    let _ = append_ledger(paths, "exit", job, tracked_gib, system_gib, Some(extra));
}

fn launch_job(
    paths: &Paths,
    job: &mut Job,
    from_queue: bool,
    tracked_gib: f64,
    system_gib: f64,
) -> Result<bool, String> {
    let job_id = job_str(job, "job_id").unwrap_or("").to_string();
    let now = now_epoch();
    let log_path = paths.logs_dir.join(format!("{job_id}.log"));
    let running_json = paths.running_dir.join(format!("{job_id}.json"));
    let queue_json = paths.queue_dir.join(format!("{job_id}.json"));

    job.insert("status".to_string(), Value::String("running".to_string()));
    job.insert("started_at".to_string(), Value::from(now));
    job.insert(
        "started_at_iso".to_string(),
        Value::String(iso_timestamp(now)),
    );
    job.insert(
        "log_path".to_string(),
        Value::String(log_path.to_string_lossy().into_owned()),
    );
    job.entry("last_alerts".to_string())
        .or_insert_with(|| Value::Object(Map::new()));

    atomic_write_json(&running_json, job)?;
    if from_queue && queue_json.exists() {
        let _ = fs::remove_file(&queue_json);
    }

    let cwd_str = job_str(job, "cwd")
        .map(PathBuf::from)
        .filter(|p| p.is_dir())
        .unwrap_or_else(|| paths.base_dir.clone());

    let mut log_fh = match OpenOptions::new().create(true).append(true).open(&log_path) {
        Ok(fh) => fh,
        Err(e) => {
            fail_launch(
                paths,
                job,
                &running_json,
                127,
                &e.to_string(),
                tracked_gib,
                system_gib,
            );
            return Ok(false);
        }
    };

    let stdout_fh = match log_fh.try_clone() {
        Ok(f) => f,
        Err(e) => {
            fail_launch(
                paths,
                job,
                &running_json,
                127,
                &e.to_string(),
                tracked_gib,
                system_gib,
            );
            return Ok(false);
        }
    };
    let stderr_fh = match log_fh.try_clone() {
        Ok(f) => f,
        Err(e) => {
            fail_launch(
                paths,
                job,
                &running_json,
                127,
                &e.to_string(),
                tracked_gib,
                system_gib,
            );
            return Ok(false);
        }
    };

    let mut cmd = Command::new(&paths.exe_path);
    cmd.args(["_run", &job_id])
        .stdin(Stdio::null())
        .stdout(Stdio::from(stdout_fh))
        .stderr(Stdio::from(stderr_fh))
        .current_dir(&cwd_str);

    // Equivalent to subprocess.Popen(..., start_new_session=True)
    unsafe {
        cmd.pre_exec(|| {
            if libc::setsid() == -1 {
                return Err(std::io::Error::last_os_error());
            }
            Ok(())
        });
    }

    let child = match cmd.spawn() {
        Ok(c) => c,
        Err(e) => {
            let _ = writeln!(log_fh, "[memgate] failed to spawn wrapper: {e}");
            let _ = log_fh.flush();
            drop(log_fh);
            fail_launch(
                paths,
                job,
                &running_json,
                127,
                &e.to_string(),
                tracked_gib,
                system_gib,
            );
            return Ok(false);
        }
    };
    drop(log_fh);

    let pid = child.id() as i64;
    drop(child);

    job.insert("wrapper_pid".to_string(), Value::from(pid));
    job.insert("pgid".to_string(), Value::from(pid));
    atomic_write_json(&running_json, job)?;

    let mut extra = Map::new();
    extra.insert("wrapper_pid".to_string(), Value::from(pid));
    extra.insert("pgid".to_string(), Value::from(pid));
    extra.insert(
        "log_path".to_string(),
        Value::String(log_path.to_string_lossy().into_owned()),
    );
    append_ledger(paths, "start", job, tracked_gib, system_gib, Some(extra))?;
    Ok(true)
}

pub fn reap_finished_jobs(paths: &Paths, system_gib: f64) -> Result<usize, String> {
    let running_jobs = list_jobs(&paths.running_dir);
    if running_jobs.is_empty() {
        return Ok(0);
    }

    let mut reaped: Vec<(Job, Option<i32>, bool)> = Vec::new();
    for mut job in running_jobs {
        let job_id = job_str(&job, "job_id").unwrap_or("").to_string();
        let exit_file = paths.running_dir.join(format!("{job_id}.exit"));
        let wrapper_pid = job_i32(&job, "wrapper_pid");

        let mut finished = false;
        let mut exit_code: Option<i32> = None;
        let mut wrapper_gone = false;

        if exit_file.is_file() {
            finished = true;
            exit_code = read_exit_code(&exit_file);
        } else if !pid_alive(wrapper_pid) {
            if exit_file.is_file() {
                finished = true;
                exit_code = read_exit_code(&exit_file);
            } else {
                finished = true;
                wrapper_gone = true;
                exit_code = None;
            }
        }

        if finished {
            let now = now_epoch();
            job.insert(
                "exit_code".to_string(),
                exit_code.map(Value::from).unwrap_or(Value::Null),
            );
            job.insert("ended_at".to_string(), Value::from(now));
            job.insert("ended_at_iso".to_string(), Value::String(iso_timestamp(now)));
            let status = if job_bool(&job, "cancel_requested") {
                "cancelled"
            } else {
                "done"
            };
            job.insert("status".to_string(), Value::String(status.to_string()));
            if wrapper_gone {
                job.insert("wrapper_gone".to_string(), Value::Bool(true));
            }

            let running_json = paths.running_dir.join(format!("{job_id}.json"));
            let done_json = paths.done_dir.join(format!("{job_id}.json"));
            atomic_write_json(&done_json, &job)?;
            if running_json.exists() {
                let _ = fs::remove_file(&running_json);
            }
            if exit_file.exists() {
                let _ = fs::remove_file(&exit_file);
            }
            reaped.push((job, exit_code, wrapper_gone));
        }
    }

    if !reaped.is_empty() {
        let still_running = list_jobs(&paths.running_dir);
        let (tracked_gib, _) = measure_tracked_gib(&still_running)?;
        for (job, exit_code, wrapper_gone) in &reaped {
            let mut extra = Map::new();
            extra.insert(
                "exit_code".to_string(),
                exit_code.map(Value::from).unwrap_or(Value::Null),
            );
            if *wrapper_gone {
                extra.insert("wrapper_gone".to_string(), Value::Bool(true));
            }
            append_ledger(paths, "exit", job, tracked_gib, system_gib, Some(extra))?;
        }
    }

    Ok(reaped.len())
}

fn drain_queue_fifo(
    paths: &Paths,
    cfg: &Config,
    tracked_gib: f64,
    system_gib: f64,
) -> Result<(Vec<String>, f64, f64), String> {
    let queued_jobs = list_jobs(&paths.queue_dir);
    let mut admitted_ids = Vec::new();
    let mut eff_tracked = tracked_gib;
    let mut eff_system = system_gib;

    for mut job in queued_jobs {
        let est_gib = job_f64(&job, "est_gib").unwrap_or(0.0);
        if can_admit(est_gib, eff_tracked, eff_system, cfg) {
            append_ledger(paths, "admit", &job, eff_tracked, eff_system, None)?;
            let launched = launch_job(paths, &mut job, true, eff_tracked, eff_system)?;
            let jid = job_str(&job, "job_id").unwrap_or("").to_string();
            admitted_ids.push(jid);
            if launched {
                eff_tracked += est_gib;
                eff_system += est_gib;
            }
        } else {
            break;
        }
    }

    Ok((admitted_ids, eff_tracked, eff_system))
}

fn run_with_timeout(mut cmd: Command, timeout: Duration) {
    let Ok(mut child) = cmd
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
    else {
        return;
    };
    let start = Instant::now();
    loop {
        match child.try_wait() {
            Ok(Some(_)) | Err(_) => return,
            Ok(None) => {
                if start.elapsed() >= timeout {
                    let _ = child.kill();
                    let _ = child.wait();
                    return;
                }
                thread::sleep(Duration::from_millis(50));
            }
        }
    }
}

fn send_alert_best_effort(
    paths: &Paths,
    job: &mut Job,
    alert_type: &str,
    rss_gib: f64,
    threshold_gib: f64,
    tracked_gib: f64,
    system_gib: f64,
) {
    let now = now_epoch();
    let prev_ts = job
        .get("last_alerts")
        .and_then(Value::as_object)
        .and_then(|m| m.get(alert_type))
        .and_then(Value::as_f64);
    if let Some(prev) = prev_ts
        && (now - prev) < ALERT_COOLDOWN_SEC
    {
        return;
    }

    let last_alerts = job
        .entry("last_alerts".to_string())
        .or_insert_with(|| Value::Object(Map::new()));
    if !last_alerts.is_object() {
        *last_alerts = Value::Object(Map::new());
    }
    if let Some(map) = last_alerts.as_object_mut() {
        map.insert(alert_type.to_string(), Value::from(now));
    }

    let job_id = job_str(job, "job_id").unwrap_or("").to_string();
    let name = job_str(job, "name").unwrap_or("").to_string();
    let est_gib = job_f64(job, "est_gib").unwrap_or(0.0);

    let running_json = paths.running_dir.join(format!("{job_id}.json"));
    if running_json.exists() {
        let _ = atomic_write_json(&running_json, job);
    }

    let ts = iso_timestamp(now);
    let msg = format!(
        "[{alert_type}] job={job_id} name={name} rss={rss_gib:.2}GiB > threshold={threshold_gib:.2}GiB (est={est_gib:.2}GiB, tracked={tracked_gib:.2}GiB, system={system_gib:.2}GiB)"
    );

    // 1. alerts.log
    if let Some(parent) = paths.alerts_log_path.parent() {
        let _ = fs::create_dir_all(parent);
    }
    if let Ok(mut fh) = OpenOptions::new()
        .create(true)
        .append(true)
        .open(&paths.alerts_log_path)
    {
        let _ = writeln!(fh, "{ts} {msg}");
        let _ = fh.flush();
    }

    // 2. ledger.jsonl
    let mut extra = Map::new();
    extra.insert("alert_type".to_string(), Value::String(alert_type.to_string()));
    extra.insert("rss_gib".to_string(), Value::from(round_dp(rss_gib, 4)));
    extra.insert(
        "threshold_gib".to_string(),
        Value::from(round_dp(threshold_gib, 4)),
    );
    extra.insert("message".to_string(), Value::String(msg.clone()));
    let _ = append_ledger(paths, "alert", job, tracked_gib, system_gib, Some(extra));

    // 3. Optional alert hook:  system NOTE memgate "<content>"
    if paths.alert_hook_path.is_file() {
        let is_exec = fs::metadata(&paths.alert_hook_path)
            .map(|m| m.permissions().mode() & 0o111 != 0)
            .unwrap_or(false);
        let cmd = if is_exec {
            let mut c = Command::new(&paths.alert_hook_path);
            c.args(["system", "NOTE", "memgate", &msg]);
            c
        } else {
            let mut c = Command::new("/bin/sh");
            c.arg(&paths.alert_hook_path)
                .args(["system", "NOTE", "memgate", &msg]);
            c
        };
        run_with_timeout(cmd, Duration::from_secs(10));
    }
}

fn check_running_alerts(paths: &Paths, cfg: &Config) {
    let running_jobs = list_jobs(&paths.running_dir);
    if running_jobs.is_empty() {
        return;
    }
    let Ok(system_gib) = measure_system_gib() else {
        return;
    };
    let Ok((tracked_gib, per_job_rss)) = measure_tracked_gib(&running_jobs) else {
        return;
    };

    for mut job in running_jobs {
        let jid = job_str(&job, "job_id").unwrap_or("").to_string();
        let rss_gib = per_job_rss.get(&jid).copied().unwrap_or(0.0);
        let est_gib = job_f64(&job, "est_gib").unwrap_or(0.0);

        if rss_gib > cfg.runaway_gib {
            send_alert_best_effort(
                paths,
                &mut job,
                "runaway",
                rss_gib,
                cfg.runaway_gib,
                tracked_gib,
                system_gib,
            );
        }

        let blowout_threshold = est_gib * cfg.est_blowout_factor + cfg.est_blowout_slack_gib;
        if rss_gib > blowout_threshold {
            send_alert_best_effort(
                paths,
                &mut job,
                "est_blowout",
                rss_gib,
                blowout_threshold,
                tracked_gib,
                system_gib,
            );
        }
    }
}

fn abspath_lexical(p: &Path) -> Result<PathBuf, String> {
    let joined = if p.is_absolute() {
        p.to_path_buf()
    } else {
        env::current_dir()
            .map_err(|e| format!("failed to get current dir: {e}"))?
            .join(p)
    };
    let mut out = PathBuf::new();
    for comp in joined.components() {
        match comp {
            Component::Prefix(pre) => out.push(pre.as_os_str()),
            Component::RootDir => out.push(comp.as_os_str()),
            Component::CurDir => {}
            Component::ParentDir => {
                out.pop();
            }
            Component::Normal(seg) => out.push(seg),
        }
    }
    Ok(out)
}

pub struct SubmitArgs {
    pub name: String,
    pub est_gib: f64,
    pub cwd: Option<String>,
    pub force: bool,
    pub command: Vec<String>,
}

pub fn cmd_submit(paths: &Paths, args: SubmitArgs) -> Result<i32, String> {
    let cfg = Config::load(&paths.config_path)?;
    if !args.est_gib.is_finite() || args.est_gib < 0.0 {
        eprintln!("Error: --est-gib must be a non-negative finite number.");
        return Ok(2);
    }

    let mut cmd = args.command;
    if cmd.first().map(String::as_str) == Some("--") {
        cmd.remove(0);
    }
    if cmd.is_empty() {
        eprintln!("Error: command is required after `--`.");
        return Ok(2);
    }

    let cwd_path = match args.cwd {
        Some(c) => abspath_lexical(Path::new(&c))?,
        None => env::current_dir().map_err(|e| format!("failed to get cwd: {e}"))?,
    };
    if !cwd_path.is_dir() {
        eprintln!(
            "Error: working directory does not exist: {}",
            cwd_path.display()
        );
        return Ok(2);
    }
    let cwd = cwd_path.to_string_lossy().into_owned();

    let env_bypass = env::var("MEMGATE_BYPASS")
        .map(|v| v.trim() == "1")
        .unwrap_or(false);
    let force = args.force;
    let bypass = force || env_bypass;

    if args.est_gib > cfg.budget_gib && !bypass {
        eprintln!(
            "Error: est-gib ({:.2} GiB) exceeds budget_gib ({:.2} GiB). Use --force or MEMGATE_BYPASS=1 to bypass.",
            args.est_gib, cfg.budget_gib
        );
        return Ok(1);
    }

    let _lock = StateLock::acquire(paths, true)?;
    let system_gib = measure_system_gib()?;
    reap_finished_jobs(paths, system_gib)?;

    let running_jobs = list_jobs(&paths.running_dir);
    let (tracked_gib, _) = measure_tracked_gib(&running_jobs)?;

    let now = now_epoch();
    let job_id = generate_job_id(&args.name, now);
    let log_path_str = paths
        .logs_dir
        .join(format!("{job_id}.log"))
        .to_string_lossy()
        .into_owned();
    let cmd_val = Value::Array(cmd.iter().cloned().map(Value::String).collect());

    let mut job = Job::new();
    job.insert("job_id".to_string(), Value::String(job_id.clone()));
    job.insert("name".to_string(), Value::String(args.name));
    job.insert("est_gib".to_string(), Value::from(args.est_gib));
    job.insert("cmd".to_string(), cmd_val.clone());
    job.insert("cwd".to_string(), Value::String(cwd.clone()));
    job.insert("submitted_at".to_string(), Value::from(now));
    job.insert(
        "submitted_at_iso".to_string(),
        Value::String(iso_timestamp(now)),
    );
    job.insert("bypass".to_string(), Value::Bool(bypass));
    job.insert("force".to_string(), Value::Bool(force));
    job.insert("status".to_string(), Value::String("queued".to_string()));
    job.insert("log_path".to_string(), Value::String(log_path_str));
    job.insert("wrapper_pid".to_string(), Value::Null);
    job.insert("pgid".to_string(), Value::Null);
    job.insert("started_at".to_string(), Value::Null);
    job.insert("started_at_iso".to_string(), Value::Null);
    job.insert("ended_at".to_string(), Value::Null);
    job.insert("ended_at_iso".to_string(), Value::Null);
    job.insert("exit_code".to_string(), Value::Null);
    job.insert("last_alerts".to_string(), Value::Object(Map::new()));

    let mut submit_extra = Map::new();
    submit_extra.insert("cmd".to_string(), cmd_val);
    submit_extra.insert("cwd".to_string(), Value::String(cwd));
    submit_extra.insert("bypass".to_string(), Value::Bool(bypass));
    append_ledger(
        paths,
        "submit",
        &job,
        tracked_gib,
        system_gib,
        Some(submit_extra),
    )?;

    if bypass {
        let reason = match (force, env_bypass) {
            (true, true) => "force+MEMGATE_BYPASS",
            (true, false) => "force",
            (false, _) => "MEMGATE_BYPASS",
        };
        job.insert("bypass_reason".to_string(), Value::String(reason.to_string()));
        let mut extra = Map::new();
        extra.insert("reason".to_string(), Value::String(reason.to_string()));
        append_ledger(paths, "bypass", &job, tracked_gib, system_gib, Some(extra))?;
        launch_job(paths, &mut job, false, tracked_gib, system_gib)?;
        println!("{job_id} ADMITTED");
        return Ok(0);
    }

    let queue_json = paths.queue_dir.join(format!("{job_id}.json"));
    atomic_write_json(&queue_json, &job)?;

    let (admitted_ids, eff_tracked, eff_system) =
        drain_queue_fifo(paths, &cfg, tracked_gib, system_gib)?;
    if admitted_ids.iter().any(|id| id == &job_id) {
        println!("{job_id} ADMITTED");
    } else {
        append_ledger(paths, "queue", &job, eff_tracked, eff_system, None)?;
        println!("{job_id} QUEUED");
    }
    Ok(0)
}

pub fn cmd_tick(paths: &Paths) -> Result<i32, String> {
    let cfg = Config::load(&paths.config_path)?;
    let _lock = StateLock::acquire(paths, true)?;

    // 1. Reap finished jobs
    let system_gib = measure_system_gib()?;
    reap_finished_jobs(paths, system_gib)?;

    // 2. Strict FIFO admission from queue
    let running_jobs = list_jobs(&paths.running_dir);
    let (tracked_gib, _) = measure_tracked_gib(&running_jobs)?;
    drain_queue_fifo(paths, &cfg, tracked_gib, system_gib)?;

    // 3. Check running jobs for runaway / est blowout alerts
    check_running_alerts(paths, &cfg);
    Ok(0)
}

pub fn cmd_status(paths: &Paths, json_output: bool) -> Result<i32, String> {
    let cfg = Config::load(&paths.config_path)?;
    let (system_gib, running_jobs, queued_jobs, tracked_gib, per_job_rss) = {
        let _lock = StateLock::acquire(paths, false)?;
        let system_gib = measure_system_gib()?;
        let running_jobs = list_jobs(&paths.running_dir);
        let queued_jobs = list_jobs(&paths.queue_dir);
        let (tracked_gib, per_job_rss) = measure_tracked_gib(&running_jobs)?;
        (system_gib, running_jobs, queued_jobs, tracked_gib, per_job_rss)
    };

    let now = now_epoch();
    if json_output {
        let running_arr: Vec<Value> = running_jobs
            .iter()
            .map(|j| {
                let jid = job_str(j, "job_id").unwrap_or("");
                let started_at = job_f64(j, "started_at").unwrap_or(now);
                let mut m = Map::new();
                m.insert(
                    "job_id".to_string(),
                    j.get("job_id").cloned().unwrap_or(Value::Null),
                );
                m.insert(
                    "name".to_string(),
                    j.get("name").cloned().unwrap_or(Value::Null),
                );
                m.insert(
                    "est_gib".to_string(),
                    j.get("est_gib").cloned().unwrap_or(Value::Null),
                );
                m.insert(
                    "rss_gib".to_string(),
                    Value::from(round_dp(per_job_rss.get(jid).copied().unwrap_or(0.0), 4)),
                );
                m.insert(
                    "elapsed_sec".to_string(),
                    Value::from(round_dp((now - started_at).max(0.0), 1)),
                );
                m.insert(
                    "wrapper_pid".to_string(),
                    j.get("wrapper_pid").cloned().unwrap_or(Value::Null),
                );
                m.insert(
                    "pgid".to_string(),
                    j.get("pgid").cloned().unwrap_or(Value::Null),
                );
                m.insert("bypass".to_string(), Value::Bool(job_bool(j, "bypass")));
                Value::Object(m)
            })
            .collect();

        let queued_arr: Vec<Value> = queued_jobs
            .iter()
            .map(|j| {
                let submitted_at = job_f64(j, "submitted_at").unwrap_or(now);
                let mut m = Map::new();
                m.insert(
                    "job_id".to_string(),
                    j.get("job_id").cloned().unwrap_or(Value::Null),
                );
                m.insert(
                    "name".to_string(),
                    j.get("name").cloned().unwrap_or(Value::Null),
                );
                m.insert(
                    "est_gib".to_string(),
                    j.get("est_gib").cloned().unwrap_or(Value::Null),
                );
                m.insert(
                    "wait_sec".to_string(),
                    Value::from(round_dp((now - submitted_at).max(0.0), 1)),
                );
                m.insert(
                    "cmd".to_string(),
                    j.get("cmd").cloned().unwrap_or(Value::Null),
                );
                Value::Object(m)
            })
            .collect();

        let mut payload = Map::new();
        payload.insert("ts".to_string(), Value::String(iso_timestamp(now)));
        payload.insert("system_gib".to_string(), Value::from(round_dp(system_gib, 4)));
        payload.insert("ceiling_gib".to_string(), Value::from(cfg.ceiling_gib));
        payload.insert("tracked_gib".to_string(), Value::from(round_dp(tracked_gib, 4)));
        payload.insert("budget_gib".to_string(), Value::from(cfg.budget_gib));
        payload.insert("running".to_string(), Value::Array(running_arr));
        payload.insert("queued".to_string(), Value::Array(queued_arr));

        let text = serde_json::to_string_pretty(&Value::Object(payload))
            .map_err(|e| format!("failed to serialize status JSON: {e}"))?;
        println!("{text}");
        return Ok(0);
    }

    println!(
        "Memory: system_gib={:.2}/{:.2} GiB  tracked_gib={:.2}/{:.2} GiB",
        system_gib, cfg.ceiling_gib, tracked_gib, cfg.budget_gib
    );
    println!();
    println!("Running ({}):", running_jobs.len());
    if running_jobs.is_empty() {
        println!("  (none)");
    } else {
        for job in &running_jobs {
            let jid = job_str(job, "job_id").unwrap_or("");
            let name = job_str(job, "name").unwrap_or("");
            let est = job_f64(job, "est_gib").unwrap_or(0.0);
            let rss = per_job_rss.get(jid).copied().unwrap_or(0.0);
            let started_at = job_f64(job, "started_at").unwrap_or(now);
            let elapsed = format_duration(now - started_at);
            let mut flags = String::new();
            if job_bool(job, "bypass") {
                flags.push_str(" [bypass]");
            }
            if job_bool(job, "cancel_requested") {
                flags.push_str(" [cancelling]");
            }
            let pid_str = match job.get("wrapper_pid").and_then(Value::as_i64) {
                Some(p) => p.to_string(),
                None => "None".to_string(),
            };
            println!(
                "  {jid}  name={name}  est={est:.2}GiB  rss={rss:.2}GiB  elapsed={elapsed}  pid={pid_str}{flags}"
            );
        }
    }

    println!();
    println!("Queued ({}):", queued_jobs.len());
    if queued_jobs.is_empty() {
        println!("  (none)");
    } else {
        for (idx, job) in queued_jobs.iter().enumerate() {
            let jid = job_str(job, "job_id").unwrap_or("");
            let name = job_str(job, "name").unwrap_or("");
            let est = job_f64(job, "est_gib").unwrap_or(0.0);
            let submitted_at = job_f64(job, "submitted_at").unwrap_or(now);
            let wait = format_duration(now - submitted_at);
            println!(
                "  {}. {jid}  name={name}  est={est:.2}GiB  wait={wait}",
                idx + 1
            );
        }
    }
    Ok(0)
}

pub fn cmd_cancel(paths: &Paths, job_id: &str) -> Result<i32, String> {
    let _lock = StateLock::acquire(paths, true)?;
    let system_gib = measure_system_gib()?;
    reap_finished_jobs(paths, system_gib)?;
    let running_jobs = list_jobs(&paths.running_dir);
    let (tracked_gib, _) = measure_tracked_gib(&running_jobs)?;

    let queue_json = paths.queue_dir.join(format!("{job_id}.json"));
    if queue_json.is_file() {
        let mut job = read_json(&queue_json)?;
        let now = now_epoch();
        job.insert("status".to_string(), Value::String("cancelled".to_string()));
        job.insert("ended_at".to_string(), Value::from(now));
        job.insert("ended_at_iso".to_string(), Value::String(iso_timestamp(now)));
        atomic_write_json(&paths.done_dir.join(format!("{job_id}.json")), &job)?;
        fs::remove_file(&queue_json)
            .map_err(|e| format!("failed to remove queue json: {e}"))?;
        let mut extra = Map::new();
        extra.insert(
            "previous_state".to_string(),
            Value::String("queued".to_string()),
        );
        append_ledger(paths, "cancel", &job, tracked_gib, system_gib, Some(extra))?;
        println!("{job_id} CANCELLED (removed from queue)");
        return Ok(0);
    }

    let running_json = paths.running_dir.join(format!("{job_id}.json"));
    if running_json.is_file() {
        let mut job = read_json(&running_json)?;
        let pgid = job_i32(&job, "pgid").or_else(|| job_i32(&job, "wrapper_pid"));
        let mut signaled = false;
        if let Some(p) = pgid {
            let my_pgrp = unsafe { libc::getpgrp() };
            if p > 1 && p != my_pgrp {
                let rc = unsafe { libc::killpg(p, libc::SIGTERM) };
                signaled = rc == 0;
            }
        }
        let now = now_epoch();
        job.insert("cancel_requested".to_string(), Value::Bool(true));
        job.insert("cancelled_at".to_string(), Value::from(now));
        job.insert(
            "cancelled_at_iso".to_string(),
            Value::String(iso_timestamp(now)),
        );
        atomic_write_json(&running_json, &job)?;

        let mut extra = Map::new();
        extra.insert(
            "previous_state".to_string(),
            Value::String("running".to_string()),
        );
        extra.insert(
            "pgid".to_string(),
            pgid.map(Value::from).unwrap_or(Value::Null),
        );
        extra.insert("signal".to_string(), Value::String("SIGTERM".to_string()));
        extra.insert("signaled".to_string(), Value::Bool(signaled));
        append_ledger(paths, "cancel", &job, tracked_gib, system_gib, Some(extra))?;

        if signaled {
            println!("{job_id} CANCELLED (sent SIGTERM to pgid {})", pgid.unwrap());
        } else {
            println!("{job_id} CANCELLED (process group already exited)");
        }
        return Ok(0);
    }

    let done_json = paths.done_dir.join(format!("{job_id}.json"));
    if done_json.is_file() {
        eprintln!("Error: job {job_id} has already finished.");
        return Ok(1);
    }

    eprintln!("Error: job not found: {job_id}");
    Ok(1)
}

pub fn cmd_config(paths: &Paths) -> Result<i32, String> {
    let cfg = Config::load(&paths.config_path)?;
    let text = serde_json::to_string_pretty(&cfg)
        .map_err(|e| format!("failed to serialize config: {e}"))?;
    println!("{text}");
    Ok(0)
}

static RUN_TERMINATED: AtomicBool = AtomicBool::new(false);
static RUN_CHILD_PID: AtomicI32 = AtomicI32::new(0);

extern "C" fn on_sigterm(_sig: libc::c_int) {
    RUN_TERMINATED.store(true, Ordering::SeqCst);
    let pid = RUN_CHILD_PID.load(Ordering::SeqCst);
    if pid > 0 {
        unsafe {
            libc::kill(pid, libc::SIGTERM);
        }
    }
}

fn write_exit_code_safe(exit_file: &Path, rc: i32) {
    if exit_file.parent().map(Path::is_dir).unwrap_or(false) {
        let _ = atomic_write_text(exit_file, &format!("{rc}\n"));
    }
}

pub fn cmd_internal_run(paths: &Paths, job_id: &str) -> Result<i32, String> {
    let running_json = paths.running_dir.join(format!("{job_id}.json"));
    let exit_file = paths.running_dir.join(format!("{job_id}.exit"));

    let job = match read_json(&running_json) {
        Ok(j) => j,
        Err(e) => {
            eprintln!(
                "[memgate _run] failed to read {}: {e}",
                running_json.display()
            );
            write_exit_code_safe(&exit_file, 127);
            return Ok(127);
        }
    };

    let cmd: Vec<String> = match job.get("cmd").and_then(Value::as_array) {
        Some(arr) if !arr.is_empty() => arr
            .iter()
            .map(|v| match v {
                Value::String(s) => s.clone(),
                other => other.to_string(),
            })
            .collect(),
        _ => {
            eprintln!(
                "[memgate _run] invalid command in {}",
                running_json.display()
            );
            write_exit_code_safe(&exit_file, 127);
            return Ok(127);
        }
    };

    let cwd = job_str(&job, "cwd")
        .map(PathBuf::from)
        .unwrap_or_else(|| paths.base_dir.clone());
    let log_path = job_str(&job, "log_path")
        .map(PathBuf::from)
        .unwrap_or_else(|| paths.logs_dir.join(format!("{job_id}.log")));

    RUN_TERMINATED.store(false, Ordering::SeqCst);
    RUN_CHILD_PID.store(0, Ordering::SeqCst);
    unsafe {
        let mut sa: libc::sigaction = std::mem::zeroed();
        sa.sa_sigaction = on_sigterm as *const () as usize;
        libc::sigemptyset(&mut sa.sa_mask);
        sa.sa_flags = 0;
        libc::sigaction(libc::SIGTERM, &sa, std::ptr::null_mut());
    }

    let rc: i32 = if RUN_TERMINATED.load(Ordering::SeqCst) {
        -libc::SIGTERM
    } else {
        if let Some(parent) = log_path.parent() {
            let _ = fs::create_dir_all(parent);
        }
        match OpenOptions::new().create(true).append(true).open(&log_path) {
            Ok(mut log_fh) => {
                let stdout_fh = log_fh.try_clone();
                let stderr_fh = log_fh.try_clone();
                match (stdout_fh, stderr_fh) {
                    (Ok(out_f), Ok(err_f)) => {
                        match Command::new(&cmd[0])
                            .args(&cmd[1..])
                            .current_dir(&cwd)
                            .stdin(Stdio::null())
                            .stdout(Stdio::from(out_f))
                            .stderr(Stdio::from(err_f))
                            .spawn()
                        {
                            Ok(mut child) => {
                                let cpid = child.id() as i32;
                                RUN_CHILD_PID.store(cpid, Ordering::SeqCst);
                                if RUN_TERMINATED.load(Ordering::SeqCst) {
                                    unsafe {
                                        libc::kill(cpid, libc::SIGTERM);
                                    }
                                }
                                let code = loop {
                                    match child.wait() {
                                        Ok(status) => {
                                            if let Some(c) = status.code() {
                                                break c;
                                            }
                                            if let Some(sig) = status.signal() {
                                                break -sig;
                                            }
                                            break 127;
                                        }
                                        Err(e) if e.kind() == std::io::ErrorKind::Interrupted => {
                                            continue;
                                        }
                                        Err(_) => break 127,
                                    }
                                };
                                RUN_CHILD_PID.store(0, Ordering::SeqCst);
                                code
                            }
                            Err(e) => {
                                let _ = writeln!(
                                    log_fh,
                                    "[memgate _run] failed to execute {cmd:?}: {e}"
                                );
                                let _ = log_fh.flush();
                                127
                            }
                        }
                    }
                    (Err(e), _) | (_, Err(e)) => {
                        let _ = writeln!(log_fh, "[memgate _run] failed to execute {cmd:?}: {e}");
                        let _ = log_fh.flush();
                        127
                    }
                }
            }
            Err(e) => {
                eprintln!("[memgate _run] failed to execute {cmd:?}: {e}");
                127
            }
        }
    };

    write_exit_code_safe(&exit_file, rc);
    Ok(if rc >= 0 { rc } else { 128 + rc.abs() })
}
