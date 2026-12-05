use crate::config::GIB;
use std::collections::{HashMap, HashSet};
use std::mem;
use std::path::Path;
use std::process::Command;

#[cfg(target_os = "macos")]
mod darwin {
    use super::*;

    const HOST_VM_INFO64: libc::c_int = 4;
    const KERN_SUCCESS: libc::c_int = 0;
    const PROC_PPID_ONLY: u32 = 6;

    #[repr(C)]
    #[derive(Default)]
    struct VmStatistics64Rev1 {
        free_count: u32,
        active_count: u32,
        inactive_count: u32,
        wire_count: u32,
        zero_fill_count: u64,
        reactivations: u64,
        pageins: u64,
        pageouts: u64,
        faults: u64,
        cow_faults: u64,
        lookups: u64,
        hits: u64,
        purges: u64,
        purgeable_count: u32,
        speculative_count: u32,
        decompressions: u64,
        compressions: u64,
        swapins: u64,
        swapouts: u64,
        compressor_page_count: u32,
        throttled_count: u32,
        external_page_count: u32,
        internal_page_count: u32,
        total_uncompressed_pages_in_compressor: u64,
    }

    const HOST_VM_INFO64_REV1_COUNT: u32 =
        (mem::size_of::<VmStatistics64Rev1>() / mem::size_of::<i32>()) as u32;

    unsafe extern "C" {
        fn mach_host_self() -> u32;
        fn host_page_size(host: u32, out_page_size: *mut usize) -> libc::c_int;
        fn host_statistics64(
            host_priv: u32,
            flavor: libc::c_int,
            host_info64_out: *mut i32,
            host_info64_out_cnt: *mut u32,
        ) -> libc::c_int;
        fn proc_listpids(
            kind: u32,
            typeinfo: u32,
            buffer: *mut libc::c_void,
            buffersize: libc::c_int,
        ) -> libc::c_int;
        fn proc_pid_rusage(
            pid: libc::c_int,
            flavor: libc::c_int,
            buffer: *mut libc::c_void,
        ) -> libc::c_int;
    }

    pub fn measure_system_gib_native() -> Result<f64, String> {
        unsafe {
            let host = mach_host_self();
            let mut page_size: usize = 0;
            let kr_ps = host_page_size(host, &mut page_size);
            if kr_ps != KERN_SUCCESS || page_size == 0 {
                let sc = libc::sysconf(libc::_SC_PAGESIZE);
                if sc <= 0 {
                    return Err(format!("host_page_size failed: kr={kr_ps}"));
                }
                page_size = sc as usize;
            }

            let mut vm_stat = VmStatistics64Rev1::default();
            let mut count = HOST_VM_INFO64_REV1_COUNT;
            let kr = host_statistics64(
                host,
                HOST_VM_INFO64,
                (&mut vm_stat as *mut VmStatistics64Rev1).cast::<i32>(),
                &mut count,
            );
            if kr != KERN_SUCCESS {
                return Err(format!("host_statistics64 failed: kr={kr}"));
            }

            let total_pages: u64 = (vm_stat.active_count as u64)
                + (vm_stat.wire_count as u64)
                + (vm_stat.compressor_page_count as u64);
            Ok((total_pages as f64 * page_size as f64) / GIB)
        }
    }

    /// Return direct child PIDs of `ppid` via `proc_listpids(PROC_PPID_ONLY, ppid, ...)`.
    /// `proc_listpids` returns the number of bytes written (or needed when buffer is null).
    pub fn list_child_pids(ppid: i32) -> Result<Vec<i32>, String> {
        if ppid <= 0 {
            return Ok(Vec::new());
        }
        unsafe {
            let needed = proc_listpids(PROC_PPID_ONLY, ppid as u32, std::ptr::null_mut(), 0);
            if needed <= 0 {
                return Ok(Vec::new());
            }
            let pid_size = mem::size_of::<i32>() as i32;
            let cap = ((needed / pid_size) as usize) + 16;
            let mut buf = vec![0i32; cap];
            let bytes = proc_listpids(
                PROC_PPID_ONLY,
                ppid as u32,
                buf.as_mut_ptr().cast::<libc::c_void>(),
                (cap * mem::size_of::<i32>()) as libc::c_int,
            );
            if bytes <= 0 {
                return Ok(Vec::new());
            }
            let count = ((bytes as usize) / mem::size_of::<i32>()).min(cap);
            buf.truncate(count);
            buf.retain(|&p| p > 0 && p != ppid);
            Ok(buf)
        }
    }

