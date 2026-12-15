//! ms bundle - Manage skill bundles

use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};
use std::path::{Path, PathBuf};

use clap::{Args, Subcommand};
use semver::Version;
use serde::Serialize;

use crate::app::AppContext;
use crate::bundler::github::{GitHubConfig, download_bundle, download_url, publish_bundle};
use crate::bundler::install::InstallReport;
use crate::bundler::local_safety::{
    ModificationStatus, SkillModificationReport, detect_modifications_ignoring, hash_bytes,
};
use crate::bundler::publication::{BundlePublication, PublicationPhase};
use crate::bundler::registry::{BundleRegistry, InstallSource, InstalledBundle, ParsedSource};
use crate::bundler::{
    Bundle, BundleInfo, BundleManifest, BundlePackage, BundledMetaSkill, BundledSkill,
};
use crate::cli::output::OutputFormat;
use crate::cli::output::emit_json;
use crate::error::{MsError, Result};
use crate::storage::GlobalLock;

#[derive(Args, Debug)]
pub struct BundleArgs {
    #[command(subcommand)]
    pub command: BundleCommand,
}

#[derive(Subcommand, Debug)]
pub enum BundleCommand {
    /// Create a new bundle
    Create(BundleCreateArgs),
    /// Publish a bundle to GitHub
    Publish(BundlePublishArgs),
    /// Install a bundle
    Install(BundleInstallArgs),
    /// Remove an installed bundle
    Remove(BundleRemoveArgs),
    /// Update installed bundles
    Update(BundleUpdateArgs),
    /// List installed bundles
    List,
    /// Show details of a bundle
    Show(BundleShowArgs),
    /// Verify bundle integrity, checksums, and signatures
    Verify(BundleVerifyArgs),
    /// Search installed and local bundles
    Search(BundleSearchArgs),
    /// Check for local modifications and conflicts
    Conflicts(BundleConflictsArgs),
}

#[derive(Args, Debug)]
pub struct BundleCreateArgs {
    /// Bundle name
    pub name: String,

    /// Skills to include (IDs or aliases), with their composition and skill prerequisites
    #[arg(long)]
    pub skills: Vec<String>,

    /// Task kits to include, with every authored source and its prerequisites
    #[arg(long, conflicts_with = "from_dir")]
    pub meta_skills: Vec<String>,

    /// Include every active indexed skill and available task kit
    #[arg(long, conflicts_with_all = ["skills", "from_dir", "tags", "min_quality"])]
    pub all: bool,

    /// Include active indexed skills matching any tag (repeatable, comma-separated)
    #[arg(long, conflicts_with_all = ["skills", "from_dir"])]
    pub tags: Vec<String>,

    /// Minimum indexed quality for selected roots (inclusive, 0.0 to 1.0)
    #[arg(long, conflicts_with_all = ["skills", "from_dir"])]
    pub min_quality: Option<f32>,

    /// Directory containing skills to discover and include
    #[arg(long, visible_alias = "from", conflicts_with = "skills")]
    pub from_dir: Option<PathBuf>,

    /// Bundle id (defaults to slug of name)
    #[arg(long)]
    pub id: Option<String>,

    /// Bundle version
    #[arg(long = "bundle-version", default_value = "0.1.0")]
    pub bundle_version: String,

    /// Output path for bundle file (.msb or .tar.gz)
    #[arg(long)]
    pub output: Option<PathBuf>,

    /// Write manifest TOML alongside bundle
    #[arg(long)]
    pub write_manifest: bool,

    /// Sign the bundle with SSH key
    #[arg(long)]
    pub sign: bool,

    /// Path to SSH private key for signing
    #[arg(long, requires = "sign")]
    pub sign_key: Option<PathBuf>,
}

#[derive(Args, Debug)]
pub struct BundlePublishArgs {
    /// Bundle path
    pub path: String,

    /// GitHub repository
    #[arg(long)]
    pub repo: Option<String>,

    /// GitHub token (overrides env)
    #[arg(long)]
    pub token: Option<String>,

    /// Release tag (defaults to `v<bundle version>`)
    #[arg(long)]
    pub tag: Option<String>,

    /// Asset name (defaults to bundle filename)
    #[arg(long)]
    pub asset_name: Option<String>,

    /// Create release as draft
    #[arg(long)]
    pub draft: bool,

    /// Create release as prerelease
    #[arg(long)]
    pub prerelease: bool,
}

#[derive(Args, Debug)]
pub struct BundleInstallArgs {
    /// Bundle source (path or URL)
    pub source: String,

    /// Skills to install, including their prerequisites from this bundle (defaults to all)
    #[arg(long)]
    pub skills: Vec<String>,

    /// Task kits to install with their sources (may be combined with --skills)
    #[arg(long)]
    pub meta_skills: Vec<String>,

    /// Target skill layer (system, global, project, local)
    #[arg(long, default_value = "project")]
    pub layer: String,

    /// GitHub token (overrides env)
    #[arg(long)]
    pub token: Option<String>,

    /// Release tag (defaults to latest)
    #[arg(long)]
    pub tag: Option<String>,

    /// Asset name to download
    #[arg(long)]
    pub asset_name: Option<String>,

    /// Skip signature and checksum verification (not recommended)
    #[arg(long)]
    pub no_verify: bool,

    /// Force reinstallation if bundle is already installed
    #[arg(long, short = 'f')]
    pub force: bool,
}

#[derive(Args, Debug)]
pub struct BundleShowArgs {
    /// Bundle source (path, URL, or repo)
    pub source: String,

    /// GitHub token (overrides env)
    #[arg(long)]
    pub token: Option<String>,

    /// Release tag (for repo sources)
    #[arg(long)]
    pub tag: Option<String>,
}

#[derive(Args, Debug)]
pub struct BundleRemoveArgs {
    /// Bundle ID to remove
    pub bundle_id: String,

    /// Remove installed skills as well
    #[arg(long)]
    pub remove_skills: bool,

    /// Force removal without confirmation
    #[arg(long, short = 'f')]
    pub force: bool,
}

#[derive(Args, Debug)]
pub struct BundleUpdateArgs {
    /// Bundle ID to update (default: all installed bundles)
    pub bundle_id: Option<String>,

    /// Check for updates without applying
    #[arg(long)]
    pub check: bool,

    /// Update all bundles (ignores `bundle_id`)
    #[arg(long)]
    pub all: bool,

    /// Show what would change without applying
    #[arg(long)]
    pub dry_run: bool,

    /// Force update (overwrite local changes)
    #[arg(long, short = 'f')]
    pub force: bool,

    /// GitHub token (overrides env)
    #[arg(long)]
    pub token: Option<String>,

    /// Skip signature verification (checksum still enforced)
    #[arg(long)]
    pub no_verify: bool,
}

#[derive(Args, Debug)]
pub struct BundleVerifyArgs {
    /// Bundle path (.msb)
    pub path: PathBuf,

    /// Optional public or private SSH/hex key file to trust for signature verification
    #[arg(long)]
    pub key: Option<PathBuf>,

    /// Allow verifying an unsigned bundle's checksum and blobs without requiring a signature
    #[arg(long, conflicts_with = "key")]
    pub allow_unsigned: bool,
}

#[derive(Args, Debug)]
pub struct BundleSearchArgs {
    /// Search query (matches bundle id, name, description, or skill names)
    pub query: String,

    /// Maximum number of results
    #[arg(long, short, default_value = "20")]
    pub limit: usize,
}

#[derive(Args, Debug)]
pub struct BundleConflictsArgs {
    /// Skill to check (default: all installed skills)
    #[arg(long)]
    pub skill: Option<String>,

    /// Bundle to check against (default: detect from installed bundles)
    #[arg(long)]
    pub bundle: Option<String>,

    /// Show only modified files
    #[arg(long)]
    pub modified_only: bool,

    /// Show detailed diff information
    #[arg(long)]
    pub diff: bool,
}

pub fn run(_ctx: &AppContext, _args: &BundleArgs) -> Result<()> {
    let ctx = _ctx;
    let args = _args;

    match &args.command {
        BundleCommand::Create(create) => run_create(ctx, create),
        BundleCommand::Install(install) => run_install(ctx, install),
        BundleCommand::Remove(remove) => run_remove(ctx, remove),
        BundleCommand::Publish(publish) => run_publish(ctx, publish),
        BundleCommand::Update(update) => run_update(ctx, update),
        BundleCommand::List => run_list(ctx),
        BundleCommand::Show(show) => run_show(ctx, show),
        BundleCommand::Verify(verify) => run_verify(ctx, verify),
        BundleCommand::Search(search) => run_search(ctx, search),
        BundleCommand::Conflicts(conflicts) => run_conflicts(ctx, conflicts),
    }
}

fn run_create(ctx: &AppContext, args: &BundleCreateArgs) -> Result<()> {
    // Keep all canonical specs and companion snapshots on one published
    // generation while computing and materializing the portable closure.
    let _snapshot_lock = args
        .from_dir
        .is_none()
        .then(|| GlobalLock::acquire(&ctx.ms_root))
        .transpose()?;
    let mut skills = if let Some(ref from_dir) = args.from_dir {
        discover_skills_in_dir(from_dir)?
    } else if args.all || !args.tags.is_empty() || args.min_quality.is_some() {
        catalog_bundle_roots(&ctx.db, &args.tags, args.min_quality)?
    } else {
        normalize_skill_list(&args.skills)
    };

    let working_dir = std::env::current_dir()?;
    let discovery = super::load::discover_meta_skills(ctx, &working_dir);
    let mut meta_ids = normalize_skill_list(&args.meta_skills);
    if args.all {
        meta_ids.extend(discovery.all().into_iter().map(|meta| meta.id.clone()));
    }
    meta_ids.sort();
    meta_ids.dedup();
    let manager = crate::meta_skills::MetaSkillManager::new(ctx);
    let mut authored_kits = Vec::new();
    for id in &meta_ids {
        let meta = discovery
            .get(id)?
            .ok_or_else(|| MsError::NotFound(format!("task kit '{id}'")))?;
        let sources = manager.export_sources(meta, &working_dir)?;
        skills.extend(sources.keys().cloned());
        authored_kits.push((meta.clone(), sources));
    }
    skills.sort();
    skills.dedup();
    if skills.is_empty() && authored_kits.is_empty() {
        return Err(MsError::ValidationFailed(
            "bundle create requires --skills, --meta-skills, --from-dir, --all, --tags or --min-quality"
                .to_string(),
        ));
    }

    let export = if args.from_dir.is_none() {
        indexed_bundle_selection(ctx, &skills)?
    } else {
        BundleSkillSelection::default()
    };
    let skills = if args.from_dir.is_some() {
        skills
    } else {
        export.specs.keys().cloned().collect()
    };
    let bundled_ids = skills.clone();
    let meta_skills = authored_kits
        .into_iter()
        .map(|(meta, sources)| portable_bundle_meta_skill(ctx, meta, &sources, &export.specs))
        .collect::<Result<Vec<_>>>()?;

    let bundle_id = args.id.clone().unwrap_or_else(|| slugify(&args.name));
    let root = if let Some(ref dir) = args.from_dir {
        dir.canonicalize().unwrap_or(dir.clone())
    } else {
        ctx.git
            .root()
            .canonicalize()
            .unwrap_or(ctx.git.root().to_path_buf())
    };

    let mut entries = Vec::new();
    let mut captured_files = HashMap::new();
    for skill_id in skills {
        ensure_safe_id(&skill_id)?;
        let (path, version) = if args.from_dir.is_some() {
            let skill_dir = root.join(&skill_id);
            crate::security::path_policy::deny_symlink_escape(&skill_dir, &root)?;
            let markdown_path = skill_dir.join("SKILL.md");
            let markdown = std::fs::read_to_string(&markdown_path)?;
            let (spec, _) = crate::core::validation::read_skill_package(&markdown_path, &markdown)?;
            if spec.metadata.id != skill_id {
                return Err(MsError::ValidationFailed(format!(
                    "bundle skill {skill_id} declares a different canonical id: {}",
                    spec.metadata.id
                )));
            }
            (PathBuf::from(&skill_id), spec.metadata.version)
        } else {
            let spec = &export.specs[&skill_id];
            let files = committed_bundle_files(ctx, spec)?;
            captured_files.insert(skill_id.clone(), files);
            (
                PathBuf::from("skills/by-id").join(&skill_id),
                spec.metadata.version.clone(),
            )
        };
        entries.push(BundledSkill {
            name: skill_id,
            path,
            version: (!version.trim().is_empty()).then_some(version),
            hash: None,
            optional: false,
        });
    }

    let mut manifest = BundleManifest {
        bundle: BundleInfo {
            id: bundle_id.clone(),
            name: args.name.clone(),
            version: args.bundle_version.clone(),
            description: None,
            authors: Vec::new(),
            license: None,
            repository: None,
            keywords: Vec::new(),
            ms_version: Some(env!("CARGO_PKG_VERSION").to_string()),
        },
        skills: entries,
        meta_skills,
        dependencies: Vec::new(),
        checksum: None,
        signatures: Vec::new(),
    };
    if let Some(dir) = &args.from_dir {
        let yaml_candidate = dir.join("bundle.yaml");
        let yml_candidate = dir.join("bundle.yml");
        let existing_yaml = if yaml_candidate.exists() {
            Some(yaml_candidate)
        } else if yml_candidate.exists() {
            Some(yml_candidate)
        } else {
            None
        };
        if let Some(yaml_path) = existing_yaml {
            if let Ok(raw) = std::fs::read_to_string(&yaml_path) {
                if let Ok(parsed) = BundleManifest::from_yaml_str(&raw) {
                    manifest.bundle.description = parsed.bundle.description;
                    manifest.bundle.authors = parsed.bundle.authors;
                    manifest.bundle.license = parsed.bundle.license;
                    manifest.bundle.repository = parsed.bundle.repository;
                    manifest.bundle.keywords = parsed.bundle.keywords;
                    manifest.dependencies = parsed.dependencies;
                }
            }
        }
    }
    manifest.validate()?;

    let mut package = if args.from_dir.is_some() {
        Bundle::new(manifest, &root).package()?
    } else {
        BundlePackage::build_from_files(manifest, &captured_files)?
    };
    package.verify()?;

    // Sign the bundle if requested
    if args.sign {
        let key_path = if let Some(path) = args.sign_key.clone() {
            path
        } else {
            let home = dirs::home_dir().ok_or_else(|| {
                MsError::Config(
                    "cannot find home directory for default SSH key; use --sign-key to specify"
                        .to_string(),
                )
            })?;
            home.join(".ssh").join("id_ed25519")
        };

        let signer = crate::bundler::Ed25519Signer::from_openssh_file(&key_path)?;

        // Sign the checksum (the payload that represents bundle integrity)
        let checksum = package.manifest.checksum.as_ref().ok_or_else(|| {
            MsError::ValidationFailed("bundle has no checksum to sign".to_string())
        })?;

        // Get signer identity from git config or username
        let signer_name = std::env::var("USER")
            .or_else(|_| std::env::var("USERNAME"))
            .unwrap_or_else(|_| "unknown".to_string());

        let signature = signer.sign(checksum.as_bytes(), &signer_name);
        package.manifest.signatures.push(signature);

        // Persist signer public key in <ms_root>/trusted_keys so locally signed
        // bundles can be verified and installed without --no-verify.
        let trusted_dir = ctx.ms_root.join("trusted_keys");
        std::fs::create_dir_all(&trusted_dir).map_err(|err| {
            MsError::Config(format!(
                "create trusted_keys directory {}: {err}",
                trusted_dir.display()
            ))
        })?;
        let safe_id = signer.key_id().replace(':', "_");
        let pub_path = trusted_dir.join(format!("{safe_id}.pub"));
        std::fs::write(&pub_path, hex::encode(signer.public_key())).map_err(|err| {
            MsError::Config(format!(
                "write trusted signer key {}: {err}",
                pub_path.display()
            ))
        })?;

        if ctx.output_format == OutputFormat::Human {
            eprintln!("Signed bundle with key: {}", key_path.display());
        }
    }

    let output = args
        .output
        .clone()
        .unwrap_or_else(|| PathBuf::from(format!("{bundle_id}.msb")));
    if output.exists() {
        return Err(MsError::ValidationFailed(format!(
            "bundle output already exists: {}",
            output.display()
        )));
    }
    let bytes = package.to_bytes()?;
    std::fs::write(&output, bytes)
        .map_err(|err| MsError::Config(format!("write {}: {err}", output.display())))?;

    let mut manifest_path = None;
    if args.write_manifest {
        let path = output
            .parent()
            .unwrap_or_else(|| std::path::Path::new("."))
            .join(format!("{bundle_id}.bundle.toml"));
        if path.exists() {
            return Err(MsError::ValidationFailed(format!(
                "manifest output already exists: {}",
                path.display()
            )));
        }
        let toml = package.manifest.to_toml_string()?;
        let _yaml = package.manifest.to_yaml_string()?;
        std::fs::write(&path, toml)
            .map_err(|err| MsError::Config(format!("write {}: {err}", path.display())))?;
        manifest_path = Some(path);
    }

    if ctx.output_format != OutputFormat::Human {
        let report = BundleCreateReport {
            id: bundle_id,
            output: output.display().to_string(),
            manifest_path: manifest_path.map(|p| p.display().to_string()),
            checksum: package.manifest.checksum.clone(),
            skills: bundled_ids,
            meta_skills: meta_ids.clone(),
            included_dependencies: export.included_dependencies,
            warnings: export.warnings,
        };
        return emit_json(&report);
    }

    println!("Bundle created: {}", output.display());
    if !meta_ids.is_empty() {
        println!("Included task kits: {}", meta_ids.join(", "));
    }
    if !export.included_dependencies.is_empty() {
        println!(
            "Included prerequisite skills: {}",
            export.included_dependencies.join(", ")
        );
    }
    for warning in &export.warnings {
        eprintln!("Warning: {warning}");
    }
    if let Some(path) = manifest_path {
        println!("Manifest written: {}", path.display());
    }

    Ok(())
}

/// Select root IDs from the index. Prerequisites are added by the same
/// archive resolution pass used for explicitly named skills.
fn catalog_bundle_roots(
    db: &crate::storage::Database,
    tags: &[String],
    min_quality: Option<f32>,
) -> Result<Vec<String>> {
    use crate::search::{SearchFilters, matches_skill_record};

    let mut requested_tags = Vec::new();
    for argument in tags {
        let normalized = SearchFilters::parse_tags(argument);
        if normalized.is_empty() {
            return Err(MsError::ValidationFailed(
                "--tags needs a nonempty tag".into(),
            ));
        }
        requested_tags.extend(normalized);
    }
    let mut filters = SearchFilters::with_tags(requested_tags);
    if let Some(score) = min_quality {
        if !(0.0..=1.0).contains(&score) {
            return Err(MsError::ValidationFailed(
                "--min-quality must be a finite number between 0 and 1".into(),
            ));
        }
        filters = filters.min_quality(score);
    }
    let mut ids = Vec::new();
    let mut offset = 0;
    loop {
        let page = db.list_skills(200, offset)?;
        if page.is_empty() {
            break;
        }
        offset += page.len();
        ids.extend(
            page.into_iter()
                .filter(|skill| matches_skill_record(&filters, skill))
                .map(|skill| skill.id),
        );
    }
    ids.sort();
    if ids.is_empty() {
        return Err(MsError::SkillNotFound(
            "no active indexed skills match this bundle selection".into(),
        ));
    }
    Ok(ids)
}

#[derive(Default)]
struct BundleSkillSelection {
    specs: BTreeMap<String, crate::core::SkillSpec>,
    included_dependencies: Vec<String>,
    warnings: Vec<String>,
}

struct ExportedSkillRepository<'a>(&'a BTreeMap<String, crate::core::SkillSpec>);

impl crate::core::resolution::SkillRepository for ExportedSkillRepository<'_> {
    fn get(&self, id: &str) -> Result<Option<crate::core::SkillSpec>> {
        Ok(self.0.get(id).cloned())
    }
}

fn canonicalize_bundle_skill_references(
    spec: &mut crate::core::SkillSpec,
    repository: &impl crate::core::resolution::SkillRepository,
) -> Result<()> {
    let references = spec
        .extends
        .iter_mut()
        .chain(spec.metadata.requires.iter_mut());
    for name in references {
        if !crate::core::requirements::is_environment_requirement(name)
            && let Some(reference) = repository.resolve_reference(name.trim())?
        {
            *name = reference.canonical_id;
        }
    }
    for include in &mut spec.includes {
        if !crate::core::requirements::is_environment_requirement(&include.skill)
            && let Some(reference) = repository.resolve_reference(include.skill.trim())?
            && include.skill != reference.canonical_id
        {
            // Include collisions use the authored source spelling, which can
            // differ from the portable lookup ID. Preserve an older namespace
            // on re-export instead of renaming already saved slice identities.
            if include.id_namespace.is_none() {
                include.id_namespace = Some(include.skill.clone());
            }
            include.skill = reference.canonical_id;
        }
    }
    Ok(())
}

fn canonicalize_bundle_meta_references(
    meta: &mut crate::meta_skills::MetaSkill,
    repository: &impl crate::core::resolution::SkillRepository,
) -> Result<()> {
    use crate::meta_skills::{PinStrategy, SliceCondition};

    for slice in &mut meta.slices {
        let source = repository
            .resolve_reference(&slice.skill_id)?
            .ok_or_else(|| {
                MsError::SkillNotFound(format!(
                    "task kit '{}' requires source '{}'",
                    meta.id, slice.skill_id
                ))
            })?;
        slice.skill_id = source.canonical_id;
        for condition in &mut slice.conditions {
            if let SliceCondition::DependsOn { skill_id, .. } = condition
                && let Some(source) = repository.resolve_reference(skill_id)?
            {
                *skill_id = source.canonical_id;
            }
        }
    }
    if let PinStrategy::PerSkill(versions) = &mut meta.pin_strategy {
        let mut canonical = HashMap::new();
        for (reference, version) in versions.iter() {
            let id = repository
                .resolve_reference(reference)?
                .map_or_else(|| reference.clone(), |source| source.canonical_id);
            if let Some(previous) = canonical.insert(id.clone(), version.clone())
                && previous != *version
            {
                return Err(MsError::ValidationFailed(format!(
                    "task kit '{}' has conflicting version pins for '{id}'",
                    meta.id
                )));
            }
        }
        *versions = canonical;
    }
    // Locked snapshots already name canonical identities. Redirecting those
    // keys would transfer a pin to a different source without author approval.
    Ok(())
}

fn serialize_bundle_meta_skill(meta: crate::meta_skills::MetaSkill) -> Result<BundledMetaSkill> {
    use crate::meta_skills::{MetaSkillDoc, MetaSkillHeader};

    let id = meta.id.clone();
    let doc = MetaSkillDoc {
        meta_skill: MetaSkillHeader {
            id: meta.id,
            name: meta.name,
            description: meta.description,
            pin_strategy: meta.pin_strategy,
            metadata: meta.metadata,
            min_context_tokens: meta.min_context_tokens,
            recommended_context_tokens: meta.recommended_context_tokens,
        },
        slices: meta.slices,
    };
    let definition = toml::to_string_pretty(&doc).map_err(|error| {
        MsError::ValidationFailed(format!("serialize task kit '{id}': {error}"))
    })?;
    let bundled = BundledMetaSkill { id, definition };
    bundled.parse()?;
    Ok(bundled)
}

/// Pins describe the effective source, while portable packages replace local
/// aliases with canonical IDs. Verify the author's pin first, then anchor only
/// the equivalent transported spec. Unpublished overlays cannot be dropped.
fn portable_bundle_meta_skill(
    ctx: &AppContext,
    mut meta: crate::meta_skills::MetaSkill,
    authored_sources: &BTreeMap<String, crate::core::SkillSpec>,
    exported: &BTreeMap<String, crate::core::SkillSpec>,
) -> Result<BundledMetaSkill> {
    use crate::core::resolution::{DbSkillRepository, SkillRepository, resolve_full};
    use crate::meta_skills::{MetaSkillManager, PinStrategy};

    let indexed = DbSkillRepository::with_archive(&ctx.db, &ctx.git);
    canonicalize_bundle_meta_references(&mut meta, &indexed)?;
    let repository = ExportedSkillRepository(exported);
    let mut snapshots = BTreeMap::new();
    for (id, source) in authored_sources {
        let mut expected = source.clone();
        canonicalize_bundle_skill_references(&mut expected, &indexed)?;
        let spec = repository
            .get(id)?
            .ok_or_else(|| MsError::SkillNotFound(id.clone()))?;
        let portable = resolve_full(&spec, &repository)?.spec;
        if serde_json::to_value(&expected)? != serde_json::to_value(&portable)? {
            return Err(MsError::ValidationFailed(format!(
                "task kit '{}' uses source '{id}' with effective changes absent from its committed package; publish those source changes before exporting the kit",
                meta.id
            )));
        }
        snapshots.insert(id.clone(), MetaSkillManager::snapshot_source(&portable)?);
    }
    if let PinStrategy::Locked { sources, .. } = &mut meta.pin_strategy {
        *sources = snapshots;
    }
    serialize_bundle_meta_skill(meta)
}

/// Export a portable closure using the same canonical references, effective
/// metadata and viable-provider policy as ordinary loads. SQLite-only aliases must
/// become canonical references in the package: the recipient does not have the
/// author's alias table.
fn indexed_bundle_selection(
    ctx: &AppContext,
    requested: &[String],
) -> Result<BundleSkillSelection> {
    use crate::core::dependencies::{DependencyLoadMode, DependencyResolver, DisclosureLevel};
    use crate::core::requirements::is_environment_requirement;
    use crate::core::resolution::{DbSkillRepository, SkillRepository, resolve_full};

    let repository = DbSkillRepository::with_archive(&ctx.db, &ctx.git);
    let mut result = BundleSkillSelection::default();
    let mut roots = BTreeSet::new();
    for name in requested {
        let reference = repository.resolve_reference(name)?.ok_or_else(|| {
            MsError::SkillNotFound(format!("bundle source '{name}' is not indexed"))
        })?;
        roots.insert(reference.canonical_id);
        result.warnings.extend(reference.warnings);
    }
    let mut pending = roots.clone();
    let mut indexes = None;
    while let Some(id) = pending.pop_first() {
        if result.specs.contains_key(&id) {
            continue;
        }
        let mut spec = repository
            .get(&id)?
            .ok_or_else(|| MsError::SkillNotFound(id.clone()))?;
        // A database-only row cannot supply a portable package or companion
        // snapshot. Do not accidentally export an unrelated working directory.
        if ctx.git.read_committed_skill(&id)?.is_none() {
            return Err(MsError::ValidationFailed(format!(
                "skill '{id}' has no committed package; run ms index before bundling it"
            )));
        }
        let resolved = resolve_full(&spec, &repository).map_err(|error| {
            MsError::ValidationFailed(format!("cannot bundle skill '{id}': {error}"))
        })?;
        pending.extend(resolved.inheritance_chain);
        pending.extend(resolved.included_from);
        result.warnings.extend(
            resolved
                .warnings
                .into_iter()
                .map(|warning| format!("{warning:?}")),
        );

        if resolved.spec.metadata.requires.iter().any(|requirement| {
            !requirement.trim().is_empty() && !is_environment_requirement(requirement)
        }) {
            if indexes.is_none() {
                indexes = Some(super::load::build_archive_dependency_indexes(ctx)?);
            }
            let (graph, warnings) = super::load::build_load_dependency_graph(
                &id,
                &resolved.spec.metadata,
                indexes.as_ref().expect("dependency indexes initialized"),
            )?;
            let plan = DependencyResolver::new(&graph).resolve(
                &id,
                DisclosureLevel::Full,
                DependencyLoadMode::Full,
            )?;
            if plan.has_issues() {
                let mut failures: Vec<_> = plan
                    .missing
                    .iter()
                    .map(|missing| {
                        format!("{} requires {}", missing.required_by, missing.capability)
                    })
                    .collect();
                failures.extend(
                    plan.cycles
                        .iter()
                        .map(|cycle| format!("dependency cycle: {}", cycle.join(" -> "))),
                );
                failures.sort();
                failures.dedup();
                return Err(MsError::ValidationFailed(format!(
                    "cannot bundle a complete dependency closure for '{id}': {}. Index the required skills; use bin:, tool: or env: for environment requirements",
                    failures.join("; ")
                )));
            }
            pending.extend(plan.ordered.into_iter().map(|entry| entry.skill_id));
            result.warnings.extend(warnings);
        }

        canonicalize_bundle_skill_references(&mut spec, &repository)?;
        result.specs.insert(id, spec);
    }
    result.included_dependencies = result
        .specs
        .keys()
        .filter(|id| !roots.contains(*id))
        .cloned()
        .collect();
    result.warnings.sort();
    result.warnings.dedup();
    Ok(result)
}

/// Export the indexed generation, including exact companion bytes, even when
/// source directories have moved or archive working files contain an unfinished write.
fn committed_bundle_files(
    ctx: &AppContext,
    spec: &crate::core::SkillSpec,
) -> Result<Vec<(PathBuf, Vec<u8>)>> {
    let skill_id = &spec.metadata.id;
    crate::core::validation::validate(spec)?;
    let assets = if let Some(snapshot) = ctx.git.read_committed_assets(skill_id)? {
        snapshot
    } else {
        if let Some(record) = ctx.db.get_skill(skill_id)? {
            let metadata: crate::core::skill::SkillAssets =
                serde_json::from_str(&record.assets_json)?;
            if !metadata.scripts.is_empty()
                || !metadata.references.is_empty()
                || !metadata.tests.is_empty()
                || !metadata.files.is_empty()
            {
                return Err(MsError::ValidationFailed(format!(
                    "skill {skill_id} has uncaptured companions; re-index it before bundling"
                )));
            }
        }
        crate::core::assets::AssetSnapshot::default()
    };
    let mut files = vec![
        (
            PathBuf::from("SKILL.md"),
            crate::core::spec_lens::compile_markdown(spec).into_bytes(),
        ),
        (
            PathBuf::from("skill.spec.json"),
            serde_json::to_vec_pretty(spec)?,
        ),
        (
            PathBuf::from("metadata.yaml"),
            serde_yaml::to_string(&spec.metadata)?.into_bytes(),
        ),
        (
            PathBuf::from("assets.json"),
            serde_json::to_vec_pretty(&assets)?,
        ),
    ];
    if let Some(evidence) = ctx.git.read_committed_evidence(skill_id)? {
        files.push((
            PathBuf::from("evidence.json"),
            serde_json::to_vec_pretty(&evidence)?,
        ));
    }
    files.extend(assets.decoded_files()?);
    Ok(files)
}

fn parse_install_layer(layer: &str) -> Result<crate::core::SkillLayer> {
    match layer.to_ascii_lowercase().as_str() {
        "system" | "base" => Ok(crate::core::SkillLayer::Base),
        "global" | "org" => Ok(crate::core::SkillLayer::Org),
        "project" => Ok(crate::core::SkillLayer::Project),
        "local" | "user" | "session" => Ok(crate::core::SkillLayer::User),
        other => Err(MsError::ValidationFailed(format!(
            "unknown layer: {other} (use system, global, project or local)"
        ))),
    }
}

