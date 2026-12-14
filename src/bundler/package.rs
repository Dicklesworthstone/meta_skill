//! Bundle packaging

use std::collections::{BTreeMap, HashMap, HashSet};
use std::io::Read;
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

use crate::bundler::blob::BlobStore;
use crate::bundler::manifest::{BundleManifest, BundledSkill, SignatureVerifier};
use crate::error::{MsError, Result};

/// Maximum size for bundle manifest in bytes (1 MB).
/// This is generous for TOML metadata; manifests should typically be <10KB.
const MAX_MANIFEST_SIZE: usize = 1024 * 1024;

/// Maximum number of blobs in a bundle.
/// 10,000 skills in a single bundle is an extremely generous upper bound.
const MAX_BLOB_COUNT: usize = 10_000;

/// Maximum size for a single blob in bytes (100 MB).
/// Individual skills should not exceed this; larger content should be split.
const MAX_BLOB_SIZE: usize = 100 * 1024 * 1024;

/// Maximum size for a blob hash string (128 bytes).
/// SHA256 with prefix is ~70 bytes; this allows for future hash algorithms.
const MAX_HASH_SIZE: usize = 128;

/// A skill bundle definition with a source root.
#[derive(Debug, Clone)]
pub struct Bundle {
    pub manifest: BundleManifest,
    pub root: PathBuf,
}

impl Bundle {
    pub fn new(manifest: BundleManifest, root: impl AsRef<Path>) -> Self {
        Self {
            manifest,
            root: root.as_ref().to_path_buf(),
        }
    }

    /// Package the bundle for distribution.
    pub fn package(&self) -> Result<BundlePackage> {
        BundlePackage::build(self.manifest.clone(), &self.root)
    }
}

/// Packaged bundle with blobs.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct BundlePackage {
    pub manifest: BundleManifest,
    pub blobs: Vec<BundleBlob>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct BundleBlob {
    pub hash: String,
    pub bytes: Vec<u8>,
}

impl BundlePackage {
    pub fn build(manifest: BundleManifest, root: &Path) -> Result<Self> {
        Self::build_with_loader(manifest, |skill| {
            let skill_path = root.join(&skill.path);
            crate::security::path_policy::deny_symlink_escape(&skill_path, root)?;
            build_blob_bytes(&skill_path)
        })
    }

    /// Package immutable file sets, keyed by manifest skill name. Archive export
    /// uses this to publish HEAD contents without reading a mutable worktree.
    pub fn build_from_files(
        manifest: BundleManifest,
        files: &HashMap<String, Vec<(PathBuf, Vec<u8>)>>,
    ) -> Result<Self> {
        if files.len() != manifest.skills.len() {
            return Err(MsError::ValidationFailed(
                "bundle file sets must match the manifest skills exactly".to_string(),
            ));
        }
        Self::build_with_loader(manifest, |skill| {
            let entries = files.get(&skill.name).ok_or_else(|| {
                MsError::ValidationFailed(format!("missing file set for skill {}", skill.name))
            })?;
            encode_file_entries(entries)
        })
    }

    fn build_with_loader(
        mut manifest: BundleManifest,
        mut load: impl FnMut(&BundledSkill) -> Result<Vec<u8>>,
    ) -> Result<Self> {
        let mut blobs = Vec::new();
        for skill in &mut manifest.skills {
            let bytes = load(skill)?;
            if let Ok(text) = std::str::from_utf8(&bytes) {
                if crate::security::secret_scanner::contains_secrets(text) {
                    tracing::warn!(
                        skill = %skill.name,
                        "potential secret detected in bundled skill content"
                    );
                }
            }
            let hash = hash_bytes(&bytes);

            if let Some(existing) = skill.hash.as_ref() {
                if existing != &hash {
                    return Err(MsError::ValidationFailed(format!(
                        "skill hash mismatch for {}",
                        skill.name
                    )));
                }
            } else {
                skill.hash = Some(hash.clone());
            }

            blobs.push(BundleBlob { hash, bytes });
        }

        let checksum = bundle_checksum(&manifest, &blobs)?;
        manifest.checksum = Some(checksum);

        Ok(Self { manifest, blobs })
    }

