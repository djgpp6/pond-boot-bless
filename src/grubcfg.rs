//! Minimal grub.cfg menuentry parser.
//!
//! This parses `menuentry ... --id <id> {` and `submenu ... --id <id> {`
//! blocks (quoted or unquoted IDs, and the `--id=<id>` form). Menu entries
//! inside a submenu get GRUB's `submenu_id>entry_id` path, joined with a
//! single `>` at each level. It is used to validate IDs for `arm` and to pick
//! entries for `arm-auto`.

use std::fs;
use std::path::Path;

/// Tokenize one GRUB script line, honoring single quotes, double quotes and
/// backslash escapes. Braces are treated as separate tokens so `{` at the end
/// of a menuentry header does not stick to the previous word.
fn tokenize_line(line: &str) -> Vec<String> {
    let mut tokens: Vec<String> = Vec::new();
    let mut current = String::new();
    let mut in_token = false;
    let mut single = false;
    let mut double = false;
    let mut escape = false;

    for ch in line.chars() {
        if escape {
            current.push(ch);
            escape = false;
            in_token = true;
            continue;
        }
        if single {
            if ch == '\'' {
                single = false;
            } else {
                current.push(ch);
            }
            in_token = true;
            continue;
        }
        if double {
            if ch == '"' {
                double = false;
            } else if ch == '\\' {
                escape = true;
            } else {
                current.push(ch);
            }
            in_token = true;
            continue;
        }
        match ch {
            '\'' => {
                single = true;
                in_token = true;
            }
            '"' => {
                double = true;
                in_token = true;
            }
            '\\' => {
                escape = true;
                in_token = true;
            }
            '{' | '}' => {
                if in_token {
                    tokens.push(std::mem::take(&mut current));
                    in_token = false;
                }
                tokens.push(ch.to_string());
            }
            c if c.is_whitespace() => {
                if in_token {
                    tokens.push(std::mem::take(&mut current));
                    in_token = false;
                }
            }
            _ => {
                current.push(ch);
                in_token = true;
            }
        }
    }
    if in_token {
        tokens.push(current);
    }
    tokens
}

/// Extract the explicit `--id` from a `menuentry` or `submenu` header.
fn parse_header_id(tokens: &[String], line_no: usize) -> Result<Option<String>, String> {
    let mut i = 1;
    while i < tokens.len() {
        let token = &tokens[i];
        if token == "{" || token == "}" {
            break;
        }
        if token == "--id" {
            if i + 1 >= tokens.len() {
                return Err(format!("grub.cfg line {}: --id has no value", line_no));
            }
            let value = &tokens[i + 1];
            if value.is_empty() {
                return Err(format!("grub.cfg line {}: --id is empty", line_no));
            }
            return Ok(Some(value.clone()));
        }
        if let Some(value) = token.strip_prefix("--id=") {
            if value.is_empty() {
                return Err(format!("grub.cfg line {}: --id is empty", line_no));
            }
            return Ok(Some(value.to_string()));
        }
        // GRUB's generated 10_linux uses `$menuentry_id_option 'id'`.
        if token == "$menuentry_id_option" || token == "${menuentry_id_option}" {
            if i + 1 < tokens.len() && !tokens[i + 1].is_empty() {
                return Ok(Some(tokens[i + 1].clone()));
            }
        }
        i += 1;
    }
    Ok(None)
}

#[derive(Debug, Clone)]
struct OpenSubmenu {
    depth: usize,
    id: Option<String>,
    title: String,
}

impl OpenSubmenu {
    fn is_snapshot(&self) -> bool {
        self.title.to_ascii_lowercase().contains("snapshot")
            || self
                .id
                .as_deref()
                .map(|id| id.to_ascii_lowercase().contains("snapshot"))
                .unwrap_or(false)
    }
}

/// Kernel flavor detected from the `linux` line of a menuentry.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum KernelKind {
    Pond,
    PondLts,
}

