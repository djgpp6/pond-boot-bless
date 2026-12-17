mod envblk;
mod grubcfg;
mod health;

use envblk::{EnvBlock, FALLBACK_KEY, ID_KEY, STATE_KEY, TARGET_KEY};
use std::fs;
use std::path::{Path, PathBuf};
use std::process::ExitCode;

const DEFAULT_ENV_PATH: &str = "/boot/efi/EFI/pond/grubenv";
const DEFAULT_GRUB_CFG: &str = "/boot/grub/grub.cfg";
const DEFAULT_MARKER: &str = "/run/pond-boot-rolled-back";

const USAGE: &str = "\
pond-boot-bless - Pond OS boot blessing and rollback prototype

Usage:
  pond-boot-bless init   [--env <path>]
  pond-boot-bless status [--env <path>] [--json]
  pond-boot-bless arm    --target <id> --fallback <id> [--id <gen>]
                         [--grub-cfg <path>] [--env <path>]
  pond-boot-bless arm-auto [--grub-cfg <path>] [--env <path>] [--id <gen>]
                         (target: first top-level linux-pond entry; fallback:
                          first linux-pond-lts entry, else first snapshot)
  pond-boot-bless check  [--root <path>] [--kver <ver>]
  pond-boot-bless bless  [--env <path>] [--marker <path>]
  pond-boot-bless clear  [--env <path>]
  pond-boot-bless notify-rollback [--marker <path>]
  pond-boot-bless --help

Defaults:
  --env       /boot/efi/EFI/pond/grubenv
  --grub-cfg  /boot/grub/grub.cfg
  --marker    /run/pond-boot-rolled-back
  --root      /
  --kver      running kernel version (/proc/sys/kernel/osrelease)

States:
  idle -> pending (arm) -> trying (first GRUB boot) -> fallback (unblessed reboot)
  bless: trying -> idle; fallback -> writes marker and stays fallback; idle -> no-op
  clear: resets state to idle and removes target/fallback/id
";

#[derive(Debug)]
struct CliError {
    code: u8,
    message: String,
}

impl CliError {
    fn usage(message: impl Into<String>) -> Self {
        CliError {
            code: 2,
            message: message.into(),
        }
    }

    fn runtime(message: impl Into<String>) -> Self {
        CliError {
            code: 1,
            message: message.into(),
        }
    }
}

fn split_long(arg: &str) -> (&str, Option<&str>) {
    if let Some(pos) = arg.find('=') {
        (&arg[..pos], Some(&arg[pos + 1..]))
    } else {
        (arg, None)
    }
}

fn take_value(
    args: &[String],
    index: &mut usize,
    flag: &str,
    inline: Option<&str>,
) -> Result<String, CliError> {
    if let Some(value) = inline {
        return Ok(value.to_string());
    }
    *index += 1;
    if *index >= args.len() {
        return Err(CliError::usage(format!("missing value for {}", flag)));
    }
    Ok(args[*index].clone())
}

fn has_help(args: &[String]) -> bool {
    args.iter().any(|arg| arg == "--help" || arg == "-h")
}

fn main() -> ExitCode {
    let args: Vec<String> = std::env::args().skip(1).collect();
    match run(&args) {
        Ok(code) => ExitCode::from(code),
        Err(err) => {
            eprintln!("pond-boot-bless: {}", err.message);
            ExitCode::from(err.code)
        }
    }
}

fn run(args: &[String]) -> Result<u8, CliError> {
    if args.is_empty() {
        return Err(CliError::usage(format!("missing subcommand\n\n{}", USAGE)));
    }
    if args[0] == "--help" || args[0] == "-h" {
        print!("{}", USAGE);
        return Ok(0);
    }
    if args[0] == "--version" || args[0] == "-V" {
        println!("pond-boot-bless {}", env!("CARGO_PKG_VERSION"));
        return Ok(0);
    }

    let command = args[0].as_str();
    let rest = &args[1..];
    if has_help(rest) {
        print!("{}", USAGE);
        return Ok(0);
    }

    match command {
        "init" => cmd_init(rest),
        "status" => cmd_status(rest),
        "arm" => cmd_arm(rest),
        "arm-auto" => cmd_arm_auto(rest),
        "check" => cmd_check(rest),
        "bless" => cmd_bless(rest),
        "clear" => cmd_clear(rest),
        "notify-rollback" => cmd_notify_rollback(rest),
        other => Err(CliError::usage(format!(
            "unknown subcommand '{}'\n\n{}",
            other, USAGE
        ))),
    }
}

