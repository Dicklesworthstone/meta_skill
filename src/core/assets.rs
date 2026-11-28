//! Deterministic, bounded snapshots of skill companion files.
//!
//! Paths in snapshots are package-relative and use forward slashes on every
//! platform. Captured bytes are never executed or read back from live sources
//! during disclosure.

use std::collections::HashSet;
use std::fs::{self, File};
use std::io::Read;
use std::path::{Path, PathBuf};

use base64::{Engine as _, engine::general_purpose::STANDARD};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

use super::skill::{
    AssetEncoding, CompanionFile, CompanionKind, ReferenceFile, ScriptFile, SkillAssets, TestFile,
};
use crate::error::{MsError, Result};

pub const MAX_ASSET_FILE_BYTES: usize = 1024 * 1024;
pub const MAX_ASSET_TOTAL_BYTES: usize = 8 * 1024 * 1024;
pub const MAX_ASSET_FILES: usize = 512;
/// Bound the serialized payload before parsing an archive blob.
pub const MAX_ASSET_SNAPSHOT_BYTES: usize = 2 * MAX_ASSET_TOTAL_BYTES + MAX_ASSET_FILES * 4096;
const MAX_ASSET_PATH_BYTES: usize = 1024;
const MAX_ASSET_ENTRIES: usize = 4096;
const MAX_ASSET_DEPTH: usize = 32;
const ASSET_DIRECTORIES: [&str; 4] = ["scripts", "references", "tests", "assets"];

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AssetSnapshot {
    pub format_version: u32,
    pub files: Vec<CompanionFile>,
}

impl Default for AssetSnapshot {
    fn default() -> Self {
        Self {
            format_version: Self::FORMAT_VERSION,
            files: Vec::new(),
        }
    }
}

impl AssetSnapshot {
    pub const FORMAT_VERSION: u32 = 1;

    /// Validate paths, canonical encoding, size limits, and every content hash.
    /// Call this before accepting any snapshot loaded from a journal or Git.
    pub fn validate(&self) -> Result<()> {
        if self.format_version != Self::FORMAT_VERSION {
            return Err(invalid(format!(
                "unsupported snapshot format {}",
                self.format_version
            )));
        }
        if self.files.len() > MAX_ASSET_FILES {
            return Err(invalid("too many companion files"));
        }
        let mut previous: Option<&str> = None;
        let mut total = 0usize;
        for file in &self.files {
            let path = validate_path(&file.path, file.kind)?;
            if previous.is_some_and(|prev| prev >= path) {
                return Err(invalid("companion paths must be sorted and unique"));
            }
            previous = Some(path);
            if file.size_bytes > MAX_ASSET_FILE_BYTES as u64 {
                return Err(invalid(format!(
                    "companion '{path}' exceeds the file size limit"
                )));
            }
            let content = file
                .content
                .as_ref()
                .ok_or_else(|| invalid(format!("companion '{path}' has no captured payload")))?;
            let bytes = match file.encoding {
                AssetEncoding::Utf8 => {
                    if content.len() > MAX_ASSET_FILE_BYTES {
                        return Err(invalid(format!(
                            "companion '{path}' exceeds the file size limit"
                        )));
                    }
                    if content.bytes().any(|byte| {
                        byte.is_ascii_control() && !matches!(byte, b'\n' | b'\r' | b'\t')
                    }) {
                        return Err(invalid(format!(
                            "companion '{path}' contains control bytes and must use base64"
                        )));
                    }
                    content.as_bytes().to_vec()
                }
                AssetEncoding::Base64 => {
                    if content.len() > MAX_ASSET_FILE_BYTES.div_ceil(3) * 4 {
                        return Err(invalid(format!(
                            "companion '{path}' exceeds the encoded size limit"
                        )));
                    }
                    let decoded = STANDARD.decode(content).map_err(|err| {
                        invalid(format!("companion '{path}' has invalid base64: {err}"))
                    })?;
                    if STANDARD.encode(&decoded) != *content {
                        return Err(invalid(format!(
                            "companion '{path}' has noncanonical base64"
                        )));
                    }
                    decoded
                }
            };
            if bytes.len() as u64 != file.size_bytes {
                return Err(invalid(format!(
                    "companion '{path}' size does not match its payload"
                )));
            }
            let actual_hash = hex::encode(Sha256::digest(&bytes));
            if file.sha256 != actual_hash {
                return Err(invalid(format!(
                    "companion '{path}' SHA-256 does not match its payload"
                )));
            }
            total = total
                .checked_add(bytes.len())
                .ok_or_else(|| invalid("companion size overflow"))?;
            if total > MAX_ASSET_TOTAL_BYTES {
                return Err(invalid("companion package exceeds the total size limit"));
            }
        }
        Ok(())
    }

