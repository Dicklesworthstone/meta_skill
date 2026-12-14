//! Resolution caching for resolved skills
//!
//! Provides a two-level cache (in-memory LRU + SQLite backing) for resolved skills
//! to avoid repeated resolution of inheritance and composition chains.

use std::collections::{HashMap, HashSet, VecDeque};

use crate::storage::conn::{Connection, ConnectionExt};
use fsqlite::compat::{OptionalExtension, RowExt};
use parking_lot::RwLock;
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

use crate::ms_params as params;

use crate::core::resolution::{ResolutionWarning, ResolvedSkillSpec};
use crate::core::skill::SkillSpec;
use crate::error::{MsError, Result};

/// Maximum entries in the in-memory LRU cache
const DEFAULT_CACHE_CAPACITY: usize = 256;

/// Cached resolved skill entry
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct CachedResolvedSkill {
    /// The resolved skill spec
    pub spec: SkillSpec,
    /// Chain of skill IDs from root to this skill
    pub inheritance_chain: Vec<String>,
    /// Skill IDs that were included into this skill
    pub included_from: Vec<String>,
    /// Warnings encountered during resolution
    pub warnings: Vec<ResolutionWarning>,
    /// Content hash of the cached entry
    pub cache_key_hash: String,
    /// Hashes of all dependency skills at cache time
    pub dependency_hashes: HashMap<String, String>,
}

impl CachedResolvedSkill {
    /// Convert to a ResolvedSkillSpec
    pub fn to_resolved_spec(&self) -> ResolvedSkillSpec {
        ResolvedSkillSpec {
            spec: self.spec.clone(),
            inheritance_chain: self.inheritance_chain.clone(),
            included_from: self.included_from.clone(),
            warnings: self.warnings.clone(),
        }
    }

    /// Decode disposable cache data independently of database access. Invalid
    /// serialized content can be rebuilt; a failed database read cannot.
    fn from_persisted(
        skill_id: &str,
        resolved_json: &str,
        cache_key_hash: String,
        chain_json: &str,
        included_json: &str,
        dep_hashes_json: &str,
        warnings_json: &str,
    ) -> Result<Self> {
        let spec: SkillSpec = serde_json::from_str(resolved_json)
            .map_err(|e| MsError::Serialization(format!("failed to parse cached spec: {e}")))?;
        let inheritance_chain: Vec<String> = serde_json::from_str(chain_json).map_err(|e| {
            MsError::Serialization(format!("failed to parse inheritance chain: {e}"))
        })?;
        let included_from: Vec<String> = serde_json::from_str(included_json)
            .map_err(|e| MsError::Serialization(format!("failed to parse included_from: {e}")))?;
        let dependency_hashes: HashMap<String, String> = serde_json::from_str(dep_hashes_json)
            .map_err(|e| {
                MsError::Serialization(format!("failed to parse dependency hashes: {e}"))
            })?;
        let warnings: Vec<ResolutionWarning> = serde_json::from_str(warnings_json)
            .map_err(|e| MsError::Serialization(format!("failed to parse warnings: {e}")))?;

        if spec.metadata.id != skill_id
            || spec.format_version != SkillSpec::FORMAT_VERSION
            || spec.extends.is_some()
            || !spec.includes.is_empty()
            || inheritance_chain.last().map(String::as_str) != Some(skill_id)
        {
            return Err(MsError::ValidationFailed(format!(
                "invalid resolved cache identity or format for '{skill_id}'"
            )));
        }
        super::validation::validate_conditional_blocks(&spec)?;

        Ok(Self {
            spec,
            inheritance_chain,
            included_from,
            warnings,
            cache_key_hash,
            dependency_hashes,
        })
    }
}

/// Key for cache entries
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct CacheKey {
    /// The skill ID
    pub skill_id: String,
    /// Hash of all dependencies' content hashes
    pub dependency_hash: String,
}

impl CacheKey {
    /// Create a new cache key from skill ID and dependency content hashes
    pub fn new(skill_id: &str, dependency_hashes: &HashMap<String, String>) -> Self {
        // Sort dependency hashes for deterministic ordering
        let mut sorted_deps: Vec<_> = dependency_hashes.iter().collect();
        sorted_deps.sort_by_key(|(k, _)| *k);

        let mut hasher = Sha256::new();
        // Version the resolved representation as well as its source inputs. A
        // cache produced by an older resolver must not hide corrected merge
        // semantics behind otherwise unchanged dependency hashes.
        hasher.update(b"resolved-skill-cache-v2\0");
        hasher.update(skill_id.as_bytes());
        for (dep_id, dep_hash) in sorted_deps {
            hasher.update(dep_id.as_bytes());
            hasher.update(dep_hash.as_bytes());
        }

        Self {
            skill_id: skill_id.to_string(),
            dependency_hash: hex::encode(hasher.finalize()),
        }
    }

    /// Get the combined hash as a string
    pub fn hash(&self) -> String {
        format!("{}:{}", self.skill_id, self.dependency_hash)
    }
}

/// In-memory LRU cache for resolved skills
struct MemoryCache {
    /// Map from skill_id to cached entry
    entries: HashMap<String, CachedResolvedSkill>,
    /// Access order for LRU eviction (front = oldest)
    order: VecDeque<String>,
    /// Maximum capacity
    capacity: usize,
}

impl MemoryCache {
    fn new(capacity: usize) -> Self {
        Self {
            entries: HashMap::with_capacity(capacity),
            order: VecDeque::with_capacity(capacity),
            capacity,
        }
    }

    fn get(&mut self, skill_id: &str) -> Option<&CachedResolvedSkill> {
        if self.entries.contains_key(skill_id) {
            // Move to back of order (most recently used)
            self.order.retain(|id| id != skill_id);
            self.order.push_back(skill_id.to_string());
            self.entries.get(skill_id)
        } else {
            None
        }
    }