fn unescape_mount_field(s: &str) -> String {
    s.replace("\\040", " ")
        .replace("\\011", "\t")
        .replace("\\012", "\n")
        .replace("\\134", "\\")
}

/// When operating on the default `/boot/efi` ESP path, verify that `/boot/efi`
/// is an actual FAT mountpoint (not a directory on the root filesystem) and,
/// for mutating operations, that it is mounted read-write.
fn validate_esp_mount(env_path: &Path, mounts_path: &Path, require_rw: bool) -> Result<(), String> {
    if !env_path.starts_with("/boot/efi") {
        return Ok(());
    }
    if mounts_path == Path::new("/proc/mounts") {
        // Trigger x-systemd.automount before reading /proc/mounts.
        let _ = fs::metadata("/boot/efi");
    }
    let content = fs::read_to_string(mounts_path).map_err(|e| {
        format!(
            "cannot read {} to verify ESP mount for {}: {}",
            mounts_path.display(),
            env_path.display(),
            e
        )
    })?;

    let mut best: Option<(usize, PathBuf, String, String)> = None;
    for line in content.lines() {
        let mut fields = line.split_whitespace();
        let _dev = match fields.next() {
            Some(v) => v,
            None => continue,
        };
        let mnt = match fields.next() {
            Some(v) => PathBuf::from(unescape_mount_field(v)),
            None => continue,
        };
        let fstype = match fields.next() {
            Some(v) => v.to_string(),
            None => continue,
        };
        let opts = fields.next().unwrap_or("").to_string();
        if env_path.starts_with(&mnt) {
            let depth = mnt.as_os_str().len();
            if best.as_ref().is_none_or(|(d, _, _, _)| depth >= *d) {
                best = Some((depth, mnt, fstype, opts));
            }
        }
    }

    let (_, mnt, fstype, opts) = best.ok_or_else(|| {
        format!(
            "no mountpoint found for {} in {}",
            env_path.display(),
            mounts_path.display()
        )
    })?;
    if !mnt.starts_with("/boot/efi") {
        return Err(format!(
            "/boot/efi is not mounted (resolved {} to {} on {}); refusing to use unmounted root directory",
            env_path.display(),
            mnt.display(),
            fstype
        ));
    }
    if !matches!(fstype.as_str(), "vfat" | "fat" | "msdos") {
        return Err(format!(
            "ESP mount {} has filesystem '{}'; expected FAT (vfat/fat/msdos)",
            mnt.display(),
            fstype
        ));
    }
    if require_rw && opts.split(',').any(|o| o == "ro") {
        return Err(format!(
            "ESP mount {} is read-only ({}); cannot persist boot state",
            mnt.display(),
            opts
        ));
    }
    Ok(())
}

fn cmd_init(args: &[String]) -> Result<u8, CliError> {
    let mut env_path = PathBuf::from(DEFAULT_ENV_PATH);
    let mut i = 0;
    while i < args.len() {
        let (name, inline) = split_long(&args[i]);
        match name {
            "--env" => env_path = PathBuf::from(take_value(args, &mut i, name, inline)?),
            _ => {
                return Err(CliError::usage(format!(
                    "unknown option '{}' for init",
                    args[i]
                )))
            }
        }
        i += 1;
    }

    validate_esp_mount(&env_path, Path::new("/proc/mounts"), true).map_err(CliError::runtime)?;
    if env_path.exists() {
        return Err(CliError::runtime(format!(
            "environment block {} already exists; use clear to reset it",
            env_path.display()
        )));
    }

    let mut env = EnvBlock::new();
    env.set(STATE_KEY, "idle").map_err(CliError::runtime)?;
    env.write_atomic(&env_path).map_err(CliError::runtime)?;
    eprintln!(
        "warning: clearing rollback state disables fallback protection and boots the newest kernel directly"
    );
    println!("initialized {} (state=idle)", env_path.display());
    Ok(0)
}