    /// Compact metadata persisted in SQLite; content stays in the Git snapshot.
    #[must_use]
    pub fn metadata(&self) -> SkillAssets {
        self.as_skill_assets(false)
    }

    /// Hydrate the same metadata with exact archived payloads for Complete load.
    #[must_use]
    pub fn with_contents(&self) -> SkillAssets {
        self.as_skill_assets(true)
    }

    fn as_skill_assets(&self, include_content: bool) -> SkillAssets {
        let mut assets = SkillAssets::default();
        for file in &self.files {
            match file.kind {
                CompanionKind::Script => assets.scripts.push(ScriptFile {
                    path: file.path.clone(),
                    language: script_language(&file.path),
                    description: None,
                }),
                CompanionKind::Reference => assets.references.push(ReferenceFile {
                    path: file.path.clone(),
                    file_type: file
                        .path
                        .extension()
                        .and_then(|value| value.to_str())
                        .unwrap_or("text")
                        .to_ascii_lowercase(),
                }),
                CompanionKind::Test => assets.tests.push(TestFile {
                    path: file.path.clone(),
                    framework: file
                        .path
                        .extension()
                        .and_then(|value| value.to_str())
                        .map(str::to_ascii_lowercase),
                }),
                CompanionKind::Asset => {}
            }
            let mut descriptor = file.clone();
            if !include_content {
                descriptor.content = None;
            }
            assets.files.push(descriptor);
        }
        assets
    }
}

fn invalid(message: impl std::fmt::Display) -> MsError {
    MsError::ValidationFailed(format!("skill companions: {message}"))
}

fn kind_for_directory(name: &str) -> Option<CompanionKind> {
    match name {
        "scripts" => Some(CompanionKind::Script),
        "references" => Some(CompanionKind::Reference),
        "tests" => Some(CompanionKind::Test),
        "assets" => Some(CompanionKind::Asset),
        _ => None,
    }
}

fn validate_path(path: &Path, kind: CompanionKind) -> Result<&str> {
    let path = path
        .to_str()
        .ok_or_else(|| invalid("companion path is not UTF-8"))?;
    if path.len() > MAX_ASSET_PATH_BYTES
        || path.contains('\\')
        || path.contains(':')
        || path.chars().any(char::is_control)
    {
        return Err(invalid(format!("unsafe companion path '{path}'")));
    }
    let mut parts = path.split('/');
    let prefix = parts.next().unwrap_or_default();
    let tail: Vec<_> = parts.collect();
    if kind_for_directory(prefix) != Some(kind)
        || tail.is_empty()
        || tail
            .iter()
            .any(|part| part.is_empty() || *part == "." || *part == "..")
    {
        return Err(invalid(format!("unsafe companion path '{path}'")));
    }
    Ok(path)
}

fn script_language(path: &Path) -> String {
    match path
        .extension()
        .and_then(|value| value.to_str())
        .unwrap_or("unknown")
        .to_ascii_lowercase()
        .as_str()
    {
        "py" => "python".to_string(),
        "rb" => "ruby".to_string(),
        "js" | "mjs" | "cjs" => "javascript".to_string(),
        "ts" => "typescript".to_string(),
        "rs" => "rust".to_string(),
        "sh" | "bash" | "zsh" => "bash".to_string(),
        other => other.to_string(),
    }
}

