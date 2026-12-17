//! Boot health checks for Pond OS.

use std::fs;
use std::path::{Path, PathBuf};

pub struct CheckOutcome {
    pub name: &'static str,
    pub description: String,
    pub result: Result<(), String>,
}

/// Parse `/proc/mounts` (or a fixture) and require `/` to be mounted `rw`.
pub fn root_is_rw(mounts_path: &Path) -> Result<(), String> {
    let content = fs::read_to_string(mounts_path)
        .map_err(|e| format!("cannot read {}: {}", mounts_path.display(), e))?;
    for line in content.lines() {
        let mut fields = line.split_whitespace();
        let _device = fields.next();
        let mount_point = fields.next();
        let _fstype = fields.next();
        let options = fields.next();
        if mount_point == Some("/") {
            if let Some(options) = options {
                if options.split(',').any(|opt| opt == "rw") {
                    return Ok(());
                }
                return Err(format!("/ is not mounted rw (options: {})", options));
            }
            return Err("/ mount entry has no options field".to_string());
        }
    }
    Err(format!(
        "no / mount entry found in {}",
        mounts_path.display()
    ))
}

pub fn vmlinuz_path(root: &Path, kver: &str) -> PathBuf {
    root.join("usr")
        .join("lib")
        .join("modules")
        .join(kver)
        .join("vmlinuz")
}

fn valid_kver(kver: &str) -> bool {
    !kver.is_empty() && !kver.contains('/') && kver != "." && kver != ".."
}

/// Require `<root>/usr/lib/modules/<kver>/vmlinuz` to exist as a file.
pub fn vmlinuz_exists(root: &Path, kver: &str) -> Result<(), String> {
    if !valid_kver(kver) {
        return Err(format!("invalid kernel version '{}'", kver));
    }
    let path = vmlinuz_path(root, kver);
    if path.is_file() {
        Ok(())
    } else {
        Err(format!("missing kernel image {}", path.display()))
    }
}

/// NVIDIA userspace driver versions installed under `root/usr/lib*`.
fn nvidia_userspace_versions(root: &Path) -> Vec<String> {
    const PREFIXES: [&str; 3] = [
        "libnvidia-glcore.so.",
        "libGLX_nvidia.so.",
        "libnvidia-ml.so.",
    ];
    let lib_dirs = [root.join("usr").join("lib"), root.join("usr").join("lib64")];
    let mut versions: Vec<String> = Vec::new();
    for dir in &lib_dirs {
        let entries = match fs::read_dir(dir) {
            Ok(entries) => entries,
            Err(_) => continue,
        };
        for entry in entries.flatten() {
            let name = entry.file_name().to_string_lossy().to_string();
            for prefix in PREFIXES {
                if let Some(ver) = name.strip_prefix(prefix) {
                    if ver.contains('.') {
                        versions.push(ver.to_string());
                    }
                }
            }
        }
    }
    versions.sort();
    versions.dedup();
    versions
}

fn nvidia_gpu_devices(root: &Path) -> Vec<PathBuf> {
    let devices = root.join("sys").join("bus").join("pci").join("devices");
    let entries = match fs::read_dir(&devices) {
        Ok(entries) => entries,
        Err(_) => return Vec::new(),
    };
    let mut found = Vec::new();
    for entry in entries.flatten() {
        let device = entry.path();
        let vendor = fs::read_to_string(device.join("vendor")).unwrap_or_default();
        if !vendor.trim().eq_ignore_ascii_case("0x10de") {
            continue;
        }
        let class = fs::read_to_string(device.join("class")).unwrap_or_default();
        if class.trim().starts_with("0x03") {
            found.push(device);
        }
    }
    found
}

/// True when an NVIDIA display/3D PCI device is present under `root`.
fn nvidia_gpu_present(root: &Path) -> bool {
    !nvidia_gpu_devices(root).is_empty()
}

/// True when every NVIDIA display/3D GPU is bound to the nouveau driver.
fn nvidia_gpu_uses_nouveau(root: &Path) -> bool {
    let devices = nvidia_gpu_devices(root);
    if devices.is_empty() {
        return false;
    }
    devices.iter().all(|device| {
        fs::read_link(device.join("driver"))
            .ok()
            .and_then(|target| {
                target
                    .file_name()
                    .map(|name| name.to_string_lossy() == "nouveau")
            })
            .unwrap_or(false)
    })
}