fn json_escape(input: &str) -> String {
    let mut out = String::new();
    for ch in input.chars() {
        match ch {
            '"' => out.push_str("\\\""),
            '\\' => out.push_str("\\\\"),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            '\t' => out.push_str("\\t"),
            c if (c as u32) < 0x20 => out.push_str(&format!("\\u{:04x}", c as u32)),
            c => out.push(c),
        }
    }
    out
}

fn json_optional(value: Option<&str>) -> String {
    match value {
        Some(v) => format!("\"{}\"", json_escape(v)),
        None => "null".to_string(),
    }
}

fn cmd_status(args: &[String]) -> Result<u8, CliError> {
    let mut env_path = PathBuf::from(DEFAULT_ENV_PATH);
    let mut json = false;
    let mut i = 0;
    while i < args.len() {
        let (name, inline) = split_long(&args[i]);
        match name {
            "--env" => env_path = PathBuf::from(take_value(args, &mut i, name, inline)?),
            "--json" => {
                if inline.is_some() {
                    return Err(CliError::usage("--json takes no value"));
                }
                json = true;
            }
            _ => {
                return Err(CliError::usage(format!(
                    "unknown option '{}' for status",
                    args[i]
                )))
            }
        }
        i += 1;
    }

    validate_esp_mount(&env_path, Path::new("/proc/mounts"), false).map_err(CliError::runtime)?;
    let env = EnvBlock::from_file(&env_path).map_err(CliError::runtime)?;
    if json {
        println!(
            "{{\"state\":{},\"target\":{},\"fallback\":{},\"id\":{}}}",
            json_optional(env.get(STATE_KEY)),
            json_optional(env.get(TARGET_KEY)),
            json_optional(env.get(FALLBACK_KEY)),
            json_optional(env.get(ID_KEY)),
        );
    } else {
        println!("state={}", env.get(STATE_KEY).unwrap_or(""));
        println!("target={}", env.get(TARGET_KEY).unwrap_or(""));
        println!("fallback={}", env.get(FALLBACK_KEY).unwrap_or(""));
        println!("id={}", env.get(ID_KEY).unwrap_or(""));
    }
    Ok(0)
}

fn cmd_arm(args: &[String]) -> Result<u8, CliError> {
    let mut env_path = PathBuf::from(DEFAULT_ENV_PATH);
    let mut grub_cfg = PathBuf::from(DEFAULT_GRUB_CFG);
    let mut target: Option<String> = None;
    let mut fallback: Option<String> = None;
    let mut generation: Option<String> = None;

    let mut i = 0;
    while i < args.len() {
        let (name, inline) = split_long(&args[i]);
        match name {
            "--env" => env_path = PathBuf::from(take_value(args, &mut i, name, inline)?),
            "--grub-cfg" => grub_cfg = PathBuf::from(take_value(args, &mut i, name, inline)?),
            "--target" => target = Some(take_value(args, &mut i, name, inline)?),
            "--fallback" => fallback = Some(take_value(args, &mut i, name, inline)?),
            "--id" => generation = Some(take_value(args, &mut i, name, inline)?),
            _ => {
                return Err(CliError::usage(format!(
                    "unknown option '{}' for arm",
                    args[i]
                )))
            }
        }
        i += 1;
    }

    let target = target.ok_or_else(|| CliError::usage("arm requires --target <id>"))?;
    let fallback = fallback.ok_or_else(|| CliError::usage("arm requires --fallback <id>"))?;
    if target.is_empty() {
        return Err(CliError::usage("--target must not be empty"));
    }
    if fallback.is_empty() {
        return Err(CliError::usage("--fallback must not be empty"));
    }
    if target == fallback {
        return Err(CliError::usage(
            "--target and --fallback must name different entries",
        ));
    }
    if let Some(gen) = &generation {
        if gen.is_empty() {
            return Err(CliError::usage("--id must not be empty"));
        }
    }

    validate_esp_mount(&env_path, Path::new("/proc/mounts"), true).map_err(CliError::runtime)?;
    grubcfg::validate_ids_from_file(&grub_cfg, &[target.as_str(), fallback.as_str()])
        .map_err(CliError::runtime)?;

    write_armed_env(&env_path, &target, &fallback, generation.as_deref())
        .map_err(CliError::runtime)?;

    println!(
        "armed: state=pending target={} fallback={} id={}",
        target,
        fallback,
        generation.as_deref().unwrap_or("")
    );
    Ok(0)
}