    pub fn to_bytes(&self) -> Result<Vec<u8>> {
        let manifest_toml = self.manifest.to_toml_string()?;
        check_transport_size(
            "manifest size",
            manifest_toml.len() as u64,
            MAX_MANIFEST_SIZE,
        )?;
        check_transport_size("blob count", self.blobs.len() as u64, MAX_BLOB_COUNT)?;
        let mut blobs: Vec<_> = self.blobs.iter().collect();
        blobs.sort_by(|a, b| a.hash.cmp(&b.hash));

        let mut out = Vec::new();
        out.extend_from_slice(b"MSBUNDLE1");
        out.push(0);
        write_u64(&mut out, manifest_toml.len() as u64);
        out.extend_from_slice(manifest_toml.as_bytes());
        write_u64(&mut out, blobs.len() as u64);
        for blob in blobs {
            check_transport_size("hash size", blob.hash.len() as u64, MAX_HASH_SIZE)?;
            check_transport_size("blob size", blob.bytes.len() as u64, MAX_BLOB_SIZE)?;
            write_u64(&mut out, blob.hash.len() as u64);
            out.extend_from_slice(blob.hash.as_bytes());
            write_u64(&mut out, blob.bytes.len() as u64);
            out.extend_from_slice(&blob.bytes);
        }
        Ok(out)
    }

    pub fn from_bytes(bytes: &[u8]) -> Result<Self> {
        let mut cursor = 0;
        let header = b"MSBUNDLE1\0";
        if bytes.len() < header.len() || &bytes[..header.len()] != header {
            return Err(MsError::ValidationFailed(
                "invalid bundle header".to_string(),
            ));
        }
        cursor += header.len();

        let manifest_len = read_u64(bytes, &mut cursor)?;
        check_transport_size("manifest size", manifest_len, MAX_MANIFEST_SIZE)?;
        let manifest_len = manifest_len as usize;
        let manifest_bytes = read_slice(bytes, &mut cursor, manifest_len)?;
        let manifest_str = std::str::from_utf8(manifest_bytes)
            .map_err(|_| MsError::ValidationFailed("manifest is not valid UTF-8".to_string()))?;
        let manifest = BundleManifest::from_toml_str(manifest_str)?;

        let blob_count = read_u64(bytes, &mut cursor)?;
        check_transport_size("blob count", blob_count, MAX_BLOB_COUNT)?;
        let blob_count = blob_count as usize;
        let mut blobs = Vec::with_capacity(blob_count);
        for _ in 0..blob_count {
            let hash_len = read_u64(bytes, &mut cursor)?;
            check_transport_size("hash size", hash_len, MAX_HASH_SIZE)?;
            let hash_len = hash_len as usize;
            let hash_bytes = read_slice(bytes, &mut cursor, hash_len)?;
            let hash = std::str::from_utf8(hash_bytes)
                .map_err(|_| MsError::ValidationFailed("invalid blob hash".to_string()))?
                .to_string();
            let blob_len = read_u64(bytes, &mut cursor)?;
            check_transport_size("blob size", blob_len, MAX_BLOB_SIZE)?;
            let blob_len = blob_len as usize;
            let blob_bytes = read_slice(bytes, &mut cursor, blob_len)?.to_vec();
            blobs.push(BundleBlob {
                hash,
                bytes: blob_bytes,
            });
        }

        Ok(Self { manifest, blobs })
    }

    pub fn verify(&self) -> Result<()> {
        self.manifest.validate()?;
        let blob_hashes = self
            .blobs
            .iter()
            .map(|blob| blob.hash.as_str())
            .collect::<HashSet<_>>();
        for blob in &self.blobs {
            let hash = hash_bytes(&blob.bytes);
            if hash != blob.hash {
                return Err(MsError::ValidationFailed(format!(
                    "blob hash mismatch: {}",
                    blob.hash
                )));
            }
        }
        for skill in &self.manifest.skills {
            if let Some(hash) = skill.hash.as_ref() {
                if !blob_hashes.contains(hash.as_str()) {
                    return Err(MsError::ValidationFailed(format!(
                        "missing blob for skill {}",
                        skill.name
                    )));
                }
            }
        }

        if let Some(expected) = self.manifest.checksum.as_ref() {
            let actual = bundle_checksum(&self.manifest, &self.blobs)?;
            if expected != &actual {
                return Err(MsError::ValidationFailed(
                    "bundle checksum mismatch".to_string(),
                ));
            }
        }

        Ok(())
    }