/// True when the nvidia kernel module is installed for the running kernel.
fn nvidia_module_available(root: &Path, kver: &str) -> bool {
    if !valid_kver(kver) {
        return false;
    }
    let module_dirs = [
        root.join("usr/lib/modules").join(kver).join("extramodules"),
        root.join("usr/lib/modules")
            .join(kver)
            .join("kernel/drivers/video"),
    ];
    for dir in module_dirs {
        for suffix in ["ko", "ko.zst", "ko.xz", "ko.gz"] {
            if dir.join(format!("nvidia.{suffix}")).is_file() {
                return true;
            }
        }
    }
    false
}

/// True when a kernel command-line blacklist option names nvidia in a
/// comma-separated module list.
fn cmdline_blacklists_nvidia(cmdline: &str) -> bool {
    const PREFIXES: [&str; 3] = [
        "module_blacklist=",
        "modprobe.blacklist=",
        "rd.driver.blacklist=",
    ];
    cmdline.split_whitespace().any(|arg| {
        PREFIXES.iter().any(|prefix| {
            arg.strip_prefix(prefix)
                .is_some_and(|list| list.split(',').any(|module| module.trim() == "nvidia"))
        })
    })
}

fn modprobe_line_disables_nvidia(line: &str) -> bool {
    let line = line.split('#').next().unwrap_or("").trim();
    let tokens: Vec<&str> = line.split_whitespace().collect();
    match tokens.as_slice() {
        ["blacklist", module] if *module == "nvidia" => true,
        ["alias", module, alias] if *module == "nvidia" && *alias == "off" => true,
        ["install", module, command, ..] if *module == "nvidia" => matches!(
            *command,
            "/bin/false" | "/usr/bin/false" | "/bin/true" | "/usr/bin/true"
        ),
        _ => false,
    }
}

/// Return active `*.conf` paths across `modprobe.d(5)` search directories in
/// precedence order, skipping backups and letting higher-priority filenames
/// shadow lower-priority ones.
fn effective_modprobe_conf_files(root: &Path) -> Vec<std::path::PathBuf> {
    let mut seen = std::collections::BTreeSet::new();
    let mut files = Vec::new();
    for rel_dir in [
        "etc/modprobe.d",
        "run/modprobe.d",
        "usr/local/lib/modprobe.d",
        "usr/lib/modprobe.d",
    ] {
        let entries = match fs::read_dir(root.join(rel_dir)) {
            Ok(entries) => entries,
            Err(_) => continue,
        };
        let mut dir_entries: Vec<_> = entries.flatten().collect();
        dir_entries.sort_by_key(|entry| entry.file_name());
        for entry in dir_entries {
            let path = entry.path();
            if path.extension().and_then(|ext| ext.to_str()) != Some("conf") {
                continue;
            }
            if !seen.insert(entry.file_name()) {
                continue;
            }
            files.push(path);
        }
    }
    files
}

/// True when the user or kernel command line explicitly disables nvidia.
fn nvidia_explicitly_disabled(root: &Path) -> bool {
    if let Ok(cmdline) = fs::read_to_string(root.join("proc/cmdline")) {
        if cmdline_blacklists_nvidia(&cmdline) {
            return true;
        }
    }
    for path in effective_modprobe_conf_files(root) {
        let Ok(content) = fs::read_to_string(path) else {
            continue;
        };
        if content.lines().any(modprobe_line_disables_nvidia) {
            return true;
        }
    }
    false
}

/// True when NVIDIA is intentionally inactive:
/// - no NVIDIA display/3D GPU is present,
/// - NVIDIA is explicitly disabled on the kernel command line or in
///   modprobe.d, or
/// - every NVIDIA GPU is bound to the nouveau driver.
///
/// A missing nvidia.ko is not enough to call the configuration intentionally
/// inactive: it can also mean the kernel module failed to build or install
/// for the running kernel.
///
/// Keep this policy in sync with package-manager `libpm/src/update.rs`.
fn nvidia_intentionally_inactive(root: &Path) -> bool {
    !nvidia_gpu_present(root) || nvidia_explicitly_disabled(root) || nvidia_gpu_uses_nouveau(root)
}