/// One parsed menuentry.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MenuEntry {
    pub id: String,
    pub title: String,
    pub submenu_ids: Vec<String>,
    pub top_level: bool,
    pub in_snapshot_submenu: bool,
    pub kernel: Option<String>,
}

impl MenuEntry {
    /// True when the entry is a snapshot entry under a submenu, or otherwise
    /// names a snapshot.
    pub fn is_snapshot(&self) -> bool {
        self.in_snapshot_submenu
            || self.title.to_ascii_lowercase().contains("snapshot")
            || self
                .kernel
                .as_deref()
                .map(|k| k.to_ascii_lowercase().contains("snapshot"))
                .unwrap_or(false)
    }

    pub fn kernel_kind(&self) -> Option<KernelKind> {
        let kernel = self.kernel.as_deref()?;
        let base = kernel.rsplit('/').next().unwrap_or(kernel);
        let lower = base.to_ascii_lowercase();
        if lower.contains("linux-pond-lts") {
            Some(KernelKind::PondLts)
        } else if lower.contains("linux-pond") {
            Some(KernelKind::Pond)
        } else {
            None
        }
    }
}

/// Result of automatic trial/fallback selection for `arm-auto`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AutoSelection {
    pub target: String,
    pub fallback: String,
}

/// Parse all menuentries that have an explicit ID, in file order.
pub fn parse_menu_entries(content: &str) -> Result<Vec<MenuEntry>, String> {
    let mut entries: Vec<MenuEntry> = Vec::new();
    // Open submenus as (brace depth inside the submenu block, id, title).
    let mut submenus: Vec<OpenSubmenu> = Vec::new();
    let mut depth: usize = 0;
    // Active menuentry: (index in entries, brace depth inside the entry).
    let mut active_entry: Option<(usize, usize)> = None;

    for (index, raw_line) in content.lines().enumerate() {
        let line_no = index + 1;
        let trimmed = raw_line.trim_start();
        if trimmed.is_empty() || trimmed.starts_with('#') {
            continue;
        }
        let tokens = tokenize_line(trimmed);
        if tokens.is_empty() {
            continue;
        }

        let keyword = tokens[0].as_str();
        let is_header = (keyword == "menuentry" || keyword == "submenu")
            && trimmed.starts_with(keyword)
            && trimmed[keyword.len()..]
                .chars()
                .next()
                .map(|c| c.is_whitespace() || c == '\'' || c == '"')
                .unwrap_or(false);

        if is_header {
            let id = parse_header_id(&tokens, line_no)?;
            let title = tokens.get(1).cloned().unwrap_or_default();
            let opens_block = tokens.iter().any(|t| t == "{");
            if keyword == "submenu" {
                if opens_block {
                    depth += 1;
                    submenus.push(OpenSubmenu { depth, id, title });
                }
            } else {
                if let Some(entry_id) = id {
                    let submenu_ids: Vec<String> =
                        submenus.iter().filter_map(|s| s.id.clone()).collect();
                    let mut path = String::new();
                    for sub_id in &submenu_ids {
                        path.push_str(sub_id);
                        path.push('>');
                    }
                    path.push_str(&entry_id);
                    let in_snapshot_submenu = submenus.iter().any(|s| s.is_snapshot());
                    entries.push(MenuEntry {
                        id: path,
                        title,
                        submenu_ids,
                        top_level: submenus.is_empty(),
                        in_snapshot_submenu,
                        kernel: None,
                    });
                    if opens_block {
                        depth += 1;
                        active_entry = Some((entries.len() - 1, depth));
                    }
                } else if opens_block {
                    depth += 1;
                }
            }
            continue;
        }

        // Capture the kernel image from `linux`-style lines in the entry body.
        if let Some((entry_index, _)) = active_entry {
            if matches!(keyword, "linux" | "linux16" | "linuxefi") {
                if entries[entry_index].kernel.is_none() {
                    if let Some(kernel) = tokens.get(1) {
                        entries[entry_index].kernel = Some(kernel.clone());
                    }
                }
            }
        }

        // Track braces so submenu and entry blocks close at the right place.
        for token in &tokens {
            if token == "{" {
                depth += 1;
            } else if token == "}" {
                depth = depth.saturating_sub(1);
                while let Some(submenu) = submenus.last() {
                    if submenu.depth > depth {
                        submenus.pop();
                    } else {
                        break;
                    }
                }
                if let Some((_, entry_depth)) = active_entry {
                    if depth < entry_depth {
                        active_entry = None;
                    }
                }
            }
        }
    }
    Ok(entries)
}

