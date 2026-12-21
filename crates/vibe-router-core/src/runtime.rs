//! Hardware-aware adaptive runtime profiler and portable drive abstraction.
//!
//! Provides:
//!   * Runtime profiles: `Auto`, `Vps` (Disk-First, Ultra-Low RAM),
//!     `Portable` (RAM-First, Zero Flash Wear), and `Workstation`.
//!   * Automatic detection of host RAM, CPU cores, and USB portable drive markers.
//!   * Drive-letter independent path expansion and normalization (`{{PORTABLE_ROOT}}`).

use std::path::{Path, PathBuf};
use std::str::FromStr;

use serde::{Deserialize, Serialize};

/// Target operating profile for Vibe Router.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum RuntimeProfile {
    #[default]
    Auto,
    Vps,
    Portable,
    Workstation,
}

impl FromStr for RuntimeProfile {
    type Err = String;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        match s.trim().to_ascii_lowercase().as_str() {
            "auto" => Ok(RuntimeProfile::Auto),
            "vps" | "low-ram" | "disk-first" => Ok(RuntimeProfile::Vps),
            "portable" | "ram-first" | "usb" => Ok(RuntimeProfile::Portable),
            "workstation" | "desktop" | "server" => Ok(RuntimeProfile::Workstation),
            other => Err(format!("unknown runtime profile: `{other}`")),
        }
    }
}

impl std::fmt::Display for RuntimeProfile {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            RuntimeProfile::Auto => write!(f, "auto"),
            RuntimeProfile::Vps => write!(f, "vps"),
            RuntimeProfile::Portable => write!(f, "portable"),
            RuntimeProfile::Workstation => write!(f, "workstation"),
        }
    }
}

/// Resolved hardware capabilities and runtime parameters.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct HardwareProfile {
    /// Active effective profile.
    pub profile: RuntimeProfile,
    /// Total host physical RAM in Megabytes.
    pub total_ram_mb: u64,
    /// Available logical CPU cores.
    pub cpu_cores: usize,
    /// True if running from a portable environment (`.portable` marker or `portable_data/`).
    pub is_portable: bool,
    /// Absolute path to the root of the portable drive/directory if detected.
    pub portable_root: Option<String>,
    /// Effective cache capacity in MB for `vibe-router-cache`.
    pub cache_capacity_mb: usize,
    /// Default global cap on concurrently served inference
    /// requests when `server.max_concurrent_requests` is absent.
    /// Per-request resources are already bounded (32 MiB body,
    /// body-read deadline); without a count bound, N sleeping
    /// requests hold N handler tasks, upstream connections, and
    /// bodies — measured ~84 KB RSS + 2 FDs per idle request and
    /// ~5.9 MB per 1 MiB-body request, retained after disconnect.
    pub max_concurrent_requests: usize,
    /// Default budget, in MiB, on the summed declared request-body
    /// sizes of concurrently served inference requests when
    /// `server.max_concurrent_body_mb` is absent. The count cap
    /// alone admits `max_concurrent_requests` x the 32 MiB body
    /// limit (32 x 32 MiB = 1 GiB of bodies on VPS) before any
    /// JSON-parse expansion; this bounds the byte side while
    /// leaving small requests count-bound exactly as before
    /// (VPS: 32 requests averaging 2 MiB still fit the 64 MiB
    /// budget). A lone request is always admitted, even one
    /// larger than the whole budget.
    pub max_concurrent_body_mb: usize,
    /// Default cap on simultaneously accepted client connections
    /// when `server.max_connections` is absent. The request cap
    /// above cannot bound these: a connection that never sends
    /// headers sits pre-auth and pre-request, held only by the
    /// 30s header-read timeout, so the *count* within that
    /// window was unbounded — measured ~13 KiB RSS + 1 FD per
    /// idle/pre-header connection, and at a 1024 soft FD limit
    /// ~1,014 of them (a sustained ~34/s refresh) exhaust the
    /// process: legitimate clients hang in the accept backlog
    /// and no FD remains for upstream connections either. The
    /// defaults sit above `max_concurrent_requests` (every
    /// in-flight inference request holds one connection, and
    /// dashboard/models/admin traffic plus pooled idle
    /// keep-alive connections need headroom the request cap
    /// does not grant) while keeping the worst case — cap +
    /// one upstream connection per in-flight request + baseline
    /// FDs — under a 1024 soft limit on every profile.
    pub max_connections: usize,
    /// If true, use in-memory SQLite with periodic flush (zero flash wear on USB).
    pub memory_first_storage: bool,
}