    fn insert(&mut self, skill_id: String, entry: CachedResolvedSkill) {
        // Remove existing entry if present
        if self.entries.contains_key(&skill_id) {
            self.order.retain(|id| id != &skill_id);
        }

        // Evict oldest entries if at capacity
        while self.entries.len() >= self.capacity {
            if let Some(oldest) = self.order.pop_front() {
                self.entries.remove(&oldest);
            } else {
                break;
            }
        }

        self.entries.insert(skill_id.clone(), entry);
        self.order.push_back(skill_id);
    }

    fn invalidate(&mut self, skill_id: &str) {
        self.entries.remove(skill_id);
        self.order.retain(|id| id != skill_id);
    }

    fn clear(&mut self) {
        self.entries.clear();
        self.order.clear();
    }
}

/// Dependency graph for cache invalidation
#[derive(Debug, Clone, Default)]
pub struct DependencyGraph {
    /// Maps skill_id -> set of skills that depend on it
    dependents: HashMap<String, HashSet<String>>,
    /// Maps skill_id -> set of skills it depends on
    dependencies: HashMap<String, HashSet<String>>,
}

impl DependencyGraph {
    /// Create a new empty dependency graph
    pub fn new() -> Self {
        Self::default()
    }

    /// Add a dependency relationship
    pub fn add_dependency(&mut self, skill_id: &str, depends_on: &str, _dep_type: &str) {
        self.dependents
            .entry(depends_on.to_string())
            .or_default()
            .insert(skill_id.to_string());
        self.dependencies
            .entry(skill_id.to_string())
            .or_default()
            .insert(depends_on.to_string());
    }

    /// Remove all dependencies for a skill
    pub fn remove_skill(&mut self, skill_id: &str) {
        // Remove from dependents of other skills
        if let Some(deps) = self.dependencies.remove(skill_id) {
            for dep in deps {
                if let Some(dependents) = self.dependents.get_mut(&dep) {
                    dependents.remove(skill_id);
                }
            }
        }

        // Incoming edges belong to the dependent skills. Refreshing this
        // skill's own dependencies must not disconnect its children from
        // future invalidation.
    }

    /// Get all skills that would need invalidation if the given skill changes
    pub fn get_transitive_dependents(&self, skill_id: &str) -> HashSet<String> {
        let mut result = HashSet::new();
        let mut to_visit = vec![skill_id.to_string()];

        while let Some(current) = to_visit.pop() {
            if let Some(dependents) = self.dependents.get(&current) {
                for dependent in dependents {
                    if result.insert(dependent.clone()) {
                        to_visit.push(dependent.clone());
                    }
                }
            }
        }

        result
    }

    /// Load from SQLite
    pub fn load_from_db(conn: &Connection) -> Result<Self> {
        let mut graph = Self::new();

        let rows: Vec<(String, String, String)> = conn.query_map_collect(
            "SELECT skill_id, depends_on, dependency_type FROM skill_dependency_graph",
            params![],
            |row| {
                Ok((
                    row.get_typed::<String>(0)?,
                    row.get_typed::<String>(1)?,
                    row.get_typed::<String>(2)?,
                ))
            },
        )?;

        for (skill_id, depends_on, dep_type) in rows {
            graph.add_dependency(&skill_id, &depends_on, &dep_type);
        }

        Ok(graph)
    }

    /// Save to SQLite (replaces all data)
    pub fn save_to_db(&self, conn: &Connection) -> Result<()> {
        // Clear existing data
        conn.execute("DELETE FROM skill_dependency_graph")?;

        for (skill_id, deps) in &self.dependencies {
            for dep in deps {
                // Determine type based on whether it's extends or includes
                // For simplicity, we'll store "dependency" - the exact type can be
                // derived from the skill spec if needed.
                //
                // fsqlite doesn't expose a reusable `PreparedStatement::execute`
                // path via the compat layer, so each row goes through
                // `execute_compat`. Internally fsqlite still caches prepared
                // statements, so the per-row overhead is comparable to the
                // rusqlite version.
                conn.execute_compat(
                    "INSERT INTO skill_dependency_graph (skill_id, depends_on, dependency_type) VALUES (?, ?, ?)",
                    params![skill_id, dep, "dependency"],
                )?;
            }
        }

        Ok(())
    }

    /// Add dependency to SQLite
    pub fn add_dependency_to_db(
        conn: &Connection,
        skill_id: &str,
        depends_on: &str,
        dep_type: &str,
    ) -> Result<()> {
        conn.execute_compat(
            "INSERT OR REPLACE INTO skill_dependency_graph (skill_id, depends_on, dependency_type) VALUES (?, ?, ?)",
            params![skill_id, depends_on, dep_type],
        )?;
        Ok(())
    }

    /// Remove skill dependencies from SQLite
    pub fn remove_skill_from_db(conn: &Connection, skill_id: &str) -> Result<()> {
        conn.execute_compat(
            "DELETE FROM skill_dependency_graph WHERE skill_id = ?",
            params![skill_id],
        )?;
        Ok(())
    }
}

/// Resolution cache with in-memory LRU and SQLite backing
pub struct ResolutionCache {
    /// In-memory LRU cache
    memory: RwLock<MemoryCache>,
    /// Dependency graph for invalidation
    dependency_graph: RwLock<DependencyGraph>,
}

impl std::fmt::Debug for ResolutionCache {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ResolutionCache")
            .field("capacity", &DEFAULT_CACHE_CAPACITY)
            .finish_non_exhaustive()
    }
}

impl Default for ResolutionCache {
    fn default() -> Self {
        Self::new()
    }
}

impl ResolutionCache {
    /// Create a new resolution cache
    pub fn new() -> Self {
        Self::with_capacity(DEFAULT_CACHE_CAPACITY)
    }