fn package_root(skill_markdown: &Path) -> Result<PathBuf> {
    let parent = skill_markdown
        .parent()
        .filter(|path| !path.as_os_str().is_empty())
        .unwrap_or_else(|| Path::new("."));
    let root = fs::canonicalize(parent)?;
    let markdown = fs::canonicalize(skill_markdown)?;
    if !markdown.starts_with(&root) || !markdown.is_file() {
        return Err(invalid(
            "SKILL.md resolves outside its package or is not a regular file",
        ));
    }
    Ok(root)
}

/// Capture all companions exactly once before beginning a persistence operation.
pub fn discover(skill_markdown: &Path) -> Result<AssetSnapshot> {
    let root = package_root(skill_markdown)?;
    let (paths, _) = companion_paths(&root)?;
    let mut snapshot = AssetSnapshot::default();
    let mut total = 0usize;
    for relative in paths {
        let portable = relative
            .components()
            .map(|component| {
                component
                    .as_os_str()
                    .to_str()
                    .ok_or_else(|| invalid("companion path is not UTF-8"))
            })
            .collect::<Result<Vec<_>>>()?
            .join("/");
        let portable_path = PathBuf::from(&portable);
        let prefix = portable.split('/').next().unwrap_or_default();
        let kind =
            kind_for_directory(prefix).ok_or_else(|| invalid("invalid companion directory"))?;
        validate_path(&portable_path, kind)?;
        // Check again immediately before reading: discovery never trusts a link
        // merely because its parent was inside the package.
        let target = fs::canonicalize(root.join(&relative))?;
        if !target.starts_with(&root) {
            return Err(invalid(format!(
                "companion '{portable}' resolves outside its package"
            )));
        }
        let file = File::open(&target)?;
        let metadata = file.metadata()?;
        if !metadata.is_file() || metadata.len() > MAX_ASSET_FILE_BYTES as u64 {
            return Err(invalid(format!(
                "companion '{portable}' is not a bounded regular file"
            )));
        }
        let mut bytes = Vec::new();
        file.take(MAX_ASSET_FILE_BYTES as u64 + 1)
            .read_to_end(&mut bytes)?;
        if bytes.len() > MAX_ASSET_FILE_BYTES {
            return Err(invalid(format!(
                "companion '{portable}' exceeds the file size limit"
            )));
        }
        total = total
            .checked_add(bytes.len())
            .ok_or_else(|| invalid("companion size overflow"))?;
        if total > MAX_ASSET_TOTAL_BYTES {
            return Err(invalid("companion package exceeds the total size limit"));
        }
        let (encoding, content) = match std::str::from_utf8(&bytes) {
            Ok(text)
                if !bytes.iter().any(|byte| {
                    byte.is_ascii_control() && !matches!(*byte, b'\n' | b'\r' | b'\t')
                }) =>
            {
                (AssetEncoding::Utf8, text.to_string())
            }
            _ => (AssetEncoding::Base64, STANDARD.encode(&bytes)),
        };
        #[cfg(unix)]
        let executable = {
            use std::os::unix::fs::PermissionsExt;
            metadata.permissions().mode() & 0o111 != 0
        };
        #[cfg(not(unix))]
        let executable = false;
        snapshot.files.push(CompanionFile {
            path: portable_path,
            kind,
            encoding,
            size_bytes: bytes.len() as u64,
            sha256: hex::encode(Sha256::digest(&bytes)),
            executable,
            content: Some(content),
        });
    }
    snapshot
        .files
        .sort_by(|left, right| left.path.to_str().cmp(&right.path.to_str()));
    snapshot.validate()?;
    Ok(snapshot)
}

fn companion_paths(root: &Path) -> Result<(Vec<PathBuf>, Vec<PathBuf>)> {
    let mut files = Vec::new();
    let mut directories = Vec::new();
    let mut visited = HashSet::new();
    let mut entry_count = 0usize;
    for name in ASSET_DIRECTORIES {
        let relative = PathBuf::from(name);
        match fs::symlink_metadata(root.join(&relative)) {
            Ok(_) => walk_companions(
                root,
                &relative,
                0,
                &mut visited,
                &mut entry_count,
                &mut files,
                &mut directories,
            )?,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
            Err(error) => return Err(error.into()),
        }
    }
    files.sort();
    directories.sort();
    Ok((files, directories))
}

