//! Readings of the machine for the indexing brake: CPU time, available memory, temperature.
use crate::brake::Host;
use serde_json::Value;
use std::sync::LazyLock;
use std::time::Instant;

static STARTED: LazyLock<Instant> = LazyLock::new(Instant::now);

/// Starts the uptime clock.
pub fn start_clock() {
    LazyLock::force(&STARTED);
}

/// Tests only: `SCRYBE_HOST_BRAKE_TEST_SIGNALS` names a JSON file whose numbers replace the readings.
fn signal(name: &str) -> Option<f64> {
    let path = std::env::var("SCRYBE_HOST_BRAKE_TEST_SIGNALS").ok().filter(|p| !p.is_empty())?;
    serde_json::from_str::<Value>(&std::fs::read_to_string(path).ok()?).ok()?[name].as_f64()
}

pub fn uptime_ms() -> f64 {
    signal("uptimeMs").unwrap_or_else(|| STARTED.elapsed().as_secs_f64() * 1000.0)
}

pub fn rss_bytes() -> Option<f64> {
    signal("rssBytes").or_else(|| crate::phase::rss_bytes().map(|b| b as f64))
}

pub struct Machine;

impl Host for Machine {
    fn now_ms(&self) -> f64 {
        STARTED.elapsed().as_secs_f64() * 1000.0
    }

    fn cores(&self) -> usize {
        sys::cores().max(1)
    }

    fn cpu_ms(&self) -> Option<(f64, f64)> {
        Some((sys::busy_ms()?, sys::process_ms()?))
    }

    fn memory(&self) -> Option<(f64, f64)> {
        let (free, total) = sys::memory()?;
        Some((signal("freeBytes").unwrap_or(free), total))
    }

    fn temp_c(&self) -> Option<f64> {
        signal("tempC").or_else(sys::temp_c)
    }
}

#[cfg(unix)]
fn sysconf(name: libc::c_int) -> f64 {
    // SAFETY: sysconf has no preconditions.
    unsafe { libc::sysconf(name) as f64 }
}

#[cfg(unix)]
pub fn rusage_ms() -> Option<f64> {
    let mut usage: libc::rusage = unsafe { std::mem::zeroed() };
    // SAFETY: `usage` is a writable rusage.
    let ok = unsafe { libc::getrusage(libc::RUSAGE_SELF, &mut usage) } == 0;
    let ms = |t: libc::timeval| t.tv_sec as f64 * 1000.0 + t.tv_usec as f64 / 1000.0;
    ok.then(|| ms(usage.ru_utime) + ms(usage.ru_stime))
}

#[cfg(target_os = "linux")]
mod sys {
    use super::sysconf;
    pub use super::rusage_ms as process_ms;
    use std::fs::{read_dir, read_to_string};
    use std::path::Path;

    /// All of them, whatever share of them this process may use.
    pub fn cores() -> usize {
        sysconf(libc::_SC_NPROCESSORS_ONLN).max(1.0) as usize
    }

    pub fn busy_ms() -> Option<f64> {
        Some(busy_ticks(&read_to_string("/proc/stat").ok()?)? * 1000.0 / sysconf(libc::_SC_CLK_TCK))
    }

    /// user, nice, system and irq.
    pub fn busy_ticks(stat: &str) -> Option<f64> {
        let fields: Vec<f64> = stat.lines().next()?.strip_prefix("cpu ")?.split_whitespace().filter_map(|v| v.parse().ok()).collect();
        Some(fields.get(..3)?.iter().sum::<f64>() + fields.get(5)?)
    }

    pub fn memory() -> Option<(f64, f64)> {
        let info = read_to_string("/proc/meminfo").ok()?;
        let field = |name: &str| info.lines().find_map(|l| l.strip_prefix(name)?.split_whitespace().next()?.parse::<f64>().ok()).map(|kb| kb * 1024.0);
        Some((field("MemAvailable:")?, field("MemTotal:")?))
    }

    pub fn temp_c() -> Option<f64> {
        hottest(Path::new("/sys/class/hwmon"))
    }

