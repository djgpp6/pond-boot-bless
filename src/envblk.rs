//! Native parser and writer for the 1024-byte GRUB environment block.
//!
//! Format (see GRUB `grub-core/lib/envblk.c`):
//! - Exactly 1024 bytes.
//! - Starts with the signature `# GRUB Environment Block\n`.
//! - Each variable is one `name=value\n` record.
//! - `\`, newline and carriage return are escaped with a leading `\`
//!   (GRUB itself only escapes `\` and newline; escaping CR the same way is
//!   understood by GRUB's unescaper, which keeps the next byte literally).
//! - Unused space is padded with `#`. Lines that start with `#` are ignored
//!   by GRUB (this also covers the warning line that newer `grub-editenv`
//!   writes after the signature).

use std::fs::{self, File, OpenOptions};
use std::io::{ErrorKind, Write};
use std::path::{Path, PathBuf};

pub const BLOCK_SIZE: usize = 1024;
pub const HEADER: &[u8] = b"# GRUB Environment Block\n";

pub const STATE_KEY: &str = "pond_boot_state";
pub const TARGET_KEY: &str = "pond_boot_target";
pub const FALLBACK_KEY: &str = "pond_boot_fallback";
pub const ID_KEY: &str = "pond_boot_id";

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct EnvBlock {
    entries: Vec<(String, String)>,
}

impl Default for EnvBlock {
    fn default() -> Self {
        Self::new()
    }
}

impl EnvBlock {
    pub fn new() -> Self {
        EnvBlock {
            entries: Vec::new(),
        }
    }

    pub fn get(&self, name: &str) -> Option<&str> {
        self.entries
            .iter()
            .find(|(key, _)| key == name)
            .map(|(_, value)| value.as_str())
    }

    pub fn set(&mut self, name: &str, value: &str) -> Result<(), String> {
        validate_name(name)?;
        if value.contains('\0') {
            return Err(format!("value for '{}' contains a NUL byte", name));
        }
        if let Some(entry) = self.entries.iter_mut().find(|(key, _)| key == name) {
            entry.1 = value.to_string();
        } else {
            self.entries.push((name.to_string(), value.to_string()));
        }
        Ok(())
    }

    pub fn remove(&mut self, name: &str) {
        self.entries.retain(|(key, _)| key != name);
    }

    /// Parse an environment block. The block must be exactly 1024 bytes.
    pub fn from_bytes(data: &[u8]) -> Result<Self, String> {
        if data.len() != BLOCK_SIZE {
            return Err(format!(
                "environment block is {} bytes; expected exactly {} bytes",
                data.len(),
                BLOCK_SIZE
            ));
        }
        if data.len() < HEADER.len() || !data.starts_with(HEADER) {
            return Err("invalid environment block signature".to_string());
        }

        let mut entries: Vec<(String, String)> = Vec::new();
        let mut pos = HEADER.len();

        while pos < data.len() {
            // Padding or a comment line (for example grub-editenv's warning).
            if data[pos] == b'#' {
                while pos < data.len() && data[pos] != b'\n' {
                    pos += 1;
                }
                if pos < data.len() {
                    pos += 1;
                }
                continue;
            }

            let name_start = pos;
            while pos < data.len() && data[pos] != b'=' && data[pos] != b'\n' {
                pos += 1;
            }
            if pos >= data.len() || data[pos] != b'=' {
                return Err("malformed environment block: missing '='".to_string());
            }
            let name = String::from_utf8(data[name_start..pos].to_vec())
                .map_err(|_| "variable name is not valid UTF-8".to_string())?;
            validate_name(&name)?;
            pos += 1;

            let mut raw_value: Vec<u8> = Vec::new();
            loop {
                if pos >= data.len() {
                    return Err(format!(
                        "malformed environment block: unterminated value for '{}'",
                        name
                    ));
                }
                let byte = data[pos];
                if byte == b'\\' {
                    pos += 1;
                    if pos >= data.len() {
                        return Err(format!(
                            "malformed environment block: dangling escape for '{}'",
                            name
                        ));
                    }
                    raw_value.push(data[pos]);
                    pos += 1;
                } else if byte == b'\n' {
                    pos += 1;
                    break;
                } else {
                    raw_value.push(byte);
                    pos += 1;
                }
            }
            let value = String::from_utf8(raw_value)
                .map_err(|_| format!("value for '{}' is not valid UTF-8", name))?;

            if let Some(entry) = entries.iter_mut().find(|(key, _)| *key == name) {
                entry.1 = value;
            } else {
                entries.push((name, value));
            }
        }

        Ok(EnvBlock { entries })
    }