    pub fn verify_signatures(&self, verifier: &impl SignatureVerifier) -> Result<()> {
        if self.manifest.signatures.is_empty() {
            return Ok(());
        }
        // Try canonical checksum payload first (used by `ms bundle create --sign`)
        if let Some(checksum) = self.manifest.checksum.as_ref() {
            if self
                .manifest
                .verify_signatures(checksum.as_bytes(), verifier)
                .is_ok()
            {
                return Ok(());
            }
        }
        // Fallback: canonical unsigned package bytes
        let mut unsigned = self.clone();
        unsigned.manifest.signatures.clear();
        if let Ok(unsigned_bytes) = unsigned.to_bytes() {
            if self
                .manifest
                .verify_signatures(&unsigned_bytes, verifier)
                .is_ok()
            {
                return Ok(());
            }
        }
        let payload = self.to_bytes()?;
        self.manifest.verify_signatures(&payload, verifier)
    }

    pub fn write_missing_blobs(&self, store: &BlobStore) -> Result<usize> {
        let mut written = 0;
        for blob in &self.blobs {
            if !store.has_blob(&blob.hash) {
                store.write_blob(&blob.bytes)?;
                written += 1;
            }
        }
        Ok(written)
    }
}

#[must_use]
pub fn missing_blobs(manifest: &BundleManifest, store: &BlobStore) -> Vec<String> {
    manifest
        .skills
        .iter()
        .filter_map(|skill| skill.hash.as_ref())
        .filter(|hash| !store.has_blob(hash))
        .cloned()
        .collect()
}

fn build_blob_bytes(path: &Path) -> Result<Vec<u8>> {
    if path.is_file() {
        return read_bounded_bundle_file(path);
    }
    if !path.is_dir() {
        return Err(MsError::ValidationFailed(format!(
            "bundle path missing: {}",
            path.display()
        )));
    }

    // Capture companions once, including contained links that the general
    // file collector deliberately skips. These captured bytes also carry
    // executable metadata through the existing MSBUNDLE1 transport.
    let markdown = path.join("SKILL.md");
    let snapshot = if markdown.is_file() {
        Some(crate::core::assets::discover(&markdown)?)
    } else {
        None
    };
    let mut entries = Vec::new();
    super::blob::collect_files_for_bundle(path, path, &mut entries)?;
    entries.sort_by(|left, right| left.0.cmp(&right.0));
    let mut files = BTreeMap::new();
    let mut total_bytes = 0usize;
    for (relative, absolute) in entries {
        crate::security::path_policy::deny_symlink_escape(&absolute, path)?;
        let bytes = read_bounded_bundle_file(&absolute)?;
        total_bytes = total_bytes
            .checked_add(bytes.len())
            .ok_or_else(|| MsError::ValidationFailed("bundle file size overflow".to_string()))?;
        if total_bytes > MAX_BLOB_SIZE {
            return Err(MsError::ValidationFailed(
                "bundle skill exceeds the blob size limit".to_string(),
            ));
        }
        files.insert(relative, bytes);
    }
    if let Some(snapshot) = snapshot {
        // Known canonical sidecars can themselves be contained symlinks.
        for name in ["SKILL.md", "skill.spec.json", "evidence.json"] {
            let source = path.join(name);
            if source.exists() {
                crate::security::path_policy::deny_symlink_escape(&source, path)?;
                files.insert(PathBuf::from(name), read_bounded_bundle_file(&source)?);
            }
        }
        for (relative, bytes) in snapshot.decoded_files()? {
            files.insert(relative, bytes);
        }
        files.insert(PathBuf::from("assets.json"), serde_json::to_vec(&snapshot)?);
    }
    encode_file_entries(&files.into_iter().collect::<Vec<_>>())
}

fn read_bounded_bundle_file(path: &Path) -> Result<Vec<u8>> {
    let file = std::fs::File::open(path)
        .map_err(|err| MsError::Config(format!("read {}: {err}", path.display())))?;
    let metadata = file.metadata()?;
    if !metadata.is_file() || metadata.len() > MAX_BLOB_SIZE as u64 {
        return Err(MsError::ValidationFailed(format!(
            "bundle file is not a bounded regular file: {}",
            path.display()
        )));
    }
    let mut bytes = Vec::new();
    file.take(MAX_BLOB_SIZE as u64 + 1)
        .read_to_end(&mut bytes)?;
    if bytes.len() > MAX_BLOB_SIZE {
        return Err(MsError::ValidationFailed(format!(
            "bundle file exceeds the blob size limit: {}",
            path.display()
        )));
    }
    Ok(bytes)
}

