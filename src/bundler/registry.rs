//! Installed bundle registry for tracking bundle installations.

use std::collections::HashMap;
use std::path::{Path, PathBuf};

use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};

use crate::bundler::manifest::{BundleDependency, BundledMetaSkill};
use crate::error::{MsError, Result};

/// Information about an installed bundle.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct InstalledBundle {
    pub id: String,
    pub version: String,
    pub source: InstallSource,
    pub installed_at: DateTime<Utc>,
    pub skills: Vec<String>,
    /// Selected definitions become visible with the same durable publication
    /// as their source skills; local TOML overrides remain independently owned.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub meta_skills: Vec<BundledMetaSkill>,
    /// Installed skills no longer supplied by the current upstream release.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub retained_skills: Vec<String>,
    /// True when --skills restricted the initial installation. Older registry
    /// entries retain their original follow-the-whole-bundle behavior.
    #[serde(default)]
    pub selected_skills_only: bool,
    #[serde(default, skip_serializing_if = "HashMap::is_empty")]
    pub skill_paths: HashMap<String, PathBuf>,
    pub checksum: Option<String>,
    /// Declared prerequisites are retained for offline reuse and safe updates/removal.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub dependencies: Vec<BundleDependency>,
    /// Exact download location for relative prerequisites, separate from the update selector.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub dependency_base: Option<InstallSource>,
}

/// Source from which a bundle was installed.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum InstallSource {
    GitHub {
        repo: String,
        tag: Option<String>,
        asset: Option<String>,
    },
    File {
        path: String,
    },
    Url {
        url: String,
    },
}

impl InstallSource {
    /// Resolve a manifest dependency without consulting the caller's current directory.
    /// GitHub-relative .msb names select another asset from the same release.
    pub fn resolve_dependency(&self, locator: &str) -> Result<Self> {
        let locator = locator.trim();
        if locator.is_empty() {
            return Err(MsError::ValidationFailed("empty dependency source".into()));
        }
        if locator.starts_with("http://") || locator.starts_with("https://") {
            return Ok(Self::Url {
                url: locator.to_string(),
            });
        }
        if locator.starts_with("github:") {
            return Ok(ParsedSource::parse(locator)?.source);
        }
        if locator.starts_with("file:") || locator.contains("://") {
            return Err(MsError::ValidationFailed(format!(
                "unsupported dependency source: {locator}; use a path, HTTP URL, or github:owner/repo"
            )));
        }

        let path = Path::new(locator);
        let relative_asset = locator
            .split(['?', '#'])
            .next()
            .is_some_and(|path| path.ends_with(".msb"));
        let file_like = path.is_absolute()
            || locator.starts_with("./")
            || locator.starts_with("../")
            || locator.starts_with('~')
            || !locator.contains('/')
            || relative_asset;
        if !file_like {
            // An explicit prefix avoids the top-level parser's local-existence
            // heuristic, which would make a manifest depend on the process cwd.
            return Ok(ParsedSource::parse(&format!("github:{locator}"))?.source);
        }

        match self {
            Self::File { path: parent } => {
                let path = ParsedSource::expand_path(locator);
                let path = if path.is_absolute() {
                    path
                } else {
                    Path::new(parent)
                        .parent()
                        .unwrap_or_else(|| Path::new("."))
                        .join(path)
                };
                Ok(Self::File {
                    path: std::path::absolute(path)?.to_string_lossy().into_owned(),
                })
            }
            Self::Url { url } => {
                if locator.starts_with('~') || locator.contains('\\') {
                    return Err(MsError::ValidationFailed(
                        "remote bundles cannot reference local dependency files".into(),
                    ));
                }
                let base = reqwest::Url::parse(url).map_err(|err| {
                    MsError::ValidationFailed(format!("invalid bundle URL: {err}"))
                })?;
                let joined = base.join(locator).map_err(|err| {
                    MsError::ValidationFailed(format!("invalid dependency URL: {err}"))
                })?;
                if !matches!(joined.scheme(), "http" | "https") {
                    return Err(MsError::ValidationFailed(
                        "remote dependencies require HTTP or HTTPS".into(),
                    ));
                }
                Ok(Self::Url {
                    url: joined.to_string(),
                })
            }
            Self::GitHub { repo, tag, .. } => {
                if path.is_absolute()
                    || locator.starts_with('~')
                    || locator.contains('\\')
                    || path.components().any(|component| {
                        matches!(
                            component,
                            std::path::Component::ParentDir
                                | std::path::Component::RootDir
                                | std::path::Component::Prefix(_)
                        )
                    })
                {
                    return Err(MsError::ValidationFailed(
                        "GitHub dependency assets must be relative; host-local files are not allowed".into(),
                    ));
                }
                let asset: PathBuf = path
                    .components()
                    .filter(|component| !matches!(component, std::path::Component::CurDir))
                    .collect();
                if asset.as_os_str().is_empty() {
                    return Err(MsError::ValidationFailed("empty dependency asset".into()));
                }
                Ok(Self::GitHub {
                    repo: repo.clone(),
                    tag: tag.clone(),
                    asset: Some(asset.to_string_lossy().into_owned()),
                })
            }
        }
    }
}