fn run_install(ctx: &AppContext, args: &BundleInstallArgs) -> Result<()> {
    let target_layer = parse_install_layer(&args.layer)?;
    ctx.require_writable_search()?;
    let _lock = GlobalLock::acquire(&ctx.ms_root)?;
    // Reopen after waiting: an earlier context may have observed stale stores.
    let current = fresh_bundle_context(ctx)?;
    let ctx = &current;
    recover_publications(ctx)?;
    crate::storage::TxManager::new(ctx.db.clone(), ctx.git.clone(), ctx.ms_root.clone())?
        .recover()?;

    let parsed = ParsedSource::parse(&args.source)?;
    let source = match parsed.source {
        InstallSource::GitHub { repo, tag, asset } => InstallSource::GitHub {
            repo,
            tag: args.tag.clone().or(tag),
            asset: args.asset_name.clone().or(asset),
        },
        InstallSource::File { path } => InstallSource::File {
            path: std::path::absolute(path)?.to_string_lossy().into_owned(),
        },
        other => other,
    };
    let candidate = fetch_bundle_candidate(source, args.token.clone())?;
    verify_candidate(ctx, args.no_verify, &candidate.package)?;
    let selection = BundleSelection {
        skills: normalize_skill_list(&args.skills),
        meta_skills: normalize_skill_list(&args.meta_skills),
        all: args.skills.is_empty() && args.meta_skills.is_empty(),
    };
    if !selection.all && selection.skills.is_empty() && selection.meta_skills.is_empty() {
        return Err(MsError::ValidationFailed(
            "bundle selection must include at least one skill or task kit".into(),
        ));
    }
    validate_selected_skills(&candidate.package, &selection.skills)?;
    for id in &selection.meta_skills {
        if !candidate
            .package
            .manifest
            .meta_skills
            .iter()
            .any(|kit| &kit.id == id)
        {
            return Err(MsError::NotFound(format!(
                "task kit {id} is absent from the bundle"
            )));
        }
    }
    if !selection.skills.is_empty() {
        validate_candidate_skills(&candidate.package, &selection.skills)?;
    }

    let registry = BundleRegistry::open(ctx.git.root())?;
    let existing = registry.get(&candidate.package.manifest.bundle.id).cloned();
    if existing.is_some() && !args.force {
        return Err(MsError::ValidationFailed(format!(
            "bundle {} is already installed; use --force to reinstall or ms bundle remove first",
            candidate.package.manifest.bundle.id
        )));
    }

    let mut plan = plan_bundle_dependencies(
        ctx,
        &candidate,
        &registry,
        args.token.clone(),
        args.no_verify,
    )?;
    let bundle_id = candidate.package.manifest.bundle.id.clone();
    let signature_verified = !args.no_verify && !candidate.package.manifest.signatures.is_empty();
    if !args.no_verify
        && candidate.package.manifest.signatures.is_empty()
        && ctx.output_format == OutputFormat::Human
    {
        eprintln!(
            "Warning: Installing unsigned bundle '{}'. Use signed bundles for production deployments.",
            bundle_id
        );
    }
    plan.pending.push(PlannedDependency {
        candidate,
        installed: existing,
    });
    let outcome = apply_bundle_plan(
        ctx,
        &registry,
        &mut plan,
        &BundlePlanOptions {
            roots: HashMap::from([(bundle_id.clone(), selection)]),
            force: args.force,
            reinstall: true,
            target_layer: Some(target_layer),
            apply: true,
        },
    )?;
    if outcome.blocked {
        let conflicts = outcome
            .members
            .iter()
            .filter(|(_, member)| !member.conflicts.is_empty())
            .map(|(id, _)| id.as_str())
            .collect::<Vec<_>>()
            .join(", ");
        return Err(MsError::ValidationFailed(format!(
            "bundle dependencies have local modifications ({conflicts}); update them explicitly before installing dependent bundles"
        )));
    }
    let installed = outcome.members[&bundle_id].updated_ids.clone();
    let skipped = plan
        .pending
        .last()
        .unwrap()
        .candidate
        .package
        .manifest
        .skills
        .iter()
        .filter(|skill| !installed.contains(&skill.name))
        .map(|skill| skill.name.clone())
        .collect();
    emit_install_result(
        ctx,
        &InstallReport {
            bundle_id,
            installed,
            skipped,
            blobs_written: outcome.blobs_written,
            signature_verified,
        },
        &plan.reports,
    )
}

fn prepare_new_bundle(
    ctx: &AppContext,
    candidate: &UpdateCandidate,
    selection: &BundleSelection,
    meta_skills: &[BundledMetaSkill],
) -> Result<PreparedBundleUpdate> {
    let package = &candidate.package;
    let mut installed = Vec::new();
    let mut directories = Vec::new();
    for skill in &package.manifest.skills {
        if !selection.skills.contains(&skill.name) {
            continue;
        }
        let (entries, _) = bundle_skill_entries(package, skill)?;
        let target = deployment_target(ctx.git.root(), None, skill)?;
        if target.try_exists()? {
            return Err(MsError::ValidationFailed(format!(
                "skill already exists at {}",
                target.display()
            )));
        }
        installed.push(skill.name.clone());
        directories.push((target, entries));
    }
    let bundle = InstalledBundle {
        id: package.manifest.bundle.id.clone(),
        version: package.manifest.bundle.version.clone(),
        source: candidate.source.clone(),
        installed_at: chrono::Utc::now(),
        skills: installed.clone(),
        meta_skills: meta_skills.to_vec(),
        retained_skills: Vec::new(),
        selected_skills_only: !selection.all,
        skill_paths: registered_skill_paths(package, &installed),
        checksum: package.manifest.checksum.clone(),
        dependencies: package.manifest.dependencies.clone(),
        dependency_base: Some(candidate.dependency_base.clone()),
    };
    Ok(PreparedBundleUpdate {
        bundle,
        updated_ids: installed,
        directories,
        conflicts: Vec::new(),
    })
}

fn emit_install_result(
    ctx: &AppContext,
    report: &InstallReport,
    dependencies: &[DependencyReport],
) -> Result<()> {
    let registry = BundleRegistry::load(ctx.git.root())?;
    let meta_skills: Vec<_> = registry
        .get(&report.bundle_id)
        .map(|bundle| {
            bundle
                .meta_skills
                .iter()
                .map(|meta| meta.id.clone())
                .collect()
        })
        .unwrap_or_default();
    if ctx.output_format != OutputFormat::Human {
        let mut payload = serde_json::to_value(report)?;
        payload["dependencies"] = serde_json::to_value(dependencies)?;
        payload["meta_skills"] = serde_json::to_value(&meta_skills)?;
        return emit_json(&payload);
    }
    print_install_report(report);
    if !meta_skills.is_empty() {
        println!("Installed task kits: {}", meta_skills.join(", "));
    }
    print_dependency_report(dependencies);
    Ok(())
}

#[derive(Debug, Clone, Serialize)]
struct DependencyReport {
    bundle_id: String,
    version: Option<String>,
    required_by: String,
    action: &'static str,
    applied: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    reason: Option<String>,
}

struct PlannedDependency {
    candidate: UpdateCandidate,
    installed: Option<InstalledBundle>,
}

#[derive(Default)]
struct DependencyPlan {
    pending: Vec<PlannedDependency>,
    reports: Vec<DependencyReport>,
}

struct DependencyPlanner<'a> {
    ctx: &'a AppContext,
    registry: &'a BundleRegistry,
    token: Option<String>,
    no_verify: bool,
    versions: HashMap<String, Version>,
    visiting: Vec<String>,
    candidates: BTreeMap<String, UpdateCandidate>,
    selected_versions: HashMap<String, Version>,
    plan: DependencyPlan,
}

fn bundle_version(id: &str, version: &str) -> Result<Version> {
    Version::parse(version)
        .map_err(|err| MsError::ValidationFailed(format!("invalid version for bundle {id}: {err}")))
}

fn dependency_requirement(
    dependency: &crate::bundler::BundleDependency,
) -> Result<semver::VersionReq> {
    semver::VersionReq::parse(&dependency.version).map_err(|err| {
        MsError::ValidationFailed(format!(
            "invalid version requirement for dependency {}: {err}",
            dependency.id
        ))
    })
}

fn installed_bundle_complete(ctx: &AppContext, installed: &InstalledBundle) -> Result<bool> {
    use crate::core::resolution::SkillRepository;
    // Legacy registrations did not record or install prerequisites. Re-read their
    // source through normal verification instead of assuming an empty graph.
    if installed.dependency_base.is_none()
        || installed.selected_skills_only
        || (installed.skills.is_empty() && installed.meta_skills.is_empty())
    {
        return Ok(false);
    }
    let repository = crate::core::resolution::DbSkillRepository::with_archive(&ctx.db, &ctx.git);
    for id in &installed.skills {
        if repository.get(id)?.is_none() {
            return Ok(false);
        }
    }
    if validate_bundle_meta_selection(ctx, &[], &BTreeSet::new(), &installed.meta_skills).is_err() {
        return Ok(false);
    }
    Ok(true)
}

impl DependencyPlanner<'_> {
    fn visit_dependencies(
        &mut self,
        dependencies: &[crate::bundler::BundleDependency],
        source: &InstallSource,
        required_by: &str,
    ) -> Result<()> {
        let mut ordered: Vec<_> = dependencies.iter().collect();
        ordered.sort_by(|left, right| left.id.cmp(&right.id));
        for dependency in ordered {
            self.visit_dependency(dependency, source, required_by)?;
        }
        Ok(())
    }

    fn visit_dependency(
        &mut self,
        dependency: &crate::bundler::BundleDependency,
        source: &InstallSource,
        required_by: &str,
    ) -> Result<()> {
        let requirement = dependency_requirement(dependency)?;
        let installed = self.registry.get(&dependency.id).cloned();

        // Optional prerequisites are opt-in: retain compatible existing ones,
        // and report absence/incompatibility without downloading or replacing them.
        if dependency.optional {
            let compatible = match &installed {
                Some(installed) => {
                    requirement.matches(&bundle_version(&installed.id, &installed.version)?)
                        && installed_bundle_complete(self.ctx, installed)?
                }
                None => false,
            };
            self.plan.reports.push(DependencyReport {
                bundle_id: dependency.id.clone(),
                version: installed.as_ref().map(|bundle| bundle.version.clone()),
                required_by: required_by.to_string(),
                action: if compatible {
                    "available_optional"
                } else {
                    "skipped_optional"
                },
                applied: false,
                reason: (!compatible).then(|| {
                    format!(
                        "optional dependency is absent, incomplete, or does not match {}",
                        dependency.version
                    )
                }),
            });
            return Ok(());
        }

        // Explicit roots follow their own configured source. A dependent's
        // locator must not silently override a pinned or unchanged release.
        if let Some(version) = self.selected_versions.get(&dependency.id) {
            if !requirement.matches(version) {
                return Err(MsError::ValidationFailed(format!(
                    "dependency {} selects {version} from its configured source, but {required_by} requires {}",
                    dependency.id, dependency.version
                )));
            }
        }

        if let Some(start) = self.visiting.iter().position(|id| id == &dependency.id) {
            let mut cycle = self.visiting[start..].to_vec();
            cycle.push(dependency.id.clone());
            return Err(MsError::ValidationFailed(format!(
                "bundle dependency cycle: {}",
                cycle.join(" -> ")
            )));
        }
        if let Some(version) = self.versions.get(&dependency.id) {
            if !requirement.matches(version) {
                return Err(MsError::ValidationFailed(format!(
                    "dependency {} resolves to {version}, but {required_by} requires {}",
                    dependency.id, dependency.version
                )));
            }
            return Ok(());
        }
        if self.visiting.len() >= 64 || self.versions.len() >= 256 {
            return Err(MsError::ValidationFailed(
                "bundle dependency graph exceeds 64 levels or 256 bundles".into(),
            ));
        }

        if let Some(candidate) = self.candidates.remove(&dependency.id) {
            return self.visit_candidate(dependency, required_by, candidate, installed, false);
        }

        if let Some(installed) = &installed {
            let version = bundle_version(&installed.id, &installed.version)?;
            if requirement.matches(&version)
                && (self.selected_versions.contains_key(&installed.id)
                    || installed_bundle_complete(self.ctx, installed)?)
            {
                self.versions.insert(installed.id.clone(), version);
                self.visiting.push(installed.id.clone());
                let base = installed
                    .dependency_base
                    .as_ref()
                    .unwrap_or(&installed.source);
                self.visit_dependencies(&installed.dependencies, base, &installed.id)?;
                self.visiting.pop();
                self.plan.reports.push(DependencyReport {
                    bundle_id: installed.id.clone(),
                    version: Some(installed.version.clone()),
                    required_by: required_by.to_string(),
                    action: "already_installed",
                    applied: false,
                    reason: None,
                });
                return Ok(());
            }
        }

        let dependency_source = if let Some(installed) = &installed {
            // A dependent may name a different mirror or release, but cannot
            // replace the source the user chose for an installed prerequisite.
            installed.source.clone()
        } else if let Some(locator) = &dependency.source {
            source.resolve_dependency(locator)?
        } else if dependency.id.starts_with("github:") || dependency.id.contains('/') {
            let locator = if dependency.id.starts_with("github:") {
                dependency.id.clone()
            } else {
                format!("github:{}", dependency.id)
            };
            ParsedSource::parse(&locator)?.source
        } else {
            return Err(MsError::ValidationFailed(format!(
                "required bundle {} ({}) for {required_by} is not installed and has no source; add dependencies.source to its manifest",
                dependency.id, dependency.version
            )));
        };
        let candidate = fetch_bundle_candidate(dependency_source, self.token.clone())?;
        let validate_all_skills = !installed
            .as_ref()
            .is_some_and(|bundle| bundle.selected_skills_only);
        self.visit_candidate(
            dependency,
            required_by,
            candidate,
            installed,
            validate_all_skills,
        )
    }

    fn visit_candidate(
        &mut self,
        dependency: &crate::bundler::BundleDependency,
        required_by: &str,
        candidate: UpdateCandidate,
        installed: Option<InstalledBundle>,
        validate_all_skills: bool,
    ) -> Result<()> {
        let requirement = dependency_requirement(dependency)?;
        verify_candidate(self.ctx, self.no_verify, &candidate.package)?;
        let info = &candidate.package.manifest.bundle;
        if info.id != dependency.id {
            return Err(MsError::ValidationFailed(format!(
                "dependency bundle id mismatch: {required_by} requires {}, source provided {}",
                dependency.id, info.id
            )));
        }
        let version = bundle_version(&info.id, &info.version)?;
        if !requirement.matches(&version) {
            return Err(MsError::ValidationFailed(format!(
                "dependency {} source provides {version}, but {required_by} requires {}",
                dependency.id, dependency.version
            )));
        }
        // Explicit selective roots validate the joint selected closure after
        // every release is known. New prerequisite bundles install all members.
        if validate_all_skills {
            validate_candidate_skills(&candidate.package, &[])?;
        }
        self.versions.insert(info.id.clone(), version);
        self.visiting.push(info.id.clone());
        if let Some(installed) = installed.as_ref().filter(|installed| {
            !validate_all_skills
                && installed.version == info.version
                && installed.dependency_base.is_some()
        }) {
            // Reusing an installed release must not adopt repacked upstream
            // metadata. Its original package identity is checked if the skill
            // closure actually needs to add a missing member from that release.
            self.visit_dependencies(
                &installed.dependencies,
                installed
                    .dependency_base
                    .as_ref()
                    .unwrap_or(&installed.source),
                &info.id,
            )?;
        } else {
            self.visit_dependencies(
                &candidate.package.manifest.dependencies,
                &candidate.dependency_base,
                &info.id,
            )?;
        }
        self.visiting.pop();
        self.plan.reports.push(DependencyReport {
            bundle_id: info.id.clone(),
            version: Some(info.version.clone()),
            required_by: required_by.to_string(),
            action: if installed.is_some() {
                "update"
            } else {
                "install"
            },
            applied: false,
            reason: None,
        });
        self.plan.pending.push(PlannedDependency {
            candidate,
            installed,
        });
        Ok(())
    }
}

fn plan_bundle_dependencies(
    ctx: &AppContext,
    root: &UpdateCandidate,
    registry: &BundleRegistry,
    token: Option<String>,
    no_verify: bool,
) -> Result<DependencyPlan> {
    let info = &root.package.manifest.bundle;
    let mut planner = DependencyPlanner {
        ctx,
        registry,
        token,
        no_verify,
        versions: HashMap::from([(info.id.clone(), bundle_version(&info.id, &info.version)?)]),
        visiting: vec![info.id.clone()],
        candidates: BTreeMap::new(),
        selected_versions: HashMap::new(),
        plan: DependencyPlan::default(),
    };
    planner.visit_dependencies(
        &root.package.manifest.dependencies,
        &root.dependency_base,
        &info.id,
    )?;

    // Check the final graph, so updating a prerequisite cannot silently break
    // another installed bundle. Bundles replaced in this plan use their new requirements.
    let mut changed = HashMap::from([(info.id.clone(), bundle_version(&info.id, &info.version)?)]);
    for pending in &planner.plan.pending {
        let info = &pending.candidate.package.manifest.bundle;
        changed.insert(info.id.clone(), bundle_version(&info.id, &info.version)?);
    }
    validate_installed_dependents(registry, &changed)?;
    Ok(planner.plan)
}

fn validate_installed_dependents(
    registry: &BundleRegistry,
    changed: &HashMap<String, Version>,
) -> Result<()> {
    for installed in registry.list() {
        if changed.contains_key(&installed.id) {
            continue;
        }
        for dependency in &installed.dependencies {
            if dependency.optional {
                continue;
            }
            if let Some(version) = changed.get(&dependency.id) {
                if !dependency_requirement(dependency)?.matches(version) {
                    return Err(MsError::ValidationFailed(format!(
                        "cannot install {} {version}: installed bundle {} requires {}",
                        dependency.id, installed.id, dependency.version
                    )));
                }
            }
        }
    }
    Ok(())
}

fn validate_candidate_skills(package: &BundlePackage, selected: &[String]) -> Result<()> {
    for skill in &package.manifest.skills {
        if selected.is_empty() || selected.contains(&skill.name) {
            bundle_skill_entries(package, skill)?;
        }
    }
    Ok(())
}

/// Reserve existing directories even when an incoming child directory does not
/// exist yet. Protect both bundled targets and standalone archived/indexed skills.
fn installed_bundle_destinations(
    ctx: &AppContext,
    registry: &BundleRegistry,
) -> Result<Vec<(PathBuf, String, String)>> {
    let mut destinations = Vec::new();
    let mut bundled = HashSet::new();
    for bundle in registry.list() {
        for id in &bundle.skills {
            let canonical = ctx.git.skill_path(id).ok_or_else(|| {
                MsError::ValidationFailed(format!("invalid installed skill id: {id}"))
            })?;
            destinations.push((canonical, bundle.id.clone(), id.clone()));
            destinations.push((
                registered_bundle_target(ctx.git.root(), bundle, id)?,
                bundle.id.clone(),
                id.clone(),
            ));
            bundled.insert(id.clone());
        }
    }

    let mut standalone: HashSet<String> = ctx.git.list_skill_ids()?.into_iter().collect();
    let mut offset = 0;
    loop {
        let skills = ctx.db.list_skills(200, offset)?;
        let count = skills.len();
        standalone.extend(skills.into_iter().map(|skill| skill.id));
        if count < 200 {
            break;
        }
        offset += count;
    }
    for id in standalone {
        if bundled.contains(&id) {
            continue;
        }
        if let Some(path) = ctx.git.skill_path(&id) {
            destinations.push((path, "<standalone>".into(), id));
        }
    }
    Ok(destinations)
}

fn reserved_archive_path(path: &Path) -> bool {
    let mut components = path.components().filter_map(|component| match component {
        std::path::Component::Normal(part) => Some(part.to_string_lossy().to_ascii_lowercase()),
        _ => None,
    });
    match components.next().as_deref() {
        None | Some(".git" | "bundles" | "builds" | "tombstones") => true,
        Some("skills") => match components.next().as_deref() {
            None | Some("by-source") => true,
            Some("by-id") => components.next().is_none(),
            _ => false,
        },
        _ => false,
    }
}

fn validate_bundle_destinations(
    ctx: &AppContext,
    registry: &BundleRegistry,
    candidate: &UpdateCandidate,
    installed: Option<&InstalledBundle>,
    selected: &[String],
    owners: &mut HashMap<String, String>,
    destinations: &mut Vec<(PathBuf, String, String)>,
) -> Result<()> {
    let bundle_id = &candidate.package.manifest.bundle.id;
    validate_candidate_skills(&candidate.package, selected)?;
    for skill in &candidate.package.manifest.skills {
        if !selected.is_empty() && !selected.contains(&skill.name) {
            continue;
        }
        if let Some(owner) = owners.insert(skill.name.clone(), bundle_id.clone()) {
            return Err(MsError::ValidationFailed(format!(
                "skill {} is supplied by both bundles {owner} and {bundle_id}",
                skill.name
            )));
        }
        if let Some(owner) = registry
            .list()
            .find(|bundle| bundle.id != *bundle_id && bundle.skills.contains(&skill.name))
        {
            return Err(MsError::ValidationFailed(format!(
                "skill {} already belongs to bundle {}; bundle {bundle_id} cannot replace it",
                skill.name, owner.id
            )));
        }
        let owned = installed.is_some_and(|bundle| bundle.skills.contains(&skill.name));
        if !owned && (ctx.db.get_skill(&skill.name)?.is_some() || ctx.git.skill_exists(&skill.name))
        {
            return Err(MsError::ValidationFailed(format!(
                "skill {} already exists outside bundle {bundle_id}; refusing to overwrite it",
                skill.name
            )));
        }
        if !skill.path.as_os_str().is_empty() && reserved_archive_path(&skill.path) {
            return Err(MsError::ValidationFailed(format!(
                "bundle {bundle_id} targets a reserved archive directory: {}",
                skill.path.display()
            )));
        }
        let target = resolve_bundle_target(ctx.git.root(), &skill.path, &skill.name)?;
        crate::security::path_policy::deny_symlink_escape(&target, ctx.git.root())?;
        let canonical = ctx.git.skill_path(&skill.name).ok_or_else(|| {
            MsError::ValidationFailed(format!("invalid skill id: {}", skill.name))
        })?;
        let previous = installed
            .map(|bundle| registered_bundle_target(ctx.git.root(), bundle, &skill.name))
            .transpose()?;
        if target.exists()
            && !(owned && (target == canonical || previous.as_ref() == Some(&target)))
        {
            return Err(MsError::ValidationFailed(format!(
                "bundle {bundle_id} would overwrite an unowned directory: {}",
                target.display()
            )));
        }
        let deployed = deployment_target(ctx.git.root(), installed, skill)?;
        check_owned_path(ctx.git.root(), &deployed)?;
        let relative = deployed.strip_prefix(ctx.git.root()).map_err(|_| {
            MsError::ValidationFailed(format!("invalid deployment path: {}", deployed.display()))
        })?;
        if reserved_archive_path(relative) {
            return Err(MsError::ValidationFailed(format!(
                "bundle {bundle_id} targets a reserved archive directory: {}",
                relative.display()
            )));
        }
        for path in [target, canonical, deployed] {
            for (other, other_bundle, other_skill) in destinations.iter() {
                if other_bundle == bundle_id && other_skill == &skill.name && path == *other {
                    continue;
                }
                if path.starts_with(other) || other.starts_with(&path) {
                    return Err(MsError::ValidationFailed(format!(
                        "bundle destinations overlap: {bundle_id}/{} and {other_bundle}/{other_skill}",
                        skill.name
                    )));
                }
            }
            destinations.push((path, bundle_id.clone(), skill.name.clone()));
        }
    }
    Ok(())
}

fn print_dependency_report(reports: &[DependencyReport]) {
    if !reports.is_empty() {
        println!("Dependencies:");
        for report in reports {
            println!(
                "  - {} {}: {}{}",
                report.bundle_id,
                report.version.as_deref().unwrap_or(""),
                report.action,
                report
                    .reason
                    .as_ref()
                    .map(|reason| format!(" ({reason})"))
                    .unwrap_or_default()
            );
        }
    }
}

struct BundleSkillOverlay<'a> {
    incoming: HashMap<String, crate::core::SkillSpec>,
    invalid: HashMap<String, String>,
    db: &'a crate::storage::Database,
    committed: crate::core::resolution::DbSkillRepository<'a>,
}

impl crate::core::resolution::SkillRepository for BundleSkillOverlay<'_> {
    fn get(&self, id: &str) -> Result<Option<crate::core::SkillSpec>> {
        if let Some(error) = self.invalid.get(id) {
            return Err(MsError::ValidationFailed(format!(
                "cannot read bundle skill '{id}': {error}"
            )));
        }
        if let Some(spec) = self.incoming.get(id) {
            return Ok(Some(spec.clone()));
        }
        let Some(reference) =
            crate::core::resolution::SkillRepository::resolve_reference(&self.committed, id)?
        else {
            return Ok(None);
        };
        if let Some(error) = self.invalid.get(&reference.canonical_id) {
            return Err(MsError::ValidationFailed(format!(
                "cannot read bundle skill '{}': {error}",
                reference.canonical_id
            )));
        }
        Ok(Some(
            self.incoming
                .get(&reference.canonical_id)
                .cloned()
                .unwrap_or(reference.spec),
        ))
    }

    fn resolve_reference(
        &self,
        reference: &str,
    ) -> Result<Option<crate::core::resolution::RepositorySkillReference>> {
        use crate::core::resolution::{RepositorySkillReference, resolve_skill_reference};

        // Publishing an incoming copy does not reactivate a retired ID. Follow
        // its existing replacement for runtime and composition references,
        // then read the replacement's incoming spec when it is being updated.
        // Raw get() still exposes each package member for artifact validation.
        if self
            .db
            .get_skill(reference)?
            .is_some_and(|record| record.is_deprecated)
        {
            let Some(resolved) = resolve_skill_reference(self.db, reference)? else {
                return Ok(None);
            };
            let canonical_id = resolved.skill.id;
            let Some(spec) = self.get(&canonical_id)? else {
                return Ok(None);
            };
            return Ok(Some(RepositorySkillReference {
                canonical_id,
                spec,
                chain: resolved.chain,
                warnings: resolved.warnings,
            }));
        }

        Ok(self.get(reference)?.map(|spec| {
            let canonical_id = spec.metadata.id.clone();
            let mut chain = vec![reference.to_string()];
            if reference != canonical_id {
                chain.push(canonical_id.clone());
            }
            RepositorySkillReference {
                canonical_id,
                spec,
                chain,
                warnings: Vec::new(),
            }
        }))
    }
}

fn bundle_skill_spec(
    package: &BundlePackage,
    skill: &BundledSkill,
) -> Result<crate::core::SkillSpec> {
    let (entries, _) = bundle_skill_entries(package, skill)?;
    let markdown = bundle_entry_text(&entries, "SKILL.md")?.ok_or_else(|| {
        MsError::ValidationFailed(format!("bundle skill {} has no SKILL.md", skill.name))
    })?;
    let (spec, _) = crate::core::validation::parse_skill_package(
        &skill.path.join("SKILL.md"),
        markdown,
        bundle_entry_text(&entries, "skill.spec.json")?,
        bundle_entry_text(&entries, "evidence.json")?,
    )?;
    Ok(spec)
}

/// Selecting a skill selects its in-bundle prerequisites too. Preserve the
/// all-skills sentinel and retained upstream removals, while keeping unrelated
/// members out of selective installs and subsequent updates.
#[cfg(test)]
fn expand_bundle_skill_selection(
    ctx: &AppContext,
    root: &UpdateCandidate,
    dependencies: &DependencyPlan,
    selected: &[String],
) -> Result<Vec<String>> {
    let mut packages = vec![&root.package];
    packages.extend(
        dependencies
            .pending
            .iter()
            .map(|entry| &entry.candidate.package),
    );
    let initial = if selected.is_empty() {
        root.package
            .manifest
            .skills
            .iter()
            .map(|skill| skill.name.clone())
            .collect()
    } else {
        selected.to_vec()
    };
    let closure = expand_bundle_package_selection(ctx, &packages, &initial, &HashSet::new())?;
    if selected.is_empty() {
        Ok(Vec::new())
    } else {
        Ok(closure
            .into_iter()
            .filter(|id| {
                selected.contains(id)
                    || root
                        .package
                        .manifest
                        .skills
                        .iter()
                        .any(|skill| skill.name == *id)
            })
            .collect())
    }
}

fn bundle_selection_repository<'a>(
    ctx: &'a AppContext,
    packages: &[&BundlePackage],
    preserve_committed: &HashSet<String>,
    selected_incoming: Option<&BTreeSet<String>>,
) -> Result<(BundleSkillOverlay<'a>, BTreeSet<String>)> {
    let mut repository = BundleSkillOverlay {
        incoming: HashMap::new(),
        invalid: HashMap::new(),
        db: &ctx.db,
        committed: crate::core::resolution::DbSkillRepository::with_archive(&ctx.db, &ctx.git),
    };
    let mut package_ids = BTreeSet::new();
    for package in packages {
        for skill in &package.manifest.skills {
            if !package_ids.insert(skill.name.clone()) {
                return Err(MsError::ValidationFailed(format!(
                    "multiple candidate bundles provide skill {}",
                    skill.name
                )));
            }
            // Only members actually published may replace installed content.
            // Other archive members cannot satisfy a publication's task kits.
            if preserve_committed.contains(&skill.name)
                || selected_incoming.is_some_and(|selected| !selected.contains(&skill.name))
            {
                continue;
            }
            match bundle_skill_spec(package, skill) {
                Ok(spec) => {
                    repository.incoming.insert(skill.name.clone(), spec);
                }
                Err(error) => {
                    repository
                        .invalid
                        .insert(skill.name.clone(), error.to_string());
                }
            }
        }
    }
    Ok((repository, package_ids))
}

fn expand_bundle_meta_selection(
    ctx: &AppContext,
    packages: &[&BundlePackage],
    meta_skills: &[BundledMetaSkill],
    preserve_committed: &HashSet<String>,
) -> Result<BTreeSet<String>> {
    bundle_meta_source_selection(ctx, packages, meta_skills, preserve_committed, None)
}

fn validate_bundle_meta_selection(
    ctx: &AppContext,
    packages: &[&BundlePackage],
    selected: &BTreeSet<String>,
    meta_skills: &[BundledMetaSkill],
) -> Result<()> {
    let required =
        bundle_meta_source_selection(ctx, packages, meta_skills, &HashSet::new(), Some(selected))?;
    for id in required {
        if !selected.contains(&id) && ctx.db.get_skill(&id)?.is_none() {
            return Err(MsError::ValidationFailed(format!(
                "task-kit publication omits required source '{id}'"
            )));
        }
    }
    Ok(())
}