fn walk_companions(
    root: &Path,
    relative: &Path,
    depth: usize,
    ancestors: &mut HashSet<PathBuf>,
    entry_count: &mut usize,
    files: &mut Vec<PathBuf>,
    directories: &mut Vec<PathBuf>,
) -> Result<()> {
    if depth > MAX_ASSET_DEPTH {
        return Err(invalid("companion directory depth limit exceeded"));
    }
    let target = fs::canonicalize(root.join(relative))?;
    if !target.starts_with(root) {
        return Err(invalid(format!(
            "companion '{}' resolves outside its package",
            relative.display()
        )));
    }
    let metadata = fs::metadata(&target)?;
    if metadata.is_file() {
        if files.len() >= MAX_ASSET_FILES {
            return Err(invalid("too many companion files"));
        }
        files.push(relative.to_path_buf());
        return Ok(());
    }
    if !metadata.is_dir() {
        return Err(invalid(format!(
            "companion '{}' is not a regular file or directory",
            relative.display()
        )));
    }
    // A nested skill is indexed as its own package, not captured into its parent.
    if target.join("SKILL.md").is_file() {
        return Ok(());
    }
    if !ancestors.insert(target.clone()) {
        return Err(invalid(format!(
            "companion directory cycle at '{}'",
            relative.display()
        )));
    }
    directories.push(relative.to_path_buf());
    let mut children = Vec::new();
    for entry in fs::read_dir(&target)? {
        *entry_count += 1;
        if *entry_count > MAX_ASSET_ENTRIES {
            return Err(invalid("companion directory entry limit exceeded"));
        }
        children.push(entry?.file_name());
    }
    children.sort();
    for child in children {
        walk_companions(
            root,
            &relative.join(child),
            depth + 1,
            ancestors,
            entry_count,
            files,
            directories,
        )?;
    }
    ancestors.remove(&target);
    Ok(())
}

/// Include directory stamps as well as files so additions/removals, including
/// the first file in a previously empty subdirectory, trigger watch refreshes.
#[must_use]
pub fn watch_paths(skill_markdown: &Path) -> Vec<PathBuf> {
    let parent = skill_markdown
        .parent()
        .filter(|path| !path.as_os_str().is_empty())
        .unwrap_or_else(|| Path::new("."));
    let mut result: Vec<_> = ASSET_DIRECTORIES
        .iter()
        .map(|name| parent.join(name))
        .collect();
    if let Ok(root) = package_root(skill_markdown) {
        if let Ok((files, directories)) = companion_paths(&root) {
            result.extend(
                files
                    .into_iter()
                    .chain(directories)
                    .map(|path| parent.join(path)),
            );
        }
    }
    result.sort();
    result.dedup();
    result
}