    /// Create a new resolution cache with the given capacity
    pub fn with_capacity(capacity: usize) -> Self {
        Self {
            memory: RwLock::new(MemoryCache::new(capacity)),
            dependency_graph: RwLock::new(DependencyGraph::new()),
        }
    }

    /// Load cache state from SQLite
    pub fn load_from_db(&self, conn: &Connection) -> Result<()> {
        // Load dependency graph
        let graph = DependencyGraph::load_from_db(conn)?;
        *self.dependency_graph.write() = graph;

        // Database errors still propagate. A malformed serialized entry is
        // only a cache miss and must not prevent loading unrelated entries or
        // rebuilding this skill from its canonical source.
        let rows: Vec<(String, String, String, String, String, String, String)> = conn
            .query_map_collect(
                "SELECT skill_id, resolved_json, cache_key_hash, inheritance_chain, \
                 included_from, dependency_hashes, warnings_json FROM resolved_skill_cache",
                params![],
                |row| {
                    Ok((
                        row.get_typed::<String>(0)?,
                        row.get_typed::<String>(1)?,
                        row.get_typed::<String>(2)?,
                        row.get_typed::<String>(3)?,
                        row.get_typed::<String>(4)?,
                        row.get_typed::<String>(5)?,
                        row.get_typed::<String>(6)?,
                    ))
                },
            )?;

        let mut memory = self.memory.write();
        memory.clear();
        for (
            skill_id,
            resolved_json,
            cache_key_hash,
            chain_json,
            included_json,
            dep_hashes_json,
            warnings_json,
        ) in rows
        {
            let entry = match CachedResolvedSkill::from_persisted(
                &skill_id,
                &resolved_json,
                cache_key_hash,
                &chain_json,
                &included_json,
                &dep_hashes_json,
                &warnings_json,
            ) {
                Ok(entry) => entry,
                Err(error) => {
                    tracing::warn!(%skill_id, %error, "ignoring invalid resolved skill cache entry");
                    continue;
                }
            };
            if entry.cache_key_hash == CacheKey::new(&skill_id, &entry.dependency_hashes).hash() {
                memory.insert(skill_id, entry);
            }
        }

        Ok(())
    }

    /// Get a cached resolved skill if valid
    pub fn get(
        &self,
        skill_id: &str,
        current_dependency_hashes: &HashMap<String, String>,
    ) -> Option<CachedResolvedSkill> {
        let mut memory = self.memory.write();

        if let Some(entry) = memory.get(skill_id) {
            // Validate that dependency hashes match
            if entry.dependency_hashes == *current_dependency_hashes
                && entry.cache_key_hash == CacheKey::new(skill_id, current_dependency_hashes).hash()
            {
                return Some(entry.clone());
            }
        }

        None
    }

    /// Get from SQLite if not in memory
    pub fn get_from_db(
        &self,
        conn: &Connection,
        skill_id: &str,
        current_dependency_hashes: &HashMap<String, String>,
    ) -> Result<Option<CachedResolvedSkill>> {
        // Check memory first
        if let Some(entry) = self.get(skill_id, current_dependency_hashes) {
            return Ok(Some(entry));
        }

        // Check SQLite. `query_row_map` returns `FrankenError::QueryReturnedNoRows`
        // when the lookup misses; the compat `optional()` adapter converts that
        // into `Ok(None)`.
        let raw: Option<(String, String, String, String, String, String)> = conn
            .query_row_map(
                "SELECT resolved_json, cache_key_hash, inheritance_chain, \
                 included_from, dependency_hashes, warnings_json FROM resolved_skill_cache WHERE skill_id = ?",
                params![skill_id],
                |row| {
                    Ok((
                        row.get_typed::<String>(0)?,
                        row.get_typed::<String>(1)?,
                        row.get_typed::<String>(2)?,
                        row.get_typed::<String>(3)?,
                        row.get_typed::<String>(4)?,
                        row.get_typed::<String>(5)?,
                    ))
                },
            )
            .optional()?;

        let Some((
            resolved_json,
            cache_key_hash,
            chain_json,
            included_json,
            dep_hashes_json,
            warnings_json,
        )) = raw
        else {
            return Ok(None);
        };

        // Do not decode payloads produced for older source or resolver versions.
        if cache_key_hash != CacheKey::new(skill_id, current_dependency_hashes).hash() {
            return Ok(None);
        }
        let entry = match CachedResolvedSkill::from_persisted(
            skill_id,
            &resolved_json,
            cache_key_hash,
            &chain_json,
            &included_json,
            &dep_hashes_json,
            &warnings_json,
        ) {
            Ok(entry) => entry,
            Err(error) => {
                tracing::warn!(%skill_id, %error, "rebuilding invalid resolved skill cache entry");
                return Ok(None);
            }
        };
        if entry.dependency_hashes != *current_dependency_hashes {
            return Ok(None);
        }

        // Update memory cache
        self.memory
            .write()
            .insert(skill_id.to_string(), entry.clone());

        Ok(Some(entry))
    }

    /// Cache a resolved skill
    pub fn put(
        &self,
        skill_id: &str,
        resolved: &ResolvedSkillSpec,
        dependency_hashes: HashMap<String, String>,
    ) {
        let cache_key = CacheKey::new(skill_id, &dependency_hashes);

        let entry = CachedResolvedSkill {
            spec: resolved.spec.clone(),
            inheritance_chain: resolved.inheritance_chain.clone(),
            included_from: resolved.included_from.clone(),
            warnings: resolved.warnings.clone(),
            cache_key_hash: cache_key.hash(),
            dependency_hashes,
        };

        self.memory.write().insert(skill_id.to_string(), entry);
    }