fn write_armed_env(
    env_path: &Path,
    target: &str,
    fallback: &str,
    generation: Option<&str>,
) -> Result<(), String> {
    let mut env = if env_path.exists() {
        EnvBlock::from_file(env_path)?
    } else {
        EnvBlock::new()
    };
    env.set(STATE_KEY, "pending")?;
    env.set(TARGET_KEY, target)?;
    env.set(FALLBACK_KEY, fallback)?;
    match generation {
        Some(gen) => env.set(ID_KEY, gen)?,
        None => env.remove(ID_KEY),
    }
    env.write_atomic(env_path)
}

fn cmd_arm_auto(args: &[String]) -> Result<u8, CliError> {
    let mut env_path = PathBuf::from(DEFAULT_ENV_PATH);
    let mut grub_cfg = PathBuf::from(DEFAULT_GRUB_CFG);
    let mut generation: Option<String> = None;

    let mut i = 0;
    while i < args.len() {
        let (name, inline) = split_long(&args[i]);
        match name {
            "--env" => env_path = PathBuf::from(take_value(args, &mut i, name, inline)?),
            "--grub-cfg" => grub_cfg = PathBuf::from(take_value(args, &mut i, name, inline)?),
            "--id" => generation = Some(take_value(args, &mut i, name, inline)?),
            _ => {
                return Err(CliError::usage(format!(
                    "unknown option '{}' for arm-auto",
                    args[i]
                )))
            }
        }
        i += 1;
    }

    if let Some(gen) = &generation {
        if gen.is_empty() {
            return Err(CliError::usage("--id must not be empty"));
        }
    }

    validate_esp_mount(&env_path, Path::new("/proc/mounts"), true).map_err(CliError::runtime)?;
    let content = fs::read_to_string(&grub_cfg).map_err(|e| {
        CliError::runtime(format!(
            "cannot read grub.cfg {}: {}",
            grub_cfg.display(),
            e
        ))
    })?;
    if !grubcfg::has_boot_blessing_integration(&content) {
        return Err(CliError::runtime(format!(
            "grub.cfg {} does not include the 07_pond_boot_bless state machine; regenerate GRUB configuration first",
            grub_cfg.display()
        )));
    }
    let selection = grubcfg::auto_select(&content).map_err(CliError::runtime)?;
    write_armed_env(
        &env_path,
        &selection.target,
        &selection.fallback,
        generation.as_deref(),
    )
    .map_err(CliError::runtime)?;

    println!(
        "armed: state=pending target={} fallback={} id={}",
        selection.target,
        selection.fallback,
        generation.as_deref().unwrap_or("")
    );
    Ok(0)
}

fn running_kernel_release() -> Result<String, CliError> {
    if let Ok(text) = fs::read_to_string("/proc/sys/kernel/osrelease") {
        let trimmed = text.trim();
        if !trimmed.is_empty() {
            return Ok(trimmed.to_string());
        }
    }
    let output = std::process::Command::new("uname")
        .arg("-r")
        .output()
        .map_err(|e| CliError::runtime(format!("cannot determine kernel version: {}", e)))?;
    if !output.status.success() {
        return Err(CliError::runtime("uname -r failed"));
    }
    let version = String::from_utf8_lossy(&output.stdout).trim().to_string();
    if version.is_empty() {
        return Err(CliError::runtime("uname -r returned an empty string"));
    }
    Ok(version)
}

fn cmd_check(args: &[String]) -> Result<u8, CliError> {
    let mut root = PathBuf::from("/");
    let mut kver: Option<String> = None;
    let mut i = 0;
    while i < args.len() {
        let (name, inline) = split_long(&args[i]);
        match name {
            "--root" => root = PathBuf::from(take_value(args, &mut i, name, inline)?),
            "--kver" => kver = Some(take_value(args, &mut i, name, inline)?),
            _ => {
                return Err(CliError::usage(format!(
                    "unknown option '{}' for check",
                    args[i]
                )))
            }
        }
        i += 1;
    }

    let kver = match kver {
        Some(v) => v,
        None => running_kernel_release()?,
    };

    // For a test root, a `<root>/proc/mounts` fixture is used when present.
    // Otherwise the real `/proc/mounts` is checked.
    let mounts_path = if root != Path::new("/") && root.join("proc").join("mounts").is_file() {
        root.join("proc").join("mounts")
    } else {
        PathBuf::from("/proc/mounts")
    };

    let outcomes = health::run_checks(&root, &kver, &mounts_path);
    let mut failed = 0usize;
    for outcome in outcomes {
        match outcome.result {
            Ok(()) => println!("ok: {} - {}", outcome.name, outcome.description),
            Err(err) => {
                failed += 1;
                println!("FAIL: {}: {}", outcome.name, err);
            }
        }
    }
    if failed > 0 {
        println!("check: {} check(s) failed", failed);
        Ok(1)
    } else {
        println!("check: ok");
        Ok(0)
    }
}

