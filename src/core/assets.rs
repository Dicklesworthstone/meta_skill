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

    /// Decode a validated snapshot into exact portable file entries for export.
    pub fn decoded_files(&self) -> Result<Vec<(PathBuf, Vec<u8>)>> {
        self.validate()?;
        self.files
            .iter()
            .map(|file| {
                let content = file
                    .content
                    .as_deref()
                    .ok_or_else(|| invalid("missing companion payload"))?;
                let bytes = match file.encoding {
                    AssetEncoding::Utf8 => content.as_bytes().to_vec(),
                    AssetEncoding::Base64 => STANDARD
                        .decode(content)
                        .map_err(|err| invalid(format!("invalid companion base64: {err}")))?,
                };
                Ok((file.path.clone(), bytes))
            })
            .collect()
    }

    /// Check a bundle's captured file entries before any installation writes.
    /// Manifest payloads and the separately transported physical bytes must agree.
    pub fn validate_file_entries(&self, entries: &[(PathBuf, Vec<u8>)]) -> Result<()> {
        self.validate()?;
        let files = normalized_entry_bytes(entries)?;
        for companion in &self.files {
            let path = companion
                .path
                .to_str()
                .ok_or_else(|| invalid("non-UTF-8 companion path"))?;
            let bytes = files.get(path).ok_or_else(|| {
                invalid(format!(
                    "packaged companion '{}' is missing",
                    companion.path.display()
                ))
            })?;
            if bytes.len() as u64 != companion.size_bytes
                || hex::encode(Sha256::digest(bytes)) != companion.sha256
            {
                return Err(invalid(format!(
                    "packaged companion '{}' differs from its snapshot",
                    companion.path.display()
                )));
            }
        }
        Ok(())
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

fn is_root_script_path(path: &str) -> bool {
    matches!(
        Path::new(path)
            .extension()
            .and_then(|extension| extension.to_str()),
        Some(
            "sh" | "bash"
                | "zsh"
                | "py"
                | "rb"
                | "js"
                | "mjs"
                | "cjs"
                | "ts"
                | "rs"
                | "go"
                | "pl"
                | "php"
                | "ps1"
                | "bat"
                | "cmd"
        )
    )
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
    let root_script =
        kind == CompanionKind::Script && tail.is_empty() && is_root_script_path(prefix);
    if (kind_for_directory(prefix) != Some(kind) && !root_script)
        || (tail.is_empty() && !root_script)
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
    capture_directory(&root)
}

/// Capture a new build's companions before its generated SKILL.md is written.
/// Existing packages should use [`discover`] to validate their Markdown entry point.
pub(crate) fn discover_in_directory(directory: &Path) -> Result<AssetSnapshot> {
    let root = directory.canonicalize()?;
    if !root.is_dir() {
        return Err(invalid("companion source is not a directory"));
    }
    capture_directory(&root)
}

fn capture_directory(root: &Path) -> Result<AssetSnapshot> {
    let (paths, _) = companion_paths(root)?;
    let mut snapshot = AssetSnapshot::default();
    let mut total = 0usize;
    for relative in paths {
        if snapshot.files.len() >= MAX_ASSET_FILES {
            break;
        }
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
        let kind = kind_for_directory(prefix)
            .or_else(|| {
                (portable.split('/').count() == 1 && is_root_script_path(&portable))
                    .then_some(CompanionKind::Script)
            })
            .ok_or_else(|| invalid("invalid companion directory"))?;
        validate_path(&portable_path, kind)?;
        // Check again immediately before reading: discovery never trusts a link
        // merely because its parent was inside the package.
        let target = fs::canonicalize(root.join(&relative))?;
        if !target.starts_with(root) {
            return Err(invalid(format!(
                "companion '{portable}' resolves outside its package"
            )));
        }
        let file = File::open(&target)?;
        let metadata = file.metadata()?;
        if !metadata.is_file() {
            return Err(invalid(format!(
                "companion '{portable}' is not a bounded regular file"
            )));
        }
        // Companion snapshots are bounded archival payloads. A large optional
        // asset should not make the whole skill unindexable: live MCP manifest
        // discovery can still list it, while read_file applies its own bound.
        if metadata.len() > MAX_ASSET_FILE_BYTES as u64 {
            continue;
        }
        let mut bytes = Vec::new();
        file.take(MAX_ASSET_FILE_BYTES as u64 + 1)
            .read_to_end(&mut bytes)?;
        if bytes.len() > MAX_ASSET_FILE_BYTES {
            continue;
        }
        total = total
            .checked_add(bytes.len())
            .ok_or_else(|| invalid("companion size overflow"))?;
        if total > MAX_ASSET_TOTAL_BYTES {
            total -= bytes.len();
            continue;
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

fn normalized_entry_bytes(
    entries: &[(PathBuf, Vec<u8>)],
) -> Result<std::collections::BTreeMap<String, &[u8]>> {
    use std::path::Component;

    let mut files = std::collections::BTreeMap::new();
    for (path, bytes) in entries {
        if path
            .to_str()
            .is_some_and(|path| path.ends_with('/') || path.ends_with('\\'))
        {
            return Err(invalid(format!(
                "packaged file path has a directory suffix: '{}'",
                path.display()
            )));
        }
        let mut parts = Vec::new();
        for component in path.components() {
            match component {
                Component::Normal(part) => {
                    let part = part
                        .to_str()
                        .ok_or_else(|| invalid("packaged path is not UTF-8"))?;
                    if part.contains('\\')
                        || part.contains(':')
                        || part.chars().any(char::is_control)
                    {
                        return Err(invalid(format!(
                            "unsafe packaged path '{}'",
                            path.display()
                        )));
                    }
                    parts.push(part);
                }
                Component::CurDir => {}
                _ => {
                    return Err(invalid(format!(
                        "packaged path escapes its root: '{}'",
                        path.display()
                    )));
                }
            }
        }
        let normalized = parts.join("/");
        if normalized.is_empty() || normalized.len() > MAX_ASSET_PATH_BYTES {
            return Err(invalid(format!(
                "invalid packaged path '{}'",
                path.display()
            )));
        }
        if files.insert(normalized.clone(), bytes.as_slice()).is_some() {
            return Err(invalid(format!("duplicate packaged path '{normalized}'")));
        }
    }
    for path in files.keys() {
        let mut parent = path.as_str();
        while let Some((prefix, _)) = parent.rsplit_once('/') {
            if files.contains_key(prefix) {
                return Err(invalid(format!(
                    "packaged file/directory collision at '{prefix}'"
                )));
            }
            parent = prefix;
        }
    }
    Ok(files)
}

/// Preflight incoming companions before installing or updating any files.
/// New bundles carry an authoritative assets.json snapshot. Legacy bundles are
/// checked against the same capture bounds, then return None to indicate that
/// no permission metadata was transported with the payload.
pub fn validate_packaged_entries(entries: &[(PathBuf, Vec<u8>)]) -> Result<Option<AssetSnapshot>> {
    let (snapshot, has_manifest) = capture_packaged_entries(entries)?;
    Ok(has_manifest.then_some(snapshot))
}

/// Capture the authoritative companion payload from immutable bundle entries.
/// Legacy bundles have no permission metadata, so their companions are captured
/// with executable=false. Installed files and sidecars are never consulted.
pub fn snapshot_packaged_entries(entries: &[(PathBuf, Vec<u8>)]) -> Result<AssetSnapshot> {
    capture_packaged_entries(entries).map(|(snapshot, _)| snapshot)
}

fn capture_packaged_entries(entries: &[(PathBuf, Vec<u8>)]) -> Result<(AssetSnapshot, bool)> {
    let files = normalized_entry_bytes(entries)?;
    if let Some(bytes) = files.get("assets.json") {
        if bytes.len() > MAX_ASSET_SNAPSHOT_BYTES {
            return Err(invalid("packaged assets.json exceeds the size limit"));
        }
        let snapshot: AssetSnapshot = serde_json::from_slice(bytes)?;
        snapshot.validate_file_entries(entries)?;
        return Ok((snapshot, true));
    }

    let nested_packages: Vec<_> = files
        .keys()
        .filter_map(|path| path.strip_suffix("/SKILL.md"))
        .collect();
    let mut snapshot = AssetSnapshot::default();
    let mut total = 0usize;
    let mut discovered_entries = HashSet::new();
    for (path, bytes) in &files {
        let prefix = path.split('/').next().unwrap_or_default();
        let Some(kind) = kind_for_directory(prefix).or_else(|| {
            (path.split('/').count() == 1 && is_root_script_path(path))
                .then_some(CompanionKind::Script)
        }) else {
            continue;
        };
        let nested = nested_packages
            .iter()
            .filter(|directory| {
                path.strip_prefix(**directory)
                    .is_some_and(|suffix| suffix.starts_with('/'))
            })
            .min_by_key(|directory| directory.len());
        let walked_path = nested.copied().unwrap_or(path.as_str());
        let parts: Vec<_> = walked_path.split('/').collect();
        if parts.len().saturating_sub(1) > MAX_ASSET_DEPTH {
            return Err(invalid(
                "legacy packaged companions exceed the directory depth limit",
            ));
        }
        for length in 2..=parts.len() {
            discovered_entries.insert(parts[..length].join("/"));
        }
        if discovered_entries.len() > MAX_ASSET_ENTRIES {
            return Err(invalid(
                "legacy packaged companions exceed the directory entry limit",
            ));
        }
        if nested.is_some() {
            continue;
        }
        validate_path(Path::new(path), kind)?;
        if snapshot.files.len() >= MAX_ASSET_FILES || bytes.len() > MAX_ASSET_FILE_BYTES {
            return Err(invalid(
                "legacy packaged companions exceed the file count or size limit",
            ));
        }
        total = total
            .checked_add(bytes.len())
            .ok_or_else(|| invalid("companion size overflow"))?;
        if total > MAX_ASSET_TOTAL_BYTES {
            return Err(invalid(
                "legacy packaged companions exceed the total size limit",
            ));
        }
        let (encoding, content) = match std::str::from_utf8(bytes) {
            Ok(text)
                if !bytes.iter().any(|byte| {
                    byte.is_ascii_control() && !matches!(*byte, b'\n' | b'\r' | b'\t')
                }) =>
            {
                (AssetEncoding::Utf8, text.to_string())
            }
            _ => (AssetEncoding::Base64, STANDARD.encode(bytes)),
        };
        snapshot.files.push(CompanionFile {
            path: PathBuf::from(path),
            kind,
            encoding,
            size_bytes: bytes.len() as u64,
            sha256: hex::encode(Sha256::digest(bytes)),
            executable: false,
            content: Some(content),
        });
    }
    snapshot.validate()?;
    Ok((snapshot, false))
}

/// Validate a packaged snapshot against its materialized files and restore
/// executable flags. The returned snapshot is authoritative for import: stale
/// or locally added files outside its manifest remain untouched and are not
/// silently included in a bundle update. Legacy packages return None.
pub fn restore_packaged_permissions(skill_dir: &Path) -> Result<Option<AssetSnapshot>> {
    let manifest = skill_dir.join("assets.json");
    match fs::symlink_metadata(&manifest) {
        Ok(_) => {}
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(error) => return Err(error.into()),
    }
    let root = fs::canonicalize(skill_dir)?;
    let manifest_target = fs::canonicalize(&manifest)?;
    if !manifest_target.starts_with(&root) {
        return Err(invalid("packaged assets.json resolves outside its package"));
    }
    let manifest_file = File::open(&manifest_target)?;
    let metadata = manifest_file.metadata()?;
    if !metadata.is_file() || metadata.len() > MAX_ASSET_SNAPSHOT_BYTES as u64 {
        return Err(invalid(
            "packaged assets.json is not a bounded regular file",
        ));
    }
    let mut manifest_bytes = Vec::new();
    manifest_file
        .take(MAX_ASSET_SNAPSHOT_BYTES as u64 + 1)
        .read_to_end(&mut manifest_bytes)?;
    if manifest_bytes.len() > MAX_ASSET_SNAPSHOT_BYTES {
        return Err(invalid("packaged assets.json exceeds the size limit"));
    }
    let snapshot: AssetSnapshot = serde_json::from_slice(&manifest_bytes)?;
    snapshot.validate()?;
    for companion in &snapshot.files {
        let target = fs::canonicalize(root.join(&companion.path))?;
        if !target.starts_with(&root) {
            return Err(invalid(format!(
                "packaged companion '{}' resolves outside its package",
                companion.path.display()
            )));
        }
        let mut file = File::open(&target)?;
        let metadata = file.metadata()?;
        if !metadata.is_file() || metadata.len() > MAX_ASSET_FILE_BYTES as u64 {
            return Err(invalid(format!(
                "packaged companion '{}' is not a bounded regular file",
                companion.path.display()
            )));
        }
        let mut bytes = Vec::new();
        (&mut file)
            .take(MAX_ASSET_FILE_BYTES as u64 + 1)
            .read_to_end(&mut bytes)?;
        if bytes.len() as u64 != companion.size_bytes
            || hex::encode(Sha256::digest(&bytes)) != companion.sha256
        {
            return Err(invalid(format!(
                "packaged companion '{}' differs from its snapshot",
                companion.path.display()
            )));
        }
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mut permissions = metadata.permissions();
            let mode = permissions.mode();
            permissions.set_mode(if companion.executable {
                mode | 0o111
            } else {
                mode & !0o111
            });
            file.set_permissions(permissions)?;
        }
    }
    Ok(Some(snapshot))
}

fn companion_paths(root: &Path) -> Result<(Vec<PathBuf>, Vec<PathBuf>)> {
    let mut files = Vec::new();
    let mut directories = Vec::new();
    let mut visited = HashSet::new();
    let mut entry_count = 0usize;
    for entry in fs::read_dir(root)? {
        let entry = entry?;
        let name = entry.file_name();
        let Some(name_str) = name.to_str() else {
            continue;
        };
        if name_str == "SKILL.md" || name_str.starts_with('.') || !is_root_script_path(name_str) {
            continue;
        }
        walk_companions(
            root,
            &PathBuf::from(name),
            0,
            &mut visited,
            &mut entry_count,
            &mut files,
            &mut directories,
        )?;
    }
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

    #[test]
    fn captures_new_build_companions_before_markdown_exists() {
        let directory = tempfile::tempdir().unwrap();
        fs::create_dir(directory.path().join("scripts")).unwrap();
        fs::write(directory.path().join("scripts/check.sh"), "echo captured\n").unwrap();
        fs::write(directory.path().join("probe.js"), "console.log('probe')\n").unwrap();
        let snapshot = discover_in_directory(directory.path()).unwrap();
        assert_eq!(snapshot.files.len(), 2);
        assert_eq!(snapshot.files[0].path, PathBuf::from("probe.js"));
        assert_eq!(snapshot.files[1].path, PathBuf::from("scripts/check.sh"));
        assert_eq!(
            snapshot.files[1].content.as_deref(),
            Some("echo captured\n")
        );
        assert!(!directory.path().join("SKILL.md").exists());
        assert!(discover(&directory.path().join("SKILL.md")).is_err());
        assert!(discover_in_directory(&directory.path().join("scripts/check.sh")).is_err());
    }

    fn package() -> tempfile::TempDir {
        let dir = tempfile::tempdir().unwrap();
        fs::write(dir.path().join("SKILL.md"), "# Package\n").unwrap();
        dir
    }

    #[test]
    fn packaged_companions_round_trip_exact_bytes_and_reject_tampering() {
        let source = package();
        fs::create_dir_all(source.path().join("scripts/nested")).unwrap();
        fs::create_dir(source.path().join("assets")).unwrap();
        fs::write(
            source.path().join("scripts/nested/check.sh"),
            "echo portable\n",
        )
        .unwrap();
        fs::write(
            source.path().join("assets/binary.dat"),
            [0, 255, 128, 13, 10],
        )
        .unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            fs::set_permissions(
                source.path().join("scripts/nested/check.sh"),
                fs::Permissions::from_mode(0o755),
            )
            .unwrap();
        }
        let snapshot = discover(&source.path().join("SKILL.md")).unwrap();
        let installed = package();
        for (path, bytes) in snapshot.decoded_files().unwrap() {
            let path = installed.path().join(path);
            fs::create_dir_all(path.parent().unwrap()).unwrap();
            fs::write(&path, bytes).unwrap();
        }
        fs::write(
            installed.path().join("assets.json"),
            serde_json::to_string(&snapshot).unwrap(),
        )
        .unwrap();
        assert_eq!(
            restore_packaged_permissions(installed.path()).unwrap(),
            Some(snapshot.clone())
        );
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            assert_ne!(
                fs::metadata(installed.path().join("scripts/nested/check.sh"))
                    .unwrap()
                    .permissions()
                    .mode()
                    & 0o111,
                0
            );
        }
        assert_eq!(
            fs::read(installed.path().join("assets/binary.dat")).unwrap(),
            [0, 255, 128, 13, 10]
        );
        fs::write(
            installed.path().join("scripts/nested/check.sh"),
            "echo tampered\n",
        )
        .unwrap();
        assert!(restore_packaged_permissions(installed.path()).is_err());
    }

    #[test]
    fn packaged_entry_preflight_rejects_missing_duplicate_and_mismatched_bytes() {
        let source = package();
        fs::create_dir(source.path().join("scripts")).unwrap();
        fs::write(source.path().join("scripts/run.sh"), "echo expected\n").unwrap();
        let snapshot = discover(&source.path().join("SKILL.md")).unwrap();
        let entries = snapshot.decoded_files().unwrap();
        snapshot.validate_file_entries(&entries).unwrap();
        assert!(snapshot.validate_file_entries(&[]).is_err());
        let mut duplicate = entries.clone();
        duplicate.push(entries[0].clone());
        assert!(snapshot.validate_file_entries(&duplicate).is_err());
        let mut tampered = entries;
        tampered[0].1 = b"echo different\n".to_vec();
        assert!(snapshot.validate_file_entries(&tampered).is_err());
    }

    #[test]
    fn packaged_manifest_preflight_is_nonmutating_and_normalizes_entry_paths() {
        let source = package();
        fs::create_dir(source.path().join("scripts")).unwrap();
        fs::write(source.path().join("scripts/run.sh"), "echo expected\n").unwrap();
        let snapshot = discover(&source.path().join("SKILL.md")).unwrap();
        let mut entries = snapshot.decoded_files().unwrap();
        entries.push((
            PathBuf::from("./assets.json"),
            serde_json::to_vec(&snapshot).unwrap(),
        ));
        assert_eq!(
            validate_packaged_entries(&entries).unwrap(),
            Some(snapshot.clone())
        );
        assert_eq!(snapshot_packaged_entries(&entries).unwrap(), snapshot);
        entries.push((
            PathBuf::from("assets.json"),
            serde_json::to_vec(&snapshot).unwrap(),
        ));
        assert!(validate_packaged_entries(&entries).is_err());
        assert!(
            validate_packaged_entries(&[(PathBuf::from("assets.json"), b"invalid JSON".to_vec())])
                .is_err()
        );
        assert!(validate_packaged_entries(&[(PathBuf::from("../escape"), vec![1])]).is_err());
    }

    #[test]
    fn legacy_bundle_preflight_enforces_companion_limits_before_writes() {
        let valid = vec![
            (PathBuf::from("SKILL.md"), b"# Legacy\n".to_vec()),
            (PathBuf::from("scripts/run.sh"), b"echo legacy\n".to_vec()),
            (PathBuf::from("assets/data.bin"), vec![0, 255, 128]),
        ];
        assert!(validate_packaged_entries(&valid).unwrap().is_none());
        let captured = snapshot_packaged_entries(&valid).unwrap();
        assert_eq!(captured.files.len(), 2);
        assert!(captured.files.iter().all(|file| !file.executable));
        assert_eq!(
            captured.decoded_files().unwrap(),
            vec![valid[2].clone(), valid[1].clone()]
        );
        assert_eq!(captured.files[0].encoding, AssetEncoding::Base64);
        assert_eq!(captured.files[1].encoding, AssetEncoding::Utf8);
        assert!(
            snapshot_packaged_entries(&valid[..1])
                .unwrap()
                .files
                .is_empty()
        );
        let oversized = vec![(
            PathBuf::from("scripts/large.sh"),
            vec![b'x'; MAX_ASSET_FILE_BYTES + 1],
        )];
        assert!(validate_packaged_entries(&oversized).is_err());
        let too_many: Vec<_> = (0..=MAX_ASSET_FILES)
            .map(|number| (PathBuf::from(format!("references/{number}.txt")), vec![]))
            .collect();
        assert!(validate_packaged_entries(&too_many).is_err());
        let too_large: Vec<_> = (0..=MAX_ASSET_TOTAL_BYTES / MAX_ASSET_FILE_BYTES)
            .map(|number| {
                (
                    PathBuf::from(format!("assets/{number}")),
                    vec![b'x'; MAX_ASSET_FILE_BYTES],
                )
            })
            .collect();
        assert!(validate_packaged_entries(&too_large).is_err());
        let deep = format!("assets/{}/file", vec!["nested"; MAX_ASSET_DEPTH].join("/"));
        assert!(validate_packaged_entries(&[(PathBuf::from(deep), vec![])]).is_err());
        let too_many_entries: Vec<_> = (0..MAX_ASSET_FILES)
            .map(|number| {
                (
                    PathBuf::from(format!("assets/{number}/a/b/c/d/e/f/g/h/file")),
                    vec![],
                )
            })
            .collect();
        assert!(validate_packaged_entries(&too_many_entries).is_err());
        let nested = vec![
            (
                PathBuf::from("assets/nested/SKILL.md"),
                b"# Another Skill".to_vec(),
            ),
            (
                PathBuf::from("assets/nested/data.bin"),
                vec![b'x'; MAX_ASSET_FILE_BYTES + 1],
            ),
        ];
        assert!(validate_packaged_entries(&nested).unwrap().is_none());
        assert!(snapshot_packaged_entries(&nested).unwrap().files.is_empty());
    }

    #[test]
    fn packaged_empty_snapshot_retires_unlisted_files_without_deleting_them() {
        let installed = package();
        fs::create_dir(installed.path().join("scripts")).unwrap();
        let retained = installed.path().join("scripts/local.sh");
        fs::write(&retained, "echo local\n").unwrap();
        let empty = AssetSnapshot::default();
        fs::write(
            installed.path().join("assets.json"),
            serde_json::to_string(&empty).unwrap(),
        )
        .unwrap();
        assert_eq!(
            restore_packaged_permissions(installed.path()).unwrap(),
            Some(empty)
        );
        assert_eq!(fs::read_to_string(retained).unwrap(), "echo local\n");
    }

    #[cfg(unix)]
    #[test]
    fn packaged_companions_reject_symlinked_payloads_outside_the_package() {
        use std::os::unix::fs::symlink;

        let source = package();
        fs::create_dir(source.path().join("scripts")).unwrap();
        fs::write(source.path().join("scripts/check.sh"), "echo original\n").unwrap();
        let snapshot = discover(&source.path().join("SKILL.md")).unwrap();
        let installed = package();
        fs::create_dir(installed.path().join("scripts")).unwrap();
        symlink(
            source.path().join("scripts/check.sh"),
            installed.path().join("scripts/check.sh"),
        )
        .unwrap();
        fs::write(
            installed.path().join("assets.json"),
            serde_json::to_string(&snapshot).unwrap(),
        )
        .unwrap();
        assert!(restore_packaged_permissions(installed.path()).is_err());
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
        assert!(
            discover(&dir.path().join("SKILL.md"))
                .unwrap()
                .files
                .is_empty()
        );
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
    fn skips_companion_files_beyond_the_snapshot_file_limit() {
        let dir = package();
        fs::create_dir(dir.path().join("references")).unwrap();
        for index in 0..=MAX_ASSET_FILES {
            fs::write(
                dir.path().join(format!("references/{index:04}.md")),
                format!("reference {index}"),
            )
            .unwrap();
        }
        let snapshot = discover(&dir.path().join("SKILL.md")).unwrap();
        assert_eq!(snapshot.files.len(), MAX_ASSET_FILES);
        assert_eq!(snapshot.files[0].path, PathBuf::from("references/0000.md"));
        assert_eq!(
            snapshot.files.last().unwrap().path,
            PathBuf::from("references/0511.md")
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