fn bundle_meta_source_selection(
    ctx: &AppContext,
    packages: &[&BundlePackage],
    meta_skills: &[BundledMetaSkill],
    preserve_committed: &HashSet<String>,
    selected_incoming: Option<&BTreeSet<String>>,
) -> Result<BTreeSet<String>> {
    use crate::core::overlay::{OverlayContext, apply_overlays_from_dir_with_warnings};
    use crate::core::resolution::{SkillRepository, resolve_full};
    use crate::core::slicing::SkillSlicer;
    use crate::meta_skills::MetaSkillManager;

    let mut selected = BTreeSet::new();
    if meta_skills.is_empty() {
        return Ok(selected);
    }
    let (repository, _) =
        bundle_selection_repository(ctx, packages, preserve_committed, selected_incoming)?;
    for bundled in meta_skills {
        let mut meta = bundled.parse()?;
        canonicalize_bundle_meta_references(&mut meta, &repository)?;
        let mut roots = BTreeSet::new();
        // Transport validates every authored branch, including optional or
        // currently inactive references that may activate on another machine.
        for slice in &meta.slices {
            let source = repository
                .resolve_reference(&slice.skill_id)?
                .ok_or_else(|| MsError::SkillNotFound(slice.skill_id.clone()))?;
            if ctx
                .db
                .get_skill(&source.canonical_id)?
                .is_some_and(|record| record.is_deprecated)
            {
                return Err(MsError::ValidationFailed(format!(
                    "task kit '{}' references retired source '{}' without an active replacement",
                    meta.id, source.canonical_id
                )));
            }
            let mut spec = resolve_full(&source.spec, &repository)?.spec;
            apply_overlays_from_dir_with_warnings(
                &mut spec,
                &ctx.ms_root,
                &OverlayContext::from_env(),
            );
            crate::core::validation::validate_conditional_blocks(&spec)?;
            MetaSkillManager::validate_source_pin(&spec, &meta.pin_strategy)?;
            let available: HashSet<_> = SkillSlicer::slice(&spec)
                .slices
                .into_iter()
                .map(|slice| slice.id)
                .collect();
            for slice_id in &slice.slice_ids {
                if !available.contains(slice_id) {
                    return Err(MsError::ValidationFailed(format!(
                        "task kit '{}' references missing slice '{}' in source '{}'",
                        meta.id, slice_id, source.canonical_id
                    )));
                }
            }
            roots.insert(source.canonical_id);
        }
        selected.extend(expand_bundle_package_selection_with_pins(
            ctx,
            packages,
            &roots.into_iter().collect::<Vec<_>>(),
            preserve_committed,
            Some(&meta.pin_strategy),
            selected_incoming,
        )?);
    }
    Ok(selected)
}

fn expand_bundle_package_selection(
    ctx: &AppContext,
    packages: &[&BundlePackage],
    selected: &[String],
    preserve_committed: &HashSet<String>,
) -> Result<BTreeSet<String>> {
    expand_bundle_package_selection_with_pins(
        ctx,
        packages,
        selected,
        preserve_committed,
        None,
        None,
    )
}

fn expand_bundle_package_selection_with_pins(
    ctx: &AppContext,
    packages: &[&BundlePackage],
    selected: &[String],
    preserve_committed: &HashSet<String>,
    pin_strategy: Option<&crate::meta_skills::PinStrategy>,
    selected_incoming: Option<&BTreeSet<String>>,
) -> Result<BTreeSet<String>> {
    use crate::core::dependencies::DependencyGraph;
    use crate::core::requirements::is_environment_requirement;
    use crate::core::resolution::{SkillRepository, resolve_full};

    let (repository, package_ids) =
        bundle_selection_repository(ctx, packages, preserve_committed, selected_incoming)?;

    // Both installed skills and pending dependency bundles can satisfy a
    // capability. Retain failed candidates for exact-reference diagnostics,
    // without letting an unusable alternative veto a selective installation.
    let mut source_ids: BTreeSet<_> = package_ids
        .iter()
        .filter(|id| selected_incoming.is_none_or(|selected| selected.contains(*id)))
        .cloned()
        .collect();
    let mut deprecated = HashSet::new();
    let mut offset = 0;
    loop {
        let records = ctx.db.list_skills(200, offset)?;
        if records.is_empty() {
            break;
        }
        offset += records.len();
        deprecated.extend(
            records
                .iter()
                .filter(|record| record.is_deprecated)
                .map(|record| record.id.clone()),
        );
        source_ids.extend(records.into_iter().map(|record| record.id));
    }
    let mut metadata = BTreeMap::new();
    let mut composition = BTreeMap::new();
    let mut unavailable = BTreeMap::new();
    let mut effective_specs = BTreeMap::new();
    for id in source_ids {
        let source = match repository.get(&id) {
            Ok(Some(source)) => source,
            Ok(None) => {
                unavailable.insert(id.clone(), MsError::SkillNotFound(id).to_string());
                continue;
            }
            Err(error) => {
                unavailable.insert(id, error.to_string());
                continue;
            }
        };
        let canonical = source.metadata.id.clone();
        if metadata.contains_key(&canonical) {
            continue;
        }
        let resolved = resolve_full(&source, &repository).and_then(|mut resolved| {
            if pin_strategy.is_some() {
                crate::core::overlay::apply_overlays_from_dir_with_warnings(
                    &mut resolved.spec,
                    &ctx.ms_root,
                    &crate::core::overlay::OverlayContext::from_env(),
                );
                crate::core::validation::validate_conditional_blocks(&resolved.spec)?;
            }
            Ok(resolved)
        });
        match resolved {
            Ok(resolved) => {
                let sources: BTreeSet<_> = resolved
                    .inheritance_chain
                    .into_iter()
                    .chain(resolved.included_from)
                    .filter(|source_id| source_id != &canonical)
                    .collect();
                composition.insert(canonical.clone(), sources);
                metadata.insert(canonical.clone(), resolved.spec.metadata.clone());
                if pin_strategy.is_some() {
                    effective_specs.insert(canonical, resolved.spec);
                }
            }
            Err(error) => {
                unavailable.insert(canonical.clone(), error.to_string());
                metadata.insert(canonical, source.metadata);
            }
        }
    }

    let mut known: HashSet<_> = metadata.keys().chain(unavailable.keys()).cloned().collect();
    known.extend(
        metadata
            .values()
            .flat_map(|source| &source.provides)
            .map(|capability| capability.trim().to_string())
            .filter(|capability| !capability.is_empty()),
    );
    let mut graph = DependencyGraph::new();
    for (id, source) in &metadata {
        let mut provides: Vec<_> = source
            .provides
            .iter()
            // Retired sources remain readable for explicit inheritance and
            // includes, but cannot provide runtime capabilities. Updating their
            // package preserves the database's existing retirement status.
            .filter(|_| !deprecated.contains(id))
            .map(|capability| capability.trim().to_string())
            .filter(|capability| !capability.is_empty())
            .collect();
        provides.push(id.clone());
        provides.sort();
        provides.dedup();
        let requirements = (|| -> Result<Vec<String>> {
            if let Some(reason) = unavailable.get(id) {
                return Err(MsError::ValidationFailed(reason.clone()));
            }
            let mut requires = Vec::new();
            for requirement in &source.requires {
                let requirement = requirement.trim();
                if requirement.is_empty() || is_environment_requirement(requirement) {
                    continue;
                }
                // Exact IDs and aliases own their names. Keep capability
                // alternatives intact for the shared dependency planner.
                if let Some(reference) = repository.resolve_reference(requirement)? {
                    if deprecated.contains(&reference.canonical_id) {
                        return Err(MsError::ValidationFailed(format!(
                            "skill '{id}' requires deprecated reference '{requirement}' without an active replacement"
                        )));
                    }
                    requires.push(reference.canonical_id);
                } else if deprecated.contains(id)
                    && source
                        .provides
                        .iter()
                        .any(|capability| capability.trim() == requirement)
                {
                    // Preserve a composition source's locally satisfied inputs
                    // without advertising it to unrelated runtime dependents.
                    continue;
                } else if known.contains(requirement)
                    || crate::core::skill::resolve_tool(requirement).is_none()
                {
                    requires.push(requirement.to_string());
                }
            }
            Ok(requires)
        })();
        match requirements {
            Ok(requires) => graph.add_skill(id.clone(), requires, provides),
            Err(error) => {
                let reason = error.to_string();
                unavailable.insert(id.clone(), reason.clone());
                graph.add_unavailable_skill(id.clone(), provides, reason);
            }
        }
    }
    for (id, reason) in &unavailable {
        if graph.get_node(id).is_none() {
            graph.add_unavailable_skill(id.clone(), vec![id.clone()], reason.clone());
        }
    }
    graph.build_edges();

    // Composition sources must also be installable, including their own
    // prerequisites. They are not runtime edges: a parent's requirements may
    // legitimately refer back to a child that overrides the inherited metadata.
    // Exclude unusable compositions before choosing a capability provider, and
    // repeat because one exclusion can invalidate another composition's plan.
    loop {
        let required_sources: BTreeSet<_> = composition
            .iter()
            .filter(|(id, _)| !unavailable.contains_key(*id))
            .flat_map(|(_, sources)| sources.iter().cloned())
            .collect();
        let mut viable = HashSet::new();
        let mut failures = BTreeMap::new();
        for source in required_sources {
            if viable.contains(&source) {
                continue;
            }
            match bundle_dependency_plan(&graph, &source) {
                Ok(plan) => viable.extend(plan.ordered.into_iter().map(|entry| entry.skill_id)),
                Err(error) => {
                    failures.insert(source, error.to_string());
                }
            }
        }
        let rejected: Vec<_> = composition
            .iter()
            .filter(|(id, _)| !unavailable.contains_key(*id))
            .filter_map(|(id, sources)| {
                sources.iter().find_map(|source| {
                    failures.get(source).map(|reason| {
                        (
                            id.clone(),
                            format!("composition source '{source}' is unavailable: {reason}"),
                        )
                    })
                })
            })
            .collect();
        if rejected.is_empty() {
            break;
        }
        for (id, reason) in rejected {
            let provides = graph
                .get_node(&id)
                .expect("resolved source node")
                .provides
                .clone();
            graph.add_unavailable_skill(id.clone(), provides, reason.clone());
            unavailable.insert(id, reason);
        }
        graph.build_edges();
    }

    let mut result: BTreeSet<_> = selected.iter().cloned().collect();
    if let Some(strategy) = pin_strategy {
        // Pin eligibility participates in provider selection. Checking only
        // the chosen plan afterwards can reject a valid pinned alternative.
        let mut runtime_graph = graph.clone();
        for (id, spec) in &effective_specs {
            if unavailable.contains_key(id) {
                continue;
            }
            if let Err(error) =
                crate::meta_skills::MetaSkillManager::validate_source_pin(spec, strategy)
            {
                let provides = runtime_graph
                    .get_node(id)
                    .expect("resolved source node")
                    .provides
                    .clone();
                runtime_graph.add_unavailable_skill(id.clone(), provides, error.to_string());
            }
        }
        runtime_graph.build_edges();
        let mut runtime_sources = BTreeSet::new();
        for id in selected {
            let plan = bundle_dependency_plan(&runtime_graph, id)?;
            runtime_sources.extend(plan.ordered.into_iter().map(|entry| entry.skill_id));
        }
        result.extend(
            runtime_sources
                .iter()
                .filter(|id| package_ids.contains(*id))
                .cloned(),
        );

        // A snapshot describes the effective composed source. Its parents and
        // includes remain necessary transport artifacts, but do not need their
        // own runtime pins unless the kit actually loads them as prerequisites.
        let mut pending: BTreeSet<_> = runtime_sources
            .iter()
            .filter_map(|id| composition.get(id))
            .flatten()
            .cloned()
            .collect();
        let mut visited = HashSet::new();
        while let Some(id) = pending.pop_first() {
            if !visited.insert(id.clone()) {
                continue;
            }
            let plan = bundle_dependency_plan(&graph, &id)?;
            for source in plan.ordered.into_iter().map(|entry| entry.skill_id) {
                if package_ids.contains(&source) {
                    result.insert(source.clone());
                }
                if let Some(sources) = composition.get(&source) {
                    pending.extend(sources.iter().filter(|id| !visited.contains(*id)).cloned());
                }
            }
        }
        return Ok(result);
    }

    let mut pending: BTreeSet<_> = result
        .iter()
        .filter(|id| package_ids.contains(*id))
        .cloned()
        .collect();
    let mut visited = HashSet::new();
    while let Some(id) = pending.pop_first() {
        if !visited.insert(id.clone()) {
            continue;
        }
        let plan = bundle_dependency_plan(&graph, &id)?;
        let mut added: BTreeSet<_> = plan
            .ordered
            .into_iter()
            .map(|entry| entry.skill_id)
            .collect();
        if let Some(sources) = composition.get(&id) {
            added.extend(sources.iter().cloned());
        }
        pending.extend(added.iter().filter(|id| !visited.contains(*id)).cloned());
        result.extend(added.into_iter().filter(|id| package_ids.contains(id)));
    }
    Ok(result)
}

fn bundle_dependency_plan(
    graph: &crate::core::dependencies::DependencyGraph,
    id: &str,
) -> Result<crate::core::dependencies::ResolvedDependencyPlan> {
    use crate::core::dependencies::{DependencyLoadMode, DependencyResolver, DisclosureLevel};

    if graph.get_node(id).is_none() {
        return Err(MsError::SkillNotFound(format!(
            "bundle dependency source '{id}'"
        )));
    }
    let plan = DependencyResolver::new(graph).resolve(
        id,
        DisclosureLevel::Full,
        DependencyLoadMode::Full,
    )?;
    if let Some(missing) = plan.missing.first() {
        return Err(MsError::ValidationFailed(format!(
            "cannot select bundle skill '{}': missing required skill or capability '{}'. Install its provider or include it in the bundle; use bin:, tool: or env: for environment requirements",
            missing.required_by, missing.capability
        )));
    }
    if let Some(cycle) = plan.cycles.first() {
        return Err(MsError::ValidationFailed(format!(
            "cannot select bundle skill '{id}': dependency cycle: {}",
            cycle.join(" -> ")
        )));
    }
    Ok(plan)
}

/// Resolve the prospective graph, including existing dependents, before sealing
/// a release. Missing parents and broken include targets must never become a
/// durable publication that every subsequent command is unable to finish.
fn preflight_bundle_resolution(
    ctx: &AppContext,
    candidates: &[(&BundlePackage, &[String])],
) -> Result<()> {
    use crate::core::resolution::{DbSkillRepository, SkillRepository, resolve_full};

    let mut overlay = BundleSkillOverlay {
        incoming: HashMap::new(),
        invalid: HashMap::new(),
        db: &ctx.db,
        committed: DbSkillRepository::with_archive(&ctx.db, &ctx.git),
    };
    for (package, selected) in candidates {
        for skill in &package.manifest.skills {
            if !selected.is_empty() && !selected.contains(&skill.name) {
                continue;
            }
            let spec = bundle_skill_spec(package, skill)?;
            if overlay.incoming.insert(skill.name.clone(), spec).is_some() {
                return Err(MsError::ValidationFailed(format!(
                    "multiple candidate bundles provide skill {}",
                    skill.name
                )));
            }
        }
    }
    let mut affected: HashSet<String> = overlay.incoming.keys().cloned().collect();
    let mut references = Vec::new();
    let mut offset = 0;
    loop {
        let records = ctx.db.list_skills(200, offset)?;
        if records.is_empty() {
            break;
        }
        offset += records.len();
        for record in records {
            if overlay.incoming.contains_key(&record.id) {
                continue;
            }
            let spec = crate::core::spec_lens::parse_markdown(&record.body)?;
            let dependencies: Vec<_> = spec
                .extends
                .iter()
                .chain(spec.includes.iter().map(|include| &include.skill))
                .cloned()
                .collect();
            references.push((record.id, dependencies));
        }
    }
    loop {
        let before = affected.len();
        for (id, dependencies) in &references {
            if dependencies
                .iter()
                .any(|dependency| affected.contains(dependency))
            {
                affected.insert(id.clone());
            }
        }
        if affected.len() == before {
            break;
        }
    }
    let mut affected: Vec<_> = affected.into_iter().collect();
    affected.sort();
    for id in affected {
        let spec = overlay
            .get(&id)?
            .ok_or_else(|| MsError::SkillNotFound(id.clone()))?;
        resolve_full(&spec, &overlay).map_err(|error| {
            MsError::ValidationFailed(format!("bundle would leave skill {id} unresolved: {error}"))
        })?;
    }
    Ok(())
}

type BundleDirectoryFiles = (PathBuf, Vec<(PathBuf, Vec<u8>)>);

/// Call only after acquiring the global lock: contexts can predate another writer.
fn fresh_bundle_context(ctx: &AppContext) -> Result<AppContext> {
    let mut current = ctx.clone();
    current.db = std::sync::Arc::new(crate::storage::Database::open(ctx.ms_root.join("ms.db"))?);
    current.git = std::sync::Arc::new(crate::storage::GitArchive::open(
        ctx.ms_root.join("archive"),
    )?);
    Ok(current)
}

fn committed_bundle_revision(ctx: &AppContext, id: &str) -> Result<Option<String>> {
    ensure_safe_id(id)?;
    let repository = git2::Repository::open(ctx.git.root())?;
    let head = match repository.head() {
        Ok(head) => head,
        Err(error)
            if matches!(
                error.code(),
                git2::ErrorCode::NotFound | git2::ErrorCode::UnbornBranch
            ) =>
        {
            return Ok(None);
        }
        Err(error) => return Err(error.into()),
    };
    let tree = head.peel_to_tree()?;
    match tree.get_path(&Path::new("skills/by-id").join(id)) {
        Ok(entry) => Ok(Some(entry.id().to_string())),
        Err(error) if error.code() == git2::ErrorCode::NotFound => Ok(None),
        Err(error) => Err(error.into()),
    }
}

#[cfg(test)]
fn publish_bundle_directories(
    ctx: &AppContext,
    package: &BundlePackage,
    bundle: InstalledBundle,
    skill_ids: &[String],
    target_layer: Option<crate::core::SkillLayer>,
    directories: Vec<BundleDirectoryFiles>,
) -> Result<usize> {
    ctx.require_writable_search()?;
    if !skill_ids.is_empty() {
        preflight_bundle_resolution(ctx, &[(package, skill_ids)])?;
    }
    let (publication, blobs_written) =
        stage_bundle_publication(ctx, package, bundle, skill_ids, target_layer, directories)?;
    publication.seal()?;
    resume_publication(ctx, publication)?;
    Ok(blobs_written)
}

fn stage_bundle_publication(
    ctx: &AppContext,
    package: &BundlePackage,
    bundle: InstalledBundle,
    skill_ids: &[String],
    target_layer: Option<crate::core::SkillLayer>,
    directories: Vec<BundleDirectoryFiles>,
) -> Result<(BundlePublication, usize)> {
    let mut default_layer = target_layer.unwrap_or(crate::core::SkillLayer::Project);
    if target_layer.is_none() {
        // A same-version expansion may publish only new members. Inherit the
        // installed bundle's layer even when no updated ID has a record yet.
        for id in skill_ids.iter().chain(&bundle.skills) {
            if let Some(record) = ctx.db.get_skill(id)? {
                default_layer = parse_install_layer(&record.source_layer)?;
                break;
            }
        }
    }
    let mut layers = HashMap::new();
    let mut canonical_before = HashMap::new();
    for id in skill_ids {
        let layer = if let Some(layer) = target_layer {
            layer
        } else if let Some(record) = ctx.db.get_skill(id)? {
            parse_install_layer(&record.source_layer)?
        } else {
            default_layer
        };
        layers.insert(id.clone(), layer);
        canonical_before.insert(id.clone(), committed_bundle_revision(ctx, id)?);
    }
    let store = crate::bundler::BlobStore::open(ctx.git.root().join("bundles"))?;
    let blobs_written = package.write_missing_blobs(&store)?;
    let mut publication = BundlePublication::create(
        ctx.git.root(),
        package,
        bundle,
        skill_ids.to_vec(),
        layers,
        canonical_before,
    )?;
    for (target, entries) in directories {
        publication.stage_directory(ctx.git.root(), &target, |stage| {
            prepare_bundle_directory(&target, stage, &entries)
        })?;
    }
    Ok((publication, blobs_written))
}

/// All callers hold the global writer lock. Recovery uses the sealed payload,
/// so an interrupted deployment never downloads a different release.
pub(crate) fn recover_publications(ctx: &AppContext) -> Result<()> {
    let pending = crate::bundler::publication::pending(ctx.git.root())?;
    if pending.is_empty() {
        return Ok(());
    }
    ctx.require_writable_search()?;
    for publication in pending {
        resume_publication(ctx, publication)?;
    }
    Ok(())
}

fn canonical_generated_files_clean(ctx: &AppContext, id: &str) -> Result<bool> {
    let canonical = ctx
        .git
        .skill_path(id)
        .ok_or_else(|| MsError::ValidationFailed("invalid canonical bundle skill ID".into()))?;
    crate::bundler::publication::check_path(ctx.git.root(), &canonical)?;
    let tree = ctx.git.repo().head()?.peel_to_tree()?;
    for name in crate::bundler::publication::CANONICAL_FILES {
        let path = canonical.join(name);
        let metadata = match std::fs::symlink_metadata(&path) {
            Ok(metadata) => metadata,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(false),
            Err(error) => return Err(error.into()),
        };
        if !metadata.is_file() {
            return Ok(false);
        }
        let entry = tree.get_path(&Path::new("skills/by-id").join(id).join(name))?;
        let blob = ctx.git.repo().find_blob(entry.id())?;
        if std::fs::read(path)?.as_slice() != blob.content() {
            return Ok(false);
        }
    }
    Ok(true)
}

fn validate_canonical_publication(
    ctx: &AppContext,
    publication: &BundlePublication,
    package: &BundlePackage,
) -> Result<HashSet<PathBuf>> {
    let mut clean_canonical = HashSet::new();
    for id in &publication.skill_ids {
        let before = publication.canonical_before.get(id).ok_or_else(|| {
            MsError::ValidationFailed(format!("pending bundle has no original revision for {id}"))
        })?;
        let skill = package
            .manifest
            .skills
            .iter()
            .find(|skill| skill.name == *id)
            .ok_or_else(|| MsError::SkillNotFound(id.clone()))?;
        let (entries, _) = bundle_skill_entries(package, skill)?;
        let markdown = bundle_entry_text(&entries, "SKILL.md")?.ok_or_else(|| {
            MsError::ValidationFailed(format!("bundle skill {id} has no SKILL.md"))
        })?;
        let (spec, evidence) = crate::core::validation::parse_skill_package(
            &skill.path.join("SKILL.md"),
            markdown,
            bundle_entry_text(&entries, "skill.spec.json")?,
            bundle_entry_text(&entries, "evidence.json")?,
        )?;
        let evidence = evidence.unwrap_or_default();
        let assets = crate::core::assets::snapshot_packaged_entries(&entries)?;
        let desired_committed =
            ctx.git
                .skill_package_committed(&spec, Some(&evidence), Some(&assets))?;
        let canonical = ctx
            .git
            .skill_path(id)
            .ok_or_else(|| MsError::ValidationFailed("invalid canonical bundle skill ID".into()))?;
        let clean = desired_committed && canonical_generated_files_clean(ctx, id)?;
        if clean {
            clean_canonical.insert(canonical.clone());
        }
        let unchanged = committed_bundle_revision(ctx, id)? == *before;
        if unchanged && publication.phase != PublicationPhase::Indexed {
            let deployed = deployment_target(ctx.git.root(), Some(&publication.bundle), skill)?;
            // Custom-layout bundles also write a separate canonical package.
            // Do not overwrite edits made there while recovery was pending.
            if deployed != canonical
                && !publication.original_canonical_matches(ctx.git.root(), id)?
                && !clean
            {
                return Err(MsError::ValidationFailed(format!(
                    "canonical worktree {id} changed after bundle publication began; preserved the files"
                )));
            }
            continue;
        }
        // A crash after the 2PC commit but before our phase is normal. Every
        // other committed replacement or subsequent worktree edit takes priority.
        if publication.phase != PublicationPhase::Prepared && clean {
            continue;
        }
        return Err(MsError::ValidationFailed(format!(
            "canonical skill {id} changed after bundle publication began; recovery preserved the newer version"
        )));
    }
    Ok(clean_canonical)
}

/// A published kit has one bundle owner. Local authored definitions remain
/// independent overrides, but two releases may not silently replace each other.
fn validate_bundle_meta_ownership(ctx: &AppContext, incoming: &[&InstalledBundle]) -> Result<()> {
    let registry = BundleRegistry::load(ctx.git.root())?;
    let replacing: HashSet<_> = incoming.iter().map(|bundle| bundle.id.as_str()).collect();
    let mut owners = BTreeMap::<String, BTreeSet<String>>::new();
    for bundle in registry
        .list()
        .filter(|bundle| !replacing.contains(bundle.id.as_str()))
    {
        for meta in &bundle.meta_skills {
            owners
                .entry(meta.id.clone())
                .or_default()
                .insert(bundle.id.clone());
        }
    }
    for bundle in incoming {
        let mut names = HashSet::new();
        for meta in &bundle.meta_skills {
            meta.parse()?;
            if !names.insert(&meta.id) {
                return Err(MsError::ValidationFailed(format!(
                    "bundle '{}' selects task kit '{}' more than once",
                    bundle.id, meta.id
                )));
            }
            let other = owners.entry(meta.id.clone()).or_default();
            if !other.is_empty() {
                return Err(MsError::ValidationFailed(format!(
                    "task kit '{}' is already owned by bundle {}; bundle '{}' cannot replace it",
                    meta.id,
                    other.iter().cloned().collect::<Vec<_>>().join(", "),
                    bundle.id
                )));
            }
            other.insert(bundle.id.clone());
        }
    }
    Ok(())
}

/// Validate the complete visible registry against the proposed source set,
/// including kits owned by bundles that are not being updated in this group.
fn validate_bundle_meta_publication(
    ctx: &AppContext,
    packages: &[&BundlePackage],
    selected: &BTreeSet<String>,
    incoming: &[&InstalledBundle],
) -> Result<()> {
    validate_bundle_meta_ownership(ctx, incoming)?;
    let registry = BundleRegistry::load(ctx.git.root())?;
    let replacing: HashSet<_> = incoming.iter().map(|bundle| bundle.id.as_str()).collect();
    let mut meta_skills: Vec<_> = registry
        .list()
        .filter(|bundle| !replacing.contains(bundle.id.as_str()))
        .flat_map(|bundle| bundle.meta_skills.iter().cloned())
        .collect();
    meta_skills.extend(
        incoming
            .iter()
            .flat_map(|bundle| bundle.meta_skills.iter().cloned()),
    );
    validate_bundle_meta_selection(ctx, packages, selected, &meta_skills)
}

fn resume_publication(ctx: &AppContext, mut publication: BundlePublication) -> Result<()> {
    let id = publication.bundle.id.clone();
    let recovery_directory = publication.recovery_directory().to_path_buf();
    let completed_directory = ctx
        .git
        .root()
        .join("bundles/backups")
        .join(hash_bytes(id.as_bytes()).replace(':', "-"))
        .join(recovery_directory.file_name().unwrap_or_default());
    let result = (|| {
        let packages = publication
            .members()
            .map(BundlePublication::package)
            .collect::<Result<Vec<_>>>()?;
        crate::storage::TxManager::new(ctx.db.clone(), ctx.git.clone(), ctx.ms_root.clone())?
            .recover()?;
        let candidates = publication
            .members()
            .zip(&packages)
            .filter(|(member, _)| !member.skill_ids.is_empty())
            .map(|(member, package)| (package, member.skill_ids.as_slice()))
            .collect::<Vec<_>>();
        preflight_bundle_resolution(ctx, &candidates)?;
        let owners: Vec<_> = publication.members().map(|member| &member.bundle).collect();
        let selected: BTreeSet<_> = publication
            .members()
            .flat_map(|member| member.skill_ids.iter().cloned())
            .collect();
        let all_packages = packages.iter().collect::<Vec<_>>();
        validate_bundle_meta_publication(ctx, &all_packages, &selected, &owners)?;
        // Validate every saved member before moving the first directory. A
        // changed worktree or corrupted payload cannot half-apply the group.
        for (member, package) in publication.members().zip(&packages) {
            for meta in &member.bundle.meta_skills {
                if !package.manifest.meta_skills.iter().any(|declared| {
                    declared.id == meta.id && declared.definition == meta.definition
                }) {
                    return Err(MsError::ValidationFailed(format!(
                        "pending bundle '{}' has a task-kit definition absent from its verified package: '{}'",
                        member.bundle.id, meta.id
                    )));
                }
            }
            validate_selected_skills(package, &member.skill_ids)?;
            if !member.skill_ids.is_empty() {
                validate_candidate_skills(package, &member.skill_ids)?;
            }
            if member
                .skill_ids
                .iter()
                .any(|id| !member.layers.contains_key(id))
            {
                return Err(MsError::ValidationFailed(
                    "pending bundle has incomplete layer assignments".into(),
                ));
            }
            member.validate_registry(ctx.git.root())?;
            let clean = validate_canonical_publication(ctx, member, package)?;
            if member.phase == PublicationPhase::Prepared {
                member.validate_prepared(ctx.git.root())?;
            } else {
                member.validate_deployed(ctx.git.root(), |path| Ok(clean.contains(path)))?;
            }
        }
        if publication.phase == PublicationPhase::Prepared {
            publication.deploy(ctx.git.root())?;
        }
        for index in 0..publication.companions.len() {
            if publication.companions[index].phase == PublicationPhase::Prepared {
                publication.companions[index].deploy(ctx.git.root())?;
                publication.seal()?;
            }
        }
        if publication
            .members()
            .any(|member| member.phase != PublicationPhase::Indexed)
        {
            let inputs = publication
                .members()
                .zip(&packages)
                .map(|(member, package)| BundleSkillPublication {
                    package,
                    skill_ids: &member.skill_ids,
                    layers: &member.layers,
                    installed: &member.bundle,
                })
                .collect::<Vec<_>>();
            persist_bundle_skill_set(ctx, &inputs)?;
            for member in &mut publication.companions {
                member.phase = PublicationPhase::Indexed;
            }
            publication.set_phase(PublicationPhase::Indexed)?;
        }
        // A crash between registry entries keeps the group journal pending;
        // reopening completes the exact recorded set before serving readers.
        let mut registry = BundleRegistry::open(ctx.git.root())?;
        for member in publication.members() {
            registry.register(member.bundle.clone())?;
        }
        publication.finish(ctx.git.root())
    })();
    result.map_err(|error| MsError::TransactionFailed(format!(
        "bundle {id} publication could not finish cleanly: {error}; recovery state: {}; original directories: {}; completed backup: {}. Preserve these files, resolve the reported conflict and retry an ms command to resume the saved release",
        recovery_directory.join("publication.json").display(),
        recovery_directory.join("previous").display(),
        completed_directory.display()
    )))
}