    /// Measure a single PID's `phys_footprint` in bytes using `proc_pid_rusage(RUSAGE_INFO_V2)`.
    /// Falls back to `proc_pidinfo(PROC_PIDTASKINFO)` resident size, then `/bin/ps` RSS.
    pub fn pid_footprint_bytes(pid: i32) -> Option<u64> {
        if pid <= 0 {
            return None;
        }
        unsafe {
            let mut rusage: libc::rusage_info_v2 = mem::zeroed();
            let rc = proc_pid_rusage(
                pid,
                libc::RUSAGE_INFO_V2,
                (&mut rusage as *mut libc::rusage_info_v2).cast::<libc::c_void>(),
            );
            if rc == 0 {
                if rusage.ri_phys_footprint > 0 || rusage.ri_resident_size == 0 {
                    return Some(rusage.ri_phys_footprint);
                }
                return Some(rusage.ri_resident_size);
            }

            // Fallback 1: proc_pidinfo(PROC_PIDTASKINFO) resident size
            let mut task_info: libc::proc_taskinfo = mem::zeroed();
            let expected = mem::size_of::<libc::proc_taskinfo>() as libc::c_int;
            let n = libc::proc_pidinfo(
                pid,
                libc::PROC_PIDTASKINFO,
                0,
                (&mut task_info as *mut libc::proc_taskinfo).cast::<libc::c_void>(),
                expected,
            );
            if n == expected {
                return Some(task_info.pti_resident_size);
            }
        }

        // Fallback 2: ps -o rss= -p <pid>
        ps_single_pid_rss_bytes(pid)
    }
}

fn ps_single_pid_rss_bytes(pid: i32) -> Option<u64> {
    let ps_bin = if Path::new("/bin/ps").exists() {
        "/bin/ps"
    } else {
        "ps"
    };
    let out = Command::new(ps_bin)
        .args(["-o", "rss=", "-p", &pid.to_string()])
        .output()
        .ok()?;
    if !out.status.success() {
        return None;
    }
    let s = String::from_utf8_lossy(&out.stdout);
    s.trim().parse::<u64>().ok().map(|kb| kb * 1024)
}

fn measure_system_gib_vm_stat() -> Result<f64, String> {
    let vm_stat_bin = if Path::new("/usr/bin/vm_stat").exists() {
        "/usr/bin/vm_stat"
    } else {
        "vm_stat"
    };
    let out = Command::new(vm_stat_bin)
        .output()
        .map_err(|e| format!("failed to run vm_stat: {e}"))?;
    if !out.status.success() {
        return Err(format!("vm_stat exited with {}", out.status));
    }
    let stdout = String::from_utf8_lossy(&out.stdout);
    let mut lines = stdout.lines();
    let first_line = lines
        .next()
        .ok_or_else(|| "vm_stat produced empty output".to_string())?;

    let mut page_size: Option<u64> = parse_page_size(first_line);
    let mut stats: HashMap<String, u64> = HashMap::new();

    for line in lines {
        if page_size.is_none() {
            page_size = parse_page_size(line);
        }
        let trimmed = line.trim();
        if let Some((k, v)) = trimmed.split_once(':') {
            let num_str = v.trim().trim_end_matches('.');
            if let Ok(n) = num_str.parse::<u64>() {
                stats.insert(k.trim().to_string(), n);
            }
        }
    }

    let page_size = page_size
        .ok_or_else(|| format!("Could not parse page size from vm_stat header: {first_line:?}"))?;
    let active = *stats
        .get("Pages active")
        .ok_or_else(|| "Missing vm_stat field: Pages active".to_string())?;
    let wired = *stats
        .get("Pages wired down")
        .ok_or_else(|| "Missing vm_stat field: Pages wired down".to_string())?;
    let comp = *stats
        .get("Pages occupied by compressor")
        .ok_or_else(|| "Missing vm_stat field: Pages occupied by compressor".to_string())?;

    let total_pages = active + wired + comp;
    Ok((total_pages as f64 * page_size as f64) / GIB)
}

fn parse_page_size(line: &str) -> Option<u64> {
    let marker = "page size of ";
    let idx = line.find(marker)?;
    let rest = &line[idx + marker.len()..];
    let digits: String = rest.chars().take_while(|c| c.is_ascii_digit()).collect();
    if digits.is_empty() {
        return None;
    }
    digits.parse::<u64>().ok()
}

pub fn measure_system_gib() -> Result<f64, String> {
    #[cfg(target_os = "macos")]
    {
        if let Ok(gib) = darwin::measure_system_gib_native() {
            return Ok(gib);
        }
    }
    measure_system_gib_vm_stat()
}

pub struct ProcessSnapshot {
    #[cfg(not(target_os = "macos"))]
    children: HashMap<i32, Vec<i32>>,
    #[cfg(not(target_os = "macos"))]
    known_pids: HashSet<i32>,
    #[cfg(not(target_os = "macos"))]
    fallback_rss_bytes: HashMap<i32, u64>,
    mem_cache: HashMap<i32, u64>,
}

impl ProcessSnapshot {
    pub fn empty() -> Self {
        Self {
            #[cfg(not(target_os = "macos"))]
            children: HashMap::new(),
            #[cfg(not(target_os = "macos"))]
            known_pids: HashSet::new(),
            #[cfg(not(target_os = "macos"))]
            fallback_rss_bytes: HashMap::new(),
            mem_cache: HashMap::new(),
        }
    }

    pub fn take() -> Result<Self, String> {
        #[cfg(target_os = "macos")]
        {
            Ok(Self::empty())
        }
        #[cfg(not(target_os = "macos"))]
        {
            Self::take_ps_fallback()
        }
    }