/// Return all `menuentry ... --id <id>` IDs in file order. Entries inside
/// `submenu ... --id <sub_id>` blocks are reported as `<sub_id>><id>`, and
/// nested submenus join all ancestor IDs with a single `>`.
pub fn menuentry_ids(content: &str) -> Result<Vec<String>, String> {
    Ok(parse_menu_entries(content)?
        .into_iter()
        .map(|entry| entry.id)
        .collect())
}

/// Verify that `grub.cfg` includes the `07_pond_boot_bless` state machine,
/// not only ordinary kernel menu entries.
pub fn has_boot_blessing_integration(content: &str) -> bool {
    const MARKER: &str = "# Pond boot blessing state machine (generated by 07_pond_boot_bless)";
    if !content.lines().any(|line| line.trim() == MARKER) {
        return false;
    }
    let mut has_load_env = false;
    let mut has_save_env = false;
    let mut has_state_var = false;
    for line in content.lines() {
        let trimmed = line.trim();
        if trimmed.is_empty() || trimmed.starts_with('#') {
            continue;
        }
        if trimmed.starts_with("load_env ") && trimmed.contains("pond_boot_state") {
            has_load_env = true;
        }
        if trimmed.contains("save_env ") && trimmed.contains("pond_boot_state") {
            has_save_env = true;
        }
        if trimmed.contains("pond_boot_state") {
            has_state_var = true;
        }
    }
    has_load_env && has_save_env && has_state_var
}

/// Choose the trial target and fallback entry automatically.
///
/// Target: first top-level `linux-pond` entry that is not `-lts` and not a
/// snapshot. Fallback: first `linux-pond-lts` entry, or else the first
/// snapshot entry under a submenu.
pub fn auto_select(content: &str) -> Result<AutoSelection, String> {
    let entries = parse_menu_entries(content)?;

    let target = entries
        .iter()
        .find(|entry| {
            entry.top_level && !entry.is_snapshot() && entry.kernel_kind() == Some(KernelKind::Pond)
        })
        .map(|entry| entry.id.clone())
        .ok_or_else(|| "no top-level linux-pond menuentry found in grub.cfg".to_string())?;

    let fallback = entries
        .iter()
        .find(|entry| !entry.is_snapshot() && entry.kernel_kind() == Some(KernelKind::PondLts))
        .map(|entry| entry.id.clone())
        .or_else(|| {
            entries
                .iter()
                .find(|entry| !entry.top_level && entry.is_snapshot())
                .map(|entry| entry.id.clone())
        })
        .ok_or_else(|| {
            "no linux-pond-lts menuentry and no snapshot entry under a submenu found in grub.cfg"
                .to_string()
        })?;

    Ok(AutoSelection { target, fallback })
}

/// Check that every requested ID exists in the grub.cfg text.
pub fn validate_ids(content: &str, wanted: &[&str]) -> Result<(), String> {
    let found = menuentry_ids(content)?;
    for id in wanted {
        if !found.iter().any(|f| f == id) {
            return Err(format!(
                "menuentry id '{}' not found in grub.cfg (found: {})",
                id,
                if found.is_empty() {
                    "none".to_string()
                } else {
                    found.join(", ")
                }
            ));
        }
    }
    Ok(())
}

pub fn validate_ids_from_file(path: &Path, wanted: &[&str]) -> Result<(), String> {
    let content = fs::read_to_string(path)
        .map_err(|e| format!("cannot read grub.cfg {}: {}", path.display(), e))?;
    validate_ids(&content, wanted)
}

#[cfg(test)]
mod tests {
    use super::*;