/// Render an exact payload in its own section. A dynamically sized fence keeps
/// backticks inside a companion from terminating the surrounding code block.
#[must_use]
pub fn render_companion(file: &CompanionFile) -> String {
    let content = file.content.as_deref().unwrap_or_default();
    let longest_run = content
        .split(|character| character != '\u{0060}')
        .map(str::len)
        .max()
        .unwrap_or(0);
    let fence = "\u{0060}".repeat(3usize.max(longest_run + 1));
    let encoding = match file.encoding {
        AssetEncoding::Utf8 => "text",
        AssetEncoding::Base64 => "base64",
    };
    format!(
        "### {}\n\nSHA-256: {} | {} bytes | executable: {}\n\n{fence}{encoding}\n{content}\n{fence}\n\n",
        file.path.display(),
        file.sha256,
        file.size_bytes,
        file.executable
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    fn package() -> tempfile::TempDir {
        let dir = tempfile::tempdir().unwrap();
        fs::write(dir.path().join("SKILL.md"), "# Package\n").unwrap();
        dir
    }

    #[test]
    fn captures_nested_text_binary_and_metadata_deterministically() {
        let dir = package();
        fs::create_dir_all(dir.path().join("scripts/nested")).unwrap();
        fs::create_dir_all(dir.path().join("references")).unwrap();
        fs::create_dir_all(dir.path().join("assets/templates")).unwrap();
        fs::write(dir.path().join("scripts/nested/check.py"), "print('ok')\n").unwrap();
        fs::write(dir.path().join("references/sample.bin"), [0, 255, 13, 10]).unwrap();
        fs::write(dir.path().join("assets/templates/config.txt"), "café 🦀\n").unwrap();
        let markdown = dir.path().join("SKILL.md");
        let first = discover(&markdown).unwrap();
        assert_eq!(first, discover(&markdown).unwrap());
        assert_eq!(first.files.len(), 3);
        assert_eq!(
            first.files[0].path,
            Path::new("assets/templates/config.txt")
        );
        assert_eq!(first.files[0].content.as_deref(), Some("café 🦀\n"));
        assert_eq!(first.files[1].encoding, AssetEncoding::Base64);
        assert_eq!(
            STANDARD
                .decode(first.files[1].content.as_ref().unwrap())
                .unwrap(),
            [0, 255, 13, 10]
        );
        let metadata = first.metadata();
        assert_eq!(metadata.scripts.len(), 1);
        assert_eq!(metadata.scripts[0].language, "python");
        assert!(metadata.files.iter().all(|file| file.content.is_none()));
        assert_eq!(first.with_contents().files, first.files);
        let json = serde_json::to_string(&first).unwrap();
        assert_eq!(serde_json::from_str::<AssetSnapshot>(&json).unwrap(), first);
    }

    #[test]
    fn sorts_nested_and_prefix_paths_by_portable_spelling() {
        let dir = package();
        fs::create_dir_all(dir.path().join("scripts/lib")).unwrap();
        fs::write(dir.path().join("scripts/lib/check.sh"), "echo nested\n").unwrap();
        fs::write(dir.path().join("scripts/lib.sh"), "echo sibling\n").unwrap();
        let snapshot = discover(&dir.path().join("SKILL.md")).unwrap();
        assert_eq!(snapshot.files[0].path, Path::new("scripts/lib.sh"));
        assert_eq!(snapshot.files[1].path, Path::new("scripts/lib/check.sh"));
        snapshot.validate().unwrap();
    }

    #[test]
    fn rejects_corrupt_or_escaping_snapshot_payloads() {
        let dir = package();
        fs::create_dir(dir.path().join("scripts")).unwrap();
        fs::write(dir.path().join("scripts/check.sh"), "echo ok\n").unwrap();
        let original = discover(&dir.path().join("SKILL.md")).unwrap();
        let mut bad = original.clone();
        bad.files[0].sha256 = "0".repeat(64);
        assert!(bad.validate().is_err());
        bad = original.clone();
        bad.files[0].size_bytes += 1;
        assert!(bad.validate().is_err());
        for path in [
            "scripts/../secret",
            "/scripts/a",
            "scripts//a",
            "scripts/a\nb",
            "scripts/C:x",
        ] {
            bad = original.clone();
            bad.files[0].path = PathBuf::from(path);
            assert!(bad.validate().is_err(), "accepted {path}");
        }
        bad = original.clone();
        bad.files[0].content = None;
        assert!(bad.validate().is_err());
        bad = original.clone();
        bad.files.push(bad.files[0].clone());
        assert!(bad.validate().is_err());
        bad = original.clone();
        bad.files[0].encoding = AssetEncoding::Base64;
        bad.files[0].content = Some("!!".to_string());
        assert!(bad.validate().is_err());
        bad = original;
        bad.format_version += 1;
        assert!(bad.validate().is_err());
    }

    #[test]
    fn enforces_per_file_and_total_snapshot_limits() {
        let dir = package();
        fs::create_dir(dir.path().join("assets")).unwrap();
        fs::write(
            dir.path().join("assets/large"),
            vec![b'x'; MAX_ASSET_FILE_BYTES + 1],
        )
        .unwrap();
        assert!(discover(&dir.path().join("SKILL.md")).is_err());
        let content = "x".repeat(MAX_ASSET_FILE_BYTES);
        let file = CompanionFile {
            path: PathBuf::from("assets/0"),
            kind: CompanionKind::Asset,
            encoding: AssetEncoding::Utf8,
            size_bytes: MAX_ASSET_FILE_BYTES as u64,
            sha256: hex::encode(Sha256::digest(content.as_bytes())),
            executable: false,
            content: Some(content),
        };
        let files = (0..=MAX_ASSET_TOTAL_BYTES / MAX_ASSET_FILE_BYTES)
            .map(|index| CompanionFile {
                path: PathBuf::from(format!("assets/{index}")),
                ..file.clone()
            })
            .collect();
        assert!(
            AssetSnapshot {
                format_version: 1,
                files
            }
            .validate()
            .is_err()
        );
    }

    #[test]
    fn watches_empty_nested_directories_and_skips_nested_skill_packages() {
        let dir = package();
        fs::create_dir_all(dir.path().join("references/empty/deep")).unwrap();
        fs::create_dir_all(dir.path().join("assets/another/scripts")).unwrap();
        fs::write(dir.path().join("assets/another/SKILL.md"), "# Another\n").unwrap();
        fs::write(
            dir.path().join("assets/another/scripts/private.sh"),
            "echo another",
        )
        .unwrap();
        let markdown = dir.path().join("SKILL.md");
        assert!(discover(&markdown).unwrap().files.is_empty());
        assert!(watch_paths(&markdown).contains(&dir.path().join("references/empty/deep")));
    }

    #[test]
    fn encodes_control_bytes_and_preserves_code_fences() {
        let dir = package();
        fs::create_dir(dir.path().join("references")).unwrap();
        fs::write(dir.path().join("references/control.txt"), b"hello\x1b[31m").unwrap();
        fs::write(
            dir.path().join("references/code.md"),
            "before\n\u{0060}\u{0060}\u{0060}\u{0060}\ninside\n",
        )
        .unwrap();
        let snapshot = discover(&dir.path().join("SKILL.md")).unwrap();
        assert_eq!(snapshot.files[1].encoding, AssetEncoding::Base64);
        let rendered = render_companion(&snapshot.files[0]);
        assert!(rendered.contains("\u{0060}\u{0060}\u{0060}\u{0060}\u{0060}text"));
        assert!(rendered.contains(snapshot.files[0].content.as_deref().unwrap()));
    }

    #[cfg(unix)]
    #[test]
    fn rejects_file_directory_and_markdown_escapes_and_cycles() {
        use std::os::unix::fs::symlink;
        let outside = tempfile::tempdir().unwrap();
        fs::write(outside.path().join("secret"), "outside").unwrap();
        for directory_link in [false, true] {
            let dir = package();
            fs::create_dir(dir.path().join("scripts")).unwrap();
            let target = if directory_link {
                outside.path().to_path_buf()
            } else {
                outside.path().join("secret")
            };
            symlink(target, dir.path().join("scripts/escape")).unwrap();
            assert!(discover(&dir.path().join("SKILL.md")).is_err());
        }
        let dir = package();
        fs::create_dir(dir.path().join("scripts")).unwrap();
        symlink(dir.path().join("scripts"), dir.path().join("scripts/loop")).unwrap();
        assert!(discover(&dir.path().join("SKILL.md")).is_err());
        let dir = tempfile::tempdir().unwrap();
        symlink(outside.path().join("secret"), dir.path().join("SKILL.md")).unwrap();
        assert!(discover(&dir.path().join("SKILL.md")).is_err());
    }

    #[cfg(unix)]
    #[test]
    fn preserves_executable_bits_and_permits_contained_file_links() {
        use std::os::unix::fs::{PermissionsExt, symlink};
        let dir = package();
        fs::create_dir(dir.path().join("scripts")).unwrap();
        let source = dir.path().join("scripts/check.sh");
        fs::write(&source, "echo ok\n").unwrap();
        fs::set_permissions(&source, fs::Permissions::from_mode(0o755)).unwrap();
        symlink(&source, dir.path().join("scripts/linked.sh")).unwrap();
        let snapshot = discover(&dir.path().join("SKILL.md")).unwrap();
        assert_eq!(snapshot.files.len(), 2);
        assert!(snapshot.files.iter().all(|file| file.executable));
        assert_eq!(snapshot.files[0].sha256, snapshot.files[1].sha256);
    }
}