fn cmd_bless(args: &[String]) -> Result<u8, CliError> {
    let mut env_path = PathBuf::from(DEFAULT_ENV_PATH);
    let mut marker_path = PathBuf::from(DEFAULT_MARKER);
    let mut i = 0;
    while i < args.len() {
        let (name, inline) = split_long(&args[i]);
        match name {
            "--env" => env_path = PathBuf::from(take_value(args, &mut i, name, inline)?),
            "--marker" => marker_path = PathBuf::from(take_value(args, &mut i, name, inline)?),
            _ => {
                return Err(CliError::usage(format!(
                    "unknown option '{}' for bless",
                    args[i]
                )))
            }
        }
        i += 1;
    }

    validate_esp_mount(&env_path, Path::new("/proc/mounts"), true).map_err(CliError::runtime)?;
    if !env_path.exists() {
        println!(
            "no environment block at {}: nothing to bless",
            env_path.display()
        );
        return Ok(0);
    }
    let mut env = EnvBlock::from_file(&env_path).map_err(CliError::runtime)?;
    let state = env.get(STATE_KEY).unwrap_or("idle").to_string();

    match state.as_str() {
        "trying" => {
            env.set(STATE_KEY, "idle").map_err(CliError::runtime)?;
            env.write_atomic(&env_path).map_err(CliError::runtime)?;
            println!("blessed: state trying -> idle");
            Ok(0)
        }
        "fallback" => {
            if let Some(parent) = marker_path.parent() {
                if !parent.as_os_str().is_empty() {
                    fs::create_dir_all(parent).map_err(|e| {
                        CliError::runtime(format!(
                            "cannot create marker directory {}: {}",
                            parent.display(),
                            e
                        ))
                    })?;
                }
            }
            fs::write(&marker_path, b"pond-boot-rolled-back\n").map_err(|e| {
                CliError::runtime(format!(
                    "cannot write rollback marker {}: {}",
                    marker_path.display(),
                    e
                ))
            })?;
            println!(
                "rollback confirmed: state stays fallback; marker={}",
                marker_path.display()
            );
            Ok(0)
        }
        "idle" => {
            println!("state idle: no-op");
            Ok(0)
        }
        "pending" => {
            println!("state pending: GRUB has not started the trial yet; no-op");
            Ok(0)
        }
        other => Err(CliError::runtime(format!(
            "unknown pond_boot_state '{}' in {}",
            other,
            env_path.display()
        ))),
    }
}

fn cmd_notify_rollback(args: &[String]) -> Result<u8, CliError> {
    let mut marker_path = PathBuf::from(DEFAULT_MARKER);
    let mut i = 0;
    while i < args.len() {
        let (name, inline) = split_long(&args[i]);
        match name {
            "--marker" => marker_path = PathBuf::from(take_value(args, &mut i, name, inline)?),
            _ => {
                return Err(CliError::usage(format!(
                    "unknown option '{}' for notify-rollback",
                    args[i]
                )))
            }
        }
        i += 1;
    }

    if !marker_path.exists() {
        return Ok(0);
    }

    let summary = "Pond Boot Rollback";
    let body = "Your previous update failed boot health checks, so Pond booted the fallback kernel. Retry the update and restart to arm a new protected trial.";
    eprintln!("warning: {summary}: {body}");
    let _ = std::process::Command::new("notify-send")
        .args(["--urgency=critical", summary, body])
        .status();
    Ok(0)
}