/// Build the whole replacement off to the side. Files retired by upstream are
/// excluded; local-only files are retained. Every original remains in the
/// directory backup once publication starts.
fn prepare_bundle_directory(
    target: &Path,
    stage: &Path,
    entries: &[(PathBuf, Vec<u8>)],
) -> Result<()> {
    std::fs::create_dir(stage)?;
    let baseline = load_bundle_meta(target)?.unwrap_or_default();
    let incoming: HashSet<_> = entries.iter().map(|(path, _)| path.as_path()).collect();
    let generated = [
        ".bundle_meta.json",
        "skill.spec.json",
        "spec.lens.json",
        "metadata.yaml",
        "evidence.json",
        "assets.json",
        "slices.json",
    ];
    let mut directory_modes = Vec::new();
    if target.try_exists()? {
        for entry in walkdir::WalkDir::new(target).follow_links(false) {
            let entry = entry
                .map_err(|error| MsError::Config(format!("stage bundle directory: {error}")))?;
            let relative = entry
                .path()
                .strip_prefix(target)
                .map_err(|error| MsError::Config(error.to_string()))?;
            if relative.as_os_str().is_empty() {
                directory_modes.push((
                    stage.to_path_buf(),
                    std::fs::metadata(entry.path())?.permissions(),
                ));
                continue;
            }
            if baseline.contains_key(relative)
                || incoming.contains(relative)
                || generated.iter().any(|name| relative == Path::new(name))
            {
                continue;
            }
            if entry.file_type().is_dir() {
                // Empty upstream directories need not survive a file replacement.
                if !incoming.iter().any(|path| relative.starts_with(path)) {
                    let path = stage.join(relative);
                    std::fs::create_dir_all(&path)?;
                    directory_modes.push((path, std::fs::metadata(entry.path())?.permissions()));
                }
                continue;
            }
            if incoming
                .iter()
                .any(|path| relative.starts_with(path) || path.starts_with(relative))
            {
                return Err(MsError::ValidationFailed(format!(
                    "incoming bundle path overlaps local-only file {}",
                    target.join(relative).display()
                )));
            }
            let destination = stage.join(relative);
            if let Some(parent) = destination.parent() {
                std::fs::create_dir_all(parent)?;
            }
            if entry.file_type().is_file() {
                std::fs::copy(entry.path(), &destination)?;
            } else if entry.file_type().is_symlink() {
                copy_bundle_symlink(entry.path(), &destination)?;
            } else {
                return Err(MsError::ValidationFailed(format!(
                    "unsupported local bundle entry {}",
                    entry.path().display()
                )));
            }
        }
    }
    write_bundle_files(stage, entries)?;
    if bundle_entry_text(entries, "assets.json")?.is_some() {
        crate::core::assets::restore_packaged_permissions(stage)?;
    }
    let hashes = entries
        .iter()
        .map(|(path, bytes)| (path.clone(), hash_bytes(bytes)))
        .collect();
    write_bundle_meta(stage, &hashes)?;
    for (path, mode) in directory_modes.into_iter().rev() {
        std::fs::set_permissions(path, mode)?;
    }
    Ok(())
}

fn copy_bundle_symlink(source: &Path, destination: &Path) -> Result<()> {
    let target = std::fs::read_link(source)?;
    #[cfg(unix)]
    std::os::unix::fs::symlink(target, destination)?;
    #[cfg(windows)]
    if source.is_dir() {
        std::os::windows::fs::symlink_dir(target, destination)?;
    } else {
        std::os::windows::fs::symlink_file(target, destination)?;
    }
    #[cfg(not(any(unix, windows)))]
    return Err(MsError::ValidationFailed(format!(
        "cannot preserve local symbolic link {}",
        source.display()
    )));
    Ok(())
}

/// Import the validated incoming bytes, preserving canonical block IDs, evidence,
/// companion bytes, and existing layer assignments across bundle updates.
#[cfg(test)]
fn persist_bundle_skills(
    ctx: &AppContext,
    package: &BundlePackage,
    skill_ids: &[String],
    layers: &HashMap<String, crate::core::SkillLayer>,
    installed: &InstalledBundle,
) -> Result<()> {
    persist_bundle_skill_set(
        ctx,
        &[BundleSkillPublication {
            package,
            skill_ids,
            layers,
            installed,
        }],
    )
}

struct BundleSkillPublication<'a> {
    package: &'a BundlePackage,
    skill_ids: &'a [String],
    layers: &'a HashMap<String, crate::core::SkillLayer>,
    installed: &'a InstalledBundle,
}

fn persist_bundle_skill_set(ctx: &AppContext, inputs: &[BundleSkillPublication<'_>]) -> Result<()> {
    if inputs.iter().all(|input| input.skill_ids.is_empty()) {
        return Ok(());
    }
    let tx_mgr =
        crate::storage::TxManager::new(ctx.db.clone(), ctx.git.clone(), ctx.ms_root.clone())?;
    tx_mgr.recover()?;
    let mut packages = Vec::new();
    let mut baselines = Vec::new();
    let mut published_ids = Vec::new();
    for input in inputs {
        let BundleSkillPublication {
            package,
            skill_ids,
            layers,
            installed,
        } = input;
        published_ids.extend(skill_ids.iter().cloned());
        for skill_id in *skill_ids {
            let bundled = package
                .manifest
                .skills
                .iter()
                .find(|skill| skill.name == *skill_id)
                .ok_or_else(|| {
                    MsError::ValidationFailed(format!(
                        "installed skill {skill_id} is absent from bundle manifest"
                    ))
                })?;
            let (incoming, hashes) = bundle_skill_entries(package, bundled)?;
            let target = deployment_target(ctx.git.root(), Some(installed), bundled)?;
            let markdown = bundle_entry_text(&incoming, "SKILL.md")?.ok_or_else(|| {
                MsError::ValidationFailed(format!("bundle skill {skill_id} has no SKILL.md"))
            })?;
            // An omitted sidecar in a replacement must not inherit a stale file
            // from a previous install, nor observe an unrelated recovered write.
            let (spec, evidence) = crate::core::validation::parse_skill_package(
                &bundled.path.join("SKILL.md"),
                markdown,
                bundle_entry_text(&incoming, "skill.spec.json")?,
                bundle_entry_text(&incoming, "evidence.json")?,
            )?;
            if spec.metadata.id != *skill_id {
                return Err(MsError::ValidationFailed(format!(
                    "bundle entry {skill_id} declares a different canonical id: {}",
                    spec.metadata.id
                )));
            }
            let assets = crate::core::assets::snapshot_packaged_entries(&incoming)?;
            let layer = *layers.get(skill_id).ok_or_else(|| {
                MsError::ValidationFailed(format!("pending bundle has no layer for {skill_id}"))
            })?;
            baselines.push((target, hashes));
            packages.push((spec, layer, evidence.unwrap_or_default(), assets));
        }
    }
    let entries: Vec<_> = packages
        .iter()
        .map(|(spec, layer, evidence, assets)| (spec, *layer, Some(evidence), Some(assets)))
        .collect();
    tx_mgr.write_skill_packages(&entries)?;
    for ((target, mut hashes), (spec, _, _, _)) in baselines.into_iter().zip(&packages) {
        if ctx.git.skill_path(&spec.metadata.id).as_ref() == Some(&target) {
            for sidecar in [
                "metadata.yaml",
                "skill.spec.json",
                "SKILL.md",
                "spec.lens.json",
                "evidence.json",
                "assets.json",
                "slices.json",
            ] {
                hashes.entry(PathBuf::from(sidecar)).or_default();
            }
            for (path, hash) in &mut hashes {
                *hash = crate::bundler::local_safety::hash_file(&target.join(path))?;
            }
        }
        write_bundle_meta(&target, &hashes)?;
    }
    super::index::refresh_published_skill(ctx, &published_ids)
}

/// Older directory bundles recorded only IDs. Recover their conventional
/// package directory only when it carries an installation baseline.
fn registered_bundle_target(root: &Path, bundle: &InstalledBundle, id: &str) -> Result<PathBuf> {
    ensure_safe_id(id)?;
    if let Some(relative) = bundle.skill_paths.get(id) {
        return resolve_bundle_target(root, relative, id);
    }
    let legacy = root.join(id);
    if legacy.join(".bundle_meta.json").is_file() {
        return Ok(legacy);
    }
    Ok(root.join("skills/by-id").join(id))
}

/// A manifest path selects a destination on first install. Existing consumers
/// and local edits continue to use that installation when upstream reorganizes.
fn deployment_target(
    root: &Path,
    installed: Option<&InstalledBundle>,
    skill: &BundledSkill,
) -> Result<PathBuf> {
    if let Some(bundle) = installed.filter(|bundle| bundle.skills.contains(&skill.name)) {
        return registered_bundle_target(root, bundle, &skill.name);
    }
    resolve_bundle_target(root, &skill.path, &skill.name)
}

/// Registry ownership is path-specific. Even a symlink within the archive
/// can point at a skill owned by a different bundle.
fn check_owned_path(root: &Path, path: &Path) -> Result<()> {
    let relative = path.strip_prefix(root).map_err(|_| {
        MsError::ValidationFailed(format!("bundle path outside archive: {}", path.display()))
    })?;
    ensure_relative(relative)?;
    let mut current = root.to_path_buf();
    for component in relative.components() {
        current.push(component.as_os_str());
        match std::fs::symlink_metadata(&current) {
            Ok(meta) if meta.is_symlink() => {
                return Err(MsError::ValidationFailed(format!(
                    "bundle path was replaced by a symlink: {}",
                    current.display()
                )));
            }
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => break,
            Err(err) => return Err(err.into()),
            Ok(_) => {}
        }
    }
    Ok(())
}

fn remove_bundle_skills(
    ctx: &AppContext,
    registry: &BundleRegistry,
    bundle: &InstalledBundle,
) -> Result<(Vec<String>, Option<PathBuf>)> {
    ctx.require_writable_search()?;
    let tx = crate::storage::TxManager::new(ctx.db.clone(), ctx.git.clone(), ctx.ms_root.clone())?;
    tx.recover()?;
    let root = ctx.git.root();
    let destinations = installed_bundle_destinations(ctx, registry)?;
    let mut skills = Vec::new();
    for id in &bundle.skills {
        ensure_safe_id(id)?;
        let canonical = root.join("skills/by-id").join(id);
        let target = registered_bundle_target(root, bundle, id)?;
        for path in [&canonical, &target] {
            check_owned_path(root, path)?;
            if destinations.iter().any(|(other, owner, skill)| {
                !(owner == &bundle.id && skill == id && other == path)
                    && (path.starts_with(other) || other.starts_with(path))
            }) {
                return Err(MsError::ValidationFailed(format!(
                    "bundle removal would affect another skill at {}",
                    path.display()
                )));
            }
        }
        let custom = if target != canonical && target.try_exists()? {
            let relative = target.strip_prefix(root).map_err(|_| {
                MsError::ValidationFailed(format!("invalid bundle path: {}", target.display()))
            })?;
            if reserved_archive_path(relative) || !target.join(".bundle_meta.json").is_file() {
                return Err(MsError::ValidationFailed(format!(
                    "cannot confirm bundle ownership of {}",
                    target.display()
                )));
            }
            Some(target)
        } else {
            None
        };
        if canonical.try_exists()? {
            // The archive tombstone copies file contents. Reject links and
            // special files before it traverses the working tree.
            for entry in walkdir::WalkDir::new(&canonical).follow_links(false) {
                let entry = entry.map_err(|err| MsError::Config(format!("inspect {id}: {err}")))?;
                if !entry.file_type().is_dir() && !entry.file_type().is_file() {
                    return Err(MsError::ValidationFailed(format!(
                        "cannot back up non-regular archive entry: {}",
                        entry.path().display()
                    )));
                }
            }
        } else if ctx.git.skill_committed(id)? {
            return Err(MsError::ValidationFailed(format!(
                "restore the missing archive directory for {id} before removing this bundle"
            )));
        }
        skills.push((id, canonical, custom));
    }

    // Preserve locally edited and locally added files in their original tree.
    // Renaming on the archive filesystem also preserves modes and symlinks.
    let backup = if skills.iter().any(|(_, _, custom)| custom.is_some()) {
        let path = backup_root(ctx, &bundle.id);
        check_owned_path(root, &path)?;
        std::fs::create_dir_all(&path)?;
        Some(path)
    } else {
        None
    };
    let mut removed = Vec::new();
    for (id, canonical, custom) in skills {
        if canonical.try_exists()? {
            tx.delete_skill_unlocked(id)?;
        } else {
            ctx.db.delete_skill(id)?;
        }
        if let (Some(target), Some(backup)) = (custom, &backup) {
            std::fs::rename(target, backup.join(id))?;
        }
        // Also clear stale entries on retry after a partial removal.
        ctx.search.delete_skill(id)?;
        removed.push(id.clone());
    }
    if !removed.is_empty() {
        ctx.search.commit()?;
    }
    Ok((removed, backup))
}

fn run_remove(ctx: &AppContext, args: &BundleRemoveArgs) -> Result<()> {
    use std::io::Write;

    // Acquire lock to prevent concurrent modifications
    let _lock = GlobalLock::acquire(&ctx.ms_root)?;
    // Reopen after waiting: an earlier context may have observed stale stores.
    let current = fresh_bundle_context(ctx)?;
    let ctx = &current;
    recover_publications(ctx)?;

    let mut registry = BundleRegistry::open(ctx.git.root())?;

    // Check if bundle is in registry
    let installed = registry.get(&args.bundle_id).cloned();

    // Also check for legacy .msb file
    let bundles_dir = ctx.git.root().join("bundles");
    let legacy_name = format!("{}.msb", args.bundle_id);
    let legacy_path = Path::new(&legacy_name);
    let bundle_path = (legacy_path.file_name() == Some(legacy_path.as_os_str()))
        .then(|| bundles_dir.join(legacy_path));
    check_owned_path(ctx.git.root(), &bundles_dir)?;
    let bundle_path = bundle_path.filter(|path| path.is_file());

    if installed.is_none() && bundle_path.is_none() {
        return Err(MsError::NotFound(format!(
            "bundle '{}' is not installed",
            args.bundle_id
        )));
    }

    let mut required_by: Vec<_> = registry
        .list()
        .filter(|bundle| {
            bundle.id != args.bundle_id
                && bundle
                    .dependencies
                    .iter()
                    .any(|dependency| !dependency.optional && dependency.id == args.bundle_id)
        })
        .map(|bundle| bundle.id.clone())
        .collect();
    required_by.sort();
    if !required_by.is_empty() {
        return Err(MsError::ValidationFailed(format!(
            "cannot remove bundle {}: required by {}; remove those bundles first",
            args.bundle_id,
            required_by.join(", ")
        )));
    }

    if !args.force && ctx.output_format == OutputFormat::Human {
        eprintln!("About to remove bundle: {}", args.bundle_id);
        if let Some(ref inst) = installed {
            eprintln!("Version: {}", inst.version);
            eprintln!("Installed skills: {}", inst.skills.join(", "));
        }
        if args.remove_skills {
            eprintln!("Warning: --remove-skills will also delete installed skill files");
        }
        eprint!("Continue? [y/N] ");
        std::io::stderr().flush()?;
        let mut input = String::new();
        std::io::stdin().read_line(&mut input)?;
        if !input.trim().eq_ignore_ascii_case("y") {
            return Err(MsError::Config("Removal cancelled".into()));
        }
    }

    let (removed_skills, backup) = match (&installed, args.remove_skills) {
        (Some(bundle), true) => remove_bundle_skills(ctx, &registry, bundle)?,
        _ => (Vec::new(), None),
    };
    if let Some(path) = bundle_path {
        std::fs::remove_file(path)?;
    }
    registry.unregister(&args.bundle_id)?;

    let removed_meta_skills: Vec<_> = installed
        .as_ref()
        .map(|bundle| {
            bundle
                .meta_skills
                .iter()
                .map(|meta| meta.id.clone())
                .collect()
        })
        .unwrap_or_default();

    if ctx.output_format != OutputFormat::Human {
        return emit_json(&serde_json::json!({
            "removed": args.bundle_id,
            "skills_removed": removed_skills,
            "meta_skills_removed": removed_meta_skills,
            "package_backup": backup,
        }));
    }

    println!("Removed bundle: {}", args.bundle_id);
    if !removed_meta_skills.is_empty() {
        println!("Removed task kits: {}", removed_meta_skills.join(", "));
    }
    if let Some(backup) = backup {
        println!("Package files backed up to {}", backup.display());
    }
    if !removed_skills.is_empty() {
        println!("Removed skills:");
        for skill in &removed_skills {
            println!("  - {skill}");
        }
    }
    Ok(())
}

#[derive(Serialize)]
struct BundleUpdateItem {
    bundle_id: String,
    current_version: String,
    available_version: Option<String>,
    update_available: bool,
    applied: bool,
    source: String,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    dependencies: Vec<DependencyReport>,
    conflicts: Vec<BundleConflictSummary>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    retained_skills: Vec<String>,
    skipped_reason: Option<String>,
    error: Option<String>,
}

#[derive(Serialize)]
struct BundleUpdateSummary {
    status: String,
    updates: Vec<BundleUpdateItem>,
}

#[derive(Clone, Serialize)]
struct BundleConflictSummary {
    skill_id: String,
    modified: usize,
    deleted: usize,
    conflict: usize,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    modified_files: Vec<String>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    conflicting_files: Vec<String>,
}

fn run_update(ctx: &AppContext, args: &BundleUpdateArgs) -> Result<()> {
    // Acquire lock to prevent concurrent modifications
    let _lock = GlobalLock::acquire(&ctx.ms_root)?;
    // Reopen after waiting: an earlier context may have observed stale stores.
    let current = fresh_bundle_context(ctx)?;
    let ctx = &current;
    recover_publications(ctx)?;
    if !args.check && !args.dry_run && (args.all || args.bundle_id.is_some()) {
        ctx.require_writable_search()?;
        crate::storage::TxManager::new(ctx.db.clone(), ctx.git.clone(), ctx.ms_root.clone())?
            .recover()?;
    }

    if args.all && args.bundle_id.is_some() {
        return Err(MsError::ValidationFailed(
            "--all cannot be used with bundle_id".to_string(),
        ));
    }

    let registry = BundleRegistry::open(ctx.git.root())?;
    let mut targets: Vec<InstalledBundle> = if let Some(ref id) = args.bundle_id {
        vec![
            registry
                .get(id)
                .cloned()
                .ok_or_else(|| MsError::NotFound(format!("bundle '{id}' is not installed")))?,
        ]
    } else {
        registry.list().cloned().collect()
    };

    if targets.is_empty() {
        if ctx.output_format != OutputFormat::Human {
            return emit_json(&BundleUpdateSummary {
                status: "ok".to_string(),
                updates: Vec::new(),
            });
        }
        println!("No bundles installed.");
        return Ok(());
    }

    targets.sort_by(|a, b| a.id.cmp(&b.id));

    let updates = coordinated_updates(ctx, args, &registry, &targets)?;

    if ctx.output_format != OutputFormat::Human {
        return emit_json(&BundleUpdateSummary {
            status: "ok".to_string(),
            updates,
        });
    }

    print_update_summary(&updates);
    Ok(())
}

/// Build and validate the final graph before staging any release. In particular,
/// an old dependent cannot veto a prerequisite when both have compatible updates.
fn coordinated_updates(
    ctx: &AppContext,
    args: &BundleUpdateArgs,
    registry: &BundleRegistry,
    targets: &[InstalledBundle],
) -> Result<Vec<BundleUpdateItem>> {
    let mut updates = Vec::new();
    let mut candidates = BTreeMap::new();
    let mut selected_versions = HashMap::new();
    for installed in targets {
        // Discovery is complete before the first write. Never partially apply
        // --all because a later source is unavailable or fails verification.
        let candidate = fetch_update_candidate(ctx, args, installed).map_err(|error| {
            MsError::ValidationFailed(format!(
                "cannot plan update for {}: {error}; no bundles were changed",
                installed.id
            ))
        })?;
        let version = &candidate.package.manifest.bundle.version;
        let newer = is_newer_version(&installed.version, version)?;
        selected_versions.insert(
            installed.id.clone(),
            bundle_version(
                &installed.id,
                if newer { version } else { &installed.version },
            )?,
        );
        updates.push(BundleUpdateItem {
            bundle_id: installed.id.clone(),
            current_version: installed.version.clone(),
            available_version: newer.then(|| version.clone()),
            update_available: newer,
            applied: false,
            source: installed.source.to_string(),
            dependencies: Vec::new(),
            conflicts: Vec::new(),
            retained_skills: installed.retained_skills.clone(),
            skipped_reason: None,
            error: None,
        });
        if newer || (installed.selected_skills_only && version == &installed.version) {
            candidates.insert(installed.id.clone(), candidate);
        }
    }
    // Same-version selective candidates are available only to a newer root's
    // dependency traversal; they must not trigger a reinstall on their own.
    let roots: Vec<_> = updates
        .iter()
        .filter(|item| item.update_available)
        .map(|item| crate::bundler::BundleDependency {
            id: item.bundle_id.clone(),
            version: format!("={}", item.available_version.as_deref().unwrap()),
            optional: false,
            source: None,
        })
        .collect();
    if roots.is_empty() {
        return Ok(updates);
    }
    let mut planner = DependencyPlanner {
        ctx,
        registry,
        token: args.token.clone(),
        no_verify: args.no_verify,
        versions: HashMap::new(),
        visiting: Vec::new(),
        candidates,
        selected_versions,
        plan: DependencyPlan::default(),
    };
    for root in roots {
        planner.visit_dependency(&root, &registry.get(&root.id).unwrap().source, "update_all")?;
    }
    let mut plan = planner.plan;
    let changed = plan
        .pending
        .iter()
        .map(|entry| {
            let info = &entry.candidate.package.manifest.bundle;
            Ok((info.id.clone(), bundle_version(&info.id, &info.version)?))
        })
        .collect::<Result<HashMap<_, _>>>()?;
    validate_installed_dependents(registry, &changed)?;

    let outcome = apply_bundle_plan(
        ctx,
        registry,
        &mut plan,
        &BundlePlanOptions {
            roots: targets
                .iter()
                .map(|installed| {
                    (
                        installed.id.clone(),
                        BundleSelection::from_installed(installed),
                    )
                })
                .collect(),
            force: args.force,
            reinstall: false,
            target_layer: None,
            apply: !args.check && !args.dry_run && (args.all || args.bundle_id.is_some()),
        },
    )?;
    for item in &mut updates {
        item.dependencies = coordinated_dependency_reports(&plan, registry, &item.bundle_id);
        if let Some(member) = outcome.members.get(&item.bundle_id) {
            item.conflicts = member.conflicts.clone();
            item.retained_skills = member.retained_skills.clone();
            item.applied = outcome.applied;
            if !outcome.applied {
                item.skipped_reason = Some(
                    if outcome.blocked {
                        if item.conflicts.is_empty() {
                            "coordinated_conflicts"
                        } else {
                            "conflicts_detected"
                        }
                    } else {
                        "check_only"
                    }
                    .into(),
                );
            }
        }
    }
    Ok(updates)
}

#[derive(Clone, Default)]
struct BundleSelection {
    skills: Vec<String>,
    meta_skills: Vec<String>,
    /// Follow all current and future members only when no selector was supplied.
    all: bool,
}

impl BundleSelection {
    fn from_installed(installed: &InstalledBundle) -> Self {
        Self {
            skills: installed.skills.clone(),
            meta_skills: installed
                .meta_skills
                .iter()
                .map(|kit| kit.id.clone())
                .collect(),
            all: !installed.selected_skills_only,
        }
    }
}

struct BundlePlanOptions {
    /// Explicit root selections distinguish an empty source set from all members.
    roots: HashMap<String, BundleSelection>,
    force: bool,
    /// Install --force may reinstall its root even when the version is unchanged.
    reinstall: bool,
    target_layer: Option<crate::core::SkillLayer>,
    apply: bool,
}

struct BundlePlanMember {
    updated_ids: Vec<String>,
    retained_skills: Vec<String>,
    conflicts: Vec<BundleConflictSummary>,
}

#[derive(Default)]
struct BundlePlanOutcome {
    members: BTreeMap<String, BundlePlanMember>,
    applied: bool,
    blocked: bool,
    blobs_written: usize,
}

/// Install, reinstall and every update mode publish the same validated final
/// graph. No prerequisite is independently committed or registered first.
fn apply_bundle_plan(
    ctx: &AppContext,
    registry: &BundleRegistry,
    plan: &mut DependencyPlan,
    options: &BundlePlanOptions,
) -> Result<BundlePlanOutcome> {
    let expanding = |entry: &PlannedDependency| {
        entry.installed.as_ref().is_some_and(|installed| {
            installed.version == entry.candidate.package.manifest.bundle.version
                && installed.selected_skills_only
                && installed.dependency_base.is_some()
                && !(options.reinstall && options.roots.contains_key(&installed.id))
        })
    };
    let mut initial = Vec::new();
    let mut requested = Vec::new();
    let mut definitions = Vec::new();
    let mut preserve_committed = HashSet::new();
    for entry in &plan.pending {
        let selection = options
            .roots
            .get(&entry.candidate.package.manifest.bundle.id)
            .cloned()
            .unwrap_or_else(|| {
                entry
                    .installed
                    .as_ref()
                    .map(BundleSelection::from_installed)
                    .unwrap_or_else(|| BundleSelection {
                        all: true,
                        ..BundleSelection::default()
                    })
            });
        if selection.all {
            initial.extend(
                entry
                    .candidate
                    .package
                    .manifest
                    .skills
                    .iter()
                    .map(|skill| skill.name.clone()),
            );
        } else {
            initial.extend(selection.skills.iter().cloned());
        }
        let mut meta_skills: Vec<_> = entry
            .candidate
            .package
            .manifest
            .meta_skills
            .iter()
            .filter(|kit| selection.all || selection.meta_skills.contains(&kit.id))
            .cloned()
            .collect();
        if expanding(entry) {
            let installed = entry.installed.as_ref().unwrap();
            preserve_committed.extend(installed.skills.iter().cloned());
            // A same-version prerequisite expansion retains the exact definitions
            // already published alongside its committed source selection.
            let additional: Vec<_> = meta_skills
                .into_iter()
                .filter(|kit| {
                    !installed
                        .meta_skills
                        .iter()
                        .any(|existing| existing.id == kit.id)
                })
                .collect();
            meta_skills = installed.meta_skills.clone();
            meta_skills.extend(additional);
        }
        definitions.push(meta_skills);
        requested.push(selection);
    }
    let packages = plan
        .pending
        .iter()
        .map(|entry| &entry.candidate.package)
        .collect::<Vec<_>>();
    let mut closure = if initial.is_empty() {
        BTreeSet::new()
    } else {
        expand_bundle_package_selection(ctx, &packages, &initial, &preserve_committed)?
    };
    let meta_skills: Vec<_> = definitions.iter().flatten().cloned().collect();
    closure.extend(expand_bundle_meta_selection(
        ctx,
        &packages,
        &meta_skills,
        &preserve_committed,
    )?);
    let selections = plan
        .pending
        .iter()
        .zip(&requested)
        .zip(&definitions)
        .map(|((entry, requested), meta_skills)| {
            let mut selected: Vec<_> = entry.candidate.package.manifest.skills.iter()
                .filter(|skill| closure.contains(&skill.name))
                .map(|skill| skill.name.clone())
                .collect();
            if expanding(entry) {
                let installed = entry.installed.as_ref().unwrap();
                selected.retain(|id| !installed.skills.contains(id));
                if !selected.is_empty() || *meta_skills != installed.meta_skills {
                    let checksum = installed.checksum.as_ref().ok_or_else(|| {
                        MsError::ValidationFailed(format!(
                            "cannot expand bundle {} without a recorded package checksum. Publish a new bundle version",
                            installed.id
                        ))
                    })?;
                    if Some(checksum) != entry.candidate.package.manifest.checksum.as_ref() {
                        return Err(MsError::ValidationFailed(format!(
                            "bundle {} changed without a version change; cannot expand its installed selection. Publish a new bundle version",
                            installed.id
                        )));
                    }
                }
            }
            Ok(BundleSelection {
                skills: selected,
                meta_skills: meta_skills.iter().map(|kit| kit.id.clone()).collect(),
                all: requested.all,
            })
        })
        .collect::<Result<Vec<_>>>()?;
    // A kit-only publication is meaningful even without ordinary source writes.
    // Only unchanged same-version expansions are no-ops.
    let active = plan
        .pending
        .iter()
        .zip(&selections)
        .zip(&definitions)
        .filter(|((entry, selected), meta_skills)| {
            !selected.skills.is_empty()
                || !expanding(entry)
                || **meta_skills != entry.installed.as_ref().unwrap().meta_skills
        })
        .map(|((entry, selected), meta_skills)| (entry, selected, meta_skills))
        .collect::<Vec<_>>();
    let changed: HashSet<_> = active
        .iter()
        .map(|(entry, _, _)| entry.candidate.package.manifest.bundle.id.clone())
        .collect();
    let expansions: HashSet<_> = plan
        .pending
        .iter()
        .filter(|entry| expanding(entry))
        .map(|entry| entry.candidate.package.manifest.bundle.id.as_str())
        .collect();
    for report in &mut plan.reports {
        if report.action == "update" && expansions.contains(report.bundle_id.as_str()) {
            report.action = if changed.contains(&report.bundle_id) {
                "expand_selection"
            } else {
                "already_installed"
            };
        }
    }

    let mut owners = HashMap::new();
    let mut destinations = installed_bundle_destinations(ctx, registry)?;
    let mut prepared = Vec::new();
    let mut outcome = BundlePlanOutcome::default();
    for (entry, selection, meta_skills) in &active {
        if !selection.skills.is_empty() {
            validate_bundle_destinations(
                ctx,
                registry,
                &entry.candidate,
                entry.installed.as_ref(),
                &selection.skills,
                &mut owners,
                &mut destinations,
            )?;
        }
        let mut update = match &entry.installed {
            Some(installed) => {
                prepare_bundle_update(ctx, installed, &entry.candidate, selection, meta_skills)?
            }
            None => prepare_new_bundle(ctx, &entry.candidate, selection, meta_skills)?,
        };
        if expanding(entry) {
            let installed = entry.installed.as_ref().unwrap();
            // The dependency graph was planned from the installed release.
            // Expanding its selection must preserve those exact selectors.
            update.bundle.source = installed.source.clone();
            update.bundle.dependencies = installed.dependencies.clone();
            update.bundle.dependency_base = installed.dependency_base.clone();
        }
        let explicitly_selected = options.roots.contains_key(&update.bundle.id);
        outcome.blocked |= !update.conflicts.is_empty() && !(options.force && explicitly_selected);
        outcome.members.insert(
            update.bundle.id.clone(),
            BundlePlanMember {
                updated_ids: update.updated_ids.clone(),
                conflicts: update.conflicts.clone(),
                retained_skills: update.bundle.retained_skills.clone(),
            },
        );
        prepared.push(update);
    }
    let resolution = active
        .iter()
        .filter(|(_, selected, _)| !selected.skills.is_empty())
        .map(|(entry, selected, _)| (&entry.candidate.package, selected.skills.as_slice()))
        .collect::<Vec<_>>();
    preflight_bundle_resolution(ctx, &resolution)?;
    let published_skills = active
        .iter()
        .flat_map(|(_, selected, _)| selected.skills.iter().cloned())
        .collect();
    let incoming = prepared
        .iter()
        .map(|update| &update.bundle)
        .collect::<Vec<_>>();
    validate_bundle_meta_publication(ctx, &packages, &published_skills, &incoming)?;
    if outcome.blocked || !options.apply || active.is_empty() {
        return Ok(outcome);
    }

    ctx.require_writable_search()?;
    let mut publications = Vec::new();
    for ((entry, _, _), update) in active.iter().zip(prepared) {
        let layer =
            if options.roots.contains_key(&update.bundle.id) && options.target_layer.is_some() {
                options.target_layer
            } else if entry.installed.is_none() {
                Some(match options.target_layer {
                    Some(layer) => layer,
                    None => coordinated_dependency_layer(ctx, plan, registry, &update.bundle.id)?,
                })
            } else {
                None
            };
        let (publication, blobs_written) = stage_bundle_publication(
            ctx,
            &entry.candidate.package,
            update.bundle,
            &update.updated_ids,
            layer,
            update.directories,
        )?;
        outcome.blobs_written += blobs_written;
        publications.push(publication);
    }
    let publication = BundlePublication::coordinate(ctx.git.root(), publications)?;
    publication.seal()?;
    resume_publication(ctx, publication)?;
    outcome.applied = true;
    for report in &mut plan.reports {
        report.applied = changed.contains(&report.bundle_id);
    }
    Ok(outcome)
}

fn coordinated_dependency_reports(
    plan: &DependencyPlan,
    registry: &BundleRegistry,
    root: &str,
) -> Vec<DependencyReport> {
    let mut pending = vec![root.to_string()];
    let mut reachable = HashSet::new();
    while let Some(id) = pending.pop() {
        if !reachable.insert(id.clone()) {
            continue;
        }
        let dependencies = plan
            .pending
            .iter()
            .find(|entry| entry.candidate.package.manifest.bundle.id == id)
            .map(|entry| {
                entry
                    .installed
                    .as_ref()
                    .filter(|installed| {
                        installed.version == entry.candidate.package.manifest.bundle.version
                            && installed.dependency_base.is_some()
                    })
                    .map(|installed| installed.dependencies.as_slice())
                    .unwrap_or_else(|| entry.candidate.package.manifest.dependencies.as_slice())
            })
            .or_else(|| {
                registry
                    .get(&id)
                    .map(|installed| installed.dependencies.as_slice())
            })
            .unwrap_or_default();
        pending.extend(dependencies.iter().map(|dependency| dependency.id.clone()));
    }
    reachable.remove(root);
    let mut reported = HashSet::new();
    plan.reports
        .iter()
        .filter(|report| {
            reachable.contains(&report.bundle_id) && reported.insert(report.bundle_id.clone())
        })
        .cloned()
        .collect()
}

fn coordinated_dependency_layer(
    ctx: &AppContext,
    plan: &DependencyPlan,
    registry: &BundleRegistry,
    id: &str,
) -> Result<crate::core::SkillLayer> {
    let mut current = id;
    let mut seen = HashSet::new();
    while seen.insert(current) {
        if let Some(installed) = registry.get(current) {
            for skill in &installed.skills {
                if let Some(record) = ctx.db.get_skill(skill)? {
                    return parse_install_layer(&record.source_layer);
                }
            }
        }
        let Some(parent) = plan
            .reports
            .iter()
            .find(|report| report.bundle_id == current)
        else {
            break;
        };
        current = &parent.required_by;
    }
    Ok(crate::core::SkillLayer::Project)
}

struct UpdateCandidate {
    package: BundlePackage,
    /// Original selector, so an unpinned GitHub install continues following releases.
    source: InstallSource,
    /// Resolved release/file location used to interpret relative dependency sources.
    dependency_base: InstallSource,
}

fn fetch_bundle_candidate(source: InstallSource, token: Option<String>) -> Result<UpdateCandidate> {
    let (bytes, dependency_base) = match &source {
        InstallSource::GitHub { repo, tag, asset } => {
            let download = download_bundle(repo, tag.as_deref(), asset.as_deref(), token)?;
            let base = InstallSource::GitHub {
                repo: download.repo,
                tag: Some(download.tag),
                asset: Some(download.asset_name),
            };
            (download.bytes, base)
        }
        InstallSource::Url { url } => (download_url(url, token)?, source.clone()),
        InstallSource::File { path } => (
            std::fs::read(path)
                .map_err(|err| MsError::Config(format!("read bundle {path}: {err}")))?,
            source.clone(),
        ),
    };
    let package = BundlePackage::from_bytes(&bytes)?;
    Ok(UpdateCandidate {
        package,
        source,
        dependency_base,
    })
}

fn fetch_update_candidate(
    ctx: &AppContext,
    args: &BundleUpdateArgs,
    installed: &InstalledBundle,
) -> Result<UpdateCandidate> {
    let candidate = fetch_bundle_candidate(installed.source.clone(), args.token.clone())?;
    if candidate.package.manifest.bundle.id != installed.id {
        return Err(MsError::ValidationFailed(format!(
            "bundle id mismatch: expected {}, got {}",
            installed.id, candidate.package.manifest.bundle.id
        )));
    }
    verify_bundle(ctx, args, &candidate.package)?;
    Ok(candidate)
}

fn verify_candidate(ctx: &AppContext, no_verify: bool, package: &BundlePackage) -> Result<()> {
    package.verify()?;
    if no_verify || package.manifest.signatures.is_empty() {
        return Ok(());
    }
    let verifier = load_trusted_verifier(&ctx.ms_root, None)?;
    package.verify_signatures(&verifier)
}

fn verify_bundle(ctx: &AppContext, args: &BundleUpdateArgs, package: &BundlePackage) -> Result<()> {
    verify_candidate(ctx, args.no_verify, package)?;
    if !args.no_verify
        && package.manifest.signatures.is_empty()
        && ctx.output_format == OutputFormat::Human
    {
        eprintln!(
            "Warning: Updating with unsigned bundle '{}'. Use signed bundles for production.",
            package.manifest.bundle.id
        );
    }
    Ok(())
}

fn registered_skill_paths(
    package: &BundlePackage,
    installed: &[String],
) -> HashMap<String, PathBuf> {
    let installed: HashSet<_> = installed.iter().collect();
    package
        .manifest
        .skills
        .iter()
        .filter(|skill| installed.contains(&skill.name))
        .map(|skill| (skill.name.clone(), skill.path.clone()))
        .collect()
}

/// Removed upstream skills stay owned, loadable and uninstallable. A
/// selectively reinstalled release can resume managing a retained skill only
/// after the bytes for that skill have actually been applied.
fn retained_bundle_skills(
    installed: &InstalledBundle,
    package: &BundlePackage,
    selected: &[String],
) -> Vec<String> {
    let mut retained: Vec<_> = installed
        .skills
        .iter()
        .filter(|id| {
            !package
                .manifest
                .skills
                .iter()
                .any(|skill| &skill.name == *id)
                || (installed.retained_skills.contains(*id) && !selected.contains(*id))
        })
        .cloned()
        .collect();
    retained.sort();
    retained
}

fn validate_selected_skills(package: &BundlePackage, selected: &[String]) -> Result<()> {
    for requested in selected {
        if !package
            .manifest
            .skills
            .iter()
            .any(|skill| &skill.name == requested)
        {
            return Err(MsError::SkillNotFound(format!(
                "skill {requested} is absent from the bundle"
            )));
        }
    }
    Ok(())
}

struct PreparedBundleUpdate {
    bundle: InstalledBundle,
    updated_ids: Vec<String>,
    directories: Vec<BundleDirectoryFiles>,
    conflicts: Vec<BundleConflictSummary>,
}

fn prepare_bundle_update(
    ctx: &AppContext,
    installed: &InstalledBundle,
    candidate: &UpdateCandidate,
    selection: &BundleSelection,
    meta_skills: &[BundledMetaSkill],
) -> Result<PreparedBundleUpdate> {
    let mut conflicts = Vec::new();
    let mut pending = Vec::new();

    for skill in &candidate.package.manifest.skills {
        if !selection.skills.contains(&skill.name) {
            continue;
        }
        let (entries, new_hashes) = bundle_skill_entries(&candidate.package, skill)?;
        let target = deployment_target(ctx.git.root(), Some(installed), skill)?;
        check_owned_path(ctx.git.root(), &target)?;

        if target.exists() {
            let baseline = load_bundle_meta(&target)?.unwrap_or_default();
            let report = crate::bundler::local_safety::detect_update_modifications(
                &target,
                &skill.name,
                &baseline,
                &new_hashes,
            )?;
            if report.needs_attention() {
                let modified_files = report
                    .modified_files()
                    .into_iter()
                    .map(|f| f.path.display().to_string())
                    .collect();
                let conflicting_files = report
                    .conflicting_files()
                    .into_iter()
                    .map(|f| f.path.display().to_string())
                    .collect();
                conflicts.push(BundleConflictSummary {
                    skill_id: report.skill_id.clone(),
                    modified: report.summary.modified,
                    deleted: report.summary.deleted,
                    conflict: report.summary.conflict,
                    modified_files,
                    conflicting_files,
                });
            }
        }

        pending.push((skill.name.clone(), target, entries));
    }

    let updated_ids: Vec<_> = candidate
        .package
        .manifest
        .skills
        .iter()
        .filter(|skill| selection.skills.contains(&skill.name))
        .map(|skill| skill.name.clone())
        .collect();
    let mut skill_ids = updated_ids.clone();
    let retained_skills = retained_bundle_skills(installed, &candidate.package, &selection.skills);
    if !selection.all {
        skill_ids.extend(installed.skills.iter().cloned());
    } else {
        skill_ids.extend(retained_skills.iter().cloned());
    }
    skill_ids.sort();
    skill_ids.dedup();

    let mut skill_paths = installed.skill_paths.clone();
    skill_paths.retain(|id, _| skill_ids.contains(id));
    for (id, target, _) in &pending {
        let relative = target.strip_prefix(ctx.git.root()).map_err(|_| {
            MsError::ValidationFailed(format!("invalid deployment path: {}", target.display()))
        })?;
        skill_paths.insert(id.clone(), relative.to_path_buf());
    }
    let installed = InstalledBundle {
        id: candidate.package.manifest.bundle.id.clone(),
        version: candidate.package.manifest.bundle.version.clone(),
        source: candidate.source.clone(),
        installed_at: chrono::Utc::now(),
        skills: skill_ids,
        meta_skills: meta_skills.to_vec(),
        retained_skills,
        skill_paths,
        selected_skills_only: !selection.all,
        checksum: candidate.package.manifest.checksum.clone(),
        dependencies: candidate.package.manifest.dependencies.clone(),
        dependency_base: Some(candidate.dependency_base.clone()),
    };
    let directories = pending
        .into_iter()
        .map(|(_, target, entries)| (target, entries))
        .collect();
    Ok(PreparedBundleUpdate {
        bundle: installed,
        updated_ids,
        directories,
        conflicts,
    })
}

fn is_newer_version(current: &str, candidate: &str) -> Result<bool> {
    let current_trim = current.trim_start_matches('v');
    let candidate_trim = candidate.trim_start_matches('v');
    match (Version::parse(current_trim), Version::parse(candidate_trim)) {
        (Ok(c), Ok(n)) => Ok(n > c),
        _ => Ok(candidate_trim != current_trim),
    }
}

fn bundle_skill_entries(
    package: &BundlePackage,
    skill: &BundledSkill,
) -> Result<(Vec<(PathBuf, Vec<u8>)>, HashMap<PathBuf, String>)> {
    let hash = skill.hash.as_ref().ok_or_else(|| {
        MsError::ValidationFailed(format!("missing blob hash for {}", skill.name))
    })?;
    let blob = package
        .blobs
        .iter()
        .find(|b| &b.hash == hash)
        .ok_or_else(|| {
            MsError::ValidationFailed(format!("bundle missing blob {} for {}", hash, skill.name))
        })?;

    let entries = decode_blob_entries(&blob.bytes)?;
    validate_bundle_skill_entries(skill, &entries)?;
    let mut expected_hashes = HashMap::new();
    for (path, bytes) in &entries {
        expected_hashes.insert(path.clone(), hash_bytes(bytes));
    }
    Ok((entries, expected_hashes))
}

fn validate_bundle_skill_entries(
    skill: &BundledSkill,
    entries: &[(PathBuf, Vec<u8>)],
) -> Result<()> {
    ensure_safe_id(&skill.name)?;
    let mut paths = HashSet::new();
    for (path, _) in entries {
        ensure_relative(path)?;
        if path.starts_with(".bundle_meta.json") {
            return Err(MsError::ValidationFailed(
                "bundle entries cannot replace local installation metadata".into(),
            ));
        }
        if path.as_os_str().is_empty() || !paths.insert(path) {
            return Err(MsError::ValidationFailed(
                "bundle has empty or duplicate file paths".into(),
            ));
        }
    }
    let markdown = bundle_entry_text(entries, "SKILL.md")?.ok_or_else(|| {
        MsError::ValidationFailed(format!("bundle skill {} has no SKILL.md", skill.name))
    })?;
    let (spec, _) = crate::core::validation::parse_skill_package(
        &skill.path.join("SKILL.md"),
        markdown,
        bundle_entry_text(entries, "skill.spec.json")?,
        bundle_entry_text(entries, "evidence.json")?,
    )?;
    if spec.metadata.id != skill.name {
        return Err(MsError::ValidationFailed(format!(
            "bundle entry {} declares a different canonical id: {}",
            skill.name, spec.metadata.id
        )));
    }
    crate::core::assets::validate_packaged_entries(entries)?;
    Ok(())
}

fn bundle_entry_text<'a>(entries: &'a [(PathBuf, Vec<u8>)], name: &str) -> Result<Option<&'a str>> {
    entries
        .iter()
        .find(|(path, _)| path == Path::new(name))
        .map(|(_, bytes)| {
            std::str::from_utf8(bytes).map_err(|err| {
                MsError::ValidationFailed(format!("bundle {name} is not UTF-8: {err}"))
            })
        })
        .transpose()
}