impl std::fmt::Display for InstallSource {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::GitHub { repo, tag, .. } => {
                write!(f, "github:{repo}")?;
                if let Some(t) = tag {
                    write!(f, "@{t}")?;
                }
                Ok(())
            }
            Self::File { path } => write!(f, "file:{path}"),
            Self::Url { url } => write!(f, "{url}"),
        }
    }
}

/// Parsed install source from user input.
#[derive(Debug, Clone)]
pub struct ParsedSource {
    pub source: InstallSource,
    pub asset_name: Option<String>,
}

impl ParsedSource {
    /// Parse a source string into a structured source.
    ///
    /// Supported formats:
    /// - `github:owner/repo` - GitHub repo, latest release
    /// - `github:owner/repo@tag` - GitHub repo, specific tag
    /// - `github:owner/repo/asset` - GitHub repo, specific asset name
    /// - `github:owner/repo/asset@tag` - GitHub repo, specific asset and tag
    /// - `owner/repo` - GitHub shorthand
    /// - `owner/repo@tag` - GitHub shorthand with tag
    /// - `http://...` or `https://...` - Direct URL
    /// - `./path` or `../path` or `/path` or `~/path` - Local file
    pub fn parse(input: &str) -> Result<Self> {
        // GitHub explicit prefix
        if let Some(rest) = input.strip_prefix("github:") {
            return Self::parse_github(rest);
        }

        // URL
        if input.starts_with("http://") || input.starts_with("https://") {
            return Ok(Self {
                source: InstallSource::Url {
                    url: input.to_string(),
                },
                asset_name: None,
            });
        }

        // Local path
        if Self::looks_like_path(input) {
            let expanded = Self::expand_path(input);
            return Ok(Self {
                source: InstallSource::File {
                    path: expanded.display().to_string(),
                },
                asset_name: None,
            });
        }

        // Check if file exists locally (even without path prefix)
        if Path::new(input).exists() {
            let expanded = Self::expand_path(input);
            return Ok(Self {
                source: InstallSource::File {
                    path: expanded.display().to_string(),
                },
                asset_name: None,
            });
        }

        // GitHub shorthand (owner/repo or owner/repo@tag)
        if input.contains('/') {
            return Self::parse_github(input);
        }

        // Unknown format - treat as local path
        Ok(Self {
            source: InstallSource::File {
                path: input.to_string(),
            },
            asset_name: None,
        })
    }

