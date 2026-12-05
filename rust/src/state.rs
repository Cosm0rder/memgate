use crate::config::Paths;
use serde_json::{Map, Value};
use std::fs::{self, File, OpenOptions};
use std::io::{self, Write};
use std::os::unix::io::AsRawFd;
use std::path::Path;
use std::time::{SystemTime, UNIX_EPOCH};

pub type Job = Map<String, Value>;

pub fn now_epoch() -> f64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs_f64())
        .unwrap_or(0.0)
}

pub fn round_dp(val: f64, decimals: u32) -> f64 {
    let factor = 10_f64.powi(decimals as i32);
    let rounded = (val * factor).round_ties_even() / factor;
    if rounded == 0.0 { 0.0 } else { rounded }
}

fn local_tm(epoch_secs: i64) -> libc::tm {
    unsafe {
        let t = epoch_secs as libc::time_t;
        let mut tm: libc::tm = std::mem::zeroed();
        libc::localtime_r(&t, &mut tm);
        tm
    }
}

pub fn iso_timestamp(epoch: f64) -> String {
    let secs = epoch.floor() as i64;
    let tm = local_tm(secs);
    let year = tm.tm_year + 1900;
    let month = tm.tm_mon + 1;
    let day = tm.tm_mday;
    let hour = tm.tm_hour;
    let min = tm.tm_min;
    let sec = tm.tm_sec;

    let gmtoff = tm.tm_gmtoff;
    let sign = if gmtoff < 0 { '-' } else { '+' };
    let abs_off = gmtoff.abs();
    let off_h = abs_off / 3600;
    let off_m = (abs_off % 3600) / 60;

    format!("{year:04}-{month:02}-{day:02}T{hour:02}:{min:02}:{sec:02}{sign}{off_h:02}:{off_m:02}")
}

pub fn random_hex(num_bytes: usize) -> String {
    let mut buf = vec![0u8; num_bytes];
    #[cfg(target_os = "macos")]
    unsafe {
        libc::arc4random_buf(buf.as_mut_ptr().cast::<libc::c_void>(), buf.len());
    }
    #[cfg(not(target_os = "macos"))]
    {
        if let Ok(mut f) = File::open("/dev/urandom") {
            let _ = std::io::Read::read_exact(&mut f, &mut buf);
        }
    }
    let mut out = String::with_capacity(num_bytes * 2);
    for b in buf {
        use std::fmt::Write as _;
        let _ = write!(&mut out, "{b:02x}");
    }
    out
}

pub fn generate_job_id(name: &str, epoch: f64) -> String {
    let secs = epoch.floor() as i64;
    let tm = local_tm(secs);
    let ts = format!(
        "{:04}{:02}{:02}-{:02}{:02}{:02}",
        tm.tm_year + 1900,
        tm.tm_mon + 1,
        tm.tm_mday,
        tm.tm_hour,
        tm.tm_min,
        tm.tm_sec
    );
    let frac = epoch - epoch.floor();
    let us = ((frac * 1_000_000.0) as u64) % 1_000_000;

    // Equivalent to re.sub(r"[^A-Za-z0-9_-]+", "-", name).strip("-")[:20]
    let mut slug = String::new();
    let mut prev_dash = false;
    for ch in name.chars() {
        if ch.is_ascii_alphanumeric() || ch == '_' || ch == '-' {
            slug.push(ch);
            prev_dash = false;
        } else if !prev_dash {
            slug.push('-');
            prev_dash = true;
        }
    }
    let trimmed = slug.trim_matches('-');
    let slug_final = if trimmed.is_empty() {
        "job"
    } else if trimmed.len() > 20 {
        &trimmed[..20]
    } else {
        trimmed
    };

    let rand = random_hex(2);
    format!("{ts}-{us:06}-{rand}-{slug_final}")
}

pub fn format_duration(seconds: f64) -> String {
    let sec = if seconds.is_finite() && seconds > 0.0 {
        seconds as u64
    } else {
        0
    };
    let hours = sec / 3600;
    let rem = sec % 3600;
    let minutes = rem / 60;
    let secs = rem % 60;
    if hours > 0 {
        format!("{hours}h{minutes:02}m{secs:02}s")
    } else if minutes > 0 {
        format!("{minutes}m{secs:02}s")
    } else {
        format!("{secs}s")
    }
}