fn cmd_clear(args: &[String]) -> Result<u8, CliError> {
    let mut env_path = PathBuf::from(DEFAULT_ENV_PATH);
    let mut i = 0;
    while i < args.len() {
        let (name, inline) = split_long(&args[i]);
        match name {
            "--env" => env_path = PathBuf::from(take_value(args, &mut i, name, inline)?),
            _ => {
                return Err(CliError::usage(format!(
                    "unknown option '{}' for clear",
                    args[i]
                )))
            }
        }
        i += 1;
    }

    validate_esp_mount(&env_path, Path::new("/proc/mounts"), true).map_err(CliError::runtime)?;
    let mut env = if env_path.exists() {
        EnvBlock::from_file(&env_path).map_err(CliError::runtime)?
    } else {
        EnvBlock::new()
    };
    env.set(STATE_KEY, "idle").map_err(CliError::runtime)?;
    env.remove(TARGET_KEY);
    env.remove(FALLBACK_KEY);
    env.remove(ID_KEY);
    env.write_atomic(&env_path).map_err(CliError::runtime)?;
    println!("cleared: state=idle target/fallback/id removed");
    Ok(0)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicU64, Ordering};
    use std::time::{SystemTime, UNIX_EPOCH};

    static TEMP_COUNTER: AtomicU64 = AtomicU64::new(0);

    const POND_REAL_GRUB_CFG: &str = r#"# Pond boot blessing state machine (generated by 07_pond_boot_bless)
load_env --file "${pond_grubenv}" pond_boot_state pond_boot_target pond_boot_fallback pond_boot_id
if save_env --file "${pond_grubenv}" pond_boot_state; then
  set default="${pond_boot_target}"
fi
# DO NOT EDIT THIS FILE
set default="0"
set timeout=3
search --no-floppy --fs-uuid --set=root 1111-2222
insmod part_gpt
insmod btrfs
insmod fat
insmod ext2

submenu 'Pond snapshots' --id 'pond-snapshots' {
  menuentry 'Pond snapshot 2026-12-16 09:00:00' --class pond --class gnu-linux --id 'pond-snapshot-1' {
    search --no-floppy --fs-uuid --set=root 1111-2222
    linux /@snapshots/1/snapshot/boot/vmlinuz-linux-pond root=UUID=1111-2222 rw quiet splash
    initrd /@snapshots/1/snapshot/boot/initramfs-linux-pond.img
  }
}

menuentry 'Pond LTS' --class pond --class gnu-linux --class gnu --id 'gnulinux-linux-pond-lts-simple' {
  linux /@/boot/vmlinuz-linux-pond-lts root=UUID=1111-2222 rw quiet splash
  initrd /@/boot/initramfs-linux-pond-lts.img
}

menuentry 'Pond' --class pond --class gnu-linux --class gnu --id 'gnulinux-linux-pond-simple' {
  linux /@/boot/vmlinuz-linux-pond root=UUID=1111-2222 rw quiet splash
  initrd /@/boot/initramfs-linux-pond.img
}