    fn parse_github(input: &str) -> Result<Self> {
        // Split on @ for tag
        let (path_part, tag) = if let Some((p, t)) = input.split_once('@') {
            (p, Some(t.to_string()))
        } else {
            (input, None)
        };

        // Split path into components: owner/repo[/asset]
        let parts: Vec<&str> = path_part.split('/').collect();

        if parts.len() < 2 {
            return Err(MsError::ValidationFailed(format!(
                "invalid GitHub source: {input} (expected owner/repo)"
            )));
        }

        let owner = parts[0];
        let repo = parts[1];
        let asset = if parts.len() > 2 {
            Some(parts[2..].join("/"))
        } else {
            None
        };

        Ok(Self {
            source: InstallSource::GitHub {
                repo: format!("{owner}/{repo}"),
                tag,
                asset: asset.clone(),
            },
            asset_name: asset,
        })
    }

    fn looks_like_path(input: &str) -> bool {
        input == "~"
            || input.starts_with("~/")
            || input.starts_with("./")
            || input.starts_with("../")
            || input.starts_with('/')
    }

    fn expand_path(input: &str) -> PathBuf {
        if input == "~" {
            if let Some(home) = dirs::home_dir() {
                return home;
            }
        }
        if let Some(stripped) = input.strip_prefix("~/") {
            if let Some(home) = dirs::home_dir() {
                return home.join(stripped);
            }
        }
        PathBuf::from(input)
    }
}

/// Registry for tracking installed bundles.
pub struct BundleRegistry {
    path: PathBuf,
    bundles: HashMap<String, InstalledBundle>,
}

impl BundleRegistry {
    const REGISTRY_FILE: &'static str = "installed_bundles.json";

    /// Open or create the bundle registry at the given root.
    pub fn open(root: &Path) -> Result<Self> {
        let bundles_dir = root.join("bundles");
        std::fs::create_dir_all(&bundles_dir)?;
        Self::load(root)
    }

    /// Read installed bundle state without creating directories or files.
    pub fn load(root: &Path) -> Result<Self> {
        let path = root.join("bundles").join(Self::REGISTRY_FILE);
        let bundles = match std::fs::read_to_string(&path) {
            Ok(content) => serde_json::from_str(&content)
                .map_err(|e| MsError::ValidationFailed(format!("invalid bundle registry: {e}")))?,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => HashMap::new(),
            Err(error) => return Err(error.into()),
        };

        Ok(Self { path, bundles })
    }

    /// Register an installed bundle.
    pub fn register(&mut self, bundle: InstalledBundle) -> Result<()> {
        self.bundles.insert(bundle.id.clone(), bundle);
        self.save()
    }

    /// Remove a bundle from the registry.
    pub fn unregister(&mut self, id: &str) -> Result<Option<InstalledBundle>> {
        let removed = self.bundles.remove(id);
        if removed.is_some() {
            self.save()?;
        }
        Ok(removed)
    }

    /// Get an installed bundle by ID.
    #[must_use]
    pub fn get(&self, id: &str) -> Option<&InstalledBundle> {
        self.bundles.get(id)
    }

    /// List all installed bundles.
    pub fn list(&self) -> impl Iterator<Item = &InstalledBundle> {
        self.bundles.values()
    }

    /// Check if a bundle is installed.
    #[must_use]
    pub fn is_installed(&self, id: &str) -> bool {
        self.bundles.contains_key(id)
    }

