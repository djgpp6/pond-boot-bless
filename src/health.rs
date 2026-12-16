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

/// Require `<root>/usr/lib/modules/<kver>/vmlinuz` to exist as a file.
pub fn vmlinuz_exists(root: &Path, kver: &str) -> Result<(), String> {
    if kver.is_empty() || kver.contains('/') || kver == "." || kver == ".." {
        return Err(format!("invalid kernel version '{}'", kver));
    }
    let path = vmlinuz_path(root, kver);
    if path.is_file() {
        Ok(())
    } else {
        Err(format!("missing kernel image {}", path.display()))
    }
}

/// Versions of `libnvidia-glcore.so.*` installed under `root/usr/lib*`.
fn nvidia_glcore_versions(root: &Path) -> Vec<String> {
    let lib_dirs = [root.join("usr").join("lib"), root.join("usr").join("lib64")];
    let mut versions: Vec<String> = Vec::new();
    for dir in &lib_dirs {
        let entries = match fs::read_dir(dir) {
            Ok(entries) => entries,
            Err(_) => continue,
        };
        for entry in entries.flatten() {
            let name = entry.file_name().to_string_lossy().to_string();
            if let Some(ver) = name.strip_prefix("libnvidia-glcore.so.") {
                versions.push(ver.to_string());
            }
        }
    }
    versions.sort();
    versions.dedup();
    versions
}

/// Require NVIDIA userspace and kernel driver versions to agree.
///
/// Systems without NVIDIA driver files are healthy. If NVIDIA userspace
/// libraries are installed, the `nvidia` kernel module must be loaded (with
/// `/sys/module/nvidia/version`) and its version must match the installed
/// `libnvidia-glcore.so.<version>`.
pub fn nvidia_matches(root: &Path) -> Result<(), String> {
    let version_file = root.join("sys").join("module").join("nvidia").join("version");
    let installed_versions = nvidia_glcore_versions(root);
    if !version_file.exists() {
        if installed_versions.is_empty() {
            return Ok(());
        }
        let found: Vec<String> = installed_versions
            .iter()
            .map(|ver| format!("libnvidia-glcore.so.{}", ver))
            .collect();
        return Err(format!(
            "NVIDIA driver is installed ({}) but {} is missing; the nvidia kernel module is not loaded",
            found.join(", "),
            version_file.display()
        ));
    }
    let version = fs::read_to_string(&version_file)
        .map_err(|e| format!("cannot read {}: {}", version_file.display(), e))?
        .trim()
        .to_string();
    if version.is_empty() {
        return Err(format!("{} is empty", version_file.display()));
    }

    if installed_versions.iter().any(|installed| installed == &version) {
        return Ok(());
    }
    Err(format!(
        "NVIDIA module version {} does not match libnvidia-glcore.so.{} (found versions: {})",
        version,
        version,
        if installed_versions.is_empty() {
            "none".to_string()
        } else {
            installed_versions.join(", ")
        }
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
            result: nvidia_matches(root),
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
    fn nvidia_version_must_match_when_present() {
        let dir = temp_root("nvidia");
        // No NVIDIA driver files and no nvidia module -> healthy system.
        assert!(nvidia_matches(&dir).is_ok());

        let sys_dir = dir.join("sys/module/nvidia");
        fs::create_dir_all(&sys_dir).unwrap();
        fs::write(sys_dir.join("version"), "570.124.04\n").unwrap();
        let lib_dir = dir.join("usr/lib");
        fs::create_dir_all(&lib_dir).unwrap();
        assert!(nvidia_matches(&dir).is_err());

        fs::write(lib_dir.join("libnvidia-glcore.so.565.1"), b"old").unwrap();
        assert!(nvidia_matches(&dir).is_err());

        fs::write(lib_dir.join("libnvidia-glcore.so.570.124.04"), b"new").unwrap();
        assert!(nvidia_matches(&dir).is_ok());
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn nvidia_installed_but_module_not_loaded_fails() {
        let dir = temp_root("nvidia-not-loaded");
        let lib_dir = dir.join("usr/lib");
        fs::create_dir_all(&lib_dir).unwrap();
        fs::write(lib_dir.join("libnvidia-glcore.so.570.124.04"), b"driver").unwrap();

        let error = nvidia_matches(&dir).unwrap_err();
        assert!(
            error.contains("nvidia kernel module is not loaded"),
            "unexpected error: {error}"
        );
        let _ = fs::remove_dir_all(&dir);
    }
}