fn encode_file_entries(entries: &[(PathBuf, Vec<u8>)]) -> Result<Vec<u8>> {
    use std::path::Component;

    let mut portable = Vec::with_capacity(entries.len());
    for (path, bytes) in entries {
        let mut parts = Vec::new();
        for component in path.components() {
            let Component::Normal(part) = component else {
                return Err(MsError::ValidationFailed(format!(
                    "bundle entry path must be relative and normalized: {}",
                    path.display()
                )));
            };
            let part = part.to_str().ok_or_else(|| {
                MsError::ValidationFailed("bundle entry path is not UTF-8".to_string())
            })?;
            if part.contains('\\') || part.contains(':') || part.chars().any(char::is_control) {
                return Err(MsError::ValidationFailed(format!(
                    "unsafe bundle entry path: {}",
                    path.display()
                )));
            }
            parts.push(part);
        }
        if parts.is_empty() {
            return Err(MsError::ValidationFailed(
                "bundle entry has an empty path".to_string(),
            ));
        }
        portable.push((parts.join("/"), bytes));
    }
    portable.sort_by(|left, right| left.0.cmp(&right.0));
    let mut seen = HashSet::new();
    let mut out = Vec::new();
    for (path, bytes) in portable {
        if !seen.insert(path.clone()) {
            return Err(MsError::ValidationFailed(format!(
                "duplicate bundle entry path: {path}"
            )));
        }
        let mut prefix = String::new();
        let parts: Vec<_> = path.split('/').collect();
        for part in &parts[..parts.len() - 1] {
            if !prefix.is_empty() {
                prefix.push('/');
            }
            prefix.push_str(part);
            if seen.contains(&prefix) {
                return Err(MsError::ValidationFailed(format!(
                    "bundle file/directory collision: {path}"
                )));
            }
        }
        let required = out
            .len()
            .checked_add(16)
            .and_then(|length| length.checked_add(path.len()))
            .and_then(|length| length.checked_add(bytes.len()))
            .ok_or_else(|| MsError::ValidationFailed("bundle file size overflow".to_string()))?;
        if required > MAX_BLOB_SIZE {
            return Err(MsError::ValidationFailed(
                "bundle skill exceeds the blob size limit".to_string(),
            ));
        }
        write_u64(&mut out, path.len() as u64);
        out.extend_from_slice(path.as_bytes());
        write_u64(&mut out, bytes.len() as u64);
        out.extend_from_slice(bytes);
    }
    Ok(out)
}

fn bundle_checksum(manifest: &BundleManifest, blobs: &[BundleBlob]) -> Result<String> {
    let mut manifest = manifest.clone();
    manifest.checksum = None;
    manifest.signatures.clear();
    let toml = manifest.to_toml_string()?;

    let mut hasher = Sha256::new();
    hasher.update(toml.as_bytes());

    let mut blob_hashes = blobs.iter().map(|b| b.hash.as_str()).collect::<Vec<_>>();
    blob_hashes.sort_unstable();
    for hash in blob_hashes {
        hasher.update(hash.as_bytes());
    }

    let digest = hasher.finalize();
    Ok(format!("sha256:{}", hex::encode(digest)))
}

fn hash_bytes(bytes: &[u8]) -> String {
    let mut hasher = Sha256::new();
    hasher.update(bytes);
    let digest = hasher.finalize();
    format!("sha256:{}", hex::encode(digest))
}

fn check_transport_size(field: &str, size: u64, maximum: usize) -> Result<()> {
    if size > maximum as u64 {
        return Err(MsError::ValidationFailed(format!(
            "{field} {size} exceeds maximum {maximum}"
        )));
    }
    Ok(())
}

fn write_u64(out: &mut Vec<u8>, value: u64) {
    out.extend_from_slice(&value.to_be_bytes());
}