    #[cfg(not(target_os = "macos"))]
    fn take_ps_fallback() -> Result<Self, String> {
        let ps_bin = if Path::new("/bin/ps").exists() {
            "/bin/ps"
        } else {
            "ps"
        };
        let out = Command::new(ps_bin)
            .args(["-Ao", "pid,ppid,rss"])
            .output()
            .map_err(|e| format!("failed to run ps: {e}"))?;
        if !out.status.success() {
            return Err(format!("ps exited with {}", out.status));
        }
        let stdout = String::from_utf8_lossy(&out.stdout);
        let mut children: HashMap<i32, Vec<i32>> = HashMap::new();
        let mut known_pids: HashSet<i32> = HashSet::new();
        let mut fallback_rss_bytes: HashMap<i32, u64> = HashMap::new();

        for line in stdout.lines().skip(1) {
            let mut it = line.split_whitespace();
            let (Some(p_s), Some(pp_s), Some(rss_s)) = (it.next(), it.next(), it.next()) else {
                continue;
            };
            let (Ok(pid), Ok(ppid), Ok(rss_kb)) =
                (p_s.parse::<i32>(), pp_s.parse::<i32>(), rss_s.parse::<u64>())
            else {
                continue;
            };
            known_pids.insert(pid);
            fallback_rss_bytes.insert(pid, rss_kb * 1024);
            children.entry(ppid).or_default().push(pid);
        }

        Ok(Self {
            children,
            known_pids,
            fallback_rss_bytes,
            mem_cache: HashMap::new(),
        })
    }

    fn pid_mem_bytes(&mut self, pid: i32) -> u64 {
        if let Some(&cached) = self.mem_cache.get(&pid) {
            return cached;
        }
        #[cfg(target_os = "macos")]
        let bytes = darwin::pid_footprint_bytes(pid).unwrap_or(0);
        #[cfg(not(target_os = "macos"))]
        let bytes = self.fallback_rss_bytes.get(&pid).copied().unwrap_or(0);

        self.mem_cache.insert(pid, bytes);
        bytes
    }

    pub fn tree_footprint_gib(&mut self, root_pids: &[i32]) -> f64 {
        let mut visited: HashSet<i32> = HashSet::new();
        let mut stack: Vec<i32> = Vec::new();
        for &pid in root_pids {
            if pid <= 0 {
                continue;
            }
            #[cfg(target_os = "macos")]
            let exists = pid_alive(Some(pid))
                || darwin::list_child_pids(pid)
                    .map(|c| !c.is_empty())
                    .unwrap_or(false);
            #[cfg(not(target_os = "macos"))]
            let exists = self.known_pids.contains(&pid) || self.children.contains_key(&pid);

            if exists && visited.insert(pid) {
                stack.push(pid);
            }
        }

        let mut total_bytes: u64 = 0;
        while let Some(cur) = stack.pop() {
            total_bytes = total_bytes.saturating_add(self.pid_mem_bytes(cur));
            #[cfg(target_os = "macos")]
            {
                if let Ok(kids) = darwin::list_child_pids(cur) {
                    for child in kids {
                        if visited.insert(child) {
                            stack.push(child);
                        }
                    }
                }
            }
            #[cfg(not(target_os = "macos"))]
            {
                if let Some(kids) = self.children.get(&cur) {
                    for &child in kids {
                        if visited.insert(child) {
                            stack.push(child);
                        }
                    }
                }
            }
        }
        (total_bytes as f64) / GIB
    }
}

pub fn pid_alive(pid: Option<i32>) -> bool {
    let Some(p) = pid else {
        return false;
    };
    if p <= 0 {
        return false;
    }
    let rc = unsafe { libc::kill(p, 0) };
    if rc == 0 {
        return true;
    }
    std::io::Error::last_os_error().raw_os_error() == Some(libc::EPERM)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_system_gib_matches_vm_stat() {
        let native = measure_system_gib().expect("native measure_system_gib");
        let vmstat = measure_system_gib_vm_stat().expect("vm_stat measure_system_gib");
        assert!(native > 0.0);
        assert!(
            (native - vmstat).abs() < 0.5,
            "native={native:.4} vmstat={vmstat:.4}"
        );
    }

    #[test]
    fn test_self_and_child_tree_footprint() {
        let mut child = Command::new("/bin/sleep")
            .arg("5")
            .spawn()
            .expect("spawn sleep");
        let child_pid = child.id() as i32;
        let my_pid = std::process::id() as i32;

        #[cfg(target_os = "macos")]
        {
            let kids = darwin::list_child_pids(my_pid).expect("list_child_pids");
            assert!(
                kids.contains(&child_pid),
                "expected child {child_pid} in {kids:?}"
            );
        }

        let mut snap = ProcessSnapshot::take().expect("ProcessSnapshot::take");
        let gib = snap.tree_footprint_gib(&[my_pid]);
        assert!(gib > 0.0, "expected positive footprint, got {gib}");

        let _ = child.kill();
        let _ = child.wait();
    }
}