    /// Cache a resolved skill and persist to SQLite
    pub fn put_to_db(
        &self,
        conn: &Connection,
        skill_id: &str,
        resolved: &ResolvedSkillSpec,
        dependency_hashes: HashMap<String, String>,
    ) -> Result<()> {
        let cache_key = CacheKey::new(skill_id, &dependency_hashes);

        let entry = CachedResolvedSkill {
            spec: resolved.spec.clone(),
            inheritance_chain: resolved.inheritance_chain.clone(),
            included_from: resolved.included_from.clone(),
            warnings: resolved.warnings.clone(),
            cache_key_hash: cache_key.hash(),
            dependency_hashes: dependency_hashes.clone(),
        };

        // Update memory
        self.memory
            .write()
            .insert(skill_id.to_string(), entry.clone());

        // Update SQLite
        let resolved_json = serde_json::to_string(&resolved.spec)?;
        let chain_json = serde_json::to_string(&resolved.inheritance_chain)?;
        let included_json = serde_json::to_string(&resolved.included_from)?;
        let dep_hashes_json = serde_json::to_string(&dependency_hashes)?;
        let warnings_json = serde_json::to_string(&resolved.warnings)?;

        conn.execute_compat(
            "INSERT OR REPLACE INTO resolved_skill_cache \
             (skill_id, resolved_json, cache_key_hash, inheritance_chain, included_from, dependency_hashes, warnings_json) \
             VALUES (?, ?, ?, ?, ?, ?, ?)",
            params![
                skill_id,
                resolved_json,
                entry.cache_key_hash,
                chain_json,
                included_json,
                dep_hashes_json,
                warnings_json,
            ],
        )?;

        // Update dependency graph
        {
            let mut graph = self.dependency_graph.write();

            // Remove old dependencies
            graph.remove_skill(skill_id);
            DependencyGraph::remove_skill_from_db(conn, skill_id)?;

            // The hashes cover the full source dependency closure, including
            // missing optional includes. Tracking those references ensures a
            // newly available include invalidates its former dependents too.
            for dependency_id in dependency_hashes.keys().filter(|id| *id != skill_id) {
                graph.add_dependency(skill_id, dependency_id, "dependency");
                DependencyGraph::add_dependency_to_db(conn, skill_id, dependency_id, "dependency")?;
            }
        }

        Ok(())
    }

    /// Invalidate a skill and all its dependents
    pub fn invalidate(&self, skill_id: &str) -> HashSet<String> {
        let dependents = self
            .dependency_graph
            .read()
            .get_transitive_dependents(skill_id);

        let mut memory = self.memory.write();
        memory.invalidate(skill_id);

        for dependent in &dependents {
            memory.invalidate(dependent);
        }

        dependents
    }

    /// Invalidate a skill and all its dependents, also removing from SQLite
    pub fn invalidate_from_db(&self, conn: &Connection, skill_id: &str) -> Result<HashSet<String>> {
        let dependents = self.invalidate(skill_id);

        // Remove from SQLite
        conn.execute_compat(
            "DELETE FROM resolved_skill_cache WHERE skill_id = ?",
            params![skill_id],
        )?;

        for dependent in &dependents {
            conn.execute_compat(
                "DELETE FROM resolved_skill_cache WHERE skill_id = ?",
                params![dependent],
            )?;
        }

        // Update dependency graph in DB
        DependencyGraph::remove_skill_from_db(conn, skill_id)?;

        Ok(dependents)
    }

    /// Get a resolved skill from cache, or resolve and cache it if not present.
    ///
    /// This is the main entry point for cached resolution. It:
    /// 1. Checks memory cache first
    /// 2. If not found, checks SQLite cache
    /// 3. If still not found or stale, resolves using the repository and caches
    ///
    /// # Arguments
    /// * `conn` - SQLite connection for persistence
    /// * `skill_id` - ID of the skill to resolve
    /// * `raw_spec` - The raw skill spec (used if resolution is needed)
    /// * `repository` - Repository to fetch parent/included skills from
    /// * `compute_hash` - Function to compute content hash for a skill ID
    pub fn get_or_resolve<R, F>(
        &self,
        conn: &Connection,
        skill_id: &str,
        raw_spec: &crate::core::skill::SkillSpec,
        repository: &R,
        compute_hash: F,
    ) -> Result<ResolvedSkillSpec>
    where
        R: crate::core::resolution::SkillRepository + ?Sized,
        F: Fn(&str) -> Option<String>,
    {
        // Build dependency hashes for cache validation
        let mut dependency_hashes = HashMap::new();

        dependency_hashes.insert(
            skill_id.to_string(),
            compute_hash(skill_id)
                .map_or_else(|| crate::storage::tx::compute_content_hash(raw_spec), Ok)?,
        );
        let mut pending = Vec::new();
        pending.extend(raw_spec.extends.iter().cloned());
        pending.extend(
            raw_spec
                .includes
                .iter()
                .map(|include| include.skill.clone()),
        );
        while let Some(dependency_id) = pending.pop() {
            if dependency_hashes.contains_key(&dependency_id) {
                continue;
            }
            let Some(dependency) = repository.get(&dependency_id)? else {
                dependency_hashes.insert(dependency_id, "<missing>".to_string());
                continue;
            };
            let hash = compute_hash(&dependency_id)
                .map_or_else(|| crate::storage::tx::compute_content_hash(&dependency), Ok)?;
            dependency_hashes.insert(dependency_id, hash);
            pending.extend(dependency.extends);
            pending.extend(dependency.includes.into_iter().map(|include| include.skill));
        }

        // Try to get from cache
        if let Some(cached) = self.get_from_db(conn, skill_id, &dependency_hashes)? {
            return Ok(cached.to_resolved_spec());
        }

        // Not in cache or stale - resolve
        let resolved = crate::core::resolution::resolve_full(raw_spec, repository)?;

        // Cache the result
        self.put_to_db(conn, skill_id, &resolved, dependency_hashes)?;

        Ok(resolved)
    }

    /// Clear all cache entries
    pub fn clear(&self) {
        self.memory.write().clear();
    }