    /// Serialize to the exact 1024-byte GRUB environment block, or fail if the
    /// encoded content does not fit in 1024 bytes.
    pub fn to_bytes(&self) -> Result<Vec<u8>, String> {
        let mut out: Vec<u8> = Vec::with_capacity(BLOCK_SIZE);
        out.extend_from_slice(HEADER);
        for (name, value) in &self.entries {
            validate_name(name)?;
            out.extend_from_slice(name.as_bytes());
            out.push(b'=');
            encode_value(value, &mut out);
            out.push(b'\n');
        }
        if out.len() > BLOCK_SIZE {
            return Err(format!(
                "environment block overflow: {} bytes exceeds {} bytes",
                out.len(),
                BLOCK_SIZE
            ));
        }
        out.resize(BLOCK_SIZE, b'#');
        Ok(out)
    }

    pub fn from_file(path: &Path) -> Result<Self, String> {
        let data = fs::read(path)
            .map_err(|e| format!("cannot read environment block {}: {}", path.display(), e))?;
        Self::from_bytes(&data)
    }

    /// Write atomically: temp file in the same directory, `sync_all`, rename,
    /// then fsync the parent directory.
    pub fn write_atomic(&self, path: &Path) -> Result<(), String> {
        let bytes = self.to_bytes()?;
        self.write_atomic_with(path, &bytes, |file, bytes| {
            file.write_all(bytes).and_then(|_| file.sync_all())
        })
    }

    fn write_atomic_with<F>(&self, path: &Path, bytes: &[u8], write_temp: F) -> Result<(), String>
    where
        F: FnOnce(&mut File, &[u8]) -> std::io::Result<()>,
    {
        let parent: PathBuf = match path.parent() {
            Some(p) if !p.as_os_str().is_empty() => p.to_path_buf(),
            _ => PathBuf::from("."),
        };
        fs::create_dir_all(&parent)
            .map_err(|e| format!("cannot create directory {}: {}", parent.display(), e))?;
        let file_name = path
            .file_name()
            .ok_or_else(|| format!("invalid path {}", path.display()))?
            .to_string_lossy()
            .to_string();

        let mut attempt: u32 = 0;
        let tmp_path = loop {
            let candidate = parent.join(format!(
                ".{}.tmp.{}.{}",
                file_name,
                std::process::id(),
                attempt
            ));
            match OpenOptions::new()
                .write(true)
                .create_new(true)
                .open(&candidate)
            {
                Ok(mut file) => {
                    let write_result = write_temp(&mut file, bytes);
                    if let Err(e) = write_result {
                        let _ = fs::remove_file(&candidate);
                        return Err(format!(
                            "cannot write temporary environment block {}: {}",
                            candidate.display(),
                            e
                        ));
                    }
                    break candidate;
                }
                Err(e) if e.kind() == ErrorKind::AlreadyExists && attempt < 1000 => {
                    attempt += 1;
                }
                Err(e) => {
                    return Err(format!(
                        "cannot create temporary environment block in {}: {}",
                        parent.display(),
                        e
                    ));
                }
            }
        };

        if let Err(e) = fs::rename(&tmp_path, path) {
            let _ = fs::remove_file(&tmp_path);
            return Err(format!(
                "cannot replace environment block {}: {}",
                path.display(),
                e
            ));
        }

        let dir = File::open(&parent).map_err(|e| {
            format!(
                "cannot open directory {} for fsync: {}",
                parent.display(),
                e
            )
        })?;
        dir.sync_all()
            .map_err(|e| format!("cannot fsync directory {}: {}", parent.display(), e))?;
        Ok(())
    }
}

fn validate_name(name: &str) -> Result<(), String> {
    if name.is_empty() {
        return Err("variable name is empty".to_string());
    }
    for byte in name.bytes() {
        if byte == b'='
            || byte == b'\n'
            || byte == b'\r'
            || byte == b'#'
            || byte == b'\0'
            || byte == b' '
            || byte == b'\t'
        {
            return Err(format!("invalid character in variable name '{}'", name));
        }
    }
    Ok(())
}