/// Parse the `VIBE_ROUTER_PROFILE` value: `Ok(None)` when unset/empty,
/// `Err` with an operator-facing warning when set but unknown.
pub fn parse_profile_env(value: Option<&str>) -> Result<Option<RuntimeProfile>, String> {
    match value {
        None => Ok(None),
        Some(v) if v.trim().is_empty() => Ok(None),
        Some(v) => v
            .parse::<RuntimeProfile>()
            .map(Some)
            .map_err(|e| format!("ignoring invalid VIBE_ROUTER_PROFILE: {e}")),
    }
}

impl HardwareProfile {
    /// Detect hardware resources and resolve the active execution profile.
    pub fn detect(profile_override: Option<RuntimeProfile>) -> Self {
        let total_ram_mb = detect_ram_mb();
        let cpu_cores = std::thread::available_parallelism()
            .map(|n| n.get())
            .unwrap_or(4);
        let (is_portable, portable_root) = detect_portable_environment();

        let explicit_profile = profile_override
            .or_else(|| {
                // An invalid VIBE_ROUTER_PROFILE used to be silently
                // ignored (unlike --profile, which errors): warn loudly
                // and fall back to auto-detection.
                match parse_profile_env(std::env::var("VIBE_ROUTER_PROFILE").ok().as_deref()) {
                    Ok(profile) => profile,
                    Err(warning) => {
                        eprintln!("warning: {warning}; falling back to auto profile detection");
                        None
                    }
                }
            })
            .unwrap_or(RuntimeProfile::Auto);

        let effective_profile = match explicit_profile {
            RuntimeProfile::Vps => RuntimeProfile::Vps,
            RuntimeProfile::Portable => RuntimeProfile::Portable,
            RuntimeProfile::Workstation => RuntimeProfile::Workstation,
            RuntimeProfile::Auto => {
                if is_portable {
                    if total_ram_mb >= 4096 {
                        RuntimeProfile::Portable
                    } else {
                        RuntimeProfile::Vps
                    }
                } else if total_ram_mb < 1024 {
                    RuntimeProfile::Vps
                } else {
                    RuntimeProfile::Workstation
                }
            }
        };

        let (
            cache_capacity_mb,
            memory_first_storage,
            max_concurrent_requests,
            max_concurrent_body_mb,
            max_connections,
        ) = match effective_profile {
            // 4MB cache, low RSS; 32 in flight bounds idle-request
            // RSS/FDs on a small VPS while leaving headroom for
            // parallel agents. 128 connections = 4x the request
            // cap: the fixed dashboard/admin/pooled-idle overhead
            // does not shrink with the profile, so the smallest
            // profile gets the largest ratio (worst case ~170 FDs
            // including upstream connections).
            RuntimeProfile::Vps => (4, false, 32, 64, 128),
            // 256MB cache, RAM-first zero wear. 256 connections =
            // 2x the request cap (worst case ~394 FDs).
            RuntimeProfile::Portable => (256, true, 128, 256, 256),
            // 512 connections = 2x the request cap (worst case
            // ~778 FDs, still under a 1024 soft limit — Auto
            // resolves here on any >=1 GiB non-portable host,
            // including small VPSes that keep that limit).
            RuntimeProfile::Workstation | RuntimeProfile::Auto => (256, false, 256, 512, 512),
        };

        Self {
            profile: effective_profile,
            total_ram_mb,
            cpu_cores,
            is_portable,
            portable_root,
            cache_capacity_mb,
            memory_first_storage,
            max_concurrent_requests,
            max_concurrent_body_mb,
            max_connections,
        }
    }