pub fn atomic_write_text(path: &Path, text: &str) -> Result<(), String> {
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent)
            .map_err(|e| format!("failed to create dir {}: {e}", parent.display()))?;
    }
    let file_name = path
        .file_name()
        .and_then(|s| s.to_str())
        .unwrap_or("file");
    let tmp_name = format!(
        ".{file_name}.tmp.{}.{}",
        std::process::id(),
        random_hex(4)
    );
    let tmp_path = path
        .parent()
        .unwrap_or_else(|| Path::new("."))
        .join(tmp_name);

    let write_res: io::Result<()> = (|| {
        let mut fh = File::create(&tmp_path)?;
        fh.write_all(text.as_bytes())?;
        fh.flush()?;
        fh.sync_all()?;
        drop(fh);
        fs::rename(&tmp_path, path)?;
        Ok(())
    })();

    if let Err(e) = write_res {
        let _ = fs::remove_file(&tmp_path);
        return Err(format!("atomic write to {} failed: {e}", path.display()));
    }
    Ok(())
}

pub fn atomic_write_json(path: &Path, data: &Job) -> Result<(), String> {
    let mut s = serde_json::to_string_pretty(data)
        .map_err(|e| format!("failed to serialize JSON: {e}"))?;
    s.push('\n');
    atomic_write_text(path, &s)
}

pub fn read_json(path: &Path) -> Result<Job, String> {
    let text = fs::read_to_string(path)
        .map_err(|e| format!("failed to read {}: {e}", path.display()))?;
    let val: Value = serde_json::from_str(&text)
        .map_err(|e| format!("failed to parse JSON {}: {e}", path.display()))?;
    val.as_object()
        .cloned()
        .ok_or_else(|| format!("expected JSON object in {}", path.display()))
}

pub struct StateLock {
    file: File,
}

impl StateLock {
    pub fn acquire(paths: &Paths, exclusive: bool) -> Result<Self, String> {
        paths.ensure_dirs()?;
        let file = OpenOptions::new()
            .create(true)
            .read(true)
            .append(true)
            .open(&paths.lock_path)
            .map_err(|e| format!("failed to open lock file {}: {e}", paths.lock_path.display()))?;

        let op = if exclusive {
            libc::LOCK_EX
        } else {
            libc::LOCK_SH
        };
        let rc = unsafe { libc::flock(file.as_raw_fd(), op) };
        if rc != 0 {
            return Err(format!(
                "flock failed on {}: {}",
                paths.lock_path.display(),
                io::Error::last_os_error()
            ));
        }
        Ok(Self { file })
    }
}

impl Drop for StateLock {
    fn drop(&mut self) {
        unsafe {
            libc::flock(self.file.as_raw_fd(), libc::LOCK_UN);
        }
    }
}

pub fn list_jobs(directory: &Path) -> Vec<Job> {
    let mut entries = Vec::new();
    let Ok(rd) = fs::read_dir(directory) else {
        return entries;
    };
    let mut paths: Vec<_> = rd.filter_map(|e| e.ok()).map(|e| e.path()).collect();
    paths.sort();

    for path in paths {
        let Some(fname) = path.file_name().and_then(|s| s.to_str()) else {
            continue;
        };
        if fname.starts_with('.') || !fname.ends_with(".json") {
            continue;
        }
        if let Ok(job) = read_json(&path) {
            entries.push(job);
        }
    }

    entries.sort_by(|a, b| {
        let a_ts = job_f64(a, "submitted_at").unwrap_or(0.0);
        let b_ts = job_f64(b, "submitted_at").unwrap_or(0.0);
        a_ts.total_cmp(&b_ts).then_with(|| {
            let a_id = job_str(a, "job_id").unwrap_or("");
            let b_id = job_str(b, "job_id").unwrap_or("");
            a_id.cmp(b_id)
        })
    });
    entries
}

pub fn job_str<'a>(job: &'a Job, key: &str) -> Option<&'a str> {
    job.get(key).and_then(Value::as_str)
}

pub fn job_f64(job: &Job, key: &str) -> Option<f64> {
    job.get(key).and_then(Value::as_f64)
}

pub fn job_i32(job: &Job, key: &str) -> Option<i32> {
    job.get(key)
        .and_then(Value::as_i64)
        .and_then(|v| i32::try_from(v).ok())
}

pub fn job_bool(job: &Job, key: &str) -> bool {
    job.get(key).and_then(Value::as_bool).unwrap_or(false)
}