/// Require NVIDIA userspace and kernel driver versions to agree.
///
/// Supported Pond configurations:
/// - No NVIDIA userspace libraries installed: healthy.
/// - NVIDIA userspace libraries installed and the `nvidia` module loaded:
///   `/sys/module/nvidia/version` must match an installed
///   `libnvidia-glcore.so.<version>`.
/// - NVIDIA userspace libraries installed but the module is not loaded:
///   healthy only when the driver is intentionally inactive (no NVIDIA GPU,
///   nvidia is explicitly disabled, or every NVIDIA GPU is bound to
///   nouveau). A missing module for the running kernel is a failure, not
///   intentional inactivity.
pub fn nvidia_matches(root: &Path, kver: &str) -> Result<(), String> {
    let version_file = root
        .join("sys")
        .join("module")
        .join("nvidia")
        .join("version");
    let installed_versions = nvidia_userspace_versions(root);

    if installed_versions.is_empty() {
        if !version_file.exists() {
            return Ok(());
        }
        let version = fs::read_to_string(&version_file)
            .map_err(|e| format!("cannot read {}: {}", version_file.display(), e))?
            .trim()
            .to_string();
        if version.is_empty() {
            return Err(format!("{} is empty", version_file.display()));
        }
        return Err(format!(
            "NVIDIA module version {} is loaded but no libnvidia-glcore.so.* is installed",
            version
        ));
    }

    if !version_file.exists() {
        if nvidia_intentionally_inactive(root) {
            return Ok(());
        }
        let found: Vec<String> = installed_versions
            .iter()
            .map(|ver| format!("libnvidia-glcore.so.{}", ver))
            .collect();
        if nvidia_module_available(root, kver) {
            return Err(format!(
                "NVIDIA driver is installed ({}) but {} is missing; the nvidia kernel module is not loaded",
                found.join(", "),
                version_file.display()
            ));
        }
        return Err(format!(
            "NVIDIA driver is installed ({}) but the nvidia kernel module is missing for kernel {} and NVIDIA is not disabled",
            found.join(", "),
            kver
        ));
    }

    let version = fs::read_to_string(&version_file)
        .map_err(|e| format!("cannot read {}: {}", version_file.display(), e))?
        .trim()
        .to_string();
    if version.is_empty() {
        return Err(format!("{} is empty", version_file.display()));
    }

    if installed_versions
        .iter()
        .any(|installed| installed == &version)
    {
        return Ok(());
    }
    Err(format!(
        "NVIDIA module version {} does not match libnvidia-glcore.so.{} (found versions: {})",
        version,
        version,
        installed_versions.join(", ")
    ))
}