    /// Expand any `{{PORTABLE_ROOT}}` placeholder into the concrete runtime path.
    pub fn expand_path(&self, raw: &str) -> String {
        expand_portable_path(raw, self.portable_root.as_deref())
    }

    /// Normalize an absolute path on a portable drive to use `{{PORTABLE_ROOT}}`.
    pub fn normalize_path(&self, path: &str) -> String {
        normalize_to_portable(path, self.portable_root.as_deref())
    }
}

/// Whether a process with `pid` exists, via `sysinfo`'s
/// native per-platform probe (already a core dependency
/// for RAM detection; no unsafe code here, no new crates).
/// Wave 80 batch C: the instance-lock liveness check read
/// `/proc/{pid}`, which does not exist on macOS, so every
/// macOS lockfile read as stale and was deleted even while
/// its holder was serving. One code path on every platform
/// keeps the behaviour identical and testable. Only called
/// on lock contention at startup, never on a request path.
pub fn pid_is_alive(pid: u32) -> bool {
    if pid == 0 {
        return false;
    }
    let pid = sysinfo::Pid::from_u32(pid);
    let mut sys = sysinfo::System::new();
    sys.refresh_processes_specifics(
        sysinfo::ProcessesToUpdate::Some(&[pid]),
        true,
        sysinfo::ProcessRefreshKind::new(),
    );
    sys.process(pid).is_some()
}

/// Detect effective system RAM in Megabytes without unsafe code.
///
/// Host RAM comes from `sysinfo`, which calls the native API on each
/// platform (`GlobalMemoryStatusEx` on Windows, `sysctl hw.memsize`
/// on macOS, `/proc/meminfo` on Linux), so Windows reports actual
/// RAM rather than a hardcoded guess. On Linux the cgroup memory
/// limit caps it: a container limited to 512 MiB on a 64 GiB host
/// must profile as 512 MiB, not as a workstation — effective RAM is
/// `min(host, limit)`. `VIBE_ROUTER_RAM_MB` overrides detection
/// entirely for testing.
pub fn detect_ram_mb() -> u64 {
    if let Ok(v) = std::env::var("VIBE_ROUTER_RAM_MB") {
        if let Ok(mb) = v.parse::<u64>() {
            return mb;
        }
    }

    let host_mb = detect_host_ram_mb();
    #[cfg(target_os = "linux")]
    let host_mb = effective_ram_mb(host_mb, cgroup_memory_limit_bytes());
    host_mb
}

fn detect_host_ram_mb() -> u64 {
    let mut sys = sysinfo::System::new();
    sys.refresh_memory();
    let bytes = sys.total_memory();
    if bytes > 0 {
        return bytes / 1024 / 1024;
    }

    // Linux fallback if sysinfo could not read memory.
    #[cfg(target_os = "linux")]
    {
        if let Ok(content) = std::fs::read_to_string("/proc/meminfo") {
            for line in content.lines() {
                if line.starts_with("MemTotal:") {
                    let parts: Vec<&str> = line.split_whitespace().collect();
                    if parts.len() >= 2 {
                        if let Ok(kb) = parts[1].parse::<u64>() {
                            return kb / 1024;
                        }
                    }
                }
            }
        }
    }

    // Last-resort default for environments where detection is unavailable.
    8192
}

/// Parse a cgroup memory-limit file body (`memory.max` v2 or
/// `memory.limit_in_bytes` v1) into a byte limit. `max`, empty,
/// unparseable, and zero mean "no usable limit stated" (`None`);
/// the v1 unlimited sentinel parses as a huge number and is
/// neutralized by the `min` in [`effective_ram_mb`].
#[cfg(any(target_os = "linux", test))]
fn parse_cgroup_memory_limit(content: &str) -> Option<u64> {
    let trimmed = content.trim();
    if trimmed.is_empty() || trimmed.eq_ignore_ascii_case("max") {
        return None;
    }
    trimmed.parse::<u64>().ok().filter(|&bytes| bytes > 0)
}