submenu 'Advanced options for Pond' --id 'gnulinux-advanced' {
  menuentry 'Pond, with Linux linux-pond' --id 'gnulinux-linux-pond-advanced' {
    linux /@/boot/vmlinuz-linux-pond root=UUID=1111-2222 rw
    initrd /@/boot/initramfs-linux-pond.img
  }
  menuentry 'Pond LTS, with Linux linux-pond-lts' --id 'gnulinux-linux-pond-lts-advanced' {
    linux /@/boot/vmlinuz-linux-pond-lts root=UUID=1111-2222 rw
    initrd /@/boot/initramfs-linux-pond-lts.img
  }
}
"#;

    fn temp_dir(tag: &str) -> PathBuf {
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let count = TEMP_COUNTER.fetch_add(1, Ordering::SeqCst);
        let dir = std::env::temp_dir().join(format!(
            "pond-boot-bless-main-{}-{}-{}-{}",
            tag,
            std::process::id(),
            nanos,
            count
        ));
        fs::create_dir_all(&dir).unwrap();
        dir
    }

    #[test]
    fn arm_auto_command_arms_pending_state() {
        let dir = temp_dir("arm-auto");
        let grub_cfg = dir.join("grub.cfg");
        fs::write(&grub_cfg, POND_REAL_GRUB_CFG).unwrap();
        let env_path = dir.join("EFI").join("pond").join("grubenv");

        let args: Vec<String> = vec![
            "--grub-cfg".to_string(),
            grub_cfg.to_string_lossy().to_string(),
            "--env".to_string(),
            env_path.to_string_lossy().to_string(),
            "--id".to_string(),
            "gen-auto-1".to_string(),
        ];
        let code = cmd_arm_auto(&args).unwrap();
        assert_eq!(code, 0);

        let env = EnvBlock::from_file(&env_path).unwrap();
        assert_eq!(env.get(STATE_KEY), Some("pending"));
        assert_eq!(env.get(TARGET_KEY), Some("gnulinux-linux-pond-simple"));
        assert_eq!(
            env.get(FALLBACK_KEY),
            Some("gnulinux-linux-pond-lts-simple")
        );
        assert_eq!(env.get(ID_KEY), Some("gen-auto-1"));
        assert_eq!(fs::read(&env_path).unwrap().len(), envblk::BLOCK_SIZE);

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn arm_auto_uses_snapshot_fallback_when_no_lts() {
        let dir = temp_dir("arm-auto-snap");
        let grub_cfg = dir.join("grub.cfg");
        let content = r#"# Pond boot blessing state machine (generated by 07_pond_boot_bless)
load_env --file "${pond_grubenv}" pond_boot_state pond_boot_target pond_boot_fallback pond_boot_id
if save_env --file "${pond_grubenv}" pond_boot_state; then
  set default="${pond_boot_target}"
fi
menuentry 'Pond' --class pond --id 'pond-main' {
  linux /@/boot/vmlinuz-linux-pond root=UUID=1111-2222 rw
}
submenu 'Pond snapshots' --id 'pond-snapshots' {
  menuentry 'Pond snapshot' --id 'pond-snapshot-1' {
    linux /@snapshots/1/snapshot/boot/vmlinuz-linux-pond root=UUID=1111-2222
  }
}
"#;
        fs::write(&grub_cfg, content).unwrap();
        let env_path = dir.join("grubenv");

        let args: Vec<String> = vec![
            "--grub-cfg".to_string(),
            grub_cfg.to_string_lossy().to_string(),
            "--env".to_string(),
            env_path.to_string_lossy().to_string(),
        ];
        assert_eq!(cmd_arm_auto(&args).unwrap(), 0);
        let env = EnvBlock::from_file(&env_path).unwrap();
        assert_eq!(env.get(STATE_KEY), Some("pending"));
        assert_eq!(env.get(TARGET_KEY), Some("pond-main"));
        assert_eq!(
            env.get(FALLBACK_KEY),
            Some("pond-snapshots>pond-snapshot-1")
        );
        assert_eq!(env.get(ID_KEY), None);

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn bless_turns_trying_into_idle_without_marker() {
        let dir = temp_dir("bless-trying");
        let env_path = dir.join("grubenv");
        let marker = dir.join("marker");
        let mut env = EnvBlock::new();
        env.set(STATE_KEY, "trying").unwrap();
        env.write_atomic(&env_path).unwrap();

        let args = vec![
            "--env".to_string(),
            env_path.to_string_lossy().to_string(),
            "--marker".to_string(),
            marker.to_string_lossy().to_string(),
        ];
        assert_eq!(cmd_bless(&args).unwrap(), 0);
        let env = EnvBlock::from_file(&env_path).unwrap();
        assert_eq!(env.get(STATE_KEY), Some("idle"));
        assert!(!marker.exists());
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn bless_on_fallback_writes_marker_and_keeps_state() {
        let dir = temp_dir("bless-fallback");
        let env_path = dir.join("grubenv");
        let marker = dir.join("marker");
        let mut env = EnvBlock::new();
        env.set(STATE_KEY, "fallback").unwrap();
        env.write_atomic(&env_path).unwrap();

        let args = vec![
            "--env".to_string(),
            env_path.to_string_lossy().to_string(),
            "--marker".to_string(),
            marker.to_string_lossy().to_string(),
        ];
        assert_eq!(cmd_bless(&args).unwrap(), 0);
        let env = EnvBlock::from_file(&env_path).unwrap();
        assert_eq!(env.get(STATE_KEY), Some("fallback"));
        assert!(marker.is_file());
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn clear_resets_state_and_removes_trial_fields() {
        let dir = temp_dir("clear");
        let env_path = dir.join("grubenv");
        let mut env = EnvBlock::new();
        env.set(STATE_KEY, "pending").unwrap();
        env.set(TARGET_KEY, "trial").unwrap();
        env.set(FALLBACK_KEY, "fallback").unwrap();
        env.set(ID_KEY, "gen-1").unwrap();
        env.write_atomic(&env_path).unwrap();

        let args = vec!["--env".to_string(), env_path.to_string_lossy().to_string()];
        assert_eq!(cmd_clear(&args).unwrap(), 0);
        let env = EnvBlock::from_file(&env_path).unwrap();
        assert_eq!(env.get(STATE_KEY), Some("idle"));
        assert_eq!(env.get(TARGET_KEY), None);
        assert_eq!(env.get(FALLBACK_KEY), None);
        assert_eq!(env.get(ID_KEY), None);
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn validate_esp_mount_accepts_rw_vfat_and_rejects_unmounted_or_nonfat_or_ro() {
        let dir = temp_dir("esp-mount");
        let mounts = dir.join("mounts");
        let esp_env = Path::new("/boot/efi/EFI/pond/grubenv");

        fs::write(&mounts, "/dev/sda2 / btrfs rw,relatime 0 0\n").unwrap();
        let err = validate_esp_mount(esp_env, &mounts, true).unwrap_err();
        assert!(err.contains("not mounted"), "unexpected err: {err}");

        fs::write(
            &mounts,
            "/dev/sda2 / btrfs rw,relatime 0 0\n/dev/sda1 /boot/efi ext4 rw,relatime 0 0\n",
        )
        .unwrap();
        let err = validate_esp_mount(esp_env, &mounts, true).unwrap_err();
        assert!(err.contains("expected FAT"), "unexpected err: {err}");

        fs::write(
            &mounts,
            "/dev/sda2 / btrfs rw,relatime 0 0\n/dev/sda1 /boot/efi vfat ro,relatime 0 0\n",
        )
        .unwrap();
        assert!(validate_esp_mount(esp_env, &mounts, false).is_ok());
        let err = validate_esp_mount(esp_env, &mounts, true).unwrap_err();
        assert!(err.contains("read-only"), "unexpected err: {err}");

        fs::write(
            &mounts,
            "/dev/sda2 / btrfs rw,relatime 0 0\n/dev/sda1 /boot/efi vfat rw,relatime 0 0\n",
        )
        .unwrap();
        assert!(validate_esp_mount(esp_env, &mounts, true).is_ok());
        assert!(validate_esp_mount(Path::new("/tmp/custom-grubenv"), &mounts, true).is_ok());
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn arm_auto_rejects_grub_cfg_without_boot_blessing_integration() {
        let dir = temp_dir("arm-auto-no-dropin");
        let grub_cfg = dir.join("grub.cfg");
        let content = r#"menuentry 'Pond' --class pond --id 'pond-main' {
  linux /@/boot/vmlinuz-linux-pond root=UUID=1111-2222 rw
}
menuentry 'Pond LTS' --class pond --id 'pond-lts' {
  linux /@/boot/vmlinuz-linux-pond-lts root=UUID=1111-2222 rw
}
"#;
        fs::write(&grub_cfg, content).unwrap();
        let env_path = dir.join("grubenv");

        let args: Vec<String> = vec![
            "--grub-cfg".to_string(),
            grub_cfg.to_string_lossy().to_string(),
            "--env".to_string(),
            env_path.to_string_lossy().to_string(),
        ];
        let err = cmd_arm_auto(&args).unwrap_err();
        assert!(err.message.contains("07_pond_boot_bless"));
        assert!(!env_path.exists());

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn validate_esp_mount_prefers_stacked_vfat_over_autofs() {
        let dir = temp_dir("esp-autofs");
        let mounts = dir.join("mounts");
        fs::write(
            &mounts,
            "systemd-1 /boot/efi autofs rw,relatime 0 0\n/dev/sda1 /boot/efi vfat rw,relatime 0 0\n",
        )
        .unwrap();
        assert!(validate_esp_mount(Path::new("/boot/efi/EFI/pond/grubenv"), &mounts, true).is_ok());
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn notify_rollback_is_noop_when_marker_missing() {
        let dir = temp_dir("notify-missing");
        let marker = dir.join("missing-marker");
        let args = vec!["--marker".to_string(), marker.to_string_lossy().to_string()];
        assert_eq!(cmd_notify_rollback(&args).unwrap(), 0);
        let _ = fs::remove_dir_all(&dir);
    }
}