    /// Clear all cache entries including SQLite
    pub fn clear_db(&self, conn: &Connection) -> Result<()> {
        self.clear();
        conn.execute("DELETE FROM resolved_skill_cache")?;
        conn.execute("DELETE FROM skill_dependency_graph")?;
        Ok(())
    }

    /// Persist the in-memory dependency graph to SQLite.
    pub fn save_graph_to_db(&self, conn: &Connection) -> Result<()> {
        self.dependency_graph.read().save_to_db(conn)
    }

    /// Get cache statistics
    pub fn stats(&self) -> CacheStats {
        let memory = self.memory.read();
        let graph = self.dependency_graph.read();

        CacheStats {
            memory_entries: memory.entries.len(),
            memory_capacity: memory.capacity,
            dependency_edges: graph.dependencies.values().map(|s| s.len()).sum(),
        }
    }
}

/// Cache statistics
#[derive(Debug, Clone)]
pub struct CacheStats {
    /// Number of entries in memory cache
    pub memory_entries: usize,
    /// Memory cache capacity
    pub memory_capacity: usize,
    /// Number of dependency edges in the graph
    pub dependency_edges: usize,
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::core::skill::SkillSpec;

    fn make_resolved(id: &str, chain: Vec<&str>, included: Vec<&str>) -> ResolvedSkillSpec {
        ResolvedSkillSpec {
            spec: SkillSpec::new(id, id),
            inheritance_chain: chain.into_iter().map(|s| s.to_string()).collect(),
            included_from: included.into_iter().map(|s| s.to_string()).collect(),
            warnings: vec![],
        }
    }

    fn make_dep_hashes(pairs: &[(&str, &str)]) -> HashMap<String, String> {
        pairs
            .iter()
            .map(|(k, v)| (k.to_string(), v.to_string()))
            .collect()
    }

    // =========================================================================
    // CacheKey tests
    // =========================================================================

    #[test]
    fn cache_key_deterministic() {
        let hashes1 = make_dep_hashes(&[("a", "hash_a"), ("b", "hash_b")]);
        let hashes2 = make_dep_hashes(&[("b", "hash_b"), ("a", "hash_a")]); // Different order

        let key1 = CacheKey::new("skill", &hashes1);
        let key2 = CacheKey::new("skill", &hashes2);

        assert_eq!(key1.dependency_hash, key2.dependency_hash);
    }

    #[test]
    fn cache_key_different_deps_different_hash() {
        let hashes1 = make_dep_hashes(&[("a", "hash_a")]);
        let hashes2 = make_dep_hashes(&[("a", "hash_b")]);

        let key1 = CacheKey::new("skill", &hashes1);
        let key2 = CacheKey::new("skill", &hashes2);

        assert_ne!(key1.dependency_hash, key2.dependency_hash);
    }

    // =========================================================================
    // MemoryCache tests
    // =========================================================================

    #[test]
    fn memory_cache_basic_operations() {
        let mut cache = MemoryCache::new(10);

        let resolved = make_resolved("skill1", vec!["skill1"], vec![]);
        let entry = CachedResolvedSkill {
            spec: resolved.spec.clone(),
            inheritance_chain: resolved.inheritance_chain.clone(),
            included_from: resolved.included_from.clone(),
            warnings: vec![],
            cache_key_hash: "hash1".to_string(),
            dependency_hashes: HashMap::new(),
        };

        cache.insert("skill1".to_string(), entry);

        assert!(cache.get("skill1").is_some());
        assert!(cache.get("nonexistent").is_none());
    }

    #[test]
    fn memory_cache_lru_eviction() {
        let mut cache = MemoryCache::new(2);

        for i in 1..=3 {
            let id = format!("skill{}", i);
            let resolved = make_resolved(&id, vec![&id], vec![]);
            let entry = CachedResolvedSkill {
                spec: resolved.spec.clone(),
                inheritance_chain: resolved.inheritance_chain.clone(),
                included_from: resolved.included_from.clone(),
                warnings: vec![],
                cache_key_hash: format!("hash{}", i),
                dependency_hashes: HashMap::new(),
            };
            cache.insert(id, entry);
        }

        // skill1 should have been evicted (oldest)
        assert!(cache.get("skill1").is_none());
        assert!(cache.get("skill2").is_some());
        assert!(cache.get("skill3").is_some());
    }

    #[test]
    fn memory_cache_lru_access_updates_order() {
        let mut cache = MemoryCache::new(2);

        // Insert skill1 and skill2
        for i in 1..=2 {
            let id = format!("skill{}", i);
            let resolved = make_resolved(&id, vec![&id], vec![]);
            let entry = CachedResolvedSkill {
                spec: resolved.spec.clone(),
                inheritance_chain: resolved.inheritance_chain.clone(),
                included_from: resolved.included_from.clone(),
                warnings: vec![],
                cache_key_hash: format!("hash{}", i),
                dependency_hashes: HashMap::new(),
            };
            cache.insert(id, entry);
        }

        // Access skill1 to make it recently used
        cache.get("skill1");

        // Insert skill3 - should evict skill2 (now oldest)
        let resolved = make_resolved("skill3", vec!["skill3"], vec![]);
        let entry = CachedResolvedSkill {
            spec: resolved.spec.clone(),
            inheritance_chain: resolved.inheritance_chain.clone(),
            included_from: resolved.included_from.clone(),
            warnings: vec![],
            cache_key_hash: "hash3".to_string(),
            dependency_hashes: HashMap::new(),
        };
        cache.insert("skill3".to_string(), entry);

        assert!(cache.get("skill1").is_some()); // Still present
        assert!(cache.get("skill2").is_none()); // Evicted
        assert!(cache.get("skill3").is_some()); // Present
    }