    const POND_GRUB_CFG: &str = r#"# Pond-style grub.cfg
set default=0
set timeout=5

submenu 'Pond snapshots' --id 'pond-snapshots' {
  menuentry 'Pond snapshot 2026-12-16' --id 'pond-snapshot-1' {
    linux /@/boot/vmlinuz-linux-pond root=UUID=1111-2222
  }
  submenu "Older snapshots" --id "pond-old" {
    menuentry 'Pond snapshot 2026-12-01' --id=pond-snapshot-old {
      linux /@/boot/vmlinuz-linux-pond root=UUID=1111-2222
    }
  }
}

menuentry 'Pond OS (linux-pond)' --class pond --class gnu-linux --id 'trial-entry' {
  linux /@/boot/vmlinuz-linux-pond root=UUID=1111-2222
  initrd /@/boot/initramfs-linux-pond.img
}

menuentry "Pond OS fallback (linux-pond-lts)" --class pond --id "fallback-entry" {
  linux /@/boot/vmlinuz-linux-pond-lts root=UUID=1111-2222
  initrd /@/boot/initramfs-linux-pond-lts.img
}

menuentry 'Unquoted ID' --id plain-id {
  linux /@/boot/vmlinuz-linux-pond root=UUID=1111-2222
}

menuentry 'Equals ID' --id=equals-id {
  linux /@/boot/vmlinuz-linux-pond root=UUID=1111-2222
}

# menuentry 'Commented out' --id commented-entry {
"#;