/// Effective RAM: the host figure capped by a cgroup limit when one
/// is stated, never below 1 MiB (a sub-MiB limit is a broken
/// declaration, and 0 would poison every profile threshold).
#[cfg(any(target_os = "linux", test))]
fn effective_ram_mb(host_mb: u64, limit_bytes: Option<u64>) -> u64 {
    match limit_bytes {
        Some(bytes) => host_mb.min(bytes / 1024 / 1024).max(1),
        None => host_mb,
    }
}

/// The tightest cgroup memory limit applying to this process, in
/// bytes: the v2 `memory.max` and v1 `memory.limit_in_bytes` at the
/// cgroup root and at this process's own cgroup path (a systemd
/// slice limit lives on the subpath, not the root).
#[cfg(target_os = "linux")]
fn cgroup_memory_limit_bytes() -> Option<u64> {
    let mut candidates: Vec<String> = vec![
        "/sys/fs/cgroup/memory.max".to_string(),
        "/sys/fs/cgroup/memory/memory.limit_in_bytes".to_string(),
    ];
    if let Ok(proc_cgroup) = std::fs::read_to_string("/proc/self/cgroup") {
        for line in proc_cgroup.lines() {
            // v2: "0::/user.slice/..."; v1: "12:memory:/docker/...".
            let mut parts = line.splitn(3, ':');
            let (Some(_id), Some(controllers), Some(path)) =
                (parts.next(), parts.next(), parts.next())
            else {
                continue;
            };
            let path = path.trim();
            if !path.starts_with('/') || path.split('/').any(|c| c == "..") || path == "/" {
                continue;
            }
            if controllers.is_empty() {
                candidates.push(format!("/sys/fs/cgroup{path}/memory.max"));
            } else if controllers.split(',').any(|c| c == "memory") {
                candidates.push(format!("/sys/fs/cgroup/memory{path}/memory.limit_in_bytes"));
            }
        }
    }
    candidates
        .iter()
        .filter_map(|path| std::fs::read_to_string(path).ok())
        .filter_map(|content| parse_cgroup_memory_limit(&content))
        .min()
}

/// Detect if the binary is running in a portable installation.
pub fn detect_portable_environment() -> (bool, Option<String>) {
    // Check current working directory first
    if Path::new(".portable").exists() || Path::new("portable_data").is_dir() {
        if let Ok(cwd) = std::env::current_dir() {
            return (true, Some(clean_path_str(&cwd)));
        }
    }

    // Check directory of executable
    if let Ok(exe_path) = std::env::current_exe() {
        if let Some(parent) = exe_path.parent() {
            if parent.join(".portable").exists() || parent.join("portable_data").is_dir() {
                return (true, Some(clean_path_str(parent)));
            }
        }
    }

    (false, None)
}

fn clean_path_str(path: &Path) -> String {
    path.to_string_lossy().replace('\\', "/")
}

/// Replace `{{PORTABLE_ROOT}}` in `path` with the actual portable root.
///
/// With no root detected the placeholder is left unexpanded (and a
/// warning printed): silently rebasing to `.` used to point the
/// database at whatever directory the process happened to start in,
/// while an unexpanded placeholder fails visibly at open time.
pub fn expand_portable_path(path: &str, portable_root: Option<&str>) -> String {
    if !path.contains("{{PORTABLE_ROOT}}") {
        return path.to_string();
    }
    match portable_root {
        Some(root) => path.replace("{{PORTABLE_ROOT}}", root),
        None => {
            eprintln!(
                "warning: path `{path}` uses {{{{PORTABLE_ROOT}}}} but no portable                  root was detected; leaving it unexpanded"
            );
            path.to_string()
        }
    }
}