pub fn run_checks(root: &Path, kver: &str, mounts_path: &Path) -> Vec<CheckOutcome> {
    vec![
        CheckOutcome {
            name: "root_rw",
            description: format!("/ mounted rw ({})", mounts_path.display()),
            result: root_is_rw(mounts_path),
        },
        CheckOutcome {
            name: "vmlinuz",
            description: format!("kernel image {}", vmlinuz_path(root, kver).display()),
            result: vmlinuz_exists(root, kver),
        },
        CheckOutcome {
            name: "nvidia",
            description: format!("NVIDIA module/library match under {}", root.display()),
            result: nvidia_matches(root, kver),
        },
    ]
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicU64, Ordering};
    use std::time::{SystemTime, UNIX_EPOCH};

    static TEMP_COUNTER: AtomicU64 = AtomicU64::new(0);

    fn temp_root(tag: &str) -> PathBuf {
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let count = TEMP_COUNTER.fetch_add(1, Ordering::SeqCst);
        let dir = std::env::temp_dir().join(format!(
            "pond-health-{}-{}-{}-{}",
            tag,
            std::process::id(),
            nanos,
            count
        ));
        fs::create_dir_all(&dir).unwrap();
        dir
    }

    fn write_file(path: &Path, content: &str) {
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(path, content).unwrap();
    }

    fn add_nvidia_gpu(root: &Path) {
        let device = root.join("sys/bus/pci/devices/0000:01:00.0");
        write_file(&device.join("vendor"), "0x10de\n");
        write_file(&device.join("class"), "0x030000\n");
    }

    fn add_nvidia_module(root: &Path, kver: &str) {
        let module = root
            .join("usr/lib/modules")
            .join(kver)
            .join("extramodules/nvidia.ko.zst");
        write_file(&module, "module");
    }

    fn add_nvidia_userspace(root: &Path, version: &str) {
        let lib = root
            .join("usr/lib")
            .join(format!("libnvidia-glcore.so.{version}"));
        write_file(&lib, "driver");
    }

    fn add_loaded_nvidia_module(root: &Path, version: &str) {
        write_file(
            &root.join("sys/module/nvidia/version"),
            &format!("{version}\n"),
        );
    }

    #[cfg(unix)]
    fn add_nouveau_driver(root: &Path) {
        use std::os::unix::fs::symlink;
        let device = root.join("sys/bus/pci/devices/0000:01:00.0");
        let driver = root.join("sys/bus/pci/drivers/nouveau");
        fs::create_dir_all(&driver).unwrap();
        symlink(&driver, device.join("driver")).unwrap();
    }

    #[test]
    fn mount_options_are_checked() {
        let dir = temp_root("mounts");
        let rw = dir.join("mounts_rw");
        let ro = dir.join("mounts_ro");
        fs::write(&rw, "overlay / overlay rw,relatime 0 0\n").unwrap();
        fs::write(&ro, "overlay / overlay ro,relatime 0 0\n").unwrap();
        assert!(root_is_rw(&rw).is_ok());
        assert!(root_is_rw(&ro).is_err());
        assert!(root_is_rw(&dir.join("missing")).is_err());
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn vmlinuz_must_exist() {
        let dir = temp_root("vmlinuz");
        assert!(vmlinuz_exists(&dir, "7.3.8-pond1").is_err());
        let kernel_dir = dir.join("usr/lib/modules/7.3.8-pond1");
        fs::create_dir_all(&kernel_dir).unwrap();
        fs::write(kernel_dir.join("vmlinuz"), b"kernel").unwrap();
        assert!(vmlinuz_exists(&dir, "7.3.8-pond1").is_ok());
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn no_nvidia_driver_is_healthy() {
        let dir = temp_root("nvidia-none");
        assert!(nvidia_matches(&dir, "7.3.8-pond1").is_ok());
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn nvidia_version_must_match_when_loaded() {
        let dir = temp_root("nvidia-match");
        let kver = "7.3.8-pond1";
        add_nvidia_userspace(&dir, "570.124.04");
        add_loaded_nvidia_module(&dir, "570.124.04");
        assert!(nvidia_matches(&dir, kver).is_ok());

        add_loaded_nvidia_module(&dir, "565.1");
        assert!(nvidia_matches(&dir, kver).is_err());

        add_nvidia_userspace(&dir, "565.1");
        assert!(nvidia_matches(&dir, kver).is_ok());
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn loaded_module_without_userspace_fails() {
        let dir = temp_root("nvidia-no-userspace");
        add_loaded_nvidia_module(&dir, "570.124.04");
        assert!(nvidia_matches(&dir, "7.3.8-pond1").is_err());
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn nvidia_installed_but_module_not_loaded_fails_when_active() {
        let dir = temp_root("nvidia-not-loaded");
        let kver = "7.3.8-pond1";
        add_nvidia_userspace(&dir, "570.124.04");
        add_nvidia_gpu(&dir);
        add_nvidia_module(&dir, kver);

        let error = nvidia_matches(&dir, kver).unwrap_err();
        assert!(
            error.contains("nvidia kernel module is not loaded"),
            "unexpected error: {error}"
        );
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn nvidia_userspace_without_gpu_is_intentionally_inactive() {
        let dir = temp_root("nvidia-no-gpu");
        let kver = "7.3.8-pond1";
        add_nvidia_userspace(&dir, "570.124.04");
        add_nvidia_module(&dir, kver);
        assert!(nvidia_matches(&dir, kver).is_ok());
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn nvidia_userspace_with_missing_kernel_module_fails_when_active() {
        let dir = temp_root("nvidia-no-module");
        let kver = "7.3.8-pond1";
        add_nvidia_userspace(&dir, "570.124.04");
        add_nvidia_gpu(&dir);
        let error = nvidia_matches(&dir, kver).unwrap_err();
        assert!(
            error.contains("nvidia kernel module is missing for kernel"),
            "unexpected error: {error}"
        );
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    #[cfg(unix)]
    fn nvidia_userspace_with_nouveau_bound_is_intentionally_inactive() {
        let dir = temp_root("nvidia-nouveau");
        let kver = "7.3.8-pond1";
        add_nvidia_userspace(&dir, "570.124.04");
        add_nvidia_gpu(&dir);
        add_nouveau_driver(&dir);
        assert!(nvidia_matches(&dir, kver).is_ok());
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn blacklisted_nvidia_is_intentionally_inactive() {
        let dir = temp_root("nvidia-blacklisted");
        let kver = "7.3.8-pond1";
        add_nvidia_userspace(&dir, "570.124.04");
        add_nvidia_gpu(&dir);
        add_nvidia_module(&dir, kver);
        write_file(
            &dir.join("etc/modprobe.d/blacklist.conf"),
            "blacklist   nvidia\n",
        );
        assert!(nvidia_matches(&dir, kver).is_ok());
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn cmdline_blacklist_parses_comma_separated_modules() {
        assert!(cmdline_blacklists_nvidia(
            "root=/dev/sda2 modprobe.blacklist=nouveau,nvidia quiet"
        ));
        assert!(cmdline_blacklists_nvidia("module_blacklist=nvidia,nouveau"));
        assert!(cmdline_blacklists_nvidia(
            "rd.driver.blacklist=nouveau,nvidia"
        ));
        assert!(!cmdline_blacklists_nvidia("modprobe.blacklist=nouveau"));
        assert!(!cmdline_blacklists_nvidia("module_blacklist=nvidia_uvm"));
    }

    #[test]
    fn nvidia_blacklisted_by_comma_separated_cmdline_is_intentionally_inactive() {
        let dir = temp_root("nvidia-cmdline-blacklist");
        let kver = "7.3.8-pond1";
        add_nvidia_userspace(&dir, "570.124.04");
        add_nvidia_gpu(&dir);
        add_nvidia_module(&dir, kver);
        write_file(
            &dir.join("proc/cmdline"),
            "root=/dev/sda2 modprobe.blacklist=nouveau,nvidia quiet\n",
        );
        assert!(nvidia_matches(&dir, kver).is_ok());
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn non_conf_modprobe_backups_do_not_disable_nvidia() {
        let dir = temp_root("nvidia-modprobe-backup");
        let kver = "7.3.8-pond1";
        add_nvidia_userspace(&dir, "570.124.04");
        add_nvidia_gpu(&dir);
        write_file(
            &dir.join("etc/modprobe.d/nvidia.conf.pacsave"),
            "blacklist nvidia\n",
        );
        write_file(
            &dir.join("usr/lib/modprobe.d/blacklist.conf.bak"),
            "blacklist nvidia\n",
        );
        assert!(nvidia_matches(&dir, kver).is_err());
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn higher_precedence_modprobe_conf_overrides_lower_blacklist() {
        let dir = temp_root("nvidia-modprobe-precedence");
        let kver = "7.3.8-pond1";
        add_nvidia_userspace(&dir, "570.124.04");
        add_nvidia_gpu(&dir);
        write_file(
            &dir.join("usr/lib/modprobe.d/nvidia.conf"),
            "blacklist nvidia\n",
        );
        write_file(&dir.join("etc/modprobe.d/nvidia.conf"), "");
        assert!(nvidia_matches(&dir, kver).is_err());
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn run_and_usr_local_modprobe_conf_disable_nvidia() {
        let dir = temp_root("nvidia-modprobe-run-local");
        let kver = "7.3.8-pond1";
        add_nvidia_userspace(&dir, "570.124.04");
        add_nvidia_gpu(&dir);
        write_file(
            &dir.join("run/modprobe.d/blacklist.conf"),
            "blacklist nvidia\n",
        );
        assert!(nvidia_matches(&dir, kver).is_ok());
        let _ = fs::remove_dir_all(&dir);

        let dir2 = temp_root("nvidia-modprobe-usr-local");
        add_nvidia_userspace(&dir2, "570.124.04");
        add_nvidia_gpu(&dir2);
        write_file(
            &dir2.join("usr/local/lib/modprobe.d/blacklist.conf"),
            "blacklist nvidia\n",
        );
        assert!(nvidia_matches(&dir2, kver).is_ok());
        let _ = fs::remove_dir_all(&dir2);
    }

    #[test]
    fn nvidia_userspace_falls_back_to_libglx_nvidia_when_glcore_missing() {
        let dir = temp_root("nvidia-glx-fallback");
        let kver = "7.3.8-pond1";
        write_file(&dir.join("usr/lib/libGLX_nvidia.so.570.124.04"), "");
        write_file(&dir.join("usr/lib/libGLX_nvidia.so.1"), "");
        add_nvidia_gpu(&dir);
        add_nvidia_module(&dir, kver);
        write_file(&dir.join("sys/module/nvidia/version"), "570.124.04\n");
        assert!(nvidia_matches(&dir, kver).is_ok());

        write_file(&dir.join("sys/module/nvidia/version"), "570.86.16\n");
        assert!(nvidia_matches(&dir, kver).is_err());
        let _ = fs::remove_dir_all(&dir);
    }
}