    /// The hottest CPU sensor.
    pub fn hottest(root: &Path) -> Option<f64> {
        const CPU: [&str; 5] = ["coretemp", "k10temp", "cpu_thermal", "acpitz", "zenpower"];
        let names = |dir: &Path| read_dir(dir).into_iter().flatten().flatten().map(|e| (e.file_name().to_string_lossy().into_owned(), e.path())).collect::<Vec<_>>();
        let sensors = names(root).into_iter().filter(|(name, dir)| name.starts_with("hwmon") && read_to_string(dir.join("name")).is_ok_and(|n| CPU.iter().any(|c| n.contains(c))));
        let inputs = sensors.flat_map(|(_, dir)| names(&dir)).filter(|(name, _)| name.strip_prefix("temp").and_then(|n| n.strip_suffix("_input")).is_some_and(|n| !n.is_empty() && n.bytes().all(|b| b.is_ascii_digit())));
        inputs.filter_map(|(_, path)| read_to_string(path).ok()?.trim().parse::<f64>().ok()).map(|v| v / 1000.0).filter(|v| *v > 0.0).max_by(f64::total_cmp)
    }
}

#[cfg(target_os = "macos")]
mod sys {
    use super::sysconf;
    pub use super::rusage_ms as process_ms;
    use std::sync::LazyLock;

    /// Each call for the host port takes another reference to it, so it is asked for once.
    #[allow(deprecated)]
    static HOST: LazyLock<libc::mach_port_t> = LazyLock::new(|| unsafe { libc::mach_host_self() });

    pub fn cores() -> usize {
        sysconf(libc::_SC_NPROCESSORS_ONLN).max(1.0) as usize
    }

    pub fn busy_ms() -> Option<f64> {
        let mut load: libc::host_cpu_load_info = unsafe { std::mem::zeroed() };
        let mut count = libc::HOST_CPU_LOAD_INFO_COUNT as libc::mach_msg_type_number_t;
        // SAFETY: `load` holds `count` integers.
        let rc = unsafe { libc::host_statistics(*HOST, libc::HOST_CPU_LOAD_INFO, std::ptr::addr_of_mut!(load).cast(), &mut count) };
        // user, system, idle, nice.
        let [user, system, _, nice] = load.cpu_ticks.map(f64::from);
        (rc == 0).then(|| (user + system + nice) * 1000.0 / sysconf(libc::_SC_CLK_TCK))
    }

    /// Available counts what the system can reclaim at once. Free pages alone are always few on a Mac, and would
    /// read as memory running out.
    pub fn memory() -> Option<(f64, f64)> {
        let mut vm: libc::vm_statistics64 = unsafe { std::mem::zeroed() };
        let mut count = libc::HOST_VM_INFO64_COUNT;
        // SAFETY: `vm` holds `count` integers.
        let rc = unsafe { libc::host_statistics64(*HOST, libc::HOST_VM_INFO64, std::ptr::addr_of_mut!(vm).cast(), &mut count) };
        let page = sysconf(libc::_SC_PAGESIZE);
        (rc == 0).then(|| ((f64::from(vm.free_count) + f64::from(vm.inactive_count)) * page, sysconf(libc::_SC_PHYS_PAGES) * page))
    }

    pub fn temp_c() -> Option<f64> {
        None
    }
}

#[cfg(windows)]
mod sys {
    use windows_sys::Win32::Foundation::FILETIME;
    use windows_sys::Win32::System::SystemInformation::{GlobalMemoryStatusEx, MEMORYSTATUSEX};
    use windows_sys::Win32::System::Threading::{GetActiveProcessorCount, GetCurrentProcess, GetProcessTimes, GetSystemTimes};

    const ALL_GROUPS: u16 = 0xffff;
    const ZERO: FILETIME = FILETIME { dwLowDateTime: 0, dwHighDateTime: 0 };

    /// Counted in units of 100 ns.
    fn ms(t: FILETIME) -> f64 {
        ((u64::from(t.dwHighDateTime) << 32) | u64::from(t.dwLowDateTime)) as f64 / 10_000.0
    }

    pub fn cores() -> usize {
        // SAFETY: no preconditions.
        unsafe { GetActiveProcessorCount(ALL_GROUPS) as usize }
    }

    pub fn busy_ms() -> Option<f64> {
        let (mut idle, mut kernel, mut user) = (ZERO, ZERO, ZERO);
        // SAFETY: three writable FILETIMEs.
        let ok = unsafe { GetSystemTimes(&mut idle, &mut kernel, &mut user) };
        // Kernel time includes idle time.
        (ok != 0).then(|| ms(kernel) - ms(idle) + ms(user))
    }

    pub fn process_ms() -> Option<f64> {
        let (mut created, mut exited, mut kernel, mut user) = (ZERO, ZERO, ZERO, ZERO);
        // SAFETY: the pseudo-handle needs no closing; four writable FILETIMEs.
        let ok = unsafe { GetProcessTimes(GetCurrentProcess(), &mut created, &mut exited, &mut kernel, &mut user) };
        (ok != 0).then(|| ms(kernel) + ms(user))
    }