    // Realistic grub-mkconfig/grub-btrfs layout: snapshots submenu, top-level
    // LTS and main entries, an Advanced submenu, and a second main entry.
    const POND_REAL_GRUB_CFG: &str = r#"# DO NOT EDIT THIS FILE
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
  menuentry 'Pond snapshot 2026-12-01 09:00:00' --class pond --class gnu-linux --id 'pond-snapshot-old' {
    linux /@snapshots/2/snapshot/boot/vmlinuz-linux-pond root=UUID=1111-2222 rw quiet splash
    initrd /@snapshots/2/snapshot/boot/initramfs-linux-pond.img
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

menuentry 'Pond (second entry)' --id 'gnulinux-linux-pond-second' {
  linux /@/boot/vmlinuz-linux-pond root=UUID=1111-2222 rw
  initrd /@/boot/initramfs-linux-pond.img
}
"#;

    const POND_SNAPSHOT_ONLY_GRUB_CFG: &str = r#"# Realistic Pond config without an LTS kernel
set default="0"
set timeout=3

submenu 'Pond snapshots' --id 'pond-snapshots' {
  menuentry 'Pond snapshot 2026-12-16 09:00:00' --class pond --id 'pond-snapshot-1' {
    linux /@snapshots/1/snapshot/boot/vmlinuz-linux-pond root=UUID=1111-2222 rw
    initrd /@snapshots/1/snapshot/boot/initramfs-linux-pond.img
  }
}

menuentry 'Pond' --class pond --class gnu-linux --id 'gnulinux-linux-pond-simple' {
  linux /@/boot/vmlinuz-linux-pond root=UUID=1111-2222 rw quiet splash
  initrd /@/boot/initramfs-linux-pond.img
}
"#;

    #[test]
    fn parses_quoted_unquoted_equals_and_submenu_ids() {
        let ids = menuentry_ids(POND_GRUB_CFG).unwrap();
        assert_eq!(
            ids,
            vec![
                "pond-snapshots>pond-snapshot-1".to_string(),
                "pond-snapshots>pond-old>pond-snapshot-old".to_string(),
                "trial-entry".to_string(),
                "fallback-entry".to_string(),
                "plain-id".to_string(),
                "equals-id".to_string(),
            ]
        );
        assert!(!ids.contains(&"pond-snapshot-1".to_string()));
        assert!(!ids.contains(&"pond-snapshots".to_string()));
        assert!(!ids.contains(&"pond-old".to_string()));
        assert!(!ids.contains(&"commented-entry".to_string()));
    }

    #[test]
    fn nested_ids_use_single_gt_separator() {
        let ids = menuentry_ids(POND_GRUB_CFG).unwrap();
        assert!(ids.contains(&"pond-snapshots>pond-snapshot-1".to_string()));
        assert!(ids.contains(&"pond-snapshots>pond-old>pond-snapshot-old".to_string()));
        for id in &ids {
            assert!(
                !id.contains(">>"),
                "ID '{}' uses a repeated '>' separator",
                id
            );
        }
        let nested = ids
            .iter()
            .find(|id| id.ends_with("pond-snapshot-old"))
            .unwrap();
        assert_eq!(nested.matches('>').count(), 2);
        assert_eq!(nested, "pond-snapshots>pond-old>pond-snapshot-old");
    }

    #[test]
    fn validates_present_and_missing_ids() {
        assert!(validate_ids(
            POND_GRUB_CFG,
            &[
                "trial-entry",
                "fallback-entry",
                "pond-snapshots>pond-snapshot-1",
            ]
        )
        .is_ok());
        let err = validate_ids(POND_GRUB_CFG, &["trial-entry", "missing-entry"]).unwrap_err();
        assert!(err.contains("missing-entry"));
        assert!(err.contains("trial-entry"));
        let err = validate_ids(POND_GRUB_CFG, &["pond-snapshot-1"]).unwrap_err();
        assert!(err.contains("pond-snapshots>pond-snapshot-1"));
    }

    #[test]
    fn rejects_empty_id() {
        let content = "menuentry 'Bad' --id '' {\n}\n";
        assert!(menuentry_ids(content).is_err());
    }

    #[test]
    fn auto_select_picks_top_level_pond_and_lts_fallback() {
        let selection = auto_select(POND_REAL_GRUB_CFG).unwrap();
        assert_eq!(selection.target, "gnulinux-linux-pond-simple");
        assert_eq!(selection.fallback, "gnulinux-linux-pond-lts-simple");
    }

    #[test]
    fn auto_select_falls_back_to_first_snapshot_entry() {
        let selection = auto_select(POND_SNAPSHOT_ONLY_GRUB_CFG).unwrap();
        assert_eq!(selection.target, "gnulinux-linux-pond-simple");
        assert_eq!(selection.fallback, "pond-snapshots>pond-snapshot-1");
    }

    #[test]
    fn auto_select_errors_without_lts_or_snapshot() {
        let content = r#"menuentry 'Pond' --class pond --id 'pond-main' {
  linux /@/boot/vmlinuz-linux-pond root=UUID=1111-2222 rw
}
"#;
        let err = auto_select(content).unwrap_err();
        assert!(err.contains("no linux-pond-lts"));
        assert!(err.contains("snapshot"));
    }

    #[test]
    fn auto_select_errors_without_top_level_pond_entry() {
        let content = r#"submenu 'Pond snapshots' --id 'pond-snapshots' {
  menuentry 'Pond snapshot' --id 'pond-snapshot-1' {
    linux /@snapshots/1/snapshot/boot/vmlinuz-linux-pond root=UUID=1111-2222
  }
}
menuentry 'Pond LTS' --id 'pond-lts' {
  linux /@/boot/vmlinuz-linux-pond-lts root=UUID=1111-2222
}
"#;
        let err = auto_select(content).unwrap_err();
        assert!(err.contains("no top-level linux-pond"));
    }

    #[test]
    fn detects_boot_blessing_integration_marker_and_directives() {
        assert!(!has_boot_blessing_integration(POND_REAL_GRUB_CFG));
        let with_bless = format!(
            "{}\n{}",
            POND_REAL_GRUB_CFG,
            r#"# Pond boot blessing state machine (generated by 07_pond_boot_bless)
load_env --file "${pond_grubenv}" pond_boot_state pond_boot_target pond_boot_fallback pond_boot_id
if save_env --file "${pond_grubenv}" pond_boot_state; then
  set default="${pond_boot_target}"
fi"#
        );
        assert!(has_boot_blessing_integration(&with_bless));
    }
}