    #[test]
    fn memory_cache_invalidate() {
        let mut cache = MemoryCache::new(10);

        let resolved = make_resolved("skill1", vec!["skill1"], vec![]);
        let entry = CachedResolvedSkill {
            spec: resolved.spec.clone(),
            inheritance_chain: resolved.inheritance_chain.clone(),
            included_from: resolved.included_from.clone(),
            warnings: vec![],
            cache_key_hash: "hash1".to_string(),
            dependency_hashes: HashMap::new(),
        };
        cache.insert("skill1".to_string(), entry);

        cache.invalidate("skill1");
        assert!(cache.get("skill1").is_none());
    }

    // =========================================================================
    // DependencyGraph tests
    // =========================================================================

    #[test]
    fn dependency_graph_basic() {
        let mut graph = DependencyGraph::new();

        graph.add_dependency("child", "parent", "extends");
        graph.add_dependency("grandchild", "child", "extends");

        let dependents = graph.get_transitive_dependents("parent");
        assert!(dependents.contains("child"));
        assert!(dependents.contains("grandchild"));
        assert!(!dependents.contains("parent"));
    }

    #[test]
    fn dependency_graph_includes() {
        let mut graph = DependencyGraph::new();

        graph.add_dependency("main", "errors", "includes");
        graph.add_dependency("main", "logging", "includes");

        let dependents = graph.get_transitive_dependents("errors");
        assert!(dependents.contains("main"));

        let dependents = graph.get_transitive_dependents("logging");
        assert!(dependents.contains("main"));
    }

    #[test]
    fn dependency_graph_remove_skill() {
        let mut graph = DependencyGraph::new();

        graph.add_dependency("child", "parent", "extends");
        graph.remove_skill("child");

        let dependents = graph.get_transitive_dependents("parent");
        assert!(!dependents.contains("child"));
    }

    #[test]
    fn dependency_graph_refresh_keeps_incoming_edges() {
        let mut graph = DependencyGraph::new();
        graph.add_dependency("child", "parent", "extends");
        graph.add_dependency("grandchild", "child", "extends");
        graph.remove_skill("child");
        graph.add_dependency("child", "replacement-parent", "extends");

        assert!(graph.get_transitive_dependents("parent").is_empty());
        let affected = graph.get_transitive_dependents("replacement-parent");
        assert!(affected.contains("child"));
        assert!(affected.contains("grandchild"));
    }

    struct SpecRepository(HashMap<String, SkillSpec>);

    impl crate::core::resolution::SkillRepository for SpecRepository {
        fn get(&self, skill_id: &str) -> Result<Option<SkillSpec>> {
            Ok(self.0.get(skill_id).cloned())
        }
    }

    impl SpecRepository {
        fn hash(&self, id: &str) -> Option<String> {
            self.0
                .get(id)
                .and_then(|spec| crate::storage::tx::compute_content_hash(spec).ok())
        }
    }

    fn rule_spec(id: &str, content: &str) -> SkillSpec {
        let mut spec = SkillSpec::new(id, id);
        spec.sections.push(crate::core::SkillSection {
            id: "rules".to_string(),
            title: "Rules".to_string(),
            blocks: vec![crate::core::SkillBlock {
                id: "source-rule".to_string(),
                block_type: crate::core::BlockType::Rule,
                content: content.to_string(),
            }],
        });
        spec
    }

    #[test]
    fn persisted_cache_rebuilds_corrupt_payloads_and_keeps_unrelated_entries() -> Result<()> {
        let temp = tempfile::tempdir()?;
        let db = crate::storage::Database::open(temp.path().join("cache.db"))?;
        let mut child = rule_spec("child", "Child guidance");
        child.extends = Some("parent".to_string());
        let other = rule_spec("other", "Unrelated guidance");
        let repo = SpecRepository(HashMap::from([
            (
                "parent".to_string(),
                rule_spec("parent", "Canonical parent guidance"),
            ),
            ("child".to_string(), child.clone()),
            ("other".to_string(), other.clone()),
        ]));
        let child_hashes = HashMap::from([
            ("child".to_string(), repo.hash("child").unwrap()),
            ("parent".to_string(), repo.hash("parent").unwrap()),
        ]);
        let other_hashes = HashMap::from([("other".to_string(), repo.hash("other").unwrap())]);
        let cache = ResolutionCache::new();
        let expected =
            cache.get_or_resolve(db.conn(), "child", &child, &repo, |id| repo.hash(id))?;
        cache.get_or_resolve(db.conn(), "other", &other, &repo, |id| repo.hash(id))?;

        for column in [
            "resolved_json",
            "inheritance_chain",
            "included_from",
            "dependency_hashes",
            "warnings_json",
        ] {
            db.conn().execute(&format!(
                "UPDATE resolved_skill_cache SET {column} = 'invalid json' WHERE skill_id = 'child'"
            ))?;

            // A failed row cannot abort preload or leave an older in-memory
            // copy of that row available after a refresh.
            cache.load_from_db(db.conn())?;
            assert!(cache.get("child", &child_hashes).is_none(), "{column}");
            assert!(cache.get("other", &other_hashes).is_some(), "{column}");
            assert!(
                cache
                    .get_from_db(db.conn(), "child", &child_hashes)?
                    .is_none(),
                "{column}"
            );

            let rebuilt =
                cache.get_or_resolve(db.conn(), "child", &child, &repo, |id| repo.hash(id))?;
            assert_eq!(
                serde_json::to_value(&rebuilt.spec)?,
                serde_json::to_value(&expected.spec)?,
                "{column}"
            );
            assert_eq!(rebuilt.inheritance_chain, vec!["parent", "child"]);

            // The repaired entry must survive a new process, rather than only
            // hiding the invalid persisted data behind a memory cache hit.
            let reopened = ResolutionCache::new();
            let persisted = reopened
                .get_from_db(db.conn(), "child", &child_hashes)?
                .expect("rebuilt cache entry is persisted");
            assert!(
                crate::core::spec_lens::compile_markdown(&persisted.spec)
                    .contains("Canonical parent guidance")
            );
        }
        Ok(())
    }