/// GRUB-compatible escaping: prefix `\`, newline and CR with `\`.
fn encode_value(value: &str, out: &mut Vec<u8>) {
    for byte in value.bytes() {
        if byte == b'\\' || byte == b'\n' || byte == b'\r' {
            out.push(b'\\');
        }
        out.push(byte);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::process::Command;
    use std::sync::atomic::{AtomicU64, Ordering};
    use std::time::{SystemTime, UNIX_EPOCH};

    static TEMP_COUNTER: AtomicU64 = AtomicU64::new(0);

    fn temp_dir(tag: &str) -> PathBuf {
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let count = TEMP_COUNTER.fetch_add(1, Ordering::SeqCst);
        let dir = std::env::temp_dir().join(format!(
            "pond-boot-bless-{}-{}-{}-{}",
            tag,
            std::process::id(),
            nanos,
            count
        ));
        fs::create_dir_all(&dir).unwrap();
        dir
    }

    #[test]
    fn roundtrip_values() {
        let mut env = EnvBlock::new();
        env.set(STATE_KEY, "pending").unwrap();
        env.set("backslash", "a\\b\\c").unwrap();
        env.set("multiline", "line1\nline2").unwrap();
        env.set("carriage", "x\ry").unwrap();
        env.set("hash_and_equal", "#a=b=c").unwrap();
        env.set("empty", "").unwrap();

        let bytes = env.to_bytes().unwrap();
        assert_eq!(bytes.len(), BLOCK_SIZE);
        let parsed = EnvBlock::from_bytes(&bytes).unwrap();
        assert_eq!(parsed.get(STATE_KEY), Some("pending"));
        assert_eq!(parsed.get("backslash"), Some("a\\b\\c"));
        assert_eq!(parsed.get("multiline"), Some("line1\nline2"));
        assert_eq!(parsed.get("carriage"), Some("x\ry"));
        assert_eq!(parsed.get("hash_and_equal"), Some("#a=b=c"));
        assert_eq!(parsed.get("empty"), Some(""));
    }

    #[test]
    fn escaping_uses_backslash_prefix() {
        let mut env = EnvBlock::new();
        env.set("k", "a\\b\nc\rd").unwrap();
        let bytes = env.to_bytes().unwrap();

        let mut expected: Vec<u8> = Vec::new();
        expected.extend_from_slice(b"k=a");
        expected.push(b'\\');
        expected.push(b'\\');
        expected.push(b'b');
        expected.push(b'\\');
        expected.push(b'\n');
        expected.push(b'c');
        expected.push(b'\\');
        expected.push(b'\r');
        expected.push(b'd');
        expected.push(b'\n');

        assert!(bytes.starts_with(HEADER));
        assert!(bytes[HEADER.len()..].starts_with(&expected));
    }

    #[test]
    fn exact_1024_byte_size_and_hash_padding() {
        let env = EnvBlock::new();
        let bytes = env.to_bytes().unwrap();
        assert_eq!(bytes.len(), BLOCK_SIZE);
        assert!(bytes.starts_with(HEADER));
        assert!(bytes[HEADER.len()..].iter().all(|b| *b == b'#'));
        assert_eq!(&bytes[bytes.len() - 4..], b"####");
    }

    #[test]
    fn overflow_is_rejected_and_existing_file_is_kept() {
        let dir = temp_dir("overflow");
        let path = dir.join("grubenv");

        let mut small = EnvBlock::new();
        small.set(STATE_KEY, "idle").unwrap();
        small.write_atomic(&path).unwrap();

        let mut huge = EnvBlock::new();
        huge.set("big", &"x".repeat(BLOCK_SIZE)).unwrap();
        assert!(huge.to_bytes().is_err());
        assert!(huge.write_atomic(&path).is_err());

        let still = EnvBlock::from_file(&path).unwrap();
        assert_eq!(still.get(STATE_KEY), Some("idle"));
        assert_eq!(fs::read(&path).unwrap().len(), BLOCK_SIZE);
        let tmp_files: Vec<_> = fs::read_dir(&dir)
            .unwrap()
            .filter_map(|e| e.ok())
            .filter(|e| e.file_name().to_string_lossy().contains(".tmp."))
            .collect();
        assert!(tmp_files.is_empty());
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn interrupted_temp_write_preserves_existing_block() {
        let dir = temp_dir("interrupted");
        let path = dir.join("grubenv");

        let mut original = EnvBlock::new();
        original.set(STATE_KEY, "idle").unwrap();
        original.write_atomic(&path).unwrap();
        let before = fs::read(&path).unwrap();

        let mut next = EnvBlock::new();
        next.set(STATE_KEY, "pending").unwrap();
        let bytes = next.to_bytes().unwrap();
        let error = next
            .write_atomic_with(&path, &bytes, |file, bytes| {
                file.write_all(&bytes[..16])?;
                Err(std::io::Error::other("simulated interruption"))
            })
            .unwrap_err();
        assert!(error.contains("simulated interruption"));
        assert_eq!(fs::read(&path).unwrap(), before);
        let tmp_files: Vec<_> = fs::read_dir(&dir)
            .unwrap()
            .filter_map(|e| e.ok())
            .filter(|e| e.file_name().to_string_lossy().contains(".tmp."))
            .collect();
        assert!(tmp_files.is_empty());
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn failed_rename_cleans_up_temp_file() {
        let dir = temp_dir("rename");
        let target = dir.join("grubenv");
        fs::create_dir(&target).unwrap();

        let mut env = EnvBlock::new();
        env.set(STATE_KEY, "idle").unwrap();
        assert!(env.write_atomic(&target).is_err());
        assert!(target.is_dir());
        let tmp_files: Vec<_> = fs::read_dir(&dir)
            .unwrap()
            .filter_map(|e| e.ok())
            .filter(|e| e.file_name().to_string_lossy().contains(".tmp."))
            .collect();
        assert!(tmp_files.is_empty());
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn stale_temp_file_does_not_affect_existing_block() {
        let dir = temp_dir("stale-temp");
        let path = dir.join("grubenv");

        let mut env = EnvBlock::new();
        env.set(STATE_KEY, "pending").unwrap();
        env.write_atomic(&path).unwrap();
        fs::write(dir.join(".grubenv.tmp.99999.0"), b"partial").unwrap();

        let parsed = EnvBlock::from_file(&path).unwrap();
        assert_eq!(parsed.get(STATE_KEY), Some("pending"));
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn accepts_exactly_1024_bytes_without_padding() {
        let mut env = EnvBlock::new();
        // Header is 22 bytes; fill exactly to 1024 bytes with one record.
        let overhead = HEADER.len() + "k=".len() + "\n".len();
        let value = "v".repeat(BLOCK_SIZE - overhead);
        env.set("k", &value).unwrap();
        let bytes = env.to_bytes().unwrap();
        assert_eq!(bytes.len(), BLOCK_SIZE);
        assert!(!bytes.ends_with(b"#"));
        let parsed = EnvBlock::from_bytes(&bytes).unwrap();
        assert_eq!(parsed.get("k"), Some(value.as_str()));
    }

    #[test]
    fn rejects_oversized_input_block() {
        let bytes = vec![b'#'; BLOCK_SIZE + 1];
        assert!(EnvBlock::from_bytes(&bytes).is_err());
    }

    #[test]
    fn rejects_truncated_input_block() {
        let bytes = vec![b'#'; BLOCK_SIZE - 1];
        assert!(EnvBlock::from_bytes(&bytes).is_err());
        let header_only = HEADER.to_vec();
        assert!(EnvBlock::from_bytes(&header_only).is_err());
    }

    #[test]
    fn interop_with_grub_editenv() {
        let available = Command::new("grub-editenv")
            .arg("--version")
            .output()
            .map(|o| o.status.success())
            .unwrap_or(false);
        if !available {
            eprintln!("grub-editenv not installed; skipping interop test");
            return;
        }

        let dir = temp_dir("interop");
        let path = dir.join("grubenv");

        // Direction 1: our writer -> grub-editenv reads and updates.
        let mut env = EnvBlock::new();
        env.set(STATE_KEY, "pending").unwrap();
        env.set("backslash", "a\\b").unwrap();
        env.set("multiline", "line1\nline2").unwrap();
        env.set("carriage", "x\ry").unwrap();
        env.write_atomic(&path).unwrap();

        let output = Command::new("grub-editenv")
            .arg(&path)
            .arg("list")
            .output()
            .unwrap();
        assert!(output.status.success(), "grub-editenv list failed");
        let listed = String::from_utf8_lossy(&output.stdout);
        assert!(listed.contains("pond_boot_state=pending"));
        assert!(listed.contains("backslash=a\\b"));
        assert!(listed.contains("multiline=line1\nline2"));
        assert!(listed.contains("carriage=x\ry"));

        let status = Command::new("grub-editenv")
            .arg(&path)
            .arg("set")
            .arg("pond_boot_target=trial-entry")
            .status()
            .unwrap();
        assert!(status.success(), "grub-editenv set failed");

        let reread = EnvBlock::from_file(&path).unwrap();
        assert_eq!(reread.get(STATE_KEY), Some("pending"));
        assert_eq!(reread.get("backslash"), Some("a\\b"));
        assert_eq!(reread.get("multiline"), Some("line1\nline2"));
        assert_eq!(reread.get("carriage"), Some("x\ry"));
        assert_eq!(reread.get("pond_boot_target"), Some("trial-entry"));
        assert_eq!(fs::read(&path).unwrap().len(), BLOCK_SIZE);

        // Direction 2: grub-editenv creates/writes -> our parser reads.
        let path2 = dir.join("grubenv2");
        let status = Command::new("grub-editenv")
            .arg(&path2)
            .arg("create")
            .status()
            .unwrap();
        assert!(status.success(), "grub-editenv create failed");
        let status = Command::new("grub-editenv")
            .arg(&path2)
            .arg("set")
            .arg("pond_boot_state=trying")
            .arg("multiline=line1\nline2")
            .arg("backslash=back\\slash")
            .status()
            .unwrap();
        assert!(status.success(), "grub-editenv set failed");

        let parsed = EnvBlock::from_file(&path2).unwrap();
        assert_eq!(parsed.get(STATE_KEY), Some("trying"));
        assert_eq!(parsed.get("multiline"), Some("line1\nline2"));
        assert_eq!(parsed.get("backslash"), Some("back\\slash"));

        let _ = fs::remove_dir_all(&dir);
    }
}