fn decode_blob_entries(input: &[u8]) -> Result<Vec<(PathBuf, Vec<u8>)>> {
    let mut cursor = 0usize;
    let mut entries = Vec::new();
    while cursor < input.len() {
        let name_len = usize::try_from(read_u64(input, &mut cursor)?).map_err(|_| {
            MsError::ValidationFailed("bundle entry path length is too large".to_string())
        })?;
        if name_len == 0 {
            return Err(MsError::ValidationFailed(
                "bundle entry has empty path".to_string(),
            ));
        }
        let name_bytes = read_slice(input, &mut cursor, name_len)?;
        let name = std::str::from_utf8(name_bytes).map_err(|_| {
            MsError::ValidationFailed("bundle entry path is invalid UTF-8".to_string())
        })?;
        let path = Path::new(name);
        ensure_relative(path)?;
        // Normalize aliases before canonical-sidecar preflight and installation
        // so ./skill.spec.json cannot evade validation and overwrite that file.
        let path: PathBuf = path
            .components()
            .filter(|component| !matches!(component, std::path::Component::CurDir))
            .collect();
        if path.as_os_str().is_empty() {
            return Err(MsError::ValidationFailed(
                "bundle entry has empty path".to_string(),
            ));
        }
        let file_len = usize::try_from(read_u64(input, &mut cursor)?).map_err(|_| {
            MsError::ValidationFailed("bundle entry file length is too large".to_string())
        })?;
        let file_bytes = read_slice(input, &mut cursor, file_len)?.to_vec();
        entries.push((path, file_bytes));
    }
    Ok(entries)
}

fn write_bundle_files(target: &Path, entries: &[(PathBuf, Vec<u8>)]) -> Result<()> {
    std::fs::create_dir_all(target)?;
    // Validate every destination before writing the first entry. Existing
    // local symlinks must not redirect a bundle update outside this package.
    let mut paths = HashSet::new();
    for (rel, _) in entries {
        ensure_relative(rel)?;
        if rel.as_os_str().is_empty() || !paths.insert(rel) {
            return Err(MsError::ValidationFailed(
                "bundle has empty or duplicate file paths".into(),
            ));
        }
        crate::security::path_policy::deny_symlink_escape(&target.join(rel), target)?;
    }
    for (rel, bytes) in entries {
        let path = target.join(rel);
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent)
                .map_err(|err| MsError::Config(format!("create {}: {err}", parent.display())))?;
        }
        crate::core::recovery::atomic_write(&path, bytes)?;
    }
    Ok(())
}

fn load_bundle_meta(target: &Path) -> Result<Option<HashMap<PathBuf, String>>> {
    let meta_path = target.join(".bundle_meta.json");
    if !meta_path.exists() {
        return Ok(None);
    }
    let content = std::fs::read_to_string(&meta_path)
        .map_err(|err| MsError::Config(format!("read {}: {err}", meta_path.display())))?;
    let parsed = serde_json::from_str(&content)
        .map_err(|err| MsError::Config(format!("parse {}: {err}", meta_path.display())))?;
    Ok(Some(parsed))
}

fn write_bundle_meta(target: &Path, expected_hashes: &HashMap<PathBuf, String>) -> Result<()> {
    let meta_path = target.join(".bundle_meta.json");
    let sorted: std::collections::BTreeMap<_, _> = expected_hashes.iter().collect();
    let content = serde_json::to_string_pretty(&sorted)
        .map_err(|err| MsError::Config(format!("serialize bundle meta: {err}")))?;
    crate::core::recovery::atomic_write(&meta_path, content.as_bytes())
}

fn resolve_bundle_target(root: &Path, path: &Path, fallback_id: &str) -> Result<PathBuf> {
    if !path.as_os_str().is_empty() {
        ensure_relative(path)?;
        return Ok(root.join(path));
    }
    ensure_safe_id(fallback_id)?;
    Ok(root.join("skills").join("by-id").join(fallback_id))
}

fn ensure_safe_id(id: &str) -> Result<()> {
    if id.trim().is_empty() {
        return Err(MsError::ValidationFailed(
            "skill id must not be empty".to_string(),
        ));
    }
    if id == "."
        || id.contains("..")
        || !id
            .chars()
            .all(|character| character.is_alphanumeric() || matches!(character, '-' | '_' | '.'))
    {
        return Err(MsError::ValidationFailed(format!(
            "skill id contains invalid characters: {id}"
        )));
    }
    Ok(())
}

fn ensure_relative(path: &Path) -> Result<()> {
    if path.is_absolute() {
        return Err(MsError::ValidationFailed(format!(
            "bundle path must be relative: {}",
            path.display()
        )));
    }
    for comp in path.components() {
        match comp {
            std::path::Component::ParentDir
            | std::path::Component::RootDir
            | std::path::Component::Prefix(_) => {
                return Err(MsError::ValidationFailed(format!(
                    "bundle path contains invalid component: {}",
                    path.display()
                )));
            }
            _ => {}
        }
    }
    Ok(())
}

fn read_u64(input: &[u8], cursor: &mut usize) -> Result<u64> {
    let mut buf = [0u8; 8];
    buf.copy_from_slice(read_slice(input, cursor, 8)?);
    Ok(u64::from_be_bytes(buf))
}

fn read_slice<'a>(input: &'a [u8], cursor: &mut usize, len: usize) -> Result<&'a [u8]> {
    let end = cursor
        .checked_add(len)
        .ok_or_else(|| MsError::ValidationFailed("bundle entry length overflow".to_string()))?;
    let slice = input
        .get(*cursor..end)
        .ok_or_else(|| MsError::ValidationFailed("bundle data truncated".to_string()))?;
    *cursor = end;
    Ok(slice)
}

fn backup_root(ctx: &AppContext, bundle_id: &str) -> PathBuf {
    let timestamp = chrono::Utc::now().format("%Y%m%d%H%M%S");
    let run = format!("{timestamp}-{}", uuid::Uuid::new_v4());
    // Legacy manifests allow display-style IDs. Keep backup storage below
    // the archive even if the ID cannot serve as a single path component.
    let directory = if ensure_safe_id(bundle_id).is_ok() {
        bundle_id.to_owned()
    } else {
        hash_bytes(bundle_id.as_bytes())
    };
    ctx.git
        .root()
        .join("bundles")
        .join("backups")
        .join(directory)
        .join(run)
}

fn print_update_summary(updates: &[BundleUpdateItem]) {
    if updates.is_empty() {
        println!("No bundles to update.");
        return;
    }

    for update in updates {
        println!(
            "{} {} (current: {})",
            if update.applied { "✓" } else { "-" },
            update.bundle_id,
            update.current_version
        );
        if let Some(ref available) = update.available_version {
            println!("  available: {available}");
        }
        if !update.retained_skills.is_empty() {
            println!(
                "  retained from earlier releases: {}",
                update.retained_skills.join(", ")
            );
        }
        if !update.conflicts.is_empty() {
            println!("  conflicts:");
            for conflict in &update.conflicts {
                println!(
                    "    - {} (modified: {}, deleted: {}, conflict: {})",
                    conflict.skill_id, conflict.modified, conflict.deleted, conflict.conflict
                );
            }
        }
        if let Some(ref reason) = update.skipped_reason {
            println!("  skipped: {reason}");
        }
        if let Some(ref error) = update.error {
            println!("  error: {error}");
        }
        print_dependency_report(&update.dependencies);
    }
}

fn run_publish(ctx: &AppContext, args: &BundlePublishArgs) -> Result<()> {
    let repo = args
        .repo
        .clone()
        .ok_or_else(|| MsError::ValidationFailed("bundle publish requires --repo".to_string()))?;
    let config = GitHubConfig {
        repo,
        token: args.token.clone(),
        tag: args.tag.clone(),
        asset_name: args.asset_name.clone(),
        draft: args.draft,
        prerelease: args.prerelease,
    };
    let result = publish_bundle(std::path::Path::new(&args.path), &config)?;

    if ctx.output_format != OutputFormat::Human {
        return emit_json(&result);
    }

    println!("Published bundle to {}", result.repo);
    println!("Release: {}", result.release_url);
    println!("Asset: {} (tag {})", result.asset_name, result.tag);
    Ok(())
}

fn run_verify(ctx: &AppContext, args: &BundleVerifyArgs) -> Result<()> {
    let path = expand_local_path(&args.path.to_string_lossy());
    if !path.exists() {
        return Err(MsError::ValidationFailed(format!(
            "bundle file not found: {}",
            path.display()
        )));
    }
    let bytes = std::fs::read(&path)
        .map_err(|err| MsError::Config(format!("read {}: {err}", path.display())))?;
    let package = BundlePackage::from_bytes(&bytes)?;
    package.verify()?;
    if package.manifest.checksum.is_none() {
        return Err(MsError::ValidationFailed(
            "bundle manifest is missing required checksum".to_string(),
        ));
    }

    let signed = !package.manifest.signatures.is_empty();
    let mut signatures_verified = false;
    if signed {
        let verifier = load_trusted_verifier(&ctx.ms_root, args.key.as_deref())?;
        package.verify_signatures(&verifier)?;
        signatures_verified = true;
    } else if !args.allow_unsigned {
        return Err(MsError::ValidationFailed(
            "bundle is unsigned; pass --allow-unsigned to verify checksum and blobs without a signature"
                .to_string(),
        ));
    }

    let mut cached_blobs_verified = 0usize;
    let mut corrupt_cached_blobs = Vec::new();
    let bundles_dir = ctx.git.root().join("bundles");
    if bundles_dir.exists() {
        let store = crate::bundler::blob::BlobStore::open(&bundles_dir)?;
        for blob in &package.blobs {
            if store.has_blob(&blob.hash) {
                match store.verify_blob(&blob.hash) {
                    Ok(true) => cached_blobs_verified += 1,
                    Ok(false) | Err(_) => corrupt_cached_blobs.push(blob.hash.clone()),
                }
            }
        }
    }
    if !corrupt_cached_blobs.is_empty() {
        return Err(MsError::ValidationFailed(format!(
            "corrupt cached bundle blob(s): {}",
            corrupt_cached_blobs.join(", ")
        )));
    }
    let archive_hash = crate::bundler::blob::BlobStore::hash_path(&path).ok();
    let unsigned_allowed = !signed && args.allow_unsigned;

    if ctx.output_format != OutputFormat::Human {
        return emit_json(&serde_json::json!({
            "status": "ok",
            "valid": true,
            "integrity_valid": true,
            "bundle_id": package.manifest.bundle.id,
            "version": package.manifest.bundle.version,
            "checksum": package.manifest.checksum,
            "archive_hash": archive_hash,
            "signed": signed,
            "signatures_verified": signatures_verified,
            "unsigned_allowed": unsigned_allowed,
            "signature_count": package.manifest.signatures.len(),
            "skills": package.manifest.skills.len(),
            "blobs": package.blobs.len(),
            "cached_blobs_verified": cached_blobs_verified,
        }));
    }

    if signed {
        println!(
            "✓ Bundle '{}' v{} is valid (checksum: {}, blobs: {}, cached_verified: {})",
            package.manifest.bundle.id,
            package.manifest.bundle.version,
            package.manifest.checksum.as_deref().unwrap_or("none"),
            package.blobs.len(),
            cached_blobs_verified
        );
        println!(
            "  ✓ {} Ed25519 signature(s) verified",
            package.manifest.signatures.len()
        );
    } else {
        println!(
            "✓ Bundle '{}' v{} integrity verified (unsigned; --allow-unsigned, checksum: {}, blobs: {}, cached_verified: {})",
            package.manifest.bundle.id,
            package.manifest.bundle.version,
            package.manifest.checksum.as_deref().unwrap_or("none"),
            package.blobs.len(),
            cached_blobs_verified
        );
    }
    Ok(())
}

fn run_search(ctx: &AppContext, args: &BundleSearchArgs) -> Result<()> {
    let q = args.query.to_lowercase();
    let registry = BundleRegistry::open(ctx.git.root())?;

    let mut matches: Vec<serde_json::Value> = Vec::new();
    let mut seen_ids = HashSet::new();

    for inst in registry.list() {
        let id_match = inst.id.to_lowercase().contains(&q);
        let skill_match = inst.skills.iter().any(|s| s.to_lowercase().contains(&q));
        let source_match = inst.source.to_string().to_lowercase().contains(&q);
        if q.is_empty() || id_match || skill_match || source_match {
            seen_ids.insert(inst.id.clone());
            matches.push(serde_json::json!({
                "id": inst.id,
                "version": inst.version,
                "source": inst.source.to_string(),
                "skills": inst.skills,
                "installed": true,
            }));
        }
    }

    // Also scan <git_root>/bundles/*.msb if present
    let bundles_dir = ctx.git.root().join("bundles");
    if bundles_dir.is_dir() {
        if let Ok(entries) = std::fs::read_dir(&bundles_dir) {
            for entry in entries.flatten() {
                let path = entry.path();
                if path.extension().and_then(|e| e.to_str()) == Some("msb") {
                    if let Ok(bytes) = std::fs::read(&path) {
                        if let Ok(pkg) = BundlePackage::from_bytes(&bytes) {
                            let b = &pkg.manifest.bundle;
                            if seen_ids.contains(&b.id) {
                                continue;
                            }
                            let skills: Vec<String> =
                                pkg.manifest.skills.iter().map(|s| s.name.clone()).collect();
                            let matched = q.is_empty()
                                || b.id.to_lowercase().contains(&q)
                                || b.name.to_lowercase().contains(&q)
                                || b.description
                                    .as_deref()
                                    .unwrap_or("")
                                    .to_lowercase()
                                    .contains(&q)
                                || skills.iter().any(|s| s.to_lowercase().contains(&q));
                            if matched {
                                seen_ids.insert(b.id.clone());
                                matches.push(serde_json::json!({
                                    "id": b.id,
                                    "version": b.version,
                                    "source": path.display().to_string(),
                                    "skills": skills,
                                    "installed": false,
                                }));
                            }
                        }
                    }
                }
            }
        }
    }

    matches.truncate(args.limit);

    if ctx.output_format != OutputFormat::Human {
        return emit_json(&serde_json::json!({
            "status": "ok",
            "query": args.query,
            "count": matches.len(),
            "bundles": matches,
        }));
    }

    if matches.is_empty() {
        println!("No bundles matching '{}' found.", args.query);
    } else {
        println!("Bundles matching '{}' ({}):", args.query, matches.len());
        for m in &matches {
            let id = m["id"].as_str().unwrap_or("");
            let ver = m["version"].as_str().unwrap_or("");
            let inst = if m["installed"].as_bool().unwrap_or(false) {
                "installed"
            } else {
                "local"
            };
            println!("  - {id} v{ver} [{inst}]");
        }
    }
    Ok(())
}

fn load_trusted_verifier(
    ms_root: &Path,
    extra_key: Option<&Path>,
) -> Result<crate::bundler::Ed25519Verifier> {
    let mut keys = Vec::new();
    let trusted_dir = ms_root.join("trusted_keys");
    if trusted_dir.is_dir() {
        if let Ok(entries) = std::fs::read_dir(&trusted_dir) {
            for entry in entries.flatten() {
                let path = entry.path();
                if path.is_file() {
                    if let Ok(pair) = parse_key_file(&path) {
                        keys.push(pair);
                    }
                }
            }
        }
    }
    let mut verifier = crate::bundler::Ed25519Verifier::from_keys(keys);
    if let Some(key_path) = extra_key {
        let (key_id, pub_bytes) = parse_key_file(key_path)?;
        verifier.add_key(key_id, pub_bytes);
    }
    Ok(verifier)
}

fn parse_key_file(path: &Path) -> Result<(String, Vec<u8>)> {
    let raw = std::fs::read_to_string(path)
        .map_err(|err| MsError::Config(format!("read key {}: {err}", path.display())))?;
    let trimmed = raw.trim();

    // Case 1: OpenSSH private key file
    if trimmed.contains("BEGIN OPENSSH PRIVATE KEY") {
        let signer = crate::bundler::Ed25519Signer::from_openssh_str(trimmed)?;
        return Ok((signer.key_id().to_string(), signer.public_key().to_vec()));
    }

    // Case 2: OpenSSH public key line: "ssh-ed25519 <base64> [comment]"
    if trimmed.starts_with("ssh-ed25519 ") {
        use base64::Engine;
        let parts: Vec<&str> = trimmed.split_whitespace().collect();
        if parts.len() >= 2 {
            let decoded = base64::engine::general_purpose::STANDARD
                .decode(parts[1])
                .map_err(|e| {
                    MsError::ValidationFailed(format!("invalid ssh-ed25519 base64: {e}"))
                })?;
            if decoded.len() >= 32 {
                let pub_bytes = decoded[decoded.len() - 32..].to_vec();
                let key_id = format!("ed25519:{}", hex::encode(&pub_bytes[..8]));
                return Ok((key_id, pub_bytes));
            }
        }
    }

    // Case 3: 64-character hex-encoded 32-byte Ed25519 public key (optionally prefixed with "ed25519:")
    let hex_str = trimmed.strip_prefix("ed25519:").unwrap_or(trimmed);
    let pub_bytes = hex::decode(hex_str).map_err(|e| {
        MsError::ValidationFailed(format!(
            "unrecognized Ed25519 key format in {}: {e}",
            path.display()
        ))
    })?;
    if pub_bytes.len() != 32 {
        return Err(MsError::ValidationFailed(format!(
            "expected 32-byte Ed25519 public key in {}, got {} bytes",
            path.display(),
            pub_bytes.len()
        )));
    }
    let key_id = format!("ed25519:{}", hex::encode(&pub_bytes[..8]));
    Ok((key_id, pub_bytes))
}