    #[test]
    fn persisted_cache_rejects_invalid_resolved_specs() -> Result<()> {
        let temp = tempfile::tempdir()?;
        let db = crate::storage::Database::open(temp.path().join("cache.db"))?;
        let source = rule_spec("source", "Canonical guidance");
        let repo = SpecRepository(HashMap::from([("source".to_string(), source.clone())]));
        let hashes = HashMap::from([("source".to_string(), repo.hash("source").unwrap())]);
        let cache = ResolutionCache::new();
        cache.get_or_resolve(db.conn(), "source", &source, &repo, |id| repo.hash(id))?;

        let mut wrong_id = source.clone();
        wrong_id.metadata.id = "different-skill".into();
        let mut wrong_version = source.clone();
        wrong_version.format_version = "future-cache-format".into();
        let mut unresolved = source.clone();
        unresolved.extends = Some("unresolved-parent".into());
        let mut invalid_scope = source.clone();
        invalid_scope.sections[0].blocks[0].content =
            "::: if file:enabled.flag :::\nUnterminated guidance".into();

        for corrupt in [wrong_id, wrong_version, unresolved, invalid_scope] {
            db.conn().execute_compat(
                "UPDATE resolved_skill_cache SET resolved_json = ? WHERE skill_id = 'source'",
                params![serde_json::to_string(&corrupt)?],
            )?;
            let reopened = ResolutionCache::new();
            assert!(
                reopened
                    .get_from_db(db.conn(), "source", &hashes)?
                    .is_none()
            );
            let rebuilt =
                reopened.get_or_resolve(db.conn(), "source", &source, &repo, |id| repo.hash(id))?;
            assert_eq!(
                serde_json::to_value(&rebuilt.spec)?,
                serde_json::to_value(&source)?
            );
        }
        Ok(())
    }

    #[test]
    fn cache_repair_does_not_hide_canonical_or_database_errors() -> Result<()> {
        let temp = tempfile::tempdir()?;
        let db = crate::storage::Database::open(temp.path().join("cache.db"))?;
        let mut child = rule_spec("child", "Child guidance");
        child.extends = Some("parent".to_string());
        let mut repo = SpecRepository(HashMap::from([
            ("parent".to_string(), rule_spec("parent", "Parent guidance")),
            ("child".to_string(), child.clone()),
        ]));
        let cache = ResolutionCache::new();
        cache.get_or_resolve(db.conn(), "child", &child, &repo, |id| repo.hash(id))?;
        db.conn().execute(
            "UPDATE resolved_skill_cache SET resolved_json = 'invalid json' WHERE skill_id = 'child'",
        )?;
        repo.0.insert(
            "parent".to_string(),
            rule_spec(
                "parent",
                "::: if file:enabled.flag :::\nInvalid canonical guidance",
            ),
        );

        let reopened = ResolutionCache::new();
        let error = reopened
            .get_or_resolve(db.conn(), "child", &child, &repo, |id| repo.hash(id))
            .unwrap_err();
        assert!(matches!(error, MsError::ValidationFailed(_)));
        assert!(error.to_string().contains("parent"));

        // Cache corruption does not turn arbitrary database failures into a
        // successful source fallback. This database has no cache schema.
        let unavailable_cache = Connection::open(":memory:")?;
        assert!(
            reopened
                .get_from_db(&unavailable_cache, "child", &HashMap::new())
                .is_err()
        );
        assert!(reopened.load_from_db(&unavailable_cache).is_err());
        Ok(())
    }

    #[test]
    fn persisted_cache_checks_transitive_sources_and_replaces_old_edges() -> Result<()> {
        let temp = tempfile::tempdir()?;
        let db = crate::storage::Database::open(temp.path().join("cache.db"))?;
        let mut parent = SkillSpec::new("parent", "Parent");
        parent.extends = Some("base".to_string());
        let mut child = SkillSpec::new("child", "Child");
        child.extends = Some("parent".to_string());
        let mut repo = SpecRepository(HashMap::from([
            ("base".to_string(), rule_spec("base", "Original guidance")),
            ("parent".to_string(), parent.clone()),
            ("child".to_string(), child.clone()),
        ]));

        let cache = ResolutionCache::new();
        let resolved =
            cache.get_or_resolve(db.conn(), "child", &child, &repo, |id| repo.hash(id))?;
        assert!(
            crate::core::spec_lens::compile_markdown(&resolved.spec).contains("Original guidance")
        );

        // Refreshing the intermediate node must preserve child -> parent,
        // including after persisting and reloading the dependency graph.
        cache.get_or_resolve(db.conn(), "parent", &parent, &repo, |id| repo.hash(id))?;
        cache.save_graph_to_db(db.conn())?;
        let graph = DependencyGraph::load_from_db(db.conn())?;
        assert!(graph.get_transitive_dependents("parent").contains("child"));

        repo.0
            .insert("base".to_string(), rule_spec("base", "Updated guidance"));
        let reopened = ResolutionCache::new();
        reopened.load_from_db(db.conn())?;
        let resolved =
            reopened.get_or_resolve(db.conn(), "child", &child, &repo, |id| repo.hash(id))?;
        let content = crate::core::spec_lens::compile_markdown(&resolved.spec);
        assert!(content.contains("Updated guidance"));
        assert!(!content.contains("Original guidance"));

        // Reparenting cannot leave obsolete edges in the persistent graph.
        child.extends = Some("replacement".to_string());
        repo.0.insert(
            "replacement".to_string(),
            rule_spec("replacement", "Replacement guidance"),
        );
        repo.0.insert("child".to_string(), child.clone());
        reopened.get_or_resolve(db.conn(), "child", &child, &repo, |id| repo.hash(id))?;
        let graph = DependencyGraph::load_from_db(db.conn())?;
        assert!(!graph.get_transitive_dependents("base").contains("child"));
        assert!(
            graph
                .get_transitive_dependents("replacement")
                .contains("child")
        );
        Ok(())
    }