    fn save(&self) -> Result<()> {
        let content = serde_json::to_string_pretty(&self.bundles)
            .map_err(|e| MsError::Config(format!("serialize bundle registry: {e}")))?;
        crate::core::recovery::atomic_write(&self.path, content.as_bytes())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn local_dependency_sources_are_relative_to_the_parent_bundle() {
        let directory = tempfile::tempdir().unwrap();
        let parent = directory.path().join("releases/root.msb");
        let source = InstallSource::File {
            path: parent.to_string_lossy().into_owned(),
        };
        match source.resolve_dependency("dependencies/base.msb").unwrap() {
            InstallSource::File { path } => {
                assert_eq!(
                    PathBuf::from(path),
                    directory.path().join("releases/dependencies/base.msb")
                );
            }
            other => panic!("expected local dependency, got {other:?}"),
        }
        match source.resolve_dependency("other/project@v2").unwrap() {
            InstallSource::GitHub { repo, tag, .. } => {
                assert_eq!(repo, "other/project");
                assert_eq!(tag.as_deref(), Some("v2"));
            }
            other => panic!("expected explicit repository, got {other:?}"),
        }
    }

    #[test]
    fn remote_dependency_sources_cannot_access_local_files() {
        let url = InstallSource::Url {
            url: "https://example.com/releases/root.msb".into(),
        };
        match url.resolve_dependency("../shared/base.msb").unwrap() {
            InstallSource::Url { url } => assert_eq!(url, "https://example.com/shared/base.msb"),
            other => panic!("expected URL dependency, got {other:?}"),
        }
        match url
            .resolve_dependency("nested/base.msb?download=1")
            .unwrap()
        {
            InstallSource::Url { url } => {
                assert_eq!(
                    url,
                    "https://example.com/releases/nested/base.msb?download=1"
                );
            }
            other => panic!("expected relative URL with query, got {other:?}"),
        }
        assert!(url.resolve_dependency("~/private.msb").is_err());
        assert!(url.resolve_dependency("file:///private.msb").is_err());
        let release = InstallSource::GitHub {
            repo: "owner/project".into(),
            tag: Some("v1.2.3".into()),
            asset: Some("root.msb".into()),
        };
        match release.resolve_dependency("./base.msb").unwrap() {
            InstallSource::GitHub { repo, tag, asset } => {
                assert_eq!(repo, "owner/project");
                assert_eq!(tag.as_deref(), Some("v1.2.3"));
                assert_eq!(asset.as_deref(), Some("base.msb"));
            }
            other => panic!("expected release asset, got {other:?}"),
        }
        assert!(release.resolve_dependency("/private.msb").is_err());
        assert!(release.resolve_dependency("../private.msb").is_err());
    }

    #[test]
    fn legacy_registry_entries_default_to_no_dependency_metadata() {
        let installed: InstalledBundle = serde_json::from_value(serde_json::json!({
            "id": "legacy",
            "version": "1.0.0",
            "source": { "type": "file", "path": "/legacy.msb" },
            "installed_at": "2026-01-01T00:00:00Z",
            "skills": ["legacy-skill"],
            "checksum": null
        }))
        .unwrap();
        assert!(installed.dependencies.is_empty());
        assert!(installed.dependency_base.is_none());
        assert!(installed.meta_skills.is_empty());
        assert!(
            serde_json::to_value(installed)
                .unwrap()
                .get("meta_skills")
                .is_none()
        );
    }

    #[test]
    fn read_only_registry_loading_preserves_missing_and_corrupt_state() {
        let directory = tempfile::tempdir().unwrap();
        let missing = directory.path().join("missing-archive");
        assert_eq!(BundleRegistry::load(&missing).unwrap().list().count(), 0);
        assert!(!missing.exists());

        let root = directory.path().join("archive");
        std::fs::create_dir_all(root.join("bundles")).unwrap();
        let path = root.join("bundles/installed_bundles.json");
        std::fs::write(&path, "{invalid registry").unwrap();
        assert!(BundleRegistry::load(&root).is_err());
        assert_eq!(std::fs::read_to_string(&path).unwrap(), "{invalid registry");
    }

    #[test]
    fn task_kits_follow_registry_publication_and_removal() {
        let directory = tempfile::tempdir().unwrap();
        let definition = "[meta_skill]\nid = 'team-standards'\nname = 'Team standards'\ndescription = 'Shared team guidance'\n\n[[slices]]\nskill_id = 'team-rules'\nrequired = true\n";
        let mut installed: InstalledBundle = serde_json::from_value(serde_json::json!({
            "id": "team-bundle",
            "version": "1.0.0",
            "source": { "type": "file", "path": "/team.msb" },
            "installed_at": "2026-01-01T00:00:00Z",
            "skills": ["team-rules"],
            "checksum": null,
            "meta_skills": [{"id": "team-standards", "definition": definition}]
        }))
        .unwrap();
        let mut registry = BundleRegistry::open(directory.path()).unwrap();
        registry.register(installed.clone()).unwrap();
        let published = BundleRegistry::load(directory.path()).unwrap();
        let kit = &published.get("team-bundle").unwrap().meta_skills[0];
        assert_eq!(kit.definition, definition);
        assert_eq!(kit.parse().unwrap().slices[0].skill_id, "team-rules");

        installed.version = "2.0.0".into();
        installed.meta_skills[0].definition =
            definition.replace("Team standards", "Updated standards");
        registry.register(installed.clone()).unwrap();
        let updated = BundleRegistry::load(directory.path()).unwrap();
        assert_eq!(
            updated.get("team-bundle").unwrap().meta_skills,
            installed.meta_skills
        );
        registry.unregister("team-bundle").unwrap();
        assert!(
            !BundleRegistry::load(directory.path())
                .unwrap()
                .is_installed("team-bundle")
        );
    }

    #[test]
    fn parse_github_prefix() {
        let parsed = ParsedSource::parse("github:owner/repo").unwrap();
        match parsed.source {
            InstallSource::GitHub { repo, tag, .. } => {
                assert_eq!(repo, "owner/repo");
                assert!(tag.is_none());
            }
            _ => panic!("expected GitHub source"),
        }
    }

    #[test]
    fn parse_github_with_tag() {
        let parsed = ParsedSource::parse("github:owner/repo@v1.0.0").unwrap();
        match parsed.source {
            InstallSource::GitHub { repo, tag, .. } => {
                assert_eq!(repo, "owner/repo");
                assert_eq!(tag, Some("v1.0.0".to_string()));
            }
            _ => panic!("expected GitHub source"),
        }
    }

    #[test]
    fn parse_github_with_asset() {
        let parsed = ParsedSource::parse("github:owner/repo/my-bundle").unwrap();
        match &parsed.source {
            InstallSource::GitHub { repo, asset, .. } => {
                assert_eq!(repo, "owner/repo");
                assert_eq!(asset, &Some("my-bundle".to_string()));
            }
            _ => panic!("expected GitHub source"),
        }
        assert_eq!(parsed.asset_name, Some("my-bundle".to_string()));
    }

    #[test]
    fn parse_github_shorthand() {
        let parsed = ParsedSource::parse("owner/repo").unwrap();
        match parsed.source {
            InstallSource::GitHub { repo, .. } => {
                assert_eq!(repo, "owner/repo");
            }
            _ => panic!("expected GitHub source"),
        }
    }

    #[test]
    fn parse_url() {
        let parsed = ParsedSource::parse("https://example.com/bundle.msb").unwrap();
        match parsed.source {
            InstallSource::Url { url } => {
                assert_eq!(url, "https://example.com/bundle.msb");
            }
            _ => panic!("expected URL source"),
        }
    }

    #[test]
    fn parse_local_path() {
        let parsed = ParsedSource::parse("./local/bundle.msb").unwrap();
        match parsed.source {
            InstallSource::File { path } => {
                assert_eq!(path, "./local/bundle.msb");
            }
            _ => panic!("expected File source"),
        }
    }

    #[test]
    fn test_ambiguous_local_path_parses_as_github() {
        // "skills/bundle.msb" looks like "owner/repo"
        let parsed = ParsedSource::parse("skills/bundle.msb").unwrap();
        match parsed.source {
            InstallSource::GitHub { repo, .. } => {
                assert_eq!(repo, "skills/bundle.msb");
            }
            _ => panic!("expected GitHub source for ambiguous path"),
        }
    }
}