fn run_conflicts(ctx: &AppContext, args: &BundleConflictsArgs) -> Result<()> {
    let by_id_dir = ctx.git.root().join("skills/by-id");
    let legacy_dir = ctx.git.root().join("skills");
    let skills_dir = if by_id_dir.exists() {
        by_id_dir
    } else {
        legacy_dir
    };
    let root = ctx.git.root();
    let registry = BundleRegistry::open(root)?;
    let bundles: Vec<_> = if let Some(id) = &args.bundle {
        vec![
            registry
                .get(id)
                .ok_or_else(|| MsError::NotFound(format!("bundle '{id}' is not installed")))?,
        ]
    } else {
        registry.list().collect()
    };
    let mut targets = std::collections::BTreeSet::new();
    let mut registered = HashSet::new();
    for bundle in bundles {
        for id in &bundle.skills {
            ensure_safe_id(id)?;
            registered.insert(id.clone());
            if args.skill.as_ref().is_some_and(|requested| requested != id) {
                continue;
            }
            let path = if let Some(relative) = bundle.skill_paths.get(id) {
                resolve_bundle_target(root, relative, id)?
            } else if root.join(id).join("SKILL.md").is_file() {
                // Legacy source-directory installs used the skill ID as their path.
                root.join(id)
            } else {
                skills_dir.join(id)
            };
            targets.insert((id.clone(), path));
        }
    }

    // Preserve explicit lookups and inspection of unregistered archive skills.
    if args.bundle.is_none() {
        if let Some(id) = &args.skill {
            ensure_safe_id(id)?;
            if !registered.contains(id) {
                targets.insert((id.clone(), skills_dir.join(id)));
            }
        } else if skills_dir.exists() {
            for entry in std::fs::read_dir(&skills_dir)? {
                let entry = entry?;
                let id = entry.file_name().to_string_lossy().into_owned();
                if entry.file_type()?.is_dir() && id != "by-id" && !registered.contains(&id) {
                    targets.insert((id, entry.path()));
                }
            }
        }
    }

    let mut reports = Vec::new();
    for (skill_id, skill_path) in targets {
        crate::security::path_policy::deny_symlink_escape(&skill_path, root)?;
        if !skill_path.exists() {
            if args.skill.is_some() {
                return Err(MsError::SkillNotFound(skill_id));
            }
            continue;
        }
        let expected_hashes = load_bundle_meta(&skill_path)?.unwrap_or_default();
        let usage_log = (ctx.git.skill_path(&skill_id).as_ref() == Some(&skill_path))
            .then_some(Path::new("usage-log.jsonl"));
        let report =
            detect_modifications_ignoring(&skill_path, &skill_id, &expected_hashes, usage_log)?;

        // Filter to modified only if requested
        if args.modified_only && report.status == ModificationStatus::Clean {
            continue;
        }

        reports.push(report);
    }

    let total_modified = reports
        .iter()
        .filter(|r| r.status != ModificationStatus::Clean)
        .count();
    let total_conflicts = reports.iter().map(|r| r.summary.conflict).sum();

    if ctx.output_format != OutputFormat::Human {
        return emit_json(&ConflictsReport {
            skills: reports,
            total_modified,
            total_conflicts,
        });
    }

    if reports.is_empty() {
        println!("No modifications detected.");
        return Ok(());
    }

    for report in &reports {
        println!("Skill: {}", report.skill_id);
        println!("  Status: {:?}", report.status);
        println!(
            "  Files: {} total, {} modified, {} new, {} deleted",
            report.summary.total(),
            report.summary.modified,
            report.summary.new,
            report.summary.deleted
        );

        if args.diff && !report.files.is_empty() {
            println!("  Changes:");
            for file in &report.files {
                let status_str = match file.status {
                    ModificationStatus::Clean => "clean",
                    ModificationStatus::Modified => "modified",
                    ModificationStatus::New => "new",
                    ModificationStatus::Deleted => "deleted",
                    ModificationStatus::Conflict => "conflict",
                };
                println!("    {} [{}]", file.path.display(), status_str);
            }
        }
        println!();
    }

    println!(
        "Summary: {total_modified} skill(s) with modifications, {total_conflicts} conflict(s)"
    );

    Ok(())
}

fn run_list(ctx: &AppContext) -> Result<()> {
    let registry = BundleRegistry::open(ctx.git.root())?;
    let installed: Vec<_> = registry.list().collect();

    if ctx.output_format != OutputFormat::Human {
        let bundles: Vec<_> = installed
            .iter()
            .map(|b| BundleListEntry {
                id: b.id.clone(),
                version: b.version.clone(),
                source: b.source.to_string(),
                skills: b.skills.clone(),
                meta_skills: b.meta_skills.iter().map(|meta| meta.id.clone()).collect(),
                retained_skills: b.retained_skills.clone(),
                skill_paths: b.skill_paths.clone(),
                installed_at: b.installed_at.to_rfc3339(),
            })
            .collect();
        return emit_json(&BundleListReportDetailed {
            count: bundles.len(),
            bundles,
        });
    }

    if installed.is_empty() {
        println!("No bundles installed.");
    } else {
        println!("Installed bundles:");
        for bundle in installed {
            println!("  {} v{}", bundle.id, bundle.version);
            println!("    Source: {}", bundle.source);
            println!("    Skills: {}", bundle.skills.join(", "));
            if !bundle.meta_skills.is_empty() {
                println!(
                    "    Task kits: {}",
                    bundle
                        .meta_skills
                        .iter()
                        .map(|meta| meta.id.as_str())
                        .collect::<Vec<_>>()
                        .join(", ")
                );
            }
            if !bundle.retained_skills.is_empty() {
                println!(
                    "    Retained from earlier releases: {}",
                    bundle.retained_skills.join(", ")
                );
            }
            println!(
                "    Installed: {}",
                bundle.installed_at.format("%Y-%m-%d %H:%M")
            );
            println!();
        }
    }
    Ok(())
}

fn run_show(ctx: &AppContext, args: &BundleShowArgs) -> Result<()> {
    let local_path = expand_local_path(&args.source);
    let bytes = if local_path.exists() {
        std::fs::read(&local_path)
            .map_err(|err| MsError::Config(format!("read {}: {err}", local_path.display())))?
    } else if looks_like_path(&args.source) {
        return Err(MsError::ValidationFailed(format!(
            "bundle source not found: {}",
            local_path.display()
        )));
    } else if args.source.starts_with("http://") || args.source.starts_with("https://") {
        download_url(&args.source, args.token.clone())?
    } else if let Some((repo, tag)) = split_repo_tag(&args.source) {
        let tag = args.tag.as_deref().or(tag);
        let download = download_bundle(repo, tag, None, args.token.clone())?;
        download.bytes
    } else {
        return Err(MsError::ValidationFailed(format!(
            "bundle source not found: {}",
            args.source
        )));
    };
    let package = crate::bundler::package::BundlePackage::from_bytes(&bytes)?;
    let manifest = &package.manifest;

    if ctx.output_format != OutputFormat::Human {
        return emit_json(&BundleShowReport {
            id: manifest.bundle.id.clone(),
            name: manifest.bundle.name.clone(),
            version: manifest.bundle.version.clone(),
            description: manifest.bundle.description.clone(),
            authors: manifest.bundle.authors.clone(),
            license: manifest.bundle.license.clone(),
            repository: manifest.bundle.repository.clone(),
            keywords: manifest.bundle.keywords.clone(),
            ms_version: manifest.bundle.ms_version.clone(),
            skills: manifest.skills.iter().map(|s| s.name.clone()).collect(),
            skill_count: manifest.skills.len(),
            meta_skills: manifest
                .meta_skills
                .iter()
                .map(|meta| meta.id.clone())
                .collect(),
            meta_skill_count: manifest.meta_skills.len(),
            checksum: manifest.checksum.clone(),
            signed: !manifest.signatures.is_empty(),
        });
    }

    println!("Bundle: {} ({})", manifest.bundle.name, manifest.bundle.id);
    println!("Version: {}", manifest.bundle.version);
    if let Some(desc) = &manifest.bundle.description {
        println!("Description: {desc}");
    }
    if !manifest.bundle.authors.is_empty() {
        println!("Authors: {}", manifest.bundle.authors.join(", "));
    }
    if let Some(license) = &manifest.bundle.license {
        println!("License: {license}");
    }
    if let Some(repo) = &manifest.bundle.repository {
        println!("Repository: {repo}");
    }
    if !manifest.bundle.keywords.is_empty() {
        println!("Keywords: {}", manifest.bundle.keywords.join(", "));
    }
    if let Some(ms_ver) = &manifest.bundle.ms_version {
        println!("MS Version: {ms_ver}");
    }

    println!("\nSkills ({}):", manifest.skills.len());
    for skill in &manifest.skills {
        let version_str = skill.version.as_deref().unwrap_or("-");
        let optional_str = if skill.optional { " (optional)" } else { "" };
        println!("  - {} v{}{}", skill.name, version_str, optional_str);
    }

    if !manifest.meta_skills.is_empty() {
        println!("\nTask kits ({}):", manifest.meta_skills.len());
        for meta in &manifest.meta_skills {
            let definition = meta.parse()?;
            println!(
                "  - {}: {} ({} slices)",
                meta.id,
                definition.name,
                definition.slices.len()
            );
        }
    }
    if let Some(checksum) = &manifest.checksum {
        println!("\nChecksum: {checksum}");
    }
    if manifest.signatures.is_empty() {
        println!("Signed: no");
    } else {
        println!("Signed: yes ({} signature(s))", manifest.signatures.len());
    }

    Ok(())
}

fn normalize_skill_list(values: &[String]) -> Vec<String> {
    let mut out = Vec::new();
    let mut seen = HashSet::new();
    for value in values {
        for part in value.split(',') {
            let trimmed = part.trim();
            if trimmed.is_empty() {
                continue;
            }
            if seen.insert(trimmed.to_string()) {
                out.push(trimmed.to_string());
            }
        }
    }
    out
}

/// Discover skills in a directory by looking for subdirectories containing SKILL.md
fn discover_skills_in_dir(dir: &std::path::Path) -> Result<Vec<String>> {
    if !dir.exists() {
        return Err(MsError::ValidationFailed(format!(
            "directory not found: {}",
            dir.display()
        )));
    }

    if !dir.is_dir() {
        return Err(MsError::ValidationFailed(format!(
            "not a directory: {}",
            dir.display()
        )));
    }

    let mut skills = Vec::new();
    let entries = std::fs::read_dir(dir)
        .map_err(|err| MsError::Config(format!("read {}: {err}", dir.display())))?;

    for entry in entries.flatten() {
        let path = entry.path();
        if !path.is_dir() {
            continue;
        }

        // Check if this directory contains SKILL.md (indicating it's a skill)
        let skill_md = path.join("SKILL.md");
        if skill_md.exists() {
            if let Some(name) = path.file_name().and_then(|s| s.to_str()) {
                skills.push(name.to_string());
            }
        }
    }

    skills.sort();
    Ok(skills)
}

fn slugify(input: &str) -> String {
    let mut out = String::new();
    let mut prev_dash = false;
    for ch in input.chars() {
        let lower = ch.to_ascii_lowercase();
        if lower.is_ascii_alphanumeric() {
            out.push(lower);
            prev_dash = false;
        } else if !prev_dash {
            out.push('-');
            prev_dash = true;
        }
    }
    let trimmed = out.trim_matches('-');
    if trimmed.is_empty() {
        "bundle".to_string()
    } else {
        trimmed.to_string()
    }
}

fn print_install_report(report: &InstallReport) {
    println!("Bundle installed: {}", report.bundle_id);
    if !report.installed.is_empty() {
        println!("Installed:");
        for skill in &report.installed {
            println!("  - {skill}");
        }
    }
    if !report.skipped.is_empty() {
        println!("Skipped:");
        for skill in &report.skipped {
            println!("  - {skill}");
        }
    }
    println!("Blobs written: {}", report.blobs_written);
}

fn split_repo_tag(input: &str) -> Option<(&str, Option<&str>)> {
    if let Some((repo, tag)) = input.split_once('@') {
        return Some((repo, Some(tag)));
    }
    if input.contains('/') {
        return Some((input, None));
    }
    None
}

fn looks_like_path(input: &str) -> bool {
    input == "~"
        || input.starts_with("~/")
        || input.starts_with("./")
        || input.starts_with("../")
        || input.starts_with('/')
}