fn read_u64(input: &[u8], cursor: &mut usize) -> Result<u64> {
    let end = cursor
        .checked_add(8)
        .ok_or_else(|| MsError::ValidationFailed("bundle parse overflow".to_string()))?;
    if end > input.len() {
        return Err(MsError::ValidationFailed(
            "bundle parse truncated".to_string(),
        ));
    }
    let mut buf = [0u8; 8];
    buf.copy_from_slice(&input[*cursor..end]);
    *cursor = end;
    Ok(u64::from_be_bytes(buf))
}

fn read_slice<'a>(input: &'a [u8], cursor: &mut usize, len: usize) -> Result<&'a [u8]> {
    let end = cursor
        .checked_add(len)
        .ok_or_else(|| MsError::ValidationFailed("bundle parse overflow".to_string()))?;
    if end > input.len() {
        return Err(MsError::ValidationFailed(
            "bundle parse truncated".to_string(),
        ));
    }
    let slice = &input[*cursor..end];
    *cursor = end;
    Ok(slice)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::bundler::BlobStore;
    use crate::bundler::manifest::{BundleDependency, BundleInfo, BundledMetaSkill, BundledSkill};
    use tempfile::tempdir;

    fn in_memory_manifest() -> BundleManifest {
        BundleManifest {
            bundle: BundleInfo {
                id: "memory-bundle".to_string(),
                name: "Memory Bundle".to_string(),
                version: "1.0.0".to_string(),
                description: None,
                authors: vec![],
                license: None,
                repository: None,
                keywords: vec![],
                ms_version: None,
            },
            skills: vec![BundledSkill {
                name: "memory-skill".to_string(),
                path: PathBuf::from("skills/by-id/memory-skill"),
                version: None,
                hash: None,
                optional: false,
            }],
            meta_skills: vec![],
            dependencies: vec![],
            checksum: None,
            signatures: vec![],
        }
    }

    fn portable_task_kit() -> BundledMetaSkill {
        BundledMetaSkill {
            id: "team-standards".into(),
            definition: "# Team-authored composition\n[meta_skill]\nid = 'team-standards'\nname = 'Team standards'\ndescription = 'Portable working guidance'\n\n[[slices]]\nskill_id = 'memory-skill'\nrequired = true\n".into(),
        }
    }

    #[test]
    fn task_kit_only_package_roundtrips_without_source_blobs() {
        let mut manifest = in_memory_manifest();
        manifest.skills.clear();
        manifest.meta_skills.push(portable_task_kit());
        let package = BundlePackage::build_from_files(manifest, &HashMap::new()).unwrap();
        package.verify().unwrap();
        assert!(package.blobs.is_empty());
        let parsed = BundlePackage::from_bytes(&package.to_bytes().unwrap()).unwrap();
        parsed.verify().unwrap();
        assert_eq!(parsed.manifest, package.manifest);
        assert_eq!(parsed.manifest.meta_skills[0], portable_task_kit());
        assert_eq!(
            parsed.manifest.meta_skills[0].parse().unwrap().slices[0].skill_id,
            "memory-skill"
        );
    }

    #[test]
    fn task_kit_definitions_are_bound_to_bundle_integrity_and_signatures() {
        use crate::bundler::manifest::{Ed25519Signer, Ed25519Verifier};

        let mut manifest = in_memory_manifest();
        manifest.meta_skills.push(portable_task_kit());
        let mut package = BundlePackage::build_from_files(
            manifest,
            &HashMap::from([(
                "memory-skill".into(),
                vec![(PathBuf::from("SKILL.md"), b"# Original source\n".to_vec())],
            )]),
        )
        .unwrap();
        let signer = Ed25519Signer::from_seed(&[17; 32]).unwrap();
        package.manifest.signatures.push(signer.sign(
            package.manifest.checksum.as_deref().unwrap().as_bytes(),
            "team-maintainer",
        ));
        let verifier = Ed25519Verifier::from_keys([(
            signer.key_id().to_string(),
            signer.public_key().to_vec(),
        )]);
        let mut parsed = BundlePackage::from_bytes(&package.to_bytes().unwrap()).unwrap();
        parsed.verify().unwrap();
        parsed.verify_signatures(&verifier).unwrap();

        parsed.manifest.meta_skills[0].definition = parsed.manifest.meta_skills[0]
            .definition
            .replace("memory-skill", "unrelated-source");
        assert!(
            parsed
                .verify()
                .unwrap_err()
                .to_string()
                .contains("checksum")
        );
        // Recomputing an unsigned checksum cannot authenticate a changed kit.
        parsed.manifest.checksum = Some(bundle_checksum(&parsed.manifest, &parsed.blobs).unwrap());
        parsed.verify().unwrap();
        assert!(parsed.verify_signatures(&verifier).is_err());
    }

    #[test]
    fn in_memory_packages_are_deterministic_and_verify() {
        let entries = vec![
            (
                PathBuf::from("scripts/nested/run.sh"),
                b"echo exact\n".to_vec(),
            ),
            (PathBuf::from("SKILL.md"), b"# Memory Skill\n".to_vec()),
            (PathBuf::from("assets/data.bin"), vec![0, 255, 128, 10]),
        ];
        let mut reversed = entries.clone();
        reversed.reverse();
        let first = BundlePackage::build_from_files(
            in_memory_manifest(),
            &HashMap::from([("memory-skill".to_string(), entries)]),
        )
        .unwrap();
        let second = BundlePackage::build_from_files(
            in_memory_manifest(),
            &HashMap::from([("memory-skill".to_string(), reversed)]),
        )
        .unwrap();
        assert_eq!(first.to_bytes().unwrap(), second.to_bytes().unwrap());
        first.verify().unwrap();
        BundlePackage::from_bytes(&first.to_bytes().unwrap())
            .unwrap()
            .verify()
            .unwrap();
        assert!(BundlePackage::build_from_files(in_memory_manifest(), &HashMap::new()).is_err());
    }

    #[test]
    fn writer_rejects_collections_larger_than_the_reader_can_open() {
        let mut package = BundlePackage {
            manifest: in_memory_manifest(),
            blobs: Vec::new(),
        };
        package.manifest.bundle.description = Some("x".repeat(MAX_MANIFEST_SIZE));
        assert!(
            package
                .to_bytes()
                .unwrap_err()
                .to_string()
                .contains("manifest size")
        );
        package.manifest.bundle.description = None;
        package.blobs = vec![
            BundleBlob {
                hash: String::new(),
                bytes: Vec::new()
            };
            MAX_BLOB_COUNT + 1
        ];
        assert!(
            package
                .to_bytes()
                .unwrap_err()
                .to_string()
                .contains("blob count")
        );
    }

    #[test]
    fn in_memory_entry_framing_rejects_traversal_duplicates_and_collisions() {
        for path in [
            "../escape",
            "/absolute",
            "scripts/../../escape",
            "scripts/a\nb",
            "C:escape",
        ] {
            assert!(
                encode_file_entries(&[(PathBuf::from(path), vec![1])]).is_err(),
                "{path}"
            );
        }
        assert!(
            encode_file_entries(&[
                (PathBuf::from("SKILL.md"), vec![1]),
                (PathBuf::from("SKILL.md"), vec![2]),
            ])
            .is_err()
        );
        assert!(
            encode_file_entries(&[
                (PathBuf::from("scripts"), vec![1]),
                (PathBuf::from("scripts/run.sh"), vec![2]),
            ])
            .is_err()
        );
    }

    #[test]
    fn package_bytes_are_deterministic() {
        let dir = tempdir().unwrap();
        let skill_dir = dir.path().join("skill");
        std::fs::create_dir_all(&skill_dir).unwrap();
        std::fs::write(skill_dir.join("SKILL.md"), "content").unwrap();

        let manifest = BundleManifest {
            bundle: BundleInfo {
                id: "bundle".to_string(),
                name: "Bundle".to_string(),
                version: "1.0.0".to_string(),
                description: None,
                authors: vec![],
                license: None,
                repository: None,
                keywords: vec![],
                ms_version: None,
            },
            skills: vec![BundledSkill {
                name: "skill".to_string(),
                path: PathBuf::from("skill"),
                version: Some("1.0.0".to_string()),
                hash: None,
                optional: false,
            }],
            meta_skills: vec![],
            dependencies: vec![BundleDependency {
                id: "dep".to_string(),
                version: "^1.0".to_string(),
                optional: true,
                source: None,
            }],
            checksum: None,
            signatures: vec![],
        };

        let bundle = Bundle::new(manifest, dir.path());
        let package = bundle.package().unwrap();
        let bytes1 = package.to_bytes().unwrap();
        let bytes2 = package.to_bytes().unwrap();
        assert_eq!(bytes1, bytes2);
    }

    #[test]
    fn write_missing_blobs_only_writes_new() {
        let dir = tempdir().unwrap();
        let skill_dir = dir.path().join("skill");
        std::fs::create_dir_all(&skill_dir).unwrap();
        std::fs::write(skill_dir.join("SKILL.md"), "content").unwrap();

        let manifest = BundleManifest {
            bundle: BundleInfo {
                id: "bundle".to_string(),
                name: "Bundle".to_string(),
                version: "1.0.0".to_string(),
                description: None,
                authors: vec![],
                license: None,
                repository: None,
                keywords: vec![],
                ms_version: None,
            },
            skills: vec![BundledSkill {
                name: "skill".to_string(),
                path: PathBuf::from("skill"),
                version: Some("1.0.0".to_string()),
                hash: None,
                optional: false,
            }],
            meta_skills: vec![],
            dependencies: vec![BundleDependency {
                id: "dep".to_string(),
                version: "^1.0".to_string(),
                optional: true,
                source: None,
            }],
            checksum: None,
            signatures: vec![],
        };

        let bundle = Bundle::new(manifest, dir.path());
        let package = bundle.package().unwrap();
        let store = BlobStore::open(dir.path().join("store")).unwrap();
        let count = package.write_missing_blobs(&store).unwrap();
        assert_eq!(count, 1);
        let count = package.write_missing_blobs(&store).unwrap();
        assert_eq!(count, 0);
    }

    #[test]
    fn roundtrip_bundle_bytes() {
        let dir = tempdir().unwrap();
        let skill_dir = dir.path().join("skill");
        std::fs::create_dir_all(&skill_dir).unwrap();
        std::fs::write(skill_dir.join("SKILL.md"), "content").unwrap();

        let manifest = BundleManifest {
            bundle: BundleInfo {
                id: "bundle".to_string(),
                name: "Bundle".to_string(),
                version: "1.0.0".to_string(),
                description: None,
                authors: vec![],
                license: None,
                repository: None,
                keywords: vec![],
                ms_version: None,
            },
            skills: vec![BundledSkill {
                name: "skill".to_string(),
                path: PathBuf::from("skill"),
                version: Some("1.0.0".to_string()),
                hash: None,
                optional: false,
            }],
            meta_skills: vec![],
            dependencies: vec![],
            checksum: None,
            signatures: vec![],
        };

        let bundle = Bundle::new(manifest, dir.path());
        let package = bundle.package().unwrap();
        let bytes = package.to_bytes().unwrap();
        let parsed = BundlePackage::from_bytes(&bytes).unwrap();
        parsed.verify().unwrap();
    }

    #[test]
    fn signed_bundle_roundtrip_and_verification() {
        use crate::bundler::manifest::{Ed25519Signer, Ed25519Verifier};

        let dir = tempdir().unwrap();
        let skill_dir = dir.path().join("skill");
        std::fs::create_dir_all(&skill_dir).unwrap();
        std::fs::write(skill_dir.join("SKILL.md"), "content").unwrap();

        let manifest = BundleManifest {
            bundle: BundleInfo {
                id: "signed-bundle".to_string(),
                name: "Signed Bundle".to_string(),
                version: "1.0.0".to_string(),
                description: None,
                authors: vec![],
                license: None,
                repository: None,
                keywords: vec![],
                ms_version: None,
            },
            skills: vec![BundledSkill {
                name: "skill".to_string(),
                path: PathBuf::from("skill"),
                version: Some("1.0.0".to_string()),
                hash: None,
                optional: false,
            }],
            meta_skills: vec![],
            dependencies: vec![],
            checksum: None,
            signatures: vec![],
        };

        let bundle = Bundle::new(manifest, dir.path());
        let mut package = bundle.package().unwrap();

        let signer = Ed25519Signer::from_seed(&[42u8; 32]).unwrap();
        let checksum = package.manifest.checksum.as_deref().unwrap();
        let sig = signer.sign(checksum.as_bytes(), "test-signer");
        package.manifest.signatures.push(sig);

        let bytes = package.to_bytes().unwrap();
        let parsed = BundlePackage::from_bytes(&bytes).unwrap();
        parsed.verify().unwrap();

        let mut verifier = Ed25519Verifier::new();
        verifier.add_key(signer.key_id(), signer.public_key().to_vec());
        parsed.verify_signatures(&verifier).unwrap();

        // Dependency locations are signed metadata, not an unsigned download hint.
        let mut redirected = parsed;
        redirected.manifest.dependencies.push(BundleDependency {
            id: "injected-dependency".into(),
            version: "^1".into(),
            optional: false,
            source: Some("https://example.com/replacement.msb".into()),
        });
        assert!(
            redirected
                .verify()
                .unwrap_err()
                .to_string()
                .contains("checksum")
        );
    }

    #[test]
    fn rejects_oversized_manifest() {
        let mut bytes = Vec::new();
        bytes.extend_from_slice(b"MSBUNDLE1\0");
        // Claim manifest is larger than MAX_MANIFEST_SIZE
        let oversized: u64 = (super::MAX_MANIFEST_SIZE + 1) as u64;
        bytes.extend_from_slice(&oversized.to_be_bytes());

        let result = BundlePackage::from_bytes(&bytes);
        assert!(result.is_err());
        let err = result.unwrap_err().to_string();
        assert!(err.contains("manifest size") && err.contains("exceeds maximum"));
    }

    #[test]
    fn rejects_excessive_blob_count() {
        let mut bytes = Vec::new();
        bytes.extend_from_slice(b"MSBUNDLE1\0");
        // Valid manifest (minimal TOML)
        let manifest = b"[bundle]\nid = \"test\"\nname = \"Test\"\nversion = \"1.0.0\"\n";
        bytes.extend_from_slice(&(manifest.len() as u64).to_be_bytes());
        bytes.extend_from_slice(manifest);
        // Excessive blob count
        let excessive_count: u64 = (super::MAX_BLOB_COUNT + 1) as u64;
        bytes.extend_from_slice(&excessive_count.to_be_bytes());

        let result = BundlePackage::from_bytes(&bytes);
        assert!(result.is_err());
        let err = result.unwrap_err().to_string();
        assert!(err.contains("blob count") && err.contains("exceeds maximum"));
    }

    #[test]
    fn rejects_oversized_hash() {
        let mut bytes = Vec::new();
        bytes.extend_from_slice(b"MSBUNDLE1\0");
        // Valid manifest
        let manifest = b"[bundle]\nid = \"test\"\nname = \"Test\"\nversion = \"1.0.0\"\n";
        bytes.extend_from_slice(&(manifest.len() as u64).to_be_bytes());
        bytes.extend_from_slice(manifest);
        // 1 blob
        bytes.extend_from_slice(&1u64.to_be_bytes());
        // Oversized hash length
        let oversized_hash: u64 = (super::MAX_HASH_SIZE + 1) as u64;
        bytes.extend_from_slice(&oversized_hash.to_be_bytes());

        let result = BundlePackage::from_bytes(&bytes);
        assert!(result.is_err());
        let err = result.unwrap_err().to_string();
        assert!(err.contains("hash size") && err.contains("exceeds maximum"));
    }

    #[test]
    fn rejects_oversized_blob() {
        let mut bytes = Vec::new();
        bytes.extend_from_slice(b"MSBUNDLE1\0");
        // Valid manifest
        let manifest = b"[bundle]\nid = \"test\"\nname = \"Test\"\nversion = \"1.0.0\"\n";
        bytes.extend_from_slice(&(manifest.len() as u64).to_be_bytes());
        bytes.extend_from_slice(manifest);
        // 1 blob
        bytes.extend_from_slice(&1u64.to_be_bytes());
        // Valid hash length
        let hash = b"sha256:0000000000000000000000000000000000000000000000000000000000000000";
        bytes.extend_from_slice(&(hash.len() as u64).to_be_bytes());
        bytes.extend_from_slice(hash);
        // Oversized blob length
        let oversized_blob: u64 = (super::MAX_BLOB_SIZE + 1) as u64;
        bytes.extend_from_slice(&oversized_blob.to_be_bytes());

        let result = BundlePackage::from_bytes(&bytes);
        assert!(result.is_err());
        let err = result.unwrap_err().to_string();
        assert!(err.contains("blob size") && err.contains("exceeds maximum"));
    }
}