/// Replace the concrete portable root prefix with `{{PORTABLE_ROOT}}`.
///
/// The root must match at a path boundary: `E:/VibeRouterEvil` is
/// not inside root `E:/VibeRouter`. Windows-style paths (drive
/// letter or backslashes) compare case-insensitively, as the
/// filesystem they name does; POSIX paths stay case-sensitive.
pub fn normalize_to_portable(path: &str, portable_root: Option<&str>) -> String {
    let Some(root) = portable_root else {
        return path.to_string();
    };
    let normalized_path = path.replace('\\', "/");
    let normalized_root = root.replace('\\', "/");
    let root = normalized_root.trim_end_matches('/');
    if root.is_empty() {
        return path.to_string();
    }
    let windows_style = |p: &str| {
        p.as_bytes().get(1) == Some(&b':')
            && p.as_bytes()
                .first()
                .is_some_and(|b| b.is_ascii_alphabetic())
    };
    let case_insensitive =
        windows_style(&normalized_path) || windows_style(root) || path.contains('\\');
    let prefix_matches = normalized_path.get(..root.len()).is_some_and(|prefix| {
        if case_insensitive {
            prefix.eq_ignore_ascii_case(root)
        } else {
            prefix == root
        }
    });
    if !prefix_matches {
        return path.to_string();
    }
    let suffix = &normalized_path[root.len()..];
    if suffix.is_empty() {
        return "{{PORTABLE_ROOT}}".to_string();
    }
    match suffix.strip_prefix('/') {
        Some(rest) if !rest.is_empty() => format!("{{{{PORTABLE_ROOT}}}}/{rest}"),
        // No separator after the root: a sibling sharing a string
        // prefix, not a path inside the root.
        _ => path.to_string(),
    }
}

