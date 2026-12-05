use serde::Serialize;
use std::env;
use std::fs;
use std::path::{Path, PathBuf};

pub const GIB: f64 = 1024.0 * 1024.0 * 1024.0;
pub const ALERT_COOLDOWN_SEC: f64 = 600.0;

#[derive(Debug, Clone)]
pub struct Paths {
    pub exe_path: PathBuf,
    pub base_dir: PathBuf,
    pub config_path: PathBuf,
    pub state_dir: PathBuf,
    pub queue_dir: PathBuf,
    pub running_dir: PathBuf,
    pub done_dir: PathBuf,
    pub lock_path: PathBuf,
    pub logs_dir: PathBuf,
    pub ledger_path: PathBuf,
    pub alerts_log_path: PathBuf,
    pub alert_hook_path: PathBuf,
}

impl Paths {
    pub fn resolve() -> Result<Self, String> {
        let raw_exe =
            env::current_exe().map_err(|e| format!("failed to locate current_exe: {e}"))?;
        let exe_path = fs::canonicalize(&raw_exe).unwrap_or(raw_exe);

        let base_dir = match env::var("MEMGATE_BASE_DIR") {
            Ok(v) if !v.trim().is_empty() => PathBuf::from(v),
            _ => exe_path
                .parent()
                .map(Path::to_path_buf)
                .ok_or_else(|| {
                    format!("executable has no parent directory: {}", exe_path.display())
                })?,
        };

        let home_dir = resolve_home_dir();
        let state_dir = base_dir.join("state");

        Ok(Self {
            exe_path,
            config_path: base_dir.join("config.json"),
            queue_dir: state_dir.join("queue"),
            running_dir: state_dir.join("running"),
            done_dir: state_dir.join("done"),
            lock_path: state_dir.join(".lock"),
            state_dir,
            logs_dir: base_dir.join("logs"),
            ledger_path: base_dir.join("ledger.jsonl"),
            alerts_log_path: base_dir.join("alerts.log"),
            alert_hook_path: std::env::var("MEMGATE_ALERT_HOOK").map(PathBuf::from).unwrap_or_default(),
            base_dir,
        })
    }

    pub fn ensure_dirs(&self) -> Result<(), String> {
        for d in [
            &self.state_dir,
            &self.queue_dir,
            &self.running_dir,
            &self.done_dir,
            &self.logs_dir,
        ] {
            fs::create_dir_all(d)
                .map_err(|e| format!("failed to create directory {}: {e}", d.display()))?;
        }
        Ok(())
    }
}

fn resolve_home_dir() -> PathBuf {
    if let Ok(home) = env::var("HOME")
        && !home.is_empty()
    {
        return PathBuf::from(home);
    }
    unsafe {
        let pw = libc::getpwuid(libc::getuid());
        if !pw.is_null() && !(*pw).pw_dir.is_null() {
            let cstr = std::ffi::CStr::from_ptr((*pw).pw_dir);
            if let Ok(s) = cstr.to_str()
                && !s.is_empty()
            {
                return PathBuf::from(s);
            }
        }
    }
    PathBuf::from("/")
}

#[derive(Debug, Clone, Serialize)]
pub struct Config {
    pub budget_gib: f64,
    pub ceiling_gib: f64,
    pub runaway_gib: f64,
    pub est_blowout_factor: f64,
    pub est_blowout_slack_gib: f64,
}

impl Default for Config {
    fn default() -> Self {
        Self {
            budget_gib: 50.0,
            ceiling_gib: 60.0,
            runaway_gib: 30.0,
            est_blowout_factor: 2.0,
            est_blowout_slack_gib: 4.0,
        }
    }
}

impl Config {
    pub fn load(config_path: &Path) -> Result<Self, String> {
        let mut cfg = Self::default();

        if config_path.is_file() {
            let text = fs::read_to_string(config_path)
                .map_err(|e| format!("failed to read {}: {e}", config_path.display()))?;
            let raw: serde_json::Value = serde_json::from_str(&text)
                .map_err(|e| format!("failed to parse {}: {e}", config_path.display()))?;
            let obj = raw.as_object().ok_or_else(|| {
                format!("config file {} must be a JSON object", config_path.display())
            })?;

            if let Some(v) = obj.get("budget_gib") {
                cfg.budget_gib = json_to_float(v, "budget_gib")?;
            }
            if let Some(v) = obj.get("ceiling_gib") {
                cfg.ceiling_gib = json_to_float(v, "ceiling_gib")?;
            }
            if let Some(v) = obj.get("runaway_gib") {
                cfg.runaway_gib = json_to_float(v, "runaway_gib")?;
            }
            if let Some(v) = obj.get("est_blowout_factor") {
                cfg.est_blowout_factor = json_to_float(v, "est_blowout_factor")?;
            }
            if let Some(v) = obj.get("est_blowout_slack_gib") {
                cfg.est_blowout_slack_gib = json_to_float(v, "est_blowout_slack_gib")?;
            }
        }

        apply_env_float("MEMGATE_BUDGET_GIB", &mut cfg.budget_gib)?;
        apply_env_float("MEMGATE_CEILING_GIB", &mut cfg.ceiling_gib)?;
        apply_env_float("MEMGATE_RUNAWAY_GIB", &mut cfg.runaway_gib)?;
        apply_env_float("MEMGATE_EST_BLOWOUT_FACTOR", &mut cfg.est_blowout_factor)?;
        apply_env_float(
            "MEMGATE_EST_BLOWOUT_SLACK_GIB",
            &mut cfg.est_blowout_slack_gib,
        )?;

        Ok(cfg)
    }
}

fn json_to_float(v: &serde_json::Value, key: &str) -> Result<f64, String> {
    if let Some(f) = v.as_f64() {
        return Ok(f);
    }
    if let Some(s) = v.as_str()
        && let Ok(f) = s.trim().parse::<f64>()
    {
        return Ok(f);
    }
    Err(format!("Invalid float for config key {key}: {v}"))
}

fn apply_env_float(env_name: &str, target: &mut f64) -> Result<(), String> {
    if let Ok(val) = env::var(env_name)
        && !val.trim().is_empty()
    {
        let parsed = val
            .trim()
            .parse::<f64>()
            .map_err(|_| format!("Invalid float for {env_name}={val:?}"))?;
        if !parsed.is_finite() {
            return Err(format!("Non-finite value for {env_name}={val:?}"));
        }
        *target = parsed;
    }
    Ok(())
}