    pub fn memory() -> Option<(f64, f64)> {
        let mut status: MEMORYSTATUSEX = unsafe { std::mem::zeroed() };
        status.dwLength = std::mem::size_of::<MEMORYSTATUSEX>() as u32;
        // SAFETY: `dwLength` is set, as the call requires.
        let ok = unsafe { GlobalMemoryStatusEx(&mut status) };
        (ok != 0).then_some((status.ullAvailPhys as f64, status.ullTotalPhys as f64))
    }

    pub fn temp_c() -> Option<f64> {
        None
    }
}

#[cfg(not(any(target_os = "linux", target_os = "macos", windows)))]
mod sys {
    pub fn cores() -> usize {
        std::thread::available_parallelism().map_or(1, |n| n.get())
    }
    pub fn busy_ms() -> Option<f64> {
        None
    }
    pub fn process_ms() -> Option<f64> {
        None
    }
    pub fn memory() -> Option<(f64, f64)> {
        None
    }
    pub fn temp_c() -> Option<f64> {
        None
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn this_machine_can_be_read() {
        let (busy, own) = Machine.cpu_ms().unwrap();
        let began = Instant::now();
        while began.elapsed().as_millis() < 300 {
            std::hint::black_box(0);
        }
        let (busy_after, own_after) = Machine.cpu_ms().unwrap();
        assert!(own_after - own > 50.0, "{own} to {own_after}");
        assert!(busy_after - busy > 50.0, "{busy} to {busy_after}");
        assert!(busy > own);
        let (free, total) = Machine.memory().unwrap();
        assert!(free > 50e6 && free <= total && total > 1e9, "{free} of {total}");
        assert!(Machine.cores() >= 1);
    }

    /// Checks the reading against `vm_stat` and `sysctl`, and prints how a free-pages-only reading would compare.
    #[cfg(target_os = "macos")]
    #[test]
    fn macos_memory_matches_vm_stat() {
        let run = |cmd: &str, args: &[&str]| String::from_utf8(std::process::Command::new(cmd).args(args).output().unwrap().stdout).unwrap();
        let vm = run("vm_stat", &[]);
        let page: f64 = vm.split("page size of ").nth(1).and_then(|s| s.split_whitespace().next()).and_then(|n| n.parse().ok()).expect("page size");
        let pages = |label: &str| -> f64 { vm.lines().find(|l| l.starts_with(label)).and_then(|l| l.rsplit(':').next()).map(|n| n.trim().trim_end_matches('.').parse().unwrap()).unwrap_or_else(|| panic!("{label} in {vm}")) };
        let (free, inactive) = (pages("Pages free") * page, pages("Pages inactive") * page);
        let total: f64 = run("sysctl", &["-n", "hw.memsize"]).trim().parse().unwrap();
        let (available, read_total) = Machine.memory().unwrap();
        println!("macos memory: total {:.0} MB, free pages only {:.0} MB ({:.1}%), free + inactive {:.0} MB ({:.1}%), this build reads {:.0} MB", total / 1e6, free / 1e6, 100.0 * free / total, (free + inactive) / 1e6, 100.0 * (free + inactive) / total, available / 1e6);
        assert_eq!(read_total, total);
        let expected = free + inactive;
        assert!((available - expected).abs() < 0.1 * total, "read {available}, vm_stat {expected}, total {total}");
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn linux_files_are_read_as_the_kernel_writes_them() {
        assert_eq!(sys::busy_ticks("cpu  100 20 30 4000 50 6 7 0 0 0\ncpu0 1 1 1 1 1 1 1\n"), Some(156.0));
        assert_eq!(sys::busy_ticks("intr 5"), None);
        let root = std::env::temp_dir().join(format!("scrybe-hwmon-{}", std::process::id()));
        for (dir, name, file, value) in [("hwmon0", "nvme", "temp1_input", "99000"), ("hwmon1", "coretemp", "temp1_input", "61000"), ("hwmon1", "coretemp", "temp12_input", "64500"), ("hwmon1", "coretemp", "temp2_crit", "105000"), ("hwmon2", "acpitz", "temp1_input", "-5000"), ("other", "coretemp", "temp1_input", "90000")] {
            std::fs::create_dir_all(root.join(dir)).unwrap();
            std::fs::write(root.join(dir).join("name"), format!("{name}\n")).unwrap();
            std::fs::write(root.join(dir).join(file), format!("{value}\n")).unwrap();
        }
        assert_eq!(sys::hottest(&root), Some(64.5));
        assert_eq!(sys::hottest(&root.join("none")), None);
        let _ = std::fs::remove_dir_all(&root);
    }
}