/// Setup portable temp directory inside `portable_data/tmp` to maintain zero host footprint.
pub fn setup_portable_temp(portable_root: Option<&str>) -> Option<PathBuf> {
    let root = portable_root?;
    let tmp = Path::new(root).join("portable_data").join("tmp");
    if std::fs::create_dir_all(&tmp).is_ok() {
        std::env::set_var("TMP", &tmp);
        std::env::set_var("TEMP", &tmp);
        Some(tmp)
    } else {
        None
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn pid_is_alive_sees_self_and_not_a_huge_pid() {
        // Wave 80 batch C: /proc does not exist on macOS.
        assert!(pid_is_alive(std::process::id()));
        assert!(!pid_is_alive(999_999_999));
        assert!(!pid_is_alive(0));
    }

    #[test]
    fn test_hardware_profiler_detection() {
        let hp = HardwareProfile::detect(Some(RuntimeProfile::Workstation));
        assert_eq!(hp.profile, RuntimeProfile::Workstation);
        assert!(hp.total_ram_mb > 0);
        assert!(hp.cpu_cores > 0);
        assert_eq!(hp.cache_capacity_mb, 256);
        assert!(!hp.memory_first_storage);
        assert_eq!(hp.max_concurrent_requests, 256);
        assert_eq!(hp.max_concurrent_body_mb, 512);
        assert_eq!(hp.max_connections, 512);
    }

    #[test]
    fn test_vps_profile_tunables() {
        let hp = HardwareProfile::detect(Some(RuntimeProfile::Vps));
        assert_eq!(hp.profile, RuntimeProfile::Vps);
        assert_eq!(hp.cache_capacity_mb, 4);
        assert!(!hp.memory_first_storage);
        assert_eq!(hp.max_concurrent_requests, 32);
        assert_eq!(hp.max_concurrent_body_mb, 64);
        assert_eq!(hp.max_connections, 128);
    }

    #[test]
    fn test_portable_profile_tunables() {
        let hp = HardwareProfile::detect(Some(RuntimeProfile::Portable));
        assert_eq!(hp.profile, RuntimeProfile::Portable);
        assert_eq!(hp.cache_capacity_mb, 256);
        assert!(hp.memory_first_storage);
        assert_eq!(hp.max_concurrent_requests, 128);
        assert_eq!(hp.max_concurrent_body_mb, 256);
        assert_eq!(hp.max_connections, 256);
    }

    #[test]
    fn test_expand_portable_path() {
        let raw = "{{PORTABLE_ROOT}}/data/vibe-router.db";
        let expanded = expand_portable_path(raw, Some("E:/VibeRouter"));
        assert_eq!(expanded, "E:/VibeRouter/data/vibe-router.db");

        let no_placeholder = "C:/local/data.db";
        assert_eq!(
            expand_portable_path(no_placeholder, Some("E:/")),
            no_placeholder
        );
    }

    #[test]
    fn test_normalize_to_portable() {
        let abs = "E:/VibeRouter/data/vibe-router.db";
        let norm = normalize_to_portable(abs, Some("E:/VibeRouter"));
        assert_eq!(norm, "{{PORTABLE_ROOT}}/data/vibe-router.db");

        let win_abs = "E:\\VibeRouter\\config\\vibe.toml";
        let norm2 = normalize_to_portable(win_abs, Some("E:/VibeRouter"));
        assert_eq!(norm2, "{{PORTABLE_ROOT}}/config/vibe.toml");
    }

    #[test]
    fn expand_without_root_leaves_placeholder_unexpanded() {
        // M7: silently rebasing to "." hid a missing portable root;
        // the placeholder must survive so the failure is visible.
        let raw = "{{PORTABLE_ROOT}}/data/vibe-router.db";
        assert_eq!(expand_portable_path(raw, None), raw);
    }

    #[test]
    fn normalize_requires_path_boundary() {
        // M7: a sibling directory sharing the root as a string
        // prefix is not inside the portable root.
        assert_eq!(
            normalize_to_portable("E:/VibeRouterEvil/data.db", Some("E:/VibeRouter")),
            "E:/VibeRouterEvil/data.db"
        );
        assert_eq!(
            normalize_to_portable("E:/VibeRouter", Some("E:/VibeRouter")),
            "{{PORTABLE_ROOT}}"
        );
        assert_eq!(
            normalize_to_portable("E:/VibeRouter/data.db", Some("E:/VibeRouter/")),
            "{{PORTABLE_ROOT}}/data.db"
        );
    }

    #[test]
    fn normalize_windows_paths_case_insensitively() {
        assert_eq!(
            normalize_to_portable("e:\\viberouter\\data\\db", Some("E:/VibeRouter")),
            "{{PORTABLE_ROOT}}/data/db"
        );
        // POSIX paths stay case-sensitive.
        assert_eq!(
            normalize_to_portable("/srv/VibeRouter/data.db", Some("/srv/viberouter")),
            "/srv/VibeRouter/data.db"
        );
    }

    #[test]
    fn cgroup_memory_limit_parsing() {
        // M6: v2 "max" and v1 sentinel mean unlimited; a real limit
        // caps effective RAM at min(host, limit).
        assert_eq!(parse_cgroup_memory_limit("max\n"), None);
        assert_eq!(parse_cgroup_memory_limit(""), None);
        assert_eq!(parse_cgroup_memory_limit("0"), None);
        assert_eq!(parse_cgroup_memory_limit("536870912\n"), Some(536_870_912));
        assert_eq!(effective_ram_mb(8192, Some(512 * 1024 * 1024)), 512);
        assert_eq!(effective_ram_mb(8192, None), 8192);
        assert_eq!(effective_ram_mb(512, Some(8 * 1024 * 1024 * 1024)), 512);
        // v1 unlimited sentinel is far above any host: min() keeps host.
        assert_eq!(
            effective_ram_mb(8192, parse_cgroup_memory_limit("9223372036854771712")),
            8192
        );
    }

    #[test]
    fn profile_env_parsing_warns_on_invalid() {
        assert_eq!(parse_profile_env(None).unwrap(), None);
        assert_eq!(parse_profile_env(Some("  ")).unwrap(), None);
        assert_eq!(
            parse_profile_env(Some("vps")).unwrap(),
            Some(RuntimeProfile::Vps)
        );
        let err = parse_profile_env(Some("bogus")).unwrap_err();
        assert!(err.contains("VIBE_ROUTER_PROFILE"), "{err}");
    }
}