pub fn job_root_pids(job: &Job) -> Vec<i32> {
    let mut pids = Vec::new();
    for key in ["wrapper_pid", "child_pid"] {
        if let Some(pid) = job_i32(job, key)
            && pid > 0
            && !pids.contains(&pid)
        {
            pids.push(pid);
        }
    }
    pids
}

/// Python-style 1-line JSON formatter using `", "` and `": "` separators
/// to match `json.dumps(record, ensure_ascii=False)` in `ledger.jsonl`.
struct PythonCompactFormatter;

impl serde_json::ser::Formatter for PythonCompactFormatter {
    fn begin_array_value<W: ?Sized + Write>(&mut self, writer: &mut W, first: bool) -> io::Result<()> {
        if first {
            Ok(())
        } else {
            writer.write_all(b", ")
        }
    }

    fn begin_object_key<W: ?Sized + Write>(&mut self, writer: &mut W, first: bool) -> io::Result<()> {
        if first {
            Ok(())
        } else {
            writer.write_all(b", ")
        }
    }

    fn begin_object_value<W: ?Sized + Write>(&mut self, writer: &mut W) -> io::Result<()> {
        writer.write_all(b": ")
    }
}

pub fn to_python_json_line(val: &Value) -> Result<String, String> {
    let mut buf = Vec::new();
    let mut ser = serde_json::Serializer::with_formatter(&mut buf, PythonCompactFormatter);
    serde::Serialize::serialize(val, &mut ser)
        .map_err(|e| format!("failed to serialize ledger JSON: {e}"))?;
    String::from_utf8(buf).map_err(|e| format!("non-utf8 JSON output: {e}"))
}

pub fn append_ledger(
    paths: &Paths,
    event: &str,
    job: &Job,
    tracked_gib: f64,
    system_gib: f64,
    extra: Option<Map<String, Value>>,
) -> Result<(), String> {
    let now = now_epoch();
    let mut record = Map::new();
    record.insert("ts".to_string(), Value::String(iso_timestamp(now)));
    record.insert("epoch".to_string(), Value::from(round_dp(now, 3)));
    record.insert("event".to_string(), Value::String(event.to_string()));
    record.insert(
        "job_id".to_string(),
        job.get("job_id").cloned().unwrap_or(Value::Null),
    );
    record.insert(
        "name".to_string(),
        job.get("name").cloned().unwrap_or(Value::Null),
    );
    record.insert(
        "est_gib".to_string(),
        job.get("est_gib").cloned().unwrap_or(Value::Null),
    );
    record.insert(
        "tracked_gib".to_string(),
        Value::from(round_dp(tracked_gib, 4)),
    );
    record.insert(
        "system_gib".to_string(),
        Value::from(round_dp(system_gib, 4)),
    );

    if let Some(ext) = extra {
        for (k, v) in ext {
            record.insert(k, v);
        }
    }

    let line = to_python_json_line(&Value::Object(record))?;
    if let Some(parent) = paths.ledger_path.parent() {
        fs::create_dir_all(parent)
            .map_err(|e| format!("failed to create ledger dir: {e}"))?;
    }
    let mut fh = OpenOptions::new()
        .create(true)
        .append(true)
        .open(&paths.ledger_path)
        .map_err(|e| format!("failed to open ledger {}: {e}", paths.ledger_path.display()))?;
    writeln!(fh, "{line}")
        .map_err(|e| format!("failed to write ledger: {e}"))?;
    fh.flush().map_err(|e| format!("failed to flush ledger: {e}"))?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_format_duration() {
        assert_eq!(format_duration(-5.0), "0s");
        assert_eq!(format_duration(0.0), "0s");
        assert_eq!(format_duration(59.9), "59s");
        assert_eq!(format_duration(60.0), "1m00s");
        assert_eq!(format_duration(3661.0), "1h01m01s");
    }

    #[test]
    fn test_generate_job_id_format() {
        let id = generate_job_id("hello world/test!@#", 1796475578.414511);
        let parts: Vec<&str> = id.splitn(5, '-').collect();
        assert_eq!(parts.len(), 5);
        assert_eq!(parts[0].len(), 8);
        assert_eq!(parts[1].len(), 6);
        assert_eq!(parts[2].len(), 6);
        assert_eq!(parts[3].len(), 4);
        assert_eq!(parts[4], "hello-world-test");
    }
}