    #[test]
    fn cache_tracks_missing_includes_and_rejects_older_resolver_entries() -> Result<()> {
        let temp = tempfile::tempdir()?;
        let db = crate::storage::Database::open(temp.path().join("cache.db"))?;
        let mut composite = SkillSpec::new("composite", "Composite");
        composite.includes.push(crate::core::skill::SkillInclude {
            skill: "optional".to_string(),
            id_namespace: None,
            into: crate::core::skill::IncludeTarget::Rules,
            prefix: None,
            sections: None,
            position: crate::core::skill::IncludePosition::Append,
        });
        let mut repo = SpecRepository(HashMap::from([(
            "composite".to_string(),
            composite.clone(),
        )]));
        let cache = ResolutionCache::new();
        cache.get_or_resolve(db.conn(), "composite", &composite, &repo, |id| {
            repo.hash(id)
        })?;
        let graph = DependencyGraph::load_from_db(db.conn())?;
        assert!(
            graph
                .get_transitive_dependents("optional")
                .contains("composite")
        );

        repo.0.insert(
            "optional".to_string(),
            rule_spec("optional", "Newly included guidance"),
        );
        let resolved = cache.get_or_resolve(db.conn(), "composite", &composite, &repo, |id| {
            repo.hash(id)
        })?;
        assert!(
            crate::core::spec_lens::compile_markdown(&resolved.spec)
                .contains("Newly included guidance")
        );

        let hashes = cache.memory.read().entries["composite"]
            .dependency_hashes
            .clone();
        db.conn()
            .execute("UPDATE resolved_skill_cache SET cache_key_hash = 'old-resolver'")?;
        let reopened = ResolutionCache::new();
        reopened.load_from_db(db.conn())?;
        assert!(
            reopened
                .get_from_db(db.conn(), "composite", &hashes)?
                .is_none()
        );
        Ok(())
    }

    // =========================================================================
    // ResolutionCache tests
    // =========================================================================

    #[test]
    fn resolution_cache_basic() {
        let cache = ResolutionCache::new();

        let resolved = make_resolved("skill1", vec!["skill1"], vec![]);
        let dep_hashes = make_dep_hashes(&[("skill1", "hash_skill1")]);

        cache.put("skill1", &resolved, dep_hashes.clone());

        let entry = cache.get("skill1", &dep_hashes);
        assert!(entry.is_some());

        let entry = entry.unwrap();
        assert_eq!(entry.spec.metadata.id, "skill1");
    }

    #[test]
    fn resolution_cache_invalid_dep_hash() {
        let cache = ResolutionCache::new();

        let resolved = make_resolved("skill1", vec!["skill1"], vec![]);
        let dep_hashes = make_dep_hashes(&[("skill1", "hash_skill1")]);

        cache.put("skill1", &resolved, dep_hashes);

        // Different hash should miss
        let different_hashes = make_dep_hashes(&[("skill1", "different_hash")]);
        let entry = cache.get("skill1", &different_hashes);
        assert!(entry.is_none());
    }

    #[test]
    fn resolution_cache_invalidate_dependents() {
        let cache = ResolutionCache::new();

        // Set up dependency: child extends parent
        {
            let mut graph = cache.dependency_graph.write();
            graph.add_dependency("child", "parent", "extends");
            graph.add_dependency("grandchild", "child", "extends");
        }

        // Cache all three
        let dep_hashes = HashMap::new();
        cache.put(
            "parent",
            &make_resolved("parent", vec!["parent"], vec![]),
            dep_hashes.clone(),
        );
        cache.put(
            "child",
            &make_resolved("child", vec!["parent", "child"], vec![]),
            dep_hashes.clone(),
        );
        cache.put(
            "grandchild",
            &make_resolved("grandchild", vec!["parent", "child", "grandchild"], vec![]),
            dep_hashes.clone(),
        );

        // Invalidate parent - should also invalidate child and grandchild
        let invalidated = cache.invalidate("parent");

        assert!(invalidated.contains("child"));
        assert!(invalidated.contains("grandchild"));

        // All should be missing from cache
        assert!(cache.get("parent", &dep_hashes).is_none());
        assert!(cache.get("child", &dep_hashes).is_none());
        assert!(cache.get("grandchild", &dep_hashes).is_none());
    }

    #[test]
    fn resolution_cache_stats() {
        let cache = ResolutionCache::new();

        let stats = cache.stats();
        assert_eq!(stats.memory_entries, 0);

        let dep_hashes = HashMap::new();
        cache.put(
            "skill1",
            &make_resolved("skill1", vec!["skill1"], vec![]),
            dep_hashes.clone(),
        );
        cache.put(
            "skill2",
            &make_resolved("skill2", vec!["skill2"], vec![]),
            dep_hashes,
        );

        let stats = cache.stats();
        assert_eq!(stats.memory_entries, 2);
    }

    #[test]
    fn cached_resolved_skill_to_resolved_spec() {
        let entry = CachedResolvedSkill {
            spec: SkillSpec::new("skill1", "Skill 1"),
            inheritance_chain: vec!["parent".to_string(), "skill1".to_string()],
            included_from: vec!["helper".to_string()],
            warnings: vec![],
            cache_key_hash: "hash".to_string(),
            dependency_hashes: HashMap::new(),
        };

        let resolved = entry.to_resolved_spec();
        assert_eq!(resolved.spec.metadata.id, "skill1");
        assert_eq!(resolved.inheritance_chain, vec!["parent", "skill1"]);
        assert_eq!(resolved.included_from, vec!["helper"]);
        assert!(resolved.warnings.is_empty());
    }
}