fn expand_local_path(input: &str) -> PathBuf {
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

#[derive(serde::Serialize)]
struct BundleCreateReport {
    id: String,
    output: String,
    manifest_path: Option<String>,
    checksum: Option<String>,
    skills: Vec<String>,
    meta_skills: Vec<String>,
    included_dependencies: Vec<String>,
    warnings: Vec<String>,
}

#[derive(serde::Serialize)]
struct BundleListReportDetailed {
    bundles: Vec<BundleListEntry>,
    count: usize,
}

#[derive(serde::Serialize)]
struct BundleListEntry {
    id: String,
    version: String,
    source: String,
    skills: Vec<String>,
    meta_skills: Vec<String>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    retained_skills: Vec<String>,
    #[serde(skip_serializing_if = "HashMap::is_empty")]
    skill_paths: HashMap<String, PathBuf>,
    installed_at: String,
}

#[derive(serde::Serialize)]
struct BundleShowReport {
    id: String,
    name: String,
    version: String,
    description: Option<String>,
    authors: Vec<String>,
    license: Option<String>,
    repository: Option<String>,
    keywords: Vec<String>,
    ms_version: Option<String>,
    skills: Vec<String>,
    skill_count: usize,
    meta_skills: Vec<String>,
    meta_skill_count: usize,
    checksum: Option<String>,
    signed: bool,
}

#[derive(serde::Serialize)]
struct ConflictsReport {
    skills: Vec<SkillModificationReport>,
    total_modified: usize,
    total_conflicts: usize,
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;
    use tempfile::TempDir;

    fn publication_context(root: &Path) -> AppContext {
        use std::sync::Arc;
        let mut config = crate::config::Config::default();
        config.search.use_embeddings = false;
        AppContext {
            ms_root: root.to_path_buf(),
            config_path: root.join("config.toml"),
            config,
            db: Arc::new(crate::storage::Database::open(root.join("ms.db")).unwrap()),
            git: Arc::new(crate::storage::GitArchive::open(root.join("archive")).unwrap()),
            search: Arc::new(crate::search::SearchIndex::open(&root.join("index")).unwrap()),
            cache: Arc::new(crate::search::CacheLayer::new()),
            robot_mode: true,
            output_format: OutputFormat::Json,
            verbosity: 0,
            search_readonly_preferred: false,
        }
    }

    mod selection_lifecycle_tests {
        use super::*;

        fn with_task_kit(package: BundlePackage, source: &str) -> BundlePackage {
            let mut manifest = package.manifest.clone();
            manifest.meta_skills = vec![bundled_test_kit(
                "selected-kit",
                source,
                crate::meta_skills::PinStrategy::LocalInstalled,
            )];
            let files = manifest
                .skills
                .iter()
                .map(|skill| {
                    (
                        skill.name.clone(),
                        bundle_skill_entries(&package, skill).unwrap().0,
                    )
                })
                .collect();
            BundlePackage::build_from_files(manifest, &files).unwrap()
        }

        fn apply_selection(
            ctx: &AppContext,
            package: BundlePackage,
            selection: BundleSelection,
        ) -> InstalledBundle {
            let id = package.manifest.bundle.id.clone();
            let source = InstallSource::File {
                path: "/selection.msb".into(),
            };
            let mut plan = DependencyPlan {
                pending: vec![PlannedDependency {
                    candidate: UpdateCandidate {
                        package,
                        source: source.clone(),
                        dependency_base: source,
                    },
                    installed: None,
                }],
                reports: Vec::new(),
            };
            let registry = BundleRegistry::open(ctx.git.root()).unwrap();
            let outcome = apply_bundle_plan(
                ctx,
                &registry,
                &mut plan,
                &BundlePlanOptions {
                    roots: HashMap::from([(id.clone(), selection)]),
                    force: false,
                    reinstall: false,
                    target_layer: Some(crate::core::SkillLayer::Project),
                    apply: true,
                },
            )
            .unwrap();
            assert!(outcome.applied);
            BundleRegistry::load(ctx.git.root())
                .unwrap()
                .get(&id)
                .unwrap()
                .clone()
        }

        #[test]
        fn ordinary_selection_omits_unrequested_task_kits() {
            let temp = TempDir::new().unwrap();
            let ctx = publication_context(temp.path());
            let selected = crate::core::SkillSpec::new("selected-source", "Selected source");
            let unrelated = crate::core::SkillSpec::new("unrelated-source", "Unrelated source");
            let package = with_task_kit(
                publication_package(&[selected, unrelated], false),
                "selected-source",
            );
            let installed = apply_selection(
                &ctx,
                package,
                BundleSelection {
                    skills: vec!["selected-source".into()],
                    ..BundleSelection::default()
                },
            );
            assert_eq!(installed.skills, ["selected-source"]);
            assert!(installed.meta_skills.is_empty());
            assert!(installed.selected_skills_only);
            assert!(ctx.db.get_skill("selected-source").unwrap().is_some());
            assert!(ctx.db.get_skill("unrelated-source").unwrap().is_none());
        }

        #[test]
        fn task_kit_selection_does_not_redeploy_unselected_source_members() {
            let temp = TempDir::new().unwrap();
            let ctx = publication_context(temp.path());
            let source = crate::core::SkillSpec::new("committed-source", "Committed source");
            crate::storage::TxManager::new(ctx.db.clone(), ctx.git.clone(), ctx.ms_root.clone())
                .unwrap()
                .write_skills_batch(&[source])
                .unwrap();
            let before = committed_bundle_revision(&ctx, "committed-source").unwrap();
            let unrelated = crate::core::SkillSpec::new("unrelated-source", "Unrelated source");
            let package =
                with_task_kit(publication_package(&[unrelated], false), "committed-source");
            let expected = package.manifest.meta_skills.clone();
            let installed = apply_selection(
                &ctx,
                package,
                BundleSelection {
                    meta_skills: vec!["selected-kit".into()],
                    ..BundleSelection::default()
                },
            );
            assert!(installed.skills.is_empty());
            assert_eq!(installed.meta_skills, expected);
            assert!(installed.selected_skills_only);
            assert!(ctx.db.get_skill("unrelated-source").unwrap().is_none());
            assert!(!ctx.git.root().join("unrelated-source").exists());
            assert_eq!(
                committed_bundle_revision(&ctx, "committed-source").unwrap(),
                before
            );
        }

        #[test]
        fn complete_task_kit_only_provider_reuses_its_committed_sources() {
            let temp = TempDir::new().unwrap();
            let ctx = publication_context(temp.path());
            let source = crate::core::SkillSpec::new("committed-source", "Committed source");
            crate::storage::TxManager::new(ctx.db.clone(), ctx.git.clone(), ctx.ms_root.clone())
                .unwrap()
                .write_skills_batch(&[source])
                .unwrap();
            let package = with_task_kit(publication_package(&[], false), "committed-source");
            let mut installed = apply_selection(
                &ctx,
                package,
                BundleSelection {
                    all: true,
                    ..BundleSelection::default()
                },
            );
            assert!(installed.skills.is_empty());
            assert!(!installed.selected_skills_only);
            assert!(installed_bundle_complete(&ctx, &installed).unwrap());
            installed.meta_skills = vec![bundled_test_kit(
                "selected-kit",
                "missing-source",
                crate::meta_skills::PinStrategy::LocalInstalled,
            )];
            assert!(!installed_bundle_complete(&ctx, &installed).unwrap());
        }
    }

    fn publication_package(specs: &[crate::core::SkillSpec], canonical: bool) -> BundlePackage {
        publication_package_named(specs, canonical, "test-release")
    }

    fn publication_package_named(
        specs: &[crate::core::SkillSpec],
        canonical: bool,
        id: &str,
    ) -> BundlePackage {
        let manifest = BundleManifest {
            bundle: BundleInfo {
                id: id.into(),
                name: "Test release".into(),
                version: "2.0.0".into(),
                description: None,
                authors: Vec::new(),
                license: None,
                repository: None,
                keywords: Vec::new(),
                ms_version: None,
            },
            skills: specs
                .iter()
                .map(|spec| BundledSkill {
                    name: spec.metadata.id.clone(),
                    path: if canonical {
                        Path::new("skills/by-id").join(&spec.metadata.id)
                    } else {
                        PathBuf::from(&spec.metadata.id)
                    },
                    version: (!spec.metadata.version.trim().is_empty())
                        .then(|| spec.metadata.version.clone()),
                    hash: None,
                    optional: false,
                })
                .collect(),
            meta_skills: Vec::new(),
            dependencies: Vec::new(),
            checksum: None,
            signatures: Vec::new(),
        };
        let files = specs
            .iter()
            .map(|spec| {
                (
                    spec.metadata.id.clone(),
                    vec![
                        (
                            PathBuf::from("SKILL.md"),
                            crate::core::spec_lens::compile_markdown(spec).into_bytes(),
                        ),
                        (
                            PathBuf::from("skill.spec.json"),
                            serde_json::to_vec_pretty(spec).unwrap(),
                        ),
                    ],
                )
            })
            .collect();
        BundlePackage::build_from_files(manifest, &files).unwrap()
    }

    fn publication_record(package: &BundlePackage) -> InstalledBundle {
        let skills: Vec<_> = package
            .manifest
            .skills
            .iter()
            .map(|skill| skill.name.clone())
            .collect();
        InstalledBundle {
            id: package.manifest.bundle.id.clone(),
            version: package.manifest.bundle.version.clone(),
            source: InstallSource::File {
                path: "/offline/test-release.msb".into(),
            },
            installed_at: chrono::Utc::now(),
            skill_paths: registered_skill_paths(package, &skills),
            skills,
            meta_skills: package.manifest.meta_skills.clone(),
            retained_skills: Vec::new(),
            selected_skills_only: false,
            checksum: package.manifest.checksum.clone(),
            dependencies: Vec::new(),
            dependency_base: None,
        }
    }

    fn stage_publication(ctx: &AppContext, package: &BundlePackage) -> BundlePublication {
        let publication = stage_unsealed_publication(ctx, package);
        publication.seal().unwrap();
        publication
    }

    fn stage_unsealed_publication(ctx: &AppContext, package: &BundlePackage) -> BundlePublication {
        let bundle = publication_record(package);
        let ids = bundle.skills.clone();
        let layers = ids
            .iter()
            .map(|id| (id.clone(), crate::core::SkillLayer::Project))
            .collect();
        let before = ids
            .iter()
            .map(|id| (id.clone(), committed_bundle_revision(ctx, id).unwrap()))
            .collect();
        let mut publication =
            BundlePublication::create(ctx.git.root(), package, bundle, ids, layers, before)
                .unwrap();
        for skill in &package.manifest.skills {
            let (entries, _) = bundle_skill_entries(package, skill).unwrap();
            let target = deployment_target(ctx.git.root(), None, skill).unwrap();
            publication
                .stage_directory(ctx.git.root(), &target, |stage| {
                    prepare_bundle_directory(&target, stage, &entries)
                })
                .unwrap();
        }
        publication
    }

    fn bundled_test_kit(
        id: &str,
        source: &str,
        pin: crate::meta_skills::PinStrategy,
    ) -> BundledMetaSkill {
        serialize_bundle_meta_skill(crate::meta_skills::MetaSkill {
            id: id.into(),
            name: format!("{id} task kit"),
            description: "Portable source selection".into(),
            slices: vec![crate::meta_skills::MetaSkillSliceRef {
                skill_id: source.into(),
                slice_ids: Vec::new(),
                level: None,
                priority: 0,
                required: true,
                conditions: Vec::new(),
            }],
            pin_strategy: pin,
            metadata: Default::default(),
            min_context_tokens: 0,
            recommended_context_tokens: 0,
        })
        .unwrap()
    }

    #[test]
    fn publication_preserves_other_bundles_task_kit_pins_and_ownership() {
        let temp = TempDir::new().unwrap();
        let ctx = publication_context(temp.path());
        let mut source = crate::core::SkillSpec::new("shared-source", "Shared source");
        source.metadata.version = "1.0.0".into();
        crate::storage::TxManager::new(ctx.db.clone(), ctx.git.clone(), ctx.ms_root.clone())
            .unwrap()
            .write_skills_batch(std::slice::from_ref(&source))
            .unwrap();
        let mut owner = publication_record(&publication_package_named(
            std::slice::from_ref(&source),
            false,
            "consumer",
        ));
        owner.skills.clear();
        owner.skill_paths.clear();
        owner.meta_skills = vec![bundled_test_kit(
            "team-kit",
            "shared-source",
            crate::meta_skills::PinStrategy::ExactVersion("1.0.0".into()),
        )];
        let mut registry = BundleRegistry::open(ctx.git.root()).unwrap();
        registry.register(owner.clone()).unwrap();

        let mut competing = owner.clone();
        competing.id = "other-owner".into();
        assert!(
            validate_bundle_meta_ownership(&ctx, &[&competing])
                .unwrap_err()
                .to_string()
                .contains("already owned")
        );
        validate_bundle_meta_ownership(&ctx, &[&owner]).unwrap();

        source.metadata.version = "2.0.0".into();
        let package = publication_package_named(&[source], false, "provider");
        let incoming = publication_record(&package);
        let result = validate_bundle_meta_publication(
            &ctx,
            &[&package],
            &BTreeSet::from(["shared-source".into()]),
            &[&incoming],
        );
        assert!(
            result.is_err(),
            "a source update must preserve another kit's exact pin"
        );
        assert_eq!(
            ctx.db
                .get_skill("shared-source")
                .unwrap()
                .unwrap()
                .version
                .as_deref(),
            Some("1.0.0")
        );
        assert!(
            BundleRegistry::load(ctx.git.root())
                .unwrap()
                .get("provider")
                .is_none()
        );
    }

    #[test]
    fn recovery_rejects_a_task_kit_definition_not_in_the_sealed_package() {
        let temp = TempDir::new().unwrap();
        let ctx = publication_context(temp.path());
        let mut source = crate::core::SkillSpec::new("kit-source", "Kit source");
        source.metadata.version = "1.0.0".into();
        let original = publication_package(&[source], false);
        let mut manifest = original.manifest.clone();
        manifest.meta_skills = vec![bundled_test_kit(
            "recovery-kit",
            "kit-source",
            crate::meta_skills::PinStrategy::LocalInstalled,
        )];
        let files = manifest
            .skills
            .iter()
            .map(|skill| {
                (
                    skill.name.clone(),
                    bundle_skill_entries(&original, skill).unwrap().0,
                )
            })
            .collect();
        let package = BundlePackage::build_from_files(manifest, &files).unwrap();
        let mut publication = stage_unsealed_publication(&ctx, &package);
        let mut tampered = package.manifest.meta_skills[0].parse().unwrap();
        tampered.name = "Unverified replacement".into();
        publication.bundle.meta_skills = vec![serialize_bundle_meta_skill(tampered).unwrap()];
        publication.seal().unwrap();
        let error = resume_publication(&ctx, publication).unwrap_err();
        assert!(
            error
                .to_string()
                .contains("definition absent from its verified package"),
            "{error}"
        );
        assert!(ctx.db.get_skill("kit-source").unwrap().is_none());
        assert!(
            BundleRegistry::load(ctx.git.root())
                .unwrap()
                .get("test-release")
                .is_none()
        );
        assert!(!ctx.git.root().join("kit-source").exists());
    }

    #[test]
    fn catalog_bundle_creation_filters_roots_and_keeps_their_prerequisites() {
        use clap::Parser;

        #[derive(Parser)]
        struct CreateCli {
            #[command(flatten)]
            create: BundleCreateArgs,
        }

        let temp = TempDir::new().unwrap();
        let ctx = publication_context(temp.path());
        let mut release = crate::core::SkillSpec::new("release", "Release");
        release.metadata.version = "1.0.0".into();
        release.metadata.tags = vec!["Rust".into()];
        release.metadata.requires = vec!["helper".into()];
        let helper = crate::core::SkillSpec::new("helper", "Helper");
        let mut draft = crate::core::SkillSpec::new("draft", "Draft");
        draft.metadata.tags = vec!["rust".into()];
        let mut retired = crate::core::SkillSpec::new("retired", "Retired");
        retired.metadata.tags = vec!["rust".into()];
        crate::storage::TxManager::new(ctx.db.clone(), ctx.git.clone(), ctx.ms_root.clone())
            .unwrap()
            .write_skills_batch(&[release, helper, draft, retired])
            .unwrap();
        ctx.db.update_skill_quality("release", 0.8).unwrap();
        ctx.db.update_skill_quality("retired", 0.9).unwrap();
        ctx.db.update_skill_quality("draft", 0.79).unwrap();
        ctx.db
            .update_skill_deprecation("retired", true, None)
            .unwrap();

        let mut args = CreateCli::parse_from([
            "test",
            "curated",
            "--tags",
            " RUST ,docs",
            "--min-quality",
            "0.8",
        ])
        .create;
        let output = temp.path().join("curated.msb");
        args.output = Some(output.clone());
        run_create(&ctx, &args).unwrap();
        let package = BundlePackage::from_bytes(&fs::read(output).unwrap()).unwrap();
        package.verify().unwrap();
        let ids: Vec<_> = package
            .manifest
            .skills
            .iter()
            .map(|skill| skill.name.as_str())
            .collect();
        assert_eq!(ids, ["helper", "release"]);
        assert_eq!(package.manifest.skills[0].version, None);
        assert_eq!(package.manifest.skills[1].version.as_deref(), Some("1.0.0"));
        assert_eq!(
            catalog_bundle_roots(&ctx.db, &[], None).unwrap(),
            ["draft", "helper", "release"]
        );
        args.output = Some(temp.path().join("empty.msb"));
        args.tags = vec!["missing".into()];
        assert!(run_create(&ctx, &args).is_err());
        assert!(!args.output.unwrap().exists());
        assert!(catalog_bundle_roots(&ctx.db, &[", ".into()], None).is_err());
        assert!(catalog_bundle_roots(&ctx.db, &[], Some(f32::NAN)).is_err());
        assert!(
            CreateCli::try_parse_from(["test", "x", "--skills", "root", "--tags", "rust"]).is_err()
        );
        assert!(CreateCli::try_parse_from(["test", "x", "--all", "--from-dir", "."]).is_err());
    }

    #[test]
    fn indexed_bundle_closure_rejects_missing_requirements_and_cycles() {
        let temp = TempDir::new().unwrap();
        let ctx = publication_context(temp.path());
        let mut root = crate::core::SkillSpec::new("root", "Root");
        root.metadata.requires = vec!["missing-bundle-capability".into()];
        let tx =
            crate::storage::TxManager::new(ctx.db.clone(), ctx.git.clone(), ctx.ms_root.clone())
                .unwrap();
        tx.write_skills_batch(std::slice::from_ref(&root)).unwrap();
        let error = indexed_bundle_selection(&ctx, &["root".into()])
            .err()
            .unwrap();
        assert!(
            error
                .to_string()
                .contains("root requires missing-bundle-capability")
        );
        root.metadata.requires = vec!["leaf".into()];
        let mut leaf = crate::core::SkillSpec::new("leaf", "Leaf");
        leaf.metadata.requires = vec!["root".into()];
        tx.write_skills_batch(&[root, leaf]).unwrap();
        let error = indexed_bundle_selection(&ctx, &["root".into()])
            .err()
            .unwrap();
        assert!(error.to_string().contains("dependency cycle"));
    }

    #[test]
    fn selective_bundle_closure_respects_exact_ids_and_self_provided_capabilities() {
        let temp = TempDir::new().unwrap();
        let ctx = publication_context(temp.path());
        let mut root = crate::core::SkillSpec::new("root", "Root");
        root.metadata.requires = vec!["foundation".into(), "local-capability".into()];
        root.metadata.provides = vec!["local-capability".into()];
        let foundation = crate::core::SkillSpec::new("foundation", "Foundation");
        let mut impostor = crate::core::SkillSpec::new("unrelated", "Unrelated");
        impostor.metadata.provides = vec!["foundation".into(), "local-capability".into()];
        impostor.metadata.requires = vec!["missing-unrelated-prerequisite".into()];
        let source = InstallSource::File {
            path: "release.msb".into(),
        };
        let candidate = UpdateCandidate {
            package: publication_package(&[root, foundation, impostor], false),
            source: source.clone(),
            dependency_base: source,
        };
        let selected = expand_bundle_skill_selection(
            &ctx,
            &candidate,
            &DependencyPlan::default(),
            &["root".into()],
        )
        .unwrap();
        assert_eq!(selected, ["foundation", "root"]);
        preflight_bundle_resolution(&ctx, &[(&candidate.package, &selected)]).unwrap();
    }

    #[test]
    fn selective_bundle_closure_uses_viable_providers_across_pending_packages() {
        use crate::core::skill::{IncludePosition, IncludeTarget, SkillInclude};

        let temp = TempDir::new().unwrap();
        let ctx = publication_context(temp.path());
        let mut root = crate::core::SkillSpec::new("root", "Root");
        root.metadata.requires = vec!["portable-capability".into()];
        let provider = |id: &str| {
            let mut spec = crate::core::SkillSpec::new(id, id);
            spec.metadata.provides = vec!["portable-capability".into()];
            spec
        };
        let mut cyclic = provider("a-cyclic");
        cyclic.metadata.requires = vec!["root".into()];
        let mut missing = provider("b-missing");
        missing.metadata.requires = vec!["missing-provider-prerequisite".into()];
        let mut unresolved = provider("c-unresolved");
        unresolved.extends = Some("missing-parent".into());
        let mut composed = provider("d-composed");
        composed.extends = Some("broken-base".into());
        composed.metadata.requires = vec!["env:OPTIONAL_PROVIDER_CONTEXT".into()];
        let mut broken_base = crate::core::SkillSpec::new("broken-base", "Broken base");
        broken_base.metadata.requires = vec!["missing-base-prerequisite".into()];
        let mut usable = provider("z-usable");
        usable.extends = Some("base".into());
        usable.includes.push(SkillInclude {
            skill: "rules".into(),
            id_namespace: None,
            into: IncludeTarget::Rules,
            prefix: None,
            sections: None,
            position: IncludePosition::Append,
        });
        let base = crate::core::SkillSpec::new("base", "Base");
        let mut rules = crate::core::SkillSpec::new("rules", "Rules");
        rules.metadata.requires = vec!["helper".into()];
        let helper = crate::core::SkillSpec::new("helper", "Helper");
        let root_package = publication_package(
            &[root, cyclic, missing, unresolved, composed, broken_base],
            false,
        );
        let providers =
            publication_package_named(&[usable, base, rules, helper], false, "providers");

        for packages in [
            vec![&root_package, &providers],
            vec![&providers, &root_package],
        ] {
            let selected =
                expand_bundle_package_selection(&ctx, &packages, &["root".into()], &HashSet::new())
                    .unwrap();
            assert_eq!(
                selected.into_iter().collect::<Vec<_>>(),
                ["base", "helper", "root", "rules", "z-usable"]
            );
        }
    }

    #[test]
    fn bundle_provider_planning_preserves_exact_ids_and_aliases() {
        let temp = TempDir::new().unwrap();
        let ctx = publication_context(temp.path());
        let foundation = crate::core::SkillSpec::new("foundation", "Foundation");
        crate::storage::TxManager::new(ctx.db.clone(), ctx.git.clone(), ctx.ms_root.clone())
            .unwrap()
            .write_skills_batch(std::slice::from_ref(&foundation))
            .unwrap();
        ctx.db
            .upsert_alias(
                "legacy-foundation",
                "foundation",
                "manual",
                "2026-01-01T00:00:00Z",
            )
            .unwrap();
        for reference in ["foundation", "legacy-foundation"] {
            for missing in [false, true] {
                let mut root = crate::core::SkillSpec::new("root", "Root");
                root.metadata.requires = vec![reference.into()];
                root.metadata.provides = vec![reference.into()];
                let mut exact = foundation.clone();
                if missing {
                    exact.metadata.requires = vec!["missing-exact-prerequisite".into()];
                }
                let mut impostor = crate::core::SkillSpec::new("impostor", "Impostor");
                impostor.metadata.provides = vec![reference.into()];
                let package = publication_package(&[root, exact, impostor], false);
                let selected = expand_bundle_package_selection(
                    &ctx,
                    &[&package],
                    &["root".into()],
                    &HashSet::new(),
                );
                if missing {
                    assert!(
                        selected
                            .unwrap_err()
                            .to_string()
                            .contains("missing-exact-prerequisite")
                    );
                } else {
                    assert_eq!(
                        selected.unwrap().into_iter().collect::<Vec<_>>(),
                        ["foundation", "root"]
                    );
                }
            }
        }
    }

    #[test]
    fn bundle_composition_sources_do_not_create_runtime_dependency_cycles() {
        let temp = TempDir::new().unwrap();
        let ctx = publication_context(temp.path());
        let mut root = crate::core::SkillSpec::new("root", "Root");
        root.extends = Some("parent".into());
        root.metadata.requires = vec!["helper".into()];
        let mut parent = crate::core::SkillSpec::new("parent", "Parent");
        parent.metadata.requires = vec!["root".into()];
        let helper = crate::core::SkillSpec::new("helper", "Helper");
        let package = publication_package(&[root, parent, helper], false);
        let selected =
            expand_bundle_package_selection(&ctx, &[&package], &["root".into()], &HashSet::new())
                .unwrap();
        assert_eq!(
            selected.into_iter().collect::<Vec<_>>(),
            ["helper", "parent", "root"]
        );

        let mut root = crate::core::SkillSpec::new("root", "Root");
        root.metadata.requires = vec!["root".into()];
        root.metadata.provides = vec!["root".into()];
        let package = publication_package(&[root], false);
        assert!(
            expand_bundle_package_selection(&ctx, &[&package], &["root".into()], &HashSet::new())
                .unwrap_err()
                .to_string()
                .contains("dependency cycle")
        );
    }

    #[test]
    fn bundle_provider_planning_respects_retirements_and_active_replacements() {
        let temp = TempDir::new().unwrap();
        let ctx = publication_context(temp.path());
        let tx =
            crate::storage::TxManager::new(ctx.db.clone(), ctx.git.clone(), ctx.ms_root.clone())
                .unwrap();
        let mut retired = crate::core::SkillSpec::new("a-retired", "Retired");
        retired.metadata.provides = vec!["portable-capability".into()];
        retired.metadata.requires = vec!["portable-capability".into()];
        tx.write_skills_batch(std::slice::from_ref(&retired))
            .unwrap();
        ctx.db
            .update_skill_deprecation("a-retired", true, Some("retired locally"))
            .unwrap();
        let mut root = crate::core::SkillSpec::new("root", "Root");
        root.metadata.requires = vec!["portable-capability".into()];
        let mut live = crate::core::SkillSpec::new("z-live", "Live");
        live.metadata.provides = vec!["portable-capability".into(), "a-retired".into()];

        for incoming_retired in [false, true] {
            let mut specs = vec![root.clone(), live.clone()];
            if incoming_retired {
                specs.push(retired.clone());
            }
            let package = publication_package(&specs, false);
            let selected = expand_bundle_package_selection(
                &ctx,
                &[&package],
                &["root".into()],
                &HashSet::new(),
            )
            .unwrap();
            assert_eq!(selected.into_iter().collect::<Vec<_>>(), ["root", "z-live"]);
        }

        let mut composed = crate::core::SkillSpec::new("composed", "Composed");
        composed.extends = Some("a-retired".into());
        let package = publication_package(&[composed], false);
        let selected = expand_bundle_package_selection(
            &ctx,
            &[&package],
            &["composed".into()],
            &HashSet::new(),
        )
        .unwrap();
        assert_eq!(selected.into_iter().collect::<Vec<_>>(), ["composed"]);

        root.metadata.requires = vec!["a-retired".into()];
        let package = publication_package(&[root.clone(), live.clone()], false);
        assert!(
            expand_bundle_package_selection(&ctx, &[&package], &["root".into()], &HashSet::new())
                .unwrap_err()
                .to_string()
                .contains("deprecated")
        );

        let mut replacement = crate::core::SkillSpec::new("replacement", "Replacement");
        tx.write_skills_batch(std::slice::from_ref(&replacement))
            .unwrap();
        ctx.db
            .upsert_alias(
                "a-retired",
                "replacement",
                "deprecated",
                "2026-01-01T00:00:00Z",
            )
            .unwrap();
        replacement.metadata.requires = vec!["helper".into()];
        let helper = crate::core::SkillSpec::new("helper", "Helper");
        let package = publication_package(
            &[
                root,
                live,
                replacement.clone(),
                helper.clone(),
                retired.clone(),
            ],
            false,
        );
        let selected =
            expand_bundle_package_selection(&ctx, &[&package], &["root".into()], &HashSet::new())
                .unwrap();
        assert_eq!(
            selected.into_iter().collect::<Vec<_>>(),
            ["helper", "replacement", "root"]
        );

        let mut composed = crate::core::SkillSpec::new("composed", "Composed");
        composed.extends = Some("a-retired".into());
        let package = publication_package(&[composed, retired, replacement, helper], false);
        let selected = expand_bundle_package_selection(
            &ctx,
            &[&package],
            &["composed".into()],
            &HashSet::new(),
        )
        .unwrap()
        .into_iter()
        .collect::<Vec<_>>();
        assert_eq!(selected, ["composed", "helper", "replacement"]);
        preflight_bundle_resolution(&ctx, &[(&package, &selected)]).unwrap();
    }

    #[test]
    fn bundle_closure_rejects_cycles_before_installing() {
        let temp = TempDir::new().unwrap();
        let ctx = publication_context(temp.path());
        let mut root = crate::core::SkillSpec::new("root", "Root");
        root.metadata.requires = vec!["base".into()];
        let mut base = crate::core::SkillSpec::new("base", "Base");
        base.metadata.requires = vec!["root".into()];
        let source = InstallSource::File {
            path: "release.msb".into(),
        };
        let candidate = UpdateCandidate {
            package: publication_package(&[root, base], false),
            source: source.clone(),
            dependency_base: source,
        };
        for selected in [Vec::new(), vec!["root".to_string()]] {
            let error = expand_bundle_skill_selection(
                &ctx,
                &candidate,
                &DependencyPlan::default(),
                &selected,
            )
            .unwrap_err();
            assert!(error.to_string().contains("dependency cycle"));
        }
        assert!(ctx.db.get_skill("root").unwrap().is_none());
        assert!(ctx.db.get_skill("base").unwrap().is_none());
    }

    #[test]
    fn bundle_closure_rejects_missing_skill_requirements_before_installing() {
        let temp = TempDir::new().unwrap();
        let ctx = publication_context(temp.path());
        let mut root = crate::core::SkillSpec::new("root", "Root");
        root.metadata.requires = vec!["unavailable-bundle-capability".into()];
        let source = InstallSource::File {
            path: "release.msb".into(),
        };
        let candidate = UpdateCandidate {
            package: publication_package(&[root], false),
            source: source.clone(),
            dependency_base: source,
        };
        for selected in [Vec::new(), vec!["root".to_string()]] {
            let error = expand_bundle_skill_selection(
                &ctx,
                &candidate,
                &DependencyPlan::default(),
                &selected,
            )
            .unwrap_err();
            assert!(
                error.to_string().contains(
                    "missing required skill or capability 'unavailable-bundle-capability'"
                )
            );
        }
        assert!(ctx.db.get_skill("root").unwrap().is_none());
    }

    #[test]
    fn bundle_closure_traverses_installed_and_pending_capability_providers() {
        for pending in [false, true] {
            let temp = TempDir::new().unwrap();
            let ctx = publication_context(temp.path());
            let mut root = crate::core::SkillSpec::new("root", "Root");
            root.metadata.requires = vec!["external-capability".into()];
            let helper = crate::core::SkillSpec::new("helper", "Helper");
            let unrelated = crate::core::SkillSpec::new("unrelated", "Unrelated");
            let mut provider = crate::core::SkillSpec::new("provider", "Provider");
            provider.metadata.provides = vec!["external-capability".into()];
            provider.metadata.requires = vec!["helper".into()];
            let source = InstallSource::File {
                path: "release.msb".into(),
            };
            let candidate = UpdateCandidate {
                package: publication_package(&[root, helper, unrelated], false),
                source: source.clone(),
                dependency_base: source.clone(),
            };
            let tx = crate::storage::TxManager::new(
                ctx.db.clone(),
                ctx.git.clone(),
                ctx.ms_root.clone(),
            )
            .unwrap();
            for missing in [false, true] {
                if missing {
                    provider.metadata.requires = vec!["missing-transitive-capability".into()];
                }
                let mut dependencies = DependencyPlan::default();
                if pending {
                    dependencies.pending.push(PlannedDependency {
                        candidate: UpdateCandidate {
                            package: publication_package(std::slice::from_ref(&provider), false),
                            source: source.clone(),
                            dependency_base: source.clone(),
                        },
                        installed: None,
                    });
                } else {
                    tx.write_skills_batch(std::slice::from_ref(&provider))
                        .unwrap();
                }
                for selected in [Vec::new(), vec!["root".to_string()]] {
                    let result =
                        expand_bundle_skill_selection(&ctx, &candidate, &dependencies, &selected);
                    if missing {
                        assert!(
                            result
                                .unwrap_err()
                                .to_string()
                                .contains("missing-transitive-capability")
                        );
                    } else if selected.is_empty() {
                        assert!(
                            result.unwrap().is_empty(),
                            "preserve the all-skills sentinel"
                        );
                    } else {
                        assert_eq!(result.unwrap(), ["helper", "root"]);
                    }
                }
            }
            assert!(ctx.db.get_skill("root").unwrap().is_none());
            assert!(ctx.db.get_skill("helper").unwrap().is_none());
        }
    }

    #[test]
    fn selective_bundle_closure_defers_unselected_parse_errors() {
        let temp = TempDir::new().unwrap();
        let ctx = publication_context(temp.path());
        for required in [false, true] {
            let mut root = crate::core::SkillSpec::new("root", "Root");
            if required {
                root.metadata.requires = vec!["broken".into()];
            }
            let broken = crate::core::SkillSpec::new("broken", "Broken");
            let original = publication_package(&[root, broken], false);
            let mut files = HashMap::new();
            for skill in &original.manifest.skills {
                let (mut entries, _) = bundle_skill_entries(&original, skill).unwrap();
                if skill.name == "broken" {
                    entries
                        .iter_mut()
                        .find(|(path, _)| path == Path::new("skill.spec.json"))
                        .unwrap()
                        .1 = b"{invalid canonical package".to_vec();
                }
                files.insert(skill.name.clone(), entries);
            }
            let mut manifest = original.manifest.clone();
            for skill in &mut manifest.skills {
                skill.hash = None;
            }
            manifest.checksum = None;
            let package = BundlePackage::build_from_files(manifest, &files).unwrap();
            package.verify().unwrap();
            let source = InstallSource::File {
                path: "release.msb".into(),
            };
            let candidate = UpdateCandidate {
                package,
                source: source.clone(),
                dependency_base: source,
            };
            let selection = expand_bundle_skill_selection(
                &ctx,
                &candidate,
                &DependencyPlan::default(),
                &["root".into()],
            );
            if required {
                assert!(selection.unwrap_err().to_string().contains("broken"));
            } else {
                let selection = selection.unwrap();
                assert_eq!(selection, ["root"]);
                preflight_bundle_resolution(&ctx, &[(&candidate.package, &selection)]).unwrap();
            }
            for selected in [Vec::new(), vec!["broken".to_string()]] {
                assert!(
                    expand_bundle_skill_selection(
                        &ctx,
                        &candidate,
                        &DependencyPlan::default(),
                        &selected,
                    )
                    .unwrap_err()
                    .to_string()
                    .contains("broken")
                );
            }
        }
    }

    #[test]
    fn bundle_staging_retires_upstream_files_and_preserves_local_content() {
        let temp = TempDir::new().unwrap();
        let target = temp.path().join("target");
        fs::create_dir_all(target.join("references")).unwrap();
        fs::write(target.join("SKILL.md"), "old skill").unwrap();
        fs::write(target.join("references/retired.txt"), "old reference").unwrap();
        fs::write(target.join("skill.spec.json"), "stale generated sidecar").unwrap();
        fs::write(target.join("notes.txt"), "local notes").unwrap();
        fs::write(target.join("references/local.bin"), [0, 128, 255]).unwrap();
        let baseline = HashMap::from([
            (PathBuf::from("SKILL.md"), hash_bytes(b"old skill")),
            (
                PathBuf::from("references/retired.txt"),
                hash_bytes(b"old reference"),
            ),
        ]);
        write_bundle_meta(&target, &baseline).unwrap();
        let stage = temp.path().join("stage");
        prepare_bundle_directory(
            &target,
            &stage,
            &[(PathBuf::from("SKILL.md"), b"new skill".to_vec())],
        )
        .unwrap();
        assert!(!stage.join("references/retired.txt").exists());
        assert!(!stage.join("skill.spec.json").exists());
        assert_eq!(
            fs::read_to_string(stage.join("notes.txt")).unwrap(),
            "local notes"
        );
        assert_eq!(
            fs::read(stage.join("references/local.bin")).unwrap(),
            [0, 128, 255]
        );
        assert_eq!(
            fs::read_to_string(target.join("SKILL.md")).unwrap(),
            "old skill"
        );
        assert_eq!(
            fs::read_to_string(target.join("references/retired.txt")).unwrap(),
            "old reference"
        );
    }

    #[test]
    fn staging_path_conflict_keeps_all_original_files_intact() {
        let temp = TempDir::new().unwrap();
        let target = temp.path().join("target");
        fs::create_dir_all(&target).unwrap();
        fs::write(target.join("SKILL.md"), "old skill").unwrap();
        fs::write(target.join("references"), "local file").unwrap();
        let entries = vec![
            (PathBuf::from("SKILL.md"), b"new skill".to_vec()),
            (
                PathBuf::from("references/new.txt"),
                b"new reference".to_vec(),
            ),
        ];
        let error =
            prepare_bundle_directory(&target, &temp.path().join("stage"), &entries).unwrap_err();
        assert!(error.to_string().contains("local-only"));
        assert_eq!(
            fs::read_to_string(target.join("SKILL.md")).unwrap(),
            "old skill"
        );
        assert_eq!(
            fs::read_to_string(target.join("references")).unwrap(),
            "local file"
        );
    }

    #[test]
    fn unresolved_bundle_graph_is_rejected_before_a_publication_is_sealed() {
        let temp = TempDir::new().unwrap();
        let ctx = publication_context(temp.path());
        let mut child = crate::core::SkillSpec::new("child", "Child");
        child.extends = Some("missing-parent".into());
        let package = publication_package(&[child.clone()], false);
        let record = publication_record(&package);
        let (entries, _) = bundle_skill_entries(&package, &package.manifest.skills[0]).unwrap();
        let result = publish_bundle_directories(
            &ctx,
            &package,
            record,
            &["child".into()],
            Some(crate::core::SkillLayer::Project),
            vec![(ctx.git.root().join("child"), entries)],
        );
        assert!(result.unwrap_err().to_string().contains("missing-parent"));
        assert!(
            crate::bundler::publication::pending(ctx.git.root())
                .unwrap()
                .is_empty()
        );
        assert!(!ctx.git.root().join("child").exists());
        assert!(ctx.db.get_skill("child").unwrap().is_none());

        let parent = crate::core::SkillSpec::new("missing-parent", "Parent");
        let complete = publication_package(&[parent, child.clone()], false);
        preflight_bundle_resolution(&ctx, &[(&complete, &[])]).unwrap();
        let restricted = vec!["child".to_string()];
        assert!(preflight_bundle_resolution(&ctx, &[(&complete, &restricted)]).is_err());

        let mut parent = crate::core::SkillSpec::new("missing-parent", "Parent");
        parent.extends = Some("child".into());
        let cycle = publication_package(&[parent, child], false);
        assert!(preflight_bundle_resolution(&ctx, &[(&cycle, &[])]).is_err());
    }

    #[test]
    fn bundle_preflight_checks_existing_dependents_against_the_replacement() {
        let temp = TempDir::new().unwrap();
        let ctx = publication_context(temp.path());
        let base = crate::core::SkillSpec::new("base", "Base");
        let mut child = crate::core::SkillSpec::new("child", "Child");
        child.extends = Some("base".into());
        crate::storage::TxManager::new(ctx.db.clone(), ctx.git.clone(), ctx.ms_root.clone())
            .unwrap()
            .write_skills_batch(&[base.clone(), child])
            .unwrap();
        let mut replacement = base;
        replacement.extends = Some("child".into());
        let package = publication_package(&[replacement], false);
        let error = preflight_bundle_resolution(&ctx, &[(&package, &[])]).unwrap_err();
        assert!(error.to_string().contains("unresolved"));
        assert!(
            crate::bundler::publication::pending(ctx.git.root())
                .unwrap()
                .is_empty()
        );
    }

    #[test]
    fn coordinated_bundle_recovery_resumes_the_exact_group_at_every_boundary() {
        for canonical in [false, true] {
            for checkpoint in 0..=5 {
                let temp = TempDir::new().unwrap();
                let ctx = publication_context(temp.path());
                let _lock = GlobalLock::acquire(&ctx.ms_root).unwrap();
                let base = crate::core::SkillSpec::new("group-base", "Group base");
                let mut derived = crate::core::SkillSpec::new("group-derived", "Group derived");
                derived.extends = Some(base.metadata.id.clone());
                // The first member cannot resolve without the later member.
                // Recovery must validate the whole overlay before publication.
                let packages = [
                    publication_package_named(&[derived], canonical, "a-derived"),
                    publication_package_named(&[base], canonical, "z-base"),
                ];
                let members = packages
                    .iter()
                    .map(|package| stage_unsealed_publication(&ctx, package))
                    .collect();
                let mut group = BundlePublication::coordinate(ctx.git.root(), members).unwrap();
                group.seal().unwrap();
                assert_eq!(
                    crate::bundler::publication::pending(ctx.git.root())
                        .unwrap()
                        .len(),
                    1
                );
                if checkpoint >= 1 {
                    group.deploy(ctx.git.root()).unwrap();
                }
                if checkpoint >= 2 {
                    group.companions[0].deploy(ctx.git.root()).unwrap();
                }
                if checkpoint >= 3 {
                    group.seal().unwrap();
                }
                if checkpoint >= 4 {
                    let inputs = group
                        .members()
                        .zip(&packages)
                        .map(|(member, package)| BundleSkillPublication {
                            package,
                            skill_ids: &member.skill_ids,
                            layers: &member.layers,
                            installed: &member.bundle,
                        })
                        .collect::<Vec<_>>();
                    persist_bundle_skill_set(&ctx, &inputs).unwrap();
                }
                if checkpoint >= 5 {
                    group.companions[0].phase = PublicationPhase::Indexed;
                    group.set_phase(PublicationPhase::Indexed).unwrap();
                    BundleRegistry::open(ctx.git.root())
                        .unwrap()
                        .register(group.bundle.clone())
                        .unwrap();
                }
                drop(group);
                // Source paths do not exist: replay must use sealed packages.
                recover_publications(&ctx).unwrap();
                assert!(
                    crate::bundler::publication::pending(ctx.git.root())
                        .unwrap()
                        .is_empty()
                );
                let registry = BundleRegistry::open(ctx.git.root()).unwrap();
                for (id, skill) in [("a-derived", "group-derived"), ("z-base", "group-base")] {
                    assert_eq!(registry.get(id).unwrap().version, "2.0.0");
                    assert!(ctx.db.get_skill(skill).unwrap().is_some());
                    assert!(ctx.git.read_committed_skill(skill).unwrap().is_some());
                }
                let spec = ctx
                    .git
                    .read_committed_skill("group-derived")
                    .unwrap()
                    .unwrap();
                let repository =
                    crate::core::resolution::DbSkillRepository::with_archive(&ctx.db, &ctx.git);
                crate::core::resolution::resolve_full(&spec, &repository).unwrap();
            }
        }
    }

    #[test]
    fn bundle_recovery_does_not_select_unrelated_members_when_only_retained_skills_remain() {
        let temp = TempDir::new().unwrap();
        let ctx = publication_context(temp.path());
        let retained = crate::core::SkillSpec::new("retained-member", "Retained member");
        crate::storage::TxManager::new(ctx.db.clone(), ctx.git.clone(), ctx.ms_root.clone())
            .unwrap()
            .write_skills_batch(&[retained.clone()])
            .unwrap();
        let _lock = GlobalLock::acquire(&ctx.ms_root).unwrap();
        let original = publication_package(&[retained.clone()], true);
        let mut previous = publication_record(&original);
        previous.version = "1.0.0".into();
        previous.selected_skills_only = true;
        BundleRegistry::open(ctx.git.root())
            .unwrap()
            .register(previous.clone())
            .unwrap();
        let mut unrelated = crate::core::SkillSpec::new("unrelated-member", "Unselected member");
        unrelated.extends = Some("unavailable-unselected-parent".into());
        let package = publication_package(&[unrelated], true);
        let mut desired = previous;
        desired.version = "2.0.0".into();
        desired.checksum = package.manifest.checksum.clone();
        desired.retained_skills = desired.skills.clone();
        let member = BundlePublication::create(
            ctx.git.root(),
            &package,
            desired,
            Vec::new(),
            HashMap::new(),
            HashMap::new(),
        )
        .unwrap();
        let group = BundlePublication::coordinate(ctx.git.root(), vec![member]).unwrap();
        group.seal().unwrap();
        drop(group);
        recover_publications(&ctx).unwrap();
        let registry = BundleRegistry::open(ctx.git.root()).unwrap();
        let installed = registry.get("test-release").unwrap();
        assert_eq!(installed.version, "2.0.0");
        assert_eq!(installed.skills, ["retained-member"]);
        assert_eq!(installed.retained_skills, ["retained-member"]);
        assert!(installed.selected_skills_only);
        assert!(ctx.db.get_skill("unrelated-member").unwrap().is_none());
        assert_eq!(
            serde_json::to_value(
                ctx.git
                    .read_committed_skill("retained-member")
                    .unwrap()
                    .unwrap()
            )
            .unwrap(),
            serde_json::to_value(retained).unwrap()
        );
        assert!(
            crate::bundler::publication::pending(ctx.git.root())
                .unwrap()
                .is_empty()
        );
    }

    #[test]
    fn coordinated_bundle_recovery_preserves_a_later_member_edit() {
        let temp = TempDir::new().unwrap();
        let ctx = publication_context(temp.path());
        let _lock = GlobalLock::acquire(&ctx.ms_root).unwrap();
        let packages = [
            publication_package_named(
                &[crate::core::SkillSpec::new("first-member", "First")],
                true,
                "first-bundle",
            ),
            publication_package_named(
                &[crate::core::SkillSpec::new("last-member", "Last")],
                true,
                "last-bundle",
            ),
        ];
        let members = packages
            .iter()
            .map(|package| stage_unsealed_publication(&ctx, package))
            .collect();
        let mut group = BundlePublication::coordinate(ctx.git.root(), members).unwrap();
        group.seal().unwrap();
        group.deploy(ctx.git.root()).unwrap();
        group.companions[0].deploy(ctx.git.root()).unwrap();
        group.seal().unwrap();
        let source = ctx.git.skill_path("last-member").unwrap().join("SKILL.md");
        fs::write(&source, "local edit after coordinated deployment").unwrap();
        drop(group);
        let error = recover_publications(&ctx).unwrap_err();
        assert!(error.to_string().contains("changed"));
        assert_eq!(
            fs::read_to_string(source).unwrap(),
            "local edit after coordinated deployment"
        );
        assert!(ctx.db.get_skill("first-member").unwrap().is_none());
        assert_eq!(
            BundleRegistry::open(ctx.git.root()).unwrap().list().count(),
            0
        );
        assert_eq!(
            crate::bundler::publication::pending(ctx.git.root())
                .unwrap()
                .len(),
            1
        );
    }

    #[test]
    fn bundle_recovery_resumes_deploy_commit_index_and_registry_checkpoints() {
        for canonical in [false, true] {
            for checkpoint in 0..=3 {
                let temp = TempDir::new().unwrap();
                let ctx = publication_context(temp.path());
                let _lock = GlobalLock::acquire(&ctx.ms_root).unwrap();
                let spec = crate::core::SkillSpec::new("recoverable", "Recoverable");
                let package = publication_package(&[spec.clone()], canonical);
                let mut publication = stage_publication(&ctx, &package);
                publication.deploy(ctx.git.root()).unwrap();
                if checkpoint >= 1 {
                    persist_bundle_skills(
                        &ctx,
                        &package,
                        &publication.skill_ids,
                        &publication.layers,
                        &publication.bundle,
                    )
                    .unwrap();
                }
                if checkpoint >= 2 {
                    publication.set_phase(PublicationPhase::Indexed).unwrap();
                }
                if checkpoint >= 3 {
                    BundleRegistry::open(ctx.git.root())
                        .unwrap()
                        .register(publication.bundle.clone())
                        .unwrap();
                }
                drop(publication);
                recover_publications(&ctx).unwrap();
                assert!(
                    crate::bundler::publication::pending(ctx.git.root())
                        .unwrap()
                        .is_empty()
                );
                assert_eq!(
                    ctx.db.get_skill("recoverable").unwrap().unwrap().name,
                    "Recoverable"
                );
                assert_eq!(
                    ctx.git
                        .read_committed_skill("recoverable")
                        .unwrap()
                        .unwrap()
                        .metadata
                        .id,
                    spec.metadata.id
                );
                assert_eq!(
                    BundleRegistry::open(ctx.git.root())
                        .unwrap()
                        .get("test-release")
                        .unwrap()
                        .version,
                    "2.0.0"
                );
            }
        }
    }

    #[test]
    fn bundle_recovery_preserves_edits_made_after_a_crash() {
        for canonical in [false, true] {
            let temp = TempDir::new().unwrap();
            let ctx = publication_context(temp.path());
            let spec = crate::core::SkillSpec::new("edited", "Edited");
            let package = publication_package(&[spec], canonical);
            let mut publication = stage_publication(&ctx, &package);
            publication.deploy(ctx.git.root()).unwrap();
            let target =
                deployment_target(ctx.git.root(), None, &package.manifest.skills[0]).unwrap();
            fs::write(target.join("SKILL.md"), "post-crash user edit").unwrap();
            drop(publication);
            let error = recover_publications(&ctx).unwrap_err();
            assert!(error.to_string().contains("changed"));
            assert_eq!(
                fs::read_to_string(target.join("SKILL.md")).unwrap(),
                "post-crash user edit"
            );
            assert_eq!(
                crate::bundler::publication::pending(ctx.git.root())
                    .unwrap()
                    .len(),
                1
            );
            assert!(
                BundleRegistry::open(ctx.git.root())
                    .unwrap()
                    .get("test-release")
                    .is_none()
            );
        }
    }

    // ==================== Helper Function Tests ====================

    #[test]
    fn bundle_entry_decoder_normalizes_aliases_and_rejects_invalid_lengths() {
        let name = b"./skill.spec.json";
        let mut bytes = Vec::new();
        bytes.extend_from_slice(&(name.len() as u64).to_be_bytes());
        bytes.extend_from_slice(name);
        bytes.extend_from_slice(&2u64.to_be_bytes());
        bytes.extend_from_slice(b"{}");
        let entries = decode_blob_entries(&bytes).unwrap();
        assert_eq!(entries[0].0, Path::new("skill.spec.json"));
        assert_eq!(
            bundle_entry_text(&entries, "skill.spec.json").unwrap(),
            Some("{}")
        );

        assert!(decode_blob_entries(&u64::MAX.to_be_bytes()).is_err());
        bytes.truncate(8 + name.len());
        bytes.extend_from_slice(&u64::MAX.to_be_bytes());
        assert!(decode_blob_entries(&bytes).is_err());
        let mut cursor = usize::MAX;
        assert!(read_slice(&[], &mut cursor, 1).is_err());
        assert!(read_u64(&[], &mut cursor).is_err());
        assert!(ensure_relative(Path::new("../skill.spec.json")).is_err());
        assert!(ensure_safe_id("Bad name").is_err());
        assert!(ensure_safe_id(".").is_err());
        assert!(ensure_safe_id("portable-procedure").is_ok());
    }

    #[test]
    fn test_normalize_skill_list_simple() {
        let input = vec!["skill1".to_string(), "skill2".to_string()];
        let result = normalize_skill_list(&input);
        assert_eq!(result, vec!["skill1", "skill2"]);
    }

    #[test]
    fn test_normalize_skill_list_comma_separated() {
        let input = vec!["skill1,skill2,skill3".to_string()];
        let result = normalize_skill_list(&input);
        assert_eq!(result, vec!["skill1", "skill2", "skill3"]);
    }

    #[test]
    fn test_normalize_skill_list_mixed() {
        let input = vec!["skill1,skill2".to_string(), "skill3".to_string()];
        let result = normalize_skill_list(&input);
        assert_eq!(result, vec!["skill1", "skill2", "skill3"]);
    }

    #[test]
    fn test_normalize_skill_list_trims_whitespace() {
        let input = vec![" skill1 , skill2 ".to_string()];
        let result = normalize_skill_list(&input);
        assert_eq!(result, vec!["skill1", "skill2"]);
    }

    #[test]
    fn test_normalize_skill_list_deduplicates() {
        let input = vec!["skill1,skill2,skill1".to_string()];
        let result = normalize_skill_list(&input);
        assert_eq!(result, vec!["skill1", "skill2"]);
    }

    #[test]
    fn test_normalize_skill_list_empty() {
        let input: Vec<String> = vec![];
        let result = normalize_skill_list(&input);
        assert!(result.is_empty());
    }

    #[test]
    fn test_normalize_skill_list_empty_strings() {
        let input = vec![",,".to_string(), "".to_string()];
        let result = normalize_skill_list(&input);
        assert!(result.is_empty());
    }

    // ==================== Slugify Tests ====================

    #[test]
    fn test_slugify_simple() {
        assert_eq!(slugify("My Bundle"), "my-bundle");
    }

    #[test]
    fn test_slugify_already_slug() {
        assert_eq!(slugify("my-bundle"), "my-bundle");
    }

    #[test]
    fn test_slugify_uppercase() {
        assert_eq!(slugify("MY_BUNDLE"), "my-bundle");
    }

    #[test]
    fn test_slugify_special_chars() {
        assert_eq!(slugify("My!@#Bundle$%^Name"), "my-bundle-name");
    }

    #[test]
    fn test_slugify_consecutive_special() {
        assert_eq!(slugify("my!!!bundle"), "my-bundle");
    }

    #[test]
    fn test_slugify_leading_trailing_special() {
        assert_eq!(slugify("!!!my-bundle!!!"), "my-bundle");
    }

    #[test]
    fn test_slugify_numbers() {
        assert_eq!(slugify("Bundle v2.0"), "bundle-v2-0");
    }

    #[test]
    fn test_slugify_empty() {
        assert_eq!(slugify(""), "bundle");
    }

    #[test]
    fn test_slugify_only_special_chars() {
        assert_eq!(slugify("!@#$%"), "bundle");
    }

    // ==================== Split Repo Tag Tests ====================

    #[test]
    fn test_split_repo_tag_with_tag() {
        let result = split_repo_tag("owner/repo@v1.0.0");
        assert_eq!(result, Some(("owner/repo", Some("v1.0.0"))));
    }

    #[test]
    fn test_split_repo_tag_without_tag() {
        let result = split_repo_tag("owner/repo");
        assert_eq!(result, Some(("owner/repo", None)));
    }

    #[test]
    fn test_split_repo_tag_no_slash() {
        let result = split_repo_tag("just-a-name");
        assert_eq!(result, None);
    }

    #[test]
    fn test_split_repo_tag_nested_path() {
        let result = split_repo_tag("owner/repo/subpath@v2.0");
        assert_eq!(result, Some(("owner/repo/subpath", Some("v2.0"))));
    }

    // ==================== Looks Like Path Tests ====================

    #[test]
    fn test_looks_like_path_absolute() {
        assert!(looks_like_path("/absolute/path"));
        assert!(looks_like_path("/"));
    }

    #[test]
    fn test_looks_like_path_relative() {
        assert!(looks_like_path("./relative/path"));
        assert!(looks_like_path("../parent/path"));
    }

    #[test]
    fn test_looks_like_path_home() {
        assert!(looks_like_path("~"));
        assert!(looks_like_path("~/path/to/file"));
    }

    #[test]
    fn test_looks_like_path_not_a_path() {
        assert!(!looks_like_path("owner/repo"));
        assert!(!looks_like_path("just-a-name"));
        assert!(!looks_like_path("https://example.com"));
    }

    // ==================== Expand Local Path Tests ====================

    #[test]
    fn test_expand_local_path_relative() {
        let result = expand_local_path("./relative");
        assert_eq!(result, PathBuf::from("./relative"));
    }

    #[test]
    fn test_expand_local_path_absolute() {
        let result = expand_local_path("/absolute/path");
        assert_eq!(result, PathBuf::from("/absolute/path"));
    }

    #[test]
    fn test_expand_local_path_home_tilde() {
        let result = expand_local_path("~");
        // Should either be home dir or "~" if no home dir
        if let Some(home) = dirs::home_dir() {
            assert_eq!(result, home);
        } else {
            assert_eq!(result, PathBuf::from("~"));
        }
    }

    #[test]
    fn test_expand_local_path_home_subpath() {
        let result = expand_local_path("~/subpath");
        if let Some(home) = dirs::home_dir() {
            assert_eq!(result, home.join("subpath"));
        } else {
            assert_eq!(result, PathBuf::from("~/subpath"));
        }
    }

    // ==================== Discover Skills In Dir Tests ====================

    #[test]
    fn test_discover_skills_in_dir_finds_skills() {
        let temp = TempDir::new().unwrap();

        // Create skill directories with SKILL.md
        let skill1_dir = temp.path().join("skill-one");
        fs::create_dir(&skill1_dir).unwrap();
        fs::write(skill1_dir.join("SKILL.md"), "# Skill One").unwrap();

        let skill2_dir = temp.path().join("skill-two");
        fs::create_dir(&skill2_dir).unwrap();
        fs::write(skill2_dir.join("SKILL.md"), "# Skill Two").unwrap();

        let result = discover_skills_in_dir(temp.path()).unwrap();
        assert_eq!(result.len(), 2);
        assert!(result.contains(&"skill-one".to_string()));
        assert!(result.contains(&"skill-two".to_string()));
    }

    #[test]
    fn test_discover_skills_in_dir_ignores_non_skills() {
        let temp = TempDir::new().unwrap();

        // Create skill directory with SKILL.md
        let skill_dir = temp.path().join("real-skill");
        fs::create_dir(&skill_dir).unwrap();
        fs::write(skill_dir.join("SKILL.md"), "# Real Skill").unwrap();

        // Create directory without SKILL.md
        let non_skill_dir = temp.path().join("not-a-skill");
        fs::create_dir(&non_skill_dir).unwrap();
        fs::write(non_skill_dir.join("README.md"), "# Not a skill").unwrap();

        // Create a regular file (not a directory)
        fs::write(temp.path().join("file.txt"), "just a file").unwrap();

        let result = discover_skills_in_dir(temp.path()).unwrap();
        assert_eq!(result, vec!["real-skill"]);
    }

    #[test]
    fn test_discover_skills_in_dir_empty() {
        let temp = TempDir::new().unwrap();
        let result = discover_skills_in_dir(temp.path()).unwrap();
        assert!(result.is_empty());
    }

    #[test]
    fn test_discover_skills_in_dir_not_found() {
        let result = discover_skills_in_dir(std::path::Path::new("/nonexistent/path"));
        assert!(result.is_err());
    }

    #[test]
    fn test_discover_skills_in_dir_not_a_directory() {
        let temp = TempDir::new().unwrap();
        let file_path = temp.path().join("file.txt");
        fs::write(&file_path, "content").unwrap();

        let result = discover_skills_in_dir(&file_path);
        assert!(result.is_err());
    }

    #[test]
    fn test_discover_skills_in_dir_sorted() {
        let temp = TempDir::new().unwrap();

        // Create skills in non-alphabetical order
        for name in ["zebra-skill", "alpha-skill", "middle-skill"] {
            let dir = temp.path().join(name);
            fs::create_dir(&dir).unwrap();
            fs::write(dir.join("SKILL.md"), format!("# {}", name)).unwrap();
        }

        let result = discover_skills_in_dir(temp.path()).unwrap();
        assert_eq!(result, vec!["alpha-skill", "middle-skill", "zebra-skill"]);
    }

    // ==================== Argument Parsing Tests ====================

    #[test]
    fn test_bundle_create_args_default_version() {
        use clap::Parser;

        #[derive(Parser)]
        struct TestCli {
            #[command(subcommand)]
            cmd: BundleCommand,
        }

        let args = TestCli::parse_from(["test", "create", "my-bundle", "--skills", "skill1"]);
        if let BundleCommand::Create(create) = args.cmd {
            assert_eq!(create.name, "my-bundle");
            assert_eq!(create.bundle_version, "0.1.0"); // default
            assert_eq!(create.skills, vec!["skill1"]);
            assert!(!create.sign);
            assert!(!create.write_manifest);
        } else {
            panic!("Expected Create command");
        }
    }

    #[test]
    fn test_bundle_create_args_with_options() {
        use clap::Parser;

        #[derive(Parser)]
        struct TestCli {
            #[command(subcommand)]
            cmd: BundleCommand,
        }

        let args = TestCli::parse_from([
            "test",
            "create",
            "my-bundle",
            "--skills",
            "skill1,skill2",
            "--bundle-version",
            "1.0.0",
            "--id",
            "custom-id",
            "--write-manifest",
        ]);

        if let BundleCommand::Create(create) = args.cmd {
            assert_eq!(create.name, "my-bundle");
            assert_eq!(create.bundle_version, "1.0.0");
            assert_eq!(create.id, Some("custom-id".to_string()));
            assert!(create.write_manifest);
        } else {
            panic!("Expected Create command");
        }
    }

    #[test]
    fn test_bundle_install_args_defaults() {
        use clap::Parser;

        #[derive(Parser)]
        struct TestCli {
            #[command(subcommand)]
            cmd: BundleCommand,
        }

        let args = TestCli::parse_from(["test", "install", "./bundle.msb"]);
        if let BundleCommand::Install(install) = args.cmd {
            assert_eq!(install.source, "./bundle.msb");
            assert!(!install.no_verify);
            assert!(!install.force);
            assert!(install.skills.is_empty());
        } else {
            panic!("Expected Install command");
        }
    }

    #[test]
    fn test_bundle_install_args_with_options() {
        use clap::Parser;

        #[derive(Parser)]
        struct TestCli {
            #[command(subcommand)]
            cmd: BundleCommand,
        }

        let args = TestCli::parse_from([
            "test",
            "install",
            "owner/repo@v1.0.0",
            "--skills",
            "skill1",
            "--force",
            "--no-verify",
        ]);

        if let BundleCommand::Install(install) = args.cmd {
            assert_eq!(install.source, "owner/repo@v1.0.0");
            assert!(install.force);
            assert!(install.no_verify);
            assert_eq!(install.skills, vec!["skill1"]);
        } else {
            panic!("Expected Install command");
        }
    }

    #[test]
    fn test_bundle_remove_args() {
        use clap::Parser;

        #[derive(Parser)]
        struct TestCli {
            #[command(subcommand)]
            cmd: BundleCommand,
        }

        let args =
            TestCli::parse_from(["test", "remove", "my-bundle", "--remove-skills", "--force"]);

        if let BundleCommand::Remove(remove) = args.cmd {
            assert_eq!(remove.bundle_id, "my-bundle");
            assert!(remove.remove_skills);
            assert!(remove.force);
        } else {
            panic!("Expected Remove command");
        }
    }

    #[test]
    fn test_bundle_publish_args() {
        use clap::Parser;

        #[derive(Parser)]
        struct TestCli {
            #[command(subcommand)]
            cmd: BundleCommand,
        }

        let args = TestCli::parse_from([
            "test",
            "publish",
            "./bundle.msb",
            "--repo",
            "owner/repo",
            "--tag",
            "v1.0.0",
            "--draft",
        ]);

        if let BundleCommand::Publish(publish) = args.cmd {
            assert_eq!(publish.path, "./bundle.msb");
            assert_eq!(publish.repo, Some("owner/repo".to_string()));
            assert_eq!(publish.tag, Some("v1.0.0".to_string()));
            assert!(publish.draft);
            assert!(!publish.prerelease);
        } else {
            panic!("Expected Publish command");
        }
    }

    #[test]
    fn test_bundle_show_args() {
        use clap::Parser;

        #[derive(Parser)]
        struct TestCli {
            #[command(subcommand)]
            cmd: BundleCommand,
        }

        let args = TestCli::parse_from(["test", "show", "owner/repo@v1.0.0", "--tag", "latest"]);

        if let BundleCommand::Show(show) = args.cmd {
            assert_eq!(show.source, "owner/repo@v1.0.0");
            assert_eq!(show.tag, Some("latest".to_string()));
        } else {
            panic!("Expected Show command");
        }
    }

    #[test]
    fn test_bundle_conflicts_args() {
        use clap::Parser;

        #[derive(Parser)]
        struct TestCli {
            #[command(subcommand)]
            cmd: BundleCommand,
        }

        let args = TestCli::parse_from([
            "test",
            "conflicts",
            "--skill",
            "my-skill",
            "--modified-only",
            "--diff",
        ]);

        if let BundleCommand::Conflicts(conflicts) = args.cmd {
            assert_eq!(conflicts.skill, Some("my-skill".to_string()));
            assert!(conflicts.modified_only);
            assert!(conflicts.diff);
        } else {
            panic!("Expected Conflicts command");
        }
    }

    #[test]
    fn test_bundle_update_args_defaults() {
        use clap::Parser;

        #[derive(Parser)]
        struct TestCli {
            #[command(subcommand)]
            cmd: BundleCommand,
        }

        let args = TestCli::parse_from(["test", "update"]);
        if let BundleCommand::Update(update) = args.cmd {
            assert!(update.bundle_id.is_none());
            assert!(!update.check);
            assert!(!update.all);
            assert!(!update.dry_run);
            assert!(!update.force);
            assert!(!update.no_verify);
        } else {
            panic!("Expected Update command");
        }
    }

    #[test]
    fn test_bundle_update_args_with_options() {
        use clap::Parser;

        #[derive(Parser)]
        struct TestCli {
            #[command(subcommand)]
            cmd: BundleCommand,
        }

        let args = TestCli::parse_from([
            "test",
            "update",
            "bundle-1",
            "--check",
            "--all",
            "--dry-run",
            "--force",
            "--token",
            "ghp_123",
            "--no-verify",
        ]);
        if let BundleCommand::Update(update) = args.cmd {
            assert_eq!(update.bundle_id.as_deref(), Some("bundle-1"));
            assert!(update.check);
            assert!(update.all);
            assert!(update.dry_run);
            assert!(update.force);
            assert_eq!(update.token.as_deref(), Some("ghp_123"));
            assert!(update.no_verify);
        } else {
            panic!("Expected Update command");
        }
    }

    #[test]
    fn test_bundle_verify_args_default_requires_signature() {
        use clap::Parser;

        #[derive(Parser)]
        struct TestCli {
            #[command(subcommand)]
            cmd: BundleCommand,
        }

        let cli = TestCli::try_parse_from(["test", "verify", "demo.msb"]).unwrap();
        match cli.cmd {
            BundleCommand::Verify(verify) => {
                assert_eq!(verify.path, PathBuf::from("demo.msb"));
                assert!(verify.key.is_none());
                assert!(!verify.allow_unsigned);
            }
            _ => panic!("expected verify command"),
        }
    }

    #[test]
    fn test_bundle_verify_args_allow_unsigned() {
        use clap::Parser;

        #[derive(Parser)]
        struct TestCli {
            #[command(subcommand)]
            cmd: BundleCommand,
        }

        let cli =
            TestCli::try_parse_from(["test", "verify", "demo.msb", "--allow-unsigned"]).unwrap();
        match cli.cmd {
            BundleCommand::Verify(verify) => {
                assert!(verify.allow_unsigned);
                assert!(verify.key.is_none());
            }
            _ => panic!("expected verify command"),
        }
    }

    #[test]
    fn test_bundle_verify_args_key_conflicts_with_allow_unsigned() {
        use clap::Parser;

        #[derive(Parser)]
        struct TestCli {
            #[command(subcommand)]
            cmd: BundleCommand,
        }

        let res = TestCli::try_parse_from([
            "test",
            "verify",
            "demo.msb",
            "--key",
            "signer.pub",
            "--allow-unsigned",
        ]);
        assert!(res.is_err(), "--key and --allow-unsigned must conflict");
    }

    #[test]
    fn test_bundle_list_command() {
        use clap::Parser;

        #[derive(Parser)]
        struct TestCli {
            #[command(subcommand)]
            cmd: BundleCommand,
        }

        let args = TestCli::parse_from(["test", "list"]);
        assert!(matches!(args.cmd, BundleCommand::List));
    }

    // ==================== Argument Conflict Tests ====================

    #[test]
    fn test_bundle_create_skills_and_from_dir_conflict() {
        use clap::Parser;

        #[derive(Parser)]
        struct TestCli {
            #[command(subcommand)]
            cmd: BundleCommand,
        }

        // --skills and --from-dir should conflict
        let result = TestCli::try_parse_from([
            "test",
            "create",
            "my-bundle",
            "--skills",
            "skill1",
            "--from-dir",
            "/some/path",
        ]);
        assert!(result.is_err());
    }

    #[test]
    fn test_bundle_create_sign_key_requires_sign() {
        use clap::Parser;

        #[derive(Parser)]
        struct TestCli {
            #[command(subcommand)]
            cmd: BundleCommand,
        }

        // --sign-key requires --sign
        let result = TestCli::try_parse_from([
            "test",
            "create",
            "my-bundle",
            "--skills",
            "skill1",
            "--sign-key",
            "/path/to/key",
        ]);
        assert!(result.is_err());
    }

    #[test]
    fn test_bundle_create_sign_with_key() {
        use clap::Parser;

        #[derive(Parser)]
        struct TestCli {
            #[command(subcommand)]
            cmd: BundleCommand,
        }

        // --sign with --sign-key should work
        let args = TestCli::parse_from([
            "test",
            "create",
            "my-bundle",
            "--skills",
            "skill1",
            "--sign",
            "--sign-key",
            "/path/to/key",
        ]);
        if let BundleCommand::Create(create) = args.cmd {
            assert!(create.sign);
            assert_eq!(create.sign_key, Some(PathBuf::from("/path/to/key")));
        } else {
            panic!("Expected Create command");
        }
    }

    #[test]
    fn test_bundle_install_force_short_flag() {
        use clap::Parser;

        #[derive(Parser)]
        struct TestCli {
            #[command(subcommand)]
            cmd: BundleCommand,
        }

        // Test -f short flag for --force
        let args = TestCli::parse_from(["test", "install", "bundle.msb", "-f"]);
        if let BundleCommand::Install(install) = args.cmd {
            assert!(install.force);
        } else {
            panic!("Expected Install command");
        }
    }

    #[test]
    fn test_bundle_remove_force_short_flag() {
        use clap::Parser;

        #[derive(Parser)]
        struct TestCli {
            #[command(subcommand)]
            cmd: BundleCommand,
        }

        // Test -f short flag for --force
        let args = TestCli::parse_from(["test", "remove", "my-bundle", "-f"]);
        if let BundleCommand::Remove(remove) = args.cmd {
            assert!(remove.force);
        } else {
            panic!("Expected Remove command");
        }
    }

    #[test]
    fn test_bundle_publish_prerelease_and_draft() {
        use clap::Parser;

        #[derive(Parser)]
        struct TestCli {
            #[command(subcommand)]
            cmd: BundleCommand,
        }

        // Both --draft and --prerelease should work together
        let args = TestCli::parse_from([
            "test",
            "publish",
            "bundle.msb",
            "--repo",
            "owner/repo",
            "--draft",
            "--prerelease",
        ]);
        if let BundleCommand::Publish(publish) = args.cmd {
            assert!(publish.draft);
            assert!(publish.prerelease);
        } else {
            panic!("Expected Publish command");
        }
    }

    mod task_kit_source_planning {
        use super::*;
        use crate::core::SkillSpec;
        use crate::core::resolution::{SkillRepository, resolve_full};
        use crate::meta_skills::{
            MetaSkillManager, MetaSkillSliceRef, PinPolicy, PinStrategy, SliceCondition,
        };

        #[test]
        fn locked_task_kits_choose_pinned_providers_and_transport_unpinned_parents() {
            let temp = TempDir::new().unwrap();
            let ctx = publication_context(temp.path());
            let mut root = SkillSpec::new("root", "Root");
            root.metadata.version = "1.0.0".into();
            root.extends = Some("parent".into());
            root.metadata.requires = vec!["task-capability".into()];
            let mut parent = SkillSpec::new("parent", "Parent");
            parent.metadata.version = "9.0.0".into();
            let mut unpinned = SkillSpec::new("a-unpinned", "Unpinned provider");
            unpinned.metadata.provides = vec!["task-capability".into()];
            let mut pinned = SkillSpec::new("z-pinned", "Pinned provider");
            pinned.metadata.provides = vec!["task-capability".into()];
            let package = publication_package(&[root, parent, unpinned, pinned.clone()], false);
            let (repository, _) =
                bundle_selection_repository(&ctx, &[&package], &HashSet::new(), None).unwrap();
            let effective_root =
                resolve_full(&repository.get("root").unwrap().unwrap(), &repository)
                    .unwrap()
                    .spec;
            let strategy = PinStrategy::Locked {
                policy: PinPolicy::Content,
                sources: BTreeMap::from([
                    (
                        "root".into(),
                        MetaSkillManager::snapshot_source(&effective_root).unwrap(),
                    ),
                    (
                        "z-pinned".into(),
                        MetaSkillManager::snapshot_source(&pinned).unwrap(),
                    ),
                ]),
            };
            let mut meta = bundled_test_kit("locked-kit", "root", strategy)
                .parse()
                .unwrap();
            meta.slices[0].required = false;
            meta.slices[0].conditions.push(SliceCondition::FileExists {
                value: "missing-task-kit-context".into(),
            });
            let kits = [serialize_bundle_meta_skill(meta).unwrap()];
            let selected =
                expand_bundle_meta_selection(&ctx, &[&package], &kits, &HashSet::new()).unwrap();
            assert_eq!(
                selected,
                BTreeSet::from(["parent".into(), "root".into(), "z-pinned".into()])
            );
            validate_bundle_meta_selection(&ctx, &[&package], &selected, &kits).unwrap();

            let incomplete = BTreeSet::from(["parent".into(), "root".into()]);
            assert!(validate_bundle_meta_selection(&ctx, &[&package], &incomplete, &kits).is_err());
            crate::storage::TxManager::new(ctx.db.clone(), ctx.git.clone(), ctx.ms_root.clone())
                .unwrap()
                .write_skills_batch(&[pinned])
                .unwrap();
            // The same omitted incoming provider is valid once its pinned
            // content is genuinely present in committed storage.
            validate_bundle_meta_selection(&ctx, &[&package], &incomplete, &kits).unwrap();
        }

        #[test]
        fn unselected_archive_members_do_not_shadow_committed_capability_providers() {
            let temp = TempDir::new().unwrap();
            let ctx = publication_context(temp.path());
            let mut root = SkillSpec::new("root", "Root");
            root.metadata.requires = vec!["shared-capability".into()];
            let omitted = SkillSpec::new("shared-capability", "Omitted member");
            let package = publication_package(&[root, omitted], false);
            let kits = [bundled_test_kit(
                "portable-kit",
                "root",
                PinStrategy::LocalInstalled,
            )];
            let selected = BTreeSet::from(["root".into()]);
            assert!(validate_bundle_meta_selection(&ctx, &[&package], &selected, &kits).is_err());
            let mut provider = SkillSpec::new("installed-provider", "Installed provider");
            provider.metadata.provides = vec!["shared-capability".into()];
            crate::storage::TxManager::new(ctx.db.clone(), ctx.git.clone(), ctx.ms_root.clone())
                .unwrap()
                .write_skills_batch(&[provider])
                .unwrap();
            validate_bundle_meta_selection(&ctx, &[&package], &selected, &kits).unwrap();
        }

        #[test]
        fn inactive_authored_sources_still_require_valid_versions_and_slice_ids() {
            let temp = TempDir::new().unwrap();
            let ctx = publication_context(temp.path());
            let mut root = SkillSpec::new("root", "Root");
            root.metadata.version = "1.0.0".into();
            let mut inactive = SkillSpec::new("inactive", "Inactive source");
            inactive.metadata.version = "2.0.0".into();
            let package = publication_package(&[root.clone(), inactive.clone()], false);
            let mut meta = bundled_test_kit("conditional-kit", "root", PinStrategy::LocalInstalled)
                .parse()
                .unwrap();
            meta.slices.push(MetaSkillSliceRef {
                skill_id: "inactive".into(),
                slice_ids: Vec::new(),
                level: None,
                priority: 0,
                required: false,
                conditions: vec![SliceCondition::FileExists {
                    value: "missing-task-kit-context".into(),
                }],
            });
            for strategy in [
                PinStrategy::ExactVersion("1.0.0".into()),
                PinStrategy::PerSkill(HashMap::from([("inactive".into(), "1.0.0".into())])),
            ] {
                meta.pin_strategy = strategy;
                let kits = [serialize_bundle_meta_skill(meta.clone()).unwrap()];
                assert!(
                    expand_bundle_meta_selection(&ctx, &[&package], &kits, &HashSet::new())
                        .is_err()
                );
            }

            inactive.metadata.version = "1.0.0".into();
            let package = publication_package(&[root, inactive], false);
            let kits = [serialize_bundle_meta_skill(meta.clone()).unwrap()];
            assert_eq!(
                expand_bundle_meta_selection(&ctx, &[&package], &kits, &HashSet::new()).unwrap(),
                BTreeSet::from(["inactive".into(), "root".into()]),
            );
            meta.slices[1].slice_ids = vec!["missing-explicit-slice".into()];
            let kits = [serialize_bundle_meta_skill(meta.clone()).unwrap()];
            let error = expand_bundle_meta_selection(&ctx, &[&package], &kits, &HashSet::new())
                .unwrap_err()
                .to_string();
            assert!(error.contains("missing-explicit-slice"), "{error}");

            meta.slices[1].slice_ids.clear();
            meta.slices[1].skill_id = "missing-source".into();
            let kits = [serialize_bundle_meta_skill(meta).unwrap()];
            assert!(
                expand_bundle_meta_selection(&ctx, &[&package], &kits, &HashSet::new()).is_err()
            );
            assert!(
                bundle_dependency_plan(
                    &crate::core::dependencies::DependencyGraph::new(),
                    "missing-source"
                )
                .is_err()
            );
        }
    }

    // ==================== Helper Edge Cases ====================

    #[test]
    fn test_normalize_skill_list_with_extra_commas() {
        let input = vec!["skill1,,skill2,,,skill3".to_string()];
        let result = normalize_skill_list(&input);
        assert_eq!(result, vec!["skill1", "skill2", "skill3"]);
    }

    #[test]
    fn test_normalize_skill_list_whitespace_only() {
        let input = vec!["   ,  ,   ".to_string()];
        let result = normalize_skill_list(&input);
        assert!(result.is_empty());
    }

    #[test]
    fn test_slugify_unicode() {
        // Unicode chars should be stripped (not alphanumeric ASCII)
        assert_eq!(slugify("café bundle"), "caf-bundle");
    }

    #[test]
    fn test_slugify_mixed_separators() {
        assert_eq!(slugify("my_bundle-name.v1"), "my-bundle-name-v1");
    }

    #[test]
    fn test_split_repo_tag_at_in_tag() {
        // Handle @ in tag name (edge case)
        let result = split_repo_tag("owner/repo@v1.0.0@special");
        // First @ splits, rest is tag
        assert_eq!(result, Some(("owner/repo", Some("v1.0.0@special"))));
    }

    #[test]
    fn test_split_repo_tag_org_repo() {
        // GitHub org/repo format
        let result = split_repo_tag("anthropic/claude-code@latest");
        assert_eq!(result, Some(("anthropic/claude-code", Some("latest"))));
    }

    #[test]
    fn test_looks_like_path_windows_style() {
        // Windows-style paths shouldn't be recognized (we're on Unix)
        assert!(!looks_like_path("C:\\Users\\name"));
    }

    #[test]
    fn test_expand_local_path_empty() {
        let result = expand_local_path("");
        assert_eq!(result, PathBuf::from(""));
    }

    // ==================== Serialization Tests ====================

    #[test]
    fn test_bundle_create_report_serialization() {
        let report = BundleCreateReport {
            id: "test-bundle".to_string(),
            output: "/path/to/output.msb".to_string(),
            manifest_path: Some("/path/to/manifest.toml".to_string()),
            checksum: Some("sha256:abc123".to_string()),
            skills: vec!["deploy".into(), "preflight".into()],
            meta_skills: vec!["release-kit".into()],
            included_dependencies: vec!["preflight".into()],
            warnings: vec!["Optional dependency unavailable".into()],
        };
        let json = serde_json::to_string(&report).unwrap();
        assert!(json.contains("\"id\":\"test-bundle\""));
        assert!(json.contains("\"checksum\":\"sha256:abc123\""));
        let report: serde_json::Value = serde_json::from_str(&json).unwrap();
        assert_eq!(report["skills"], serde_json::json!(["deploy", "preflight"]));
        assert_eq!(report["meta_skills"], serde_json::json!(["release-kit"]));
        assert_eq!(
            report["included_dependencies"],
            serde_json::json!(["preflight"])
        );
        assert_eq!(report["warnings"][0], "Optional dependency unavailable");
    }

    #[test]
    fn test_bundle_show_report_serialization() {
        let report = BundleShowReport {
            id: "test".to_string(),
            name: "Test Bundle".to_string(),
            version: "1.0.0".to_string(),
            description: Some("A test bundle".to_string()),
            authors: vec!["author1".to_string()],
            license: Some("MIT".to_string()),
            repository: None,
            keywords: vec!["test".to_string()],
            ms_version: Some("0.1.0".to_string()),
            skills: vec!["skill1".to_string(), "skill2".to_string()],
            skill_count: 2,
            meta_skills: vec!["team-kit".into()],
            meta_skill_count: 1,
            checksum: Some("sha256:xyz".to_string()),
            signed: false,
        };
        let json = serde_json::to_string(&report).unwrap();
        assert!(json.contains("\"signed\":false"));
        assert!(json.contains("\"skill_count\":2"));
        assert!(json.contains("\"meta_skill_count\":1"));
    }

    #[test]
    fn test_bundle_list_entry_serialization() {
        let entry = BundleListEntry {
            id: "bundle-1".to_string(),
            version: "1.0.0".to_string(),
            source: "owner/repo".to_string(),
            skills: vec!["skill1".to_string()],
            meta_skills: vec!["team-kit".into()],
            retained_skills: Vec::new(),
            skill_paths: HashMap::new(),
            installed_at: "2026-01-14T12:00:00Z".to_string(),
        };
        let json = serde_json::to_string(&entry).unwrap();
        assert!(json.contains("\"id\":\"bundle-1\""));
        assert!(json.contains("\"installed_at\":\"2026-01-14T12:00:00Z\""));
    }

    // ==================== Conflicts Report Tests ====================

    #[test]
    fn test_conflicts_report_serialization() {
        let report = ConflictsReport {
            skills: vec![],
            total_modified: 0,
            total_conflicts: 0,
        };
        let json = serde_json::to_string(&report).unwrap();
        assert!(json.contains("\"total_modified\":0"));
        assert!(json.contains("\"total_conflicts\":0"));
    }
}
