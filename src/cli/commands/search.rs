//! ms search - Search for skills
//!
//! Provides hybrid search combining BM25 full-text and semantic vector
//! similarity via RRF fusion.

use clap::Args;
use serde::Serialize;
use tracing::debug;

use crate::storage::sqlite::SkillRecord;

use crate::app::AppContext;
use crate::cli::formatters::{SearchFallbackInfo, SearchResults};
use crate::cli::output::{Formattable, OutputFormat};
use crate::core::resolution::resolve_skill_reference;
use crate::error::{MsError, Result};
use crate::search::hybrid::TaskMatch;
use crate::search::{
    Embedder, EmbedderOutcome, FilterResult, HybridResult, RrfConfig, SearchContext, SearchFilters,
    SearchLayer, VectorIndex, admit_semantic_candidates, build_embedder, fuse_results,
    matches_skill_record,
};

#[derive(Args, Debug)]
pub struct SearchArgs {
    /// Search query
    pub query: String,

    /// Maximum number of results
    #[arg(long, short, default_value = "20")]
    pub limit: usize,

    /// Filter by tags (comma-separated)
    #[arg(long, short)]
    pub tags: Option<String>,

    /// Filter by layer: base, org, project, user (aliases: system, global, local)
    #[arg(long)]
    pub layer: Option<String>,

    /// Minimum quality score (0.0-1.0)
    #[arg(long)]
    pub min_quality: Option<f32>,

    /// Include deprecated skills
    #[arg(long)]
    pub include_deprecated: bool,

    /// Search type: hybrid (default), bm25, semantic
    #[arg(long, default_value = "hybrid")]
    pub search_type: String,

    /// Show snippets of matching content
    #[arg(long)]
    pub snippets: bool,

    /// Show detailed ranking explanation (BM25 rank/score, semantic rank/score, RRF contribution)
    #[arg(long)]
    pub explain: bool,
}

#[derive(Debug, Clone, Serialize)]
struct EmbeddingMetadata {
    backend: String,
    identity: String,
    dimensions: usize,
}

impl EmbeddingMetadata {
    fn from_embedder(embedder: &dyn Embedder) -> Self {
        Self {
            backend: embedder.name().to_string(),
            identity: embedder.identity().to_string(),
            dimensions: embedder.dims(),
        }
    }
}

enum HybridCandidates {
    Ranked {
        results: Vec<HybridResult>,
        embedding: Option<EmbeddingMetadata>,
    },
    LexicalFallback(SearchFallbackInfo),
}

struct RankedSearch {
    results: Vec<(SkillRecord, f32)>,
    explanations: Vec<HybridResult>,
    config: RrfConfig,
    filter_audit: FilterResult,
    search_ctx: SearchContext,
    search_type: &'static str,
    embedding: Option<EmbeddingMetadata>,
    fallback: Option<SearchFallbackInfo>,
}

impl SearchArgs {
    pub(super) fn filters(&self) -> std::result::Result<SearchFilters, String> {
        let mut filters = SearchFilters::new().include_deprecated(self.include_deprecated);
        if let Some(tags) = &self.tags {
            filters = filters.tags(SearchFilters::parse_tags(tags));
        }
        if let Some(value) = &self.layer {
            let layer = SearchLayer::from_str(value).ok_or_else(|| {
                format!("Invalid layer '{value}'. Valid: base, org, project, user")
            })?;
            filters = filters.layer(layer);
        }
        if let Some(min_quality) = self.min_quality {
            filters = filters.min_quality(min_quality);
        }
        Ok(filters)
    }
}

pub fn run(ctx: &AppContext, args: &SearchArgs) -> Result<()> {
    let filters = match args.filters() {
        Ok(filters) => filters,
        Err(message) => {
            if matches!(ctx.output_format, OutputFormat::Json | OutputFormat::Jsonl) {
                println!(
                    "{}",
                    serde_json::json!({"status": "error", "message": message})
                );
            } else {
                println!("! {message}");
            }
            return Ok(());
        }
    };
    let ranked = execute_search(ctx, args, &filters, None)?;
    if args.explain {
        if ctx.output_format != OutputFormat::Human {
            return crate::cli::output::emit_json(&explained_payload(ctx, args, &ranked));
        }
        display_explained_results(ctx, args, &ranked);
        return Ok(());
    }
    println!("{}", format_results(args, &ranked, ctx.output_format));
    Ok(())
}

/// Return the CLI's machine-readable search response without writing to MCP stdout.
pub(super) fn search_json(
    ctx: &AppContext,
    args: &SearchArgs,
    filters: &SearchFilters,
    cwd: Option<&std::path::Path>,
) -> Result<String> {
    let ranked = execute_search(ctx, args, filters, cwd)?;
    if args.explain {
        Ok(serde_json::to_string_pretty(&explained_payload(
            ctx, args, &ranked,
        ))?)
    } else {
        Ok(format_results(args, &ranked, OutputFormat::Json))
    }
}

/// Return canonical skill IDs and scores in final CLI rank order without
/// emitting output or recording usage. Test steps consume this same pipeline.
pub(crate) fn search_ranked_skills(
    ctx: &AppContext,
    args: &SearchArgs,
    cwd: Option<&std::path::Path>,
) -> Result<Vec<(String, f32)>> {
    let filters = args.filters().map_err(MsError::ValidationFailed)?;
    Ok(execute_search(ctx, args, &filters, cwd)?
        .results
        .into_iter()
        .map(|(skill, score)| (skill.id, score))
        .collect())
}

fn execute_search(
    ctx: &AppContext,
    args: &SearchArgs,
    filters: &SearchFilters,
    cwd: Option<&std::path::Path>,
) -> Result<RankedSearch> {
    if args.search_type == "semantic" && !ctx.config.search.use_embeddings {
        return Err(MsError::Config(
            "semantic search disabled (search.use_embeddings=false)".to_string(),
        ));
    }

    // Aliases are registry references. Resolve them before textual retrieval so an
    // alias can be added or removed without rewriting the search index.
    if let Some((skill, search_type)) = exact_alias(ctx, &args.query)? {
        let mut audit = FilterResult::new(1, filters);
        let mut results = Vec::new();
        let mut explanations = Vec::new();
        if audit.evaluate_candidate(
            &parse_tags_from_metadata(&skill.metadata_json),
            &skill.source_layer,
            skill.quality_score as f32,
            skill.is_deprecated,
        ) && args.limit > 0
        {
            explanations.push(HybridResult {
                skill_id: skill.id.clone(),
                score: 1.0,
                bm25_rank: None,
                semantic_rank: None,
                bm25_score: None,
                semantic_score: None,
            });
            results.push((skill, 1.0));
        }
        return Ok(RankedSearch {
            results,
            explanations,
            config: RrfConfig::with_weights(0.0, 0.0),
            filter_audit: audit,
            search_ctx: SearchContext::default(),
            search_type,
            embedding: None,
            fallback: None,
        });
    }

    let config = RrfConfig::with_weights(
        ctx.config.search.bm25_weight,
        ctx.config.search.semantic_weight,
    );
    // A blank layer query is a scoped browse. There is no text to embed.
    let hybrid = ctx.config.search.use_embeddings
        && args.search_type != "bm25"
        && !(filters.layer.is_some() && args.query.trim().is_empty());
    if args.limit == 0 {
        let (search_type, embedding, fallback) = if args.search_type == "semantic" {
            let embedder = build_embedder(&ctx.config.search)?;
            (
                "semantic",
                Some(EmbeddingMetadata::from_embedder(embedder.as_ref())),
                None,
            )
        } else if hybrid && config.semantic_weight > 0.0 {
            match EmbedderOutcome::resolve(&ctx.config.search) {
                EmbedderOutcome::Ready(embedder) => (
                    "hybrid",
                    Some(EmbeddingMetadata::from_embedder(embedder.as_ref())),
                    None,
                ),
                EmbedderOutcome::Disabled => ("bm25", None, None),
                EmbedderOutcome::Unavailable {
                    requested_backend,
                    error,
                } if config.bm25_weight > 0.0 => (
                    "bm25",
                    None,
                    Some(SearchFallbackInfo {
                        requested_mode: "hybrid".to_string(),
                        requested_backend,
                        error_code: error.code(),
                        reason: error.to_string(),
                    }),
                ),
                EmbedderOutcome::Unavailable { error, .. } => return Err(error),
            }
        } else if hybrid {
            ("hybrid", None, None)
        } else {
            ("bm25", None, None)
        };
        return Ok(RankedSearch {
            results: Vec::new(),
            explanations: Vec::new(),
            config,
            filter_audit: FilterResult::new(0, filters),
            search_ctx: SearchContext::default(),
            search_type,
            embedding,
            fallback,
        });
    }
    if args.search_type == "semantic" {
        return search_semantic(ctx, args, filters, cwd);
    }
    let mut fallback = None;
    if hybrid {
        match hybrid_candidates(ctx, &args.query, &config)? {
            HybridCandidates::Ranked { results, embedding } => {
                return search_hybrid(ctx, args, filters, results, config, embedding, cwd);
            }
            HybridCandidates::LexicalFallback(info) => {
                fallback = Some(info);
            }
        }
    }

    // BM25 on its own is already sorted by final score. Expand the lexical
    // window only when a rare tag or other filter hides the requested hits.
    let mut fetch_limit = args.limit.saturating_mul(50);
    loop {
        let ranked = search_bm25(ctx, args, filters, fetch_limit, cwd, fallback.clone())?;
        let next = fetch_limit.saturating_mul(2);
        if ranked.results.len() >= args.limit
            || ranked.filter_audit.total_before < fetch_limit
            || next == fetch_limit
        {
            return Ok(ranked);
        }
        fetch_limit = next;
    }
}

/// Only an alias lookup bypasses free-text search. An active skill whose ID
/// happens to be a common search word must still allow ordinary keyword hits.
fn exact_alias(ctx: &AppContext, query: &str) -> Result<Option<(SkillRecord, &'static str)>> {
    if ctx.db.resolve_alias(query)?.is_none() {
        return Ok(None);
    }
    // Historical stores can contain aliases shadowed by active IDs, or chains
    // crossing several retired IDs. Follow the same rules as a subsequent load.
    Ok(resolve_skill_reference(&ctx.db, query)?.map(|reference| {
        let search_type = if reference.chain.len() > 1 {
            "exact_alias"
        } else {
            "exact_id"
        };
        (reference.skill, search_type)
    }))
}

/// Ranked lexical (BM25) candidates for the CLI search path.
///
/// Prefers the Tantivy BM25 index (`ctx.search`), which ranks by true BM25
/// relevance across name/description/body/tags/aliases — the same engine the
/// MCP server uses. Falls back to the SQLite substring scan only when the
/// index is unavailable: never built / empty (e.g. a state dir produced by an
/// older binary) or erroring (corrupt segment, unparsable query syntax). The
/// fallback assigns descending pseudo-scores so downstream RRF fusion still
/// sees a rank ordering (issue #144).
fn bm25_ranked(
    ctx: &AppContext,
    query: &str,
    layer_filter: Option<&str>,
    fetch_limit: usize,
) -> Result<Vec<(String, f32)>> {
    if fetch_limit == 0 {
        return Ok(Vec::new());
    }
    if ctx.search.is_empty() {
        debug!(
            target: "search",
            "bm25: tantivy index empty; falling back to substring scan"
        );
    } else {
        let fetch_limit = fetch_limit.min(ctx.search.num_docs() as usize);
        let search_res = if let Some(layer) = layer_filter {
            ctx.search.search_with_layer(query, layer, fetch_limit)
        } else {
            ctx.search.search(query, fetch_limit)
        };
        match search_res {
            Ok(hits) => {
                debug!(target: "search", backend = "tantivy", hits = hits.len(), "bm25 candidates");
                return Ok(hits.into_iter().map(|r| (r.skill_id, r.score)).collect());
            }
            Err(err) => {
                debug!(
                    target: "search",
                    error = %err,
                    "bm25: tantivy search failed; falling back to substring scan"
                );
            }
        }
    }

    let candidates = ctx.db.search_fts(query, fetch_limit)?;
    debug!(target: "search", backend = "substring", hits = candidates.len(), "bm25 candidates");
    Ok(candidates
        .into_iter()
        .enumerate()
        .map(|(i, c)| (c.id, 1.0 / (i + 1) as f32)) // Convert rank to pseudo-score
        .collect())
}

/// Retrieve the whole candidate pool once. Eligibility, preferences, and
/// cooldowns are applied by the recommender before it limits the results.
pub(super) fn task_matches(
    ctx: &AppContext,
    query: &str,
    catalog_size: usize,
) -> Result<std::collections::HashMap<String, TaskMatch>> {
    use std::collections::HashMap;
    if catalog_size == 0 {
        return Ok(HashMap::new());
    }
    if let Some(reference) = resolve_skill_reference(&ctx.db, query)? {
        return Ok(HashMap::from([(
            reference.skill.id,
            TaskMatch {
                exact: true,
                ..TaskMatch::default()
            },
        )]));
    }
    let config = RrfConfig::with_weights(
        ctx.config.search.bm25_weight,
        ctx.config.search.semantic_weight,
    );
    if ctx.config.search.use_embeddings
        && let HybridCandidates::Ranked { results: hits, .. } =
            hybrid_candidates(ctx, query, &config)?
    {
        return Ok(hits
            .into_iter()
            .map(|hit| {
                let contribution = |rank: Option<usize>, weight| {
                    rank.map_or(0.0, |r| weight / (config.k + r as f32))
                };
                (
                    hit.skill_id,
                    TaskMatch {
                        lexical: contribution(hit.bm25_rank, config.bm25_weight),
                        semantic: contribution(hit.semantic_rank, config.semantic_weight),
                        exact: false,
                    },
                )
            })
            .collect());
    }
    Ok(bm25_ranked(ctx, query, None, catalog_size)?
        .into_iter()
        .map(|(id, score)| {
            (
                id,
                TaskMatch {
                    lexical: score,
                    ..TaskMatch::default()
                },
            )
        })
        .collect())
}

fn hybrid_candidates(
    ctx: &AppContext,
    query: &str,
    config: &RrfConfig,
) -> Result<HybridCandidates> {
    // A candidate ranked 51st by BM25 and first by similarity can win even
    // when --limit is 1. Rank both channels over the same full catalog, then
    // apply filters, context and limits. Cache only the pre-filter ranking.
    const ALL: usize = usize::MAX;
    const MAX_CACHED_HITS: usize = 4096;
    if !config.bm25_weight.is_finite()
        || !config.semantic_weight.is_finite()
        || config.bm25_weight < 0.0
        || config.semantic_weight < 0.0
        || (config.bm25_weight == 0.0 && config.semantic_weight == 0.0)
    {
        return Err(MsError::Config(
            "search weights must be finite and non-negative with at least one positive weight"
                .into(),
        ));
    }
    // Resolve the actual vector space before consulting the result cache.
    // Equal-width backends (or two API models) cannot share a ranking, and
    // an unavailable backend must not be hidden by a previously cached hit.
    // A disabled semantic channel does not require credentials or a model.
    let embedder = if config.semantic_weight > 0.0 {
        match EmbedderOutcome::resolve(&ctx.config.search) {
            EmbedderOutcome::Ready(embedder) => Some(embedder),
            EmbedderOutcome::Disabled => None,
            EmbedderOutcome::Unavailable {
                requested_backend,
                error,
            } if config.bm25_weight > 0.0 => {
                debug!(target: "search", error = %error, "semantic backend unavailable; using BM25");
                return Ok(HybridCandidates::LexicalFallback(SearchFallbackInfo {
                    requested_mode: "hybrid".to_string(),
                    requested_backend,
                    error_code: error.code(),
                    reason: error.to_string(),
                }));
            }
            EmbedderOutcome::Unavailable { error, .. } => return Err(error),
        }
    } else {
        None
    };
    let embedding = embedder.as_deref().map(EmbeddingMetadata::from_embedder);
    let (identity, dims) = embedder.as_deref().map_or(("disabled", 0), |backend| {
        (backend.identity(), backend.dims())
    });
    let query_cache_key = format!(
        "{}:{}:{}:{}:{identity}:{dims}\0{query}",
        ctx.search.generation(),
        config.k,
        config.bm25_weight,
        config.semantic_weight,
    );
    if let Some(cached) = ctx.cache.get_query(&query_cache_key, ALL) {
        return Ok(HybridCandidates::Ranked {
            results: cached,
            embedding,
        });
    }

    // With zero semantic weight, never send query text to an external provider.
    let lexical = bm25_ranked(ctx, query, None, ALL)?;
    let semantic = if let Some(embedder) = embedder.as_deref() {
        match semantic_candidates(ctx, query, Some(&lexical), embedder) {
            Ok(hits) => hits,
            Err(err) if config.bm25_weight > 0.0 => {
                // Do not cache an outage. The next request can retry.
                debug!(target: "search", error = %err, "semantic request failed; using BM25");
                return Ok(HybridCandidates::LexicalFallback(SearchFallbackInfo {
                    requested_mode: "hybrid".to_string(),
                    requested_backend: embedder.name().to_string(),
                    error_code: err.code(),
                    reason: err.to_string(),
                }));
            }
            Err(err) => return Err(err),
        }
    } else {
        Vec::new()
    };
    let fused = fuse_results(&lexical, &semantic, config);
    if fused.len() <= MAX_CACHED_HITS {
        ctx.cache.put_query(&query_cache_key, ALL, fused.clone());
    }
    Ok(HybridCandidates::Ranked {
        results: fused,
        embedding,
    })
}

fn search_hybrid(
    ctx: &AppContext,
    args: &SearchArgs,
    filters: &SearchFilters,
    fused: Vec<HybridResult>,
    config: RrfConfig,
    embedding: Option<EmbeddingMetadata>,
    cwd: Option<&std::path::Path>,
) -> Result<RankedSearch> {
    let search_ctx = build_search_context(ctx, cwd);
    let mut filter_audit = FilterResult::new(fused.len(), filters);

    // Select by the score the caller will see. A context boost can promote
    // a hit across the limit, so the unboosted top K is only a starting point.
    let mut eligible = Vec::new();
    let max_boost = search_ctx.max_boost();
    let mut score_floor = f32::NEG_INFINITY;
    for mut hit in fused {
        if hit.score + max_boost < score_floor {
            break;
        }
        let Some(candidate) = ctx.db.get_skill_candidate(&hit.skill_id)? else {
            continue;
        };
        let tags = parse_tags_from_metadata(&candidate.metadata_json);
        if !filter_audit.evaluate_candidate(
            &tags,
            &candidate.source_layer,
            candidate.quality_score as f32,
            candidate.is_deprecated,
        ) {
            continue;
        }
        hit.score += search_ctx.boost_for(&hit.skill_id, &tags);
        eligible.push(hit);
        if eligible.len() == args.limit {
            if max_boost == 0.0 {
                break;
            }
            // Later candidates must beat the lowest of these first K winners
            // even after receiving the largest possible context adjustment.
            score_floor = eligible
                .iter()
                .map(|r| r.score)
                .fold(f32::INFINITY, f32::min);
        }
    }
    eligible.sort_by(HybridResult::rank_order);
    let mut results = Vec::new();
    let mut explanations = Vec::new();
    for hit in eligible {
        if let Some(skill) = ctx.db.get_skill(&hit.skill_id)? {
            if matches_skill_record(filters, &skill) {
                results.push((skill, hit.score));
                explanations.push(hit);
            }
        }
        if results.len() >= args.limit {
            break;
        }
    }

    Ok(RankedSearch {
        results,
        explanations,
        config,
        filter_audit,
        search_ctx,
        search_type: "hybrid",
        embedding,
        fallback: None,
    })
}

fn search_bm25(
    ctx: &AppContext,
    args: &SearchArgs,
    filters: &SearchFilters,
    fetch_limit: usize,
    cwd: Option<&std::path::Path>,
    fallback: Option<SearchFallbackInfo>,
) -> Result<RankedSearch> {
    // Increase limit to allow for filtering
    let ranked = bm25_ranked(
        ctx,
        &args.query,
        filters.layer.map(|layer| layer.as_str()),
        fetch_limit,
    )?;
    let mut filter_audit = FilterResult::new(ranked.len(), filters);

    let mut results = Vec::new();
    let mut explanations = Vec::new();
    for (idx, (skill_id, score)) in ranked.into_iter().enumerate() {
        if let Some(candidate) = ctx.db.get_skill_candidate(&skill_id)? {
            let skill_tags = parse_tags_from_metadata(&candidate.metadata_json);

            if filter_audit.evaluate_candidate(
                &skill_tags,
                &candidate.source_layer,
                candidate.quality_score as f32,
                candidate.is_deprecated,
            ) {
                if let Some(skill) = ctx.db.get_skill(&skill_id)? {
                    if matches_skill_record(filters, &skill) {
                        results.push((skill, score));
                        explanations.push(HybridResult {
                            skill_id,
                            score,
                            bm25_rank: Some(idx + 1),
                            semantic_rank: None,
                            bm25_score: Some(score),
                            semantic_score: None,
                        });
                    }
                }
            }
        }

        if results.len() >= args.limit {
            break;
        }
    }

    Ok(RankedSearch {
        results,
        explanations,
        config: RrfConfig::with_weights(ctx.config.search.bm25_weight, 0.0),
        filter_audit,
        search_ctx: if args.explain {
            build_search_context(ctx, cwd)
        } else {
            SearchContext::default()
        },
        search_type: "bm25",
        embedding: None,
        fallback,
    })
}

/// The vector index already scores and sorts every vector. Admit candidates
/// once so filters never force another database scan or embedding request.
fn semantic_candidates(
    ctx: &AppContext,
    query: &str,
    lexical: Option<&[(String, f32)]>,
    embedder: &dyn Embedder,
) -> Result<Vec<(String, f32)>> {
    let query_embedding = ctx.cache.embed_query(embedder, query)?;

    // Load the embeddings that live in the query vector's space
    let mut vector_index = VectorIndex::for_embedder(embedder);
    let all_embeddings = ctx
        .db
        .get_embeddings_for(embedder.identity(), embedder.dims())?;

    // These rows were just decoded from f16. A cached vector keyed only by
    // skill ID and model could replace the fresh row after a content update.
    for (id, embedding) in all_embeddings {
        let _ = vector_index.insert_for(embedder.identity(), id, embedding);
    }

    // Hash embeddings are lexical evidence. In hybrid mode, use them to
    // re-rank matching skills without introducing collisions as new hits.
    Ok(admit_semantic_candidates(
        lexical.unwrap_or_default(),
        vector_index.search_for(embedder.identity(), &query_embedding, vector_index.len()),
        lexical.is_some() && embedder.name() == "hash",
    ))
}

fn search_semantic(
    ctx: &AppContext,
    args: &SearchArgs,
    filters: &SearchFilters,
    cwd: Option<&std::path::Path>,
) -> Result<RankedSearch> {
    let embedder = build_embedder(&ctx.config.search)?;
    let embedding = Some(EmbeddingMetadata::from_embedder(embedder.as_ref()));
    let search_results = semantic_candidates(ctx, &args.query, None, embedder.as_ref())?;
    let mut filter_audit = FilterResult::new(search_results.len(), filters);

    let mut results = Vec::new();
    let mut explanations = Vec::new();
    for (idx, (skill_id, score)) in search_results.into_iter().enumerate() {
        // Fetch metadata first
        if let Some(candidate) = ctx.db.get_skill_candidate(&skill_id)? {
            let skill_tags = parse_tags_from_metadata(&candidate.metadata_json);

            if filter_audit.evaluate_candidate(
                &skill_tags,
                &candidate.source_layer,
                candidate.quality_score as f32,
                candidate.is_deprecated,
            ) {
                if let Some(skill) = ctx.db.get_skill(&skill_id)? {
                    if matches_skill_record(filters, &skill) {
                        results.push((skill, score));
                        explanations.push(HybridResult {
                            skill_id,
                            score,
                            bm25_rank: None,
                            semantic_rank: Some(idx + 1),
                            bm25_score: None,
                            semantic_score: Some(score),
                        });
                    }
                }
            }
        }

        if results.len() >= args.limit {
            break;
        }
    }

    Ok(RankedSearch {
        results,
        explanations,
        config: RrfConfig::with_weights(0.0, ctx.config.search.semantic_weight),
        filter_audit,
        search_ctx: if args.explain {
            build_search_context(ctx, cwd)
        } else {
            SearchContext::default()
        },
        search_type: "semantic",
        embedding,
        fallback: None,
    })
}

fn build_search_context(ctx: &AppContext, cwd: Option<&std::path::Path>) -> SearchContext {
    use crate::context::{DefaultDetector, ProjectDetector, ProjectMarker, ProjectType};
    let cwd_path = cwd
        .map(std::path::Path::to_path_buf)
        .or_else(|| std::env::current_dir().ok());
    let tech_stack = cwd_path
        .as_deref()
        .map(|dir| {
            let mut detector = DefaultDetector::new();
            detector.add_marker(ProjectMarker::new(
                "rust-toolchain.toml",
                ProjectType::Rust,
                0.9,
            ));
            detector
                .detect(dir)
                .into_iter()
                .map(|d| d.project_type.name().to_lowercase())
                .collect::<Vec<_>>()
        })
        .unwrap_or_default();
    let recent_skills = ctx.db.get_recent_skill_ids(5).unwrap_or_default();
    SearchContext {
        cwd: cwd_path.map(|p| p.display().to_string()),
        recent_skills,
        tech_stack,
    }
}

fn explained_payload(
    ctx: &AppContext,
    args: &SearchArgs,
    ranked: &RankedSearch,
) -> serde_json::Value {
    let RankedSearch {
        results,
        explanations,
        config,
        filter_audit,
        search_ctx,
        search_type,
        embedding,
        fallback,
    } = ranked;
    let items: Vec<serde_json::Value> = results
        .iter()
        .zip(explanations.iter())
        .map(|((skill, score), exp)| {
            let bm25_rrf = exp
                .bm25_rank
                .map(|r| config.bm25_weight / (config.k + r as f32))
                .unwrap_or(0.0);
            let semantic_rrf = exp
                .semantic_rank
                .map(|r| config.semantic_weight / (config.k + r as f32))
                .unwrap_or(0.0);
            let skill_tags = parse_tags_from_metadata(&skill.metadata_json);
            let context_boost = if ranked.search_type == "hybrid" {
                search_ctx.boost_for(&skill.id, &skill_tags)
            } else {
                0.0
            };
            serde_json::json!({
                "id": skill.id,
                "name": skill.name,
                "description": skill.description,
                "score": score,
                "layer": skill.source_layer,
                "quality_score": skill.quality_score,
                "explanation": {
                    "bm25_rank": exp.bm25_rank,
                    "bm25_score": exp.bm25_score,
                    "bm25_rrf_contribution": bm25_rrf,
                    "semantic_rank": exp.semantic_rank,
                    "semantic_score": exp.semantic_score,
                    "semantic_rrf_contribution": semantic_rrf,
                    "context_boost": context_boost,
                    "rrf_k": config.k,
                    "bm25_weight": config.bm25_weight,
                    "semantic_weight": config.semantic_weight,
                }
            })
        })
        .collect();
    let cache_stats = ctx.cache.stats();
    let (query_cache_size, embedding_cache_size, fingerprint_cache_size) = ctx.cache.sizes();
    let mut payload = serde_json::json!({
        "status": "ok",
        "query": args.query,
        "search_type": search_type,
        "count": items.len(),
        "filter_audit": filter_audit,
        "search_context": search_ctx,
        "cache": {
            "query_hit_rate": cache_stats.query_hit_rate(),
            "embedding_hit_rate": cache_stats.embedding_hit_rate(),
            "fingerprint_hit_rate": cache_stats.fingerprint_hit_rate(),
            "sizes": {
                "query": query_cache_size,
                "embedding": embedding_cache_size,
                "fingerprint": fingerprint_cache_size,
            }
        },
        "results": items,
    });
    if let Some(obj) = payload.as_object_mut() {
        if let Some(embedding) = embedding {
            obj.insert("embedding".to_string(), serde_json::json!(embedding));
        }
        if let Some(fallback) = fallback {
            obj.insert("fallback".to_string(), serde_json::json!(fallback));
        }
    }
    payload
}

fn display_explained_results(ctx: &AppContext, args: &SearchArgs, ranked: &RankedSearch) {
    let RankedSearch {
        results,
        explanations,
        config,
        filter_audit,
        search_type,
        embedding,
        fallback,
        ..
    } = ranked;

    let cache_stats = ctx.cache.stats();
    let (query_cache_size, embedding_cache_size, fingerprint_cache_size) = ctx.cache.sizes();
    println!(
        "Search Explain for '{}' (mode: {}, k={}, bm25_w={:.2}, sem_w={:.2}):",
        args.query, search_type, config.k, config.bm25_weight, config.semantic_weight
    );
    if let Some(embedding) = embedding {
        println!(
            "  Embedding: backend={}, identity={}, dims={}",
            embedding.backend, embedding.identity, embedding.dimensions
        );
    }
    if let Some(fallback) = fallback {
        println!(
            "  Fallback: {} ({}) -> {} ({:?}): {}",
            fallback.requested_mode,
            fallback.requested_backend,
            search_type,
            fallback.error_code,
            fallback.reason
        );
    }
    println!(
        "  Filter Audit: before={}, passed={}, filtered=(tags={}, layer={}, quality={}, deprecated={})",
        filter_audit.total_before,
        filter_audit.total_after,
        filter_audit.filtered_by_tags,
        filter_audit.filtered_by_layer,
        filter_audit.filtered_by_quality,
        filter_audit.filtered_by_deprecated
    );
    println!(
        "  Cache: entries=(q={}, emb={}, fp={}), hit_rates=(q={:.1}%, emb={:.1}%, fp={:.1}%)",
        query_cache_size,
        embedding_cache_size,
        fingerprint_cache_size,
        cache_stats.query_hit_rate() * 100.0,
        cache_stats.embedding_hit_rate() * 100.0,
        cache_stats.fingerprint_hit_rate() * 100.0
    );
    for ((skill, score), exp) in results.iter().zip(explanations.iter()) {
        let bm25_rrf = exp
            .bm25_rank
            .map(|r| config.bm25_weight / (config.k + r as f32))
            .unwrap_or(0.0);
        let semantic_rrf = exp
            .semantic_rank
            .map(|r| config.semantic_weight / (config.k + r as f32))
            .unwrap_or(0.0);
        println!("  - {} ({}) [score: {:.4}]", skill.id, skill.name, score);
        println!(
            "    BM25: rank={:?}, raw={:?}, rrf={:.4} | Semantic: rank={:?}, raw={:?}, rrf={:.4}",
            exp.bm25_rank,
            exp.bm25_score,
            bm25_rrf,
            exp.semantic_rank,
            exp.semantic_score,
            semantic_rrf
        );
    }
}

fn format_results(args: &SearchArgs, ranked: &RankedSearch, format: OutputFormat) -> String {
    let results = &ranked.results;
    let search_type = ranked.search_type;
    let start = std::time::Instant::now();

    // Build SearchResults using the formatter
    let mut search_results = if args.snippets {
        let mut sr = SearchResults::new(&args.query, search_type);
        for (skill, score) in results {
            if !skill.body.is_empty()
                && let Some(snippet) = find_snippet(&skill.body, &args.query)
            {
                sr.add_result_with_snippet(skill.clone(), *score, snippet);
            } else {
                sr.add_result(skill.clone(), *score);
            }
        }
        sr
    } else {
        SearchResults::from_tuples(&args.query, search_type, results)
    };
    search_results = search_results.with_duration(start.elapsed().as_millis() as u64);
    if let Some(fallback) = &ranked.fallback {
        search_results = search_results.with_fallback(fallback.clone());
    }

    search_results.format(format)
}

fn parse_tags_from_metadata(metadata_json: &str) -> Vec<String> {
    if let Ok(meta) = serde_json::from_str::<serde_json::Value>(metadata_json) {
        if let Some(tags) = meta.get("tags").and_then(|t| t.as_array()) {
            return tags
                .iter()
                .filter_map(|v| v.as_str().map(str::to_lowercase))
                .collect();
        }
    }
    Vec::new()
}

fn find_snippet(body: &str, query: &str) -> Option<String> {
    let query_lower = query.to_lowercase();
    let body_chars: Vec<char> = body.chars().collect();
    let total_chars = body_chars.len();

    for word in query_lower.split_whitespace() {
        for (char_idx, (byte_idx, _)) in body.char_indices().enumerate() {
            if is_match_at(body, byte_idx, word) {
                let source_len = count_source_chars_consumed(body, byte_idx, word);

                let start_char = char_idx.saturating_sub(30);
                let end_char = (char_idx + source_len + 50).min(total_chars);

                // Find word boundaries (scan for whitespace)
                let start_char = body_chars[..start_char]
                    .iter()
                    .rposition(|c| c.is_whitespace())
                    .map_or(start_char, |p| p + 1);
                let end_char = body_chars[end_char..]
                    .iter()
                    .position(|c| c.is_whitespace())
                    .map_or(end_char, |p| end_char + p);

                let snippet: String = body_chars[start_char..end_char].iter().collect();
                let snippet = snippet.trim();
                if !snippet.is_empty() {
                    let prefix = if start_char > 0 { "..." } else { "" };
                    let suffix = if end_char < total_chars { "..." } else { "" };
                    return Some(format!("{prefix}{snippet}{suffix}"));
                }
            }
        }
    }
    None
}

fn is_match_at(body: &str, start_byte: usize, word_lower: &str) -> bool {
    let slice = &body[start_byte..];
    let mut slice_chars = slice.chars().flat_map(char::to_lowercase);
    let mut word_chars = word_lower.chars();

    loop {
        match (slice_chars.next(), word_chars.next()) {
            (Some(sc), Some(wc)) => {
                if sc != wc {
                    return false;
                }
            }
            (None, Some(_)) => return false, // slice ended before word
            (_, None) => return true,        // word ended, match!
        }
    }
}

fn count_source_chars_consumed(body: &str, start_byte: usize, word_lower: &str) -> usize {
    let slice = &body[start_byte..];
    let mut slice_chars = slice.chars();
    let mut consumed_count = 0;
    let mut matched_lower_count = 0;
    let target_count = word_lower.chars().count();

    while matched_lower_count < target_count {
        if let Some(c) = slice_chars.next() {
            consumed_count += 1;
            matched_lower_count += c.to_lowercase().count();
        } else {
            break;
        }
    }
    consumed_count
}

/// Truncate a string to a maximum number of characters (not bytes), safe for UTF-8
#[cfg(test)]
fn truncate_str(s: &str, max_chars: usize) -> String {
    s.chars().take(max_chars).collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn hybrid_cache_cannot_cross_embedding_backends() {
        use std::sync::Arc;

        use crate::config::Config;
        use crate::search::{CacheLayer, SearchIndex};
        use crate::storage::sqlite::EmbeddingRecord;
        use crate::storage::{Database, GitArchive};

        let temp = tempfile::tempdir().unwrap();
        let root = temp.path();
        let mut ctx = AppContext {
            ms_root: root.to_path_buf(),
            config_path: root.join("config.toml"),
            config: Config::default(),
            db: Arc::new(Database::open(root.join("ms.db")).unwrap()),
            git: Arc::new(GitArchive::open(root.join("archive")).unwrap()),
            search: Arc::new(SearchIndex::open(root.join("index")).unwrap()),
            cache: Arc::new(CacheLayer::new()),
            robot_mode: true,
            output_format: OutputFormat::Json,
            verbosity: 0,
            search_readonly_preferred: false,
        };
        let record = SkillRecord {
            id: "backend-canary".into(),
            name: "backend-canary".into(),
            description: "zebradrive".into(),
            version: Some("1.0.0".into()),
            author: None,
            source_path: "/skills/backend-canary/SKILL.md".into(),
            source_layer: "project".into(),
            git_remote: None,
            git_commit: None,
            content_hash: "canary".into(),
            body: "zebradrive".into(),
            metadata_json: "{}".into(),
            assets_json: "[]".into(),
            token_count: 1,
            quality_score: 1.0,
            indexed_at: String::new(),
            modified_at: String::new(),
            is_deprecated: false,
            deprecation_reason: None,
        };
        ctx.db.upsert_skill(&record).unwrap();
        let hash = build_embedder(&ctx.config.search).unwrap();
        ctx.db
            .upsert_embedding(&EmbeddingRecord {
                skill_id: record.id,
                dims: hash.dims(),
                embedding: hash.embed("zebradrive").unwrap(),
                embedder_type: hash.identity().to_string(),
                content_hash: Some(record.content_hash),
                computed_at: String::new(),
            })
            .unwrap();
        let config = RrfConfig::with_weights(0.0, 1.0);
        let initial = match hybrid_candidates(&ctx, "zebradrive", &config).unwrap() {
            HybridCandidates::Ranked { results, embedding } => {
                let meta = embedding.expect("hash embedding metadata");
                assert_eq!(meta.backend, "hash");
                assert_eq!(meta.identity, "hash");
                results
            }
            HybridCandidates::LexicalFallback(_) => panic!("expected ranked hash results"),
        };
        assert_eq!(initial.len(), 1);
        assert_eq!(initial[0].skill_id, "backend-canary");

        // The new backend has no indexed vectors. Reusing the hash ranking
        // would fabricate a successful retrieval in this different space.
        ctx.config.search.embedding_backend = "subword".into();
        let changed = match hybrid_candidates(&ctx, "zebradrive", &config).unwrap() {
            HybridCandidates::Ranked { results, embedding } => {
                let meta = embedding.expect("subword embedding metadata");
                assert_eq!(meta.backend, "subword");
                assert!(meta.identity.starts_with("subword:"));
                results
            }
            HybridCandidates::LexicalFallback(_) => panic!("expected ranked subword results"),
        };
        assert!(changed.is_empty());
        ctx.config.search.embedding_backend = "hash".into();
        let restored = match hybrid_candidates(&ctx, "zebradrive", &config).unwrap() {
            HybridCandidates::Ranked { results, .. } => results,
            HybridCandidates::LexicalFallback(_) => panic!("expected restored hash results"),
        };
        assert_eq!(restored.len(), 1);

        ctx.config.search.embedding_backend = "local".into();
        #[cfg(not(feature = "local-embeddings"))]
        assert!(matches!(
            hybrid_candidates(&ctx, "zebradrive", &config),
            Err(MsError::NotImplemented(_))
        ));
        #[cfg(feature = "local-embeddings")]
        assert!(matches!(
            hybrid_candidates(&ctx, "zebradrive", &config),
            Err(MsError::Config(_))
        ));
        let fallback = RrfConfig::with_weights(0.5, 0.5);
        let cache_before = ctx.cache.sizes();
        match hybrid_candidates(&ctx, "zebradrive", &fallback).unwrap() {
            HybridCandidates::LexicalFallback(info) => {
                assert_eq!(info.requested_mode, "hybrid");
                assert_eq!(info.requested_backend, "local");
                assert!(info.reason.contains("No model was loaded"));
                #[cfg(not(feature = "local-embeddings"))]
                assert_eq!(info.error_code, crate::error::ErrorCode::NotImplemented);
                #[cfg(feature = "local-embeddings")]
                assert_eq!(info.error_code, crate::error::ErrorCode::ConfigInvalid);
            }
            HybridCandidates::Ranked { .. } => {
                panic!("unavailable local model must return labeled LexicalFallback")
            }
        }
        // Fallback must never enter the hybrid query or embedding cache.
        assert_eq!(ctx.cache.sizes(), cache_before);
    }

    // ==================== truncate_str Tests ====================

    #[test]
    fn test_truncate_str_short() {
        assert_eq!(truncate_str("hello", 10), "hello");
    }

    #[test]
    fn test_truncate_str_exact() {
        assert_eq!(truncate_str("hello", 5), "hello");
    }

    #[test]
    fn test_truncate_str_truncated() {
        assert_eq!(truncate_str("hello world", 5), "hello");
    }

    #[test]
    fn test_truncate_str_empty() {
        assert_eq!(truncate_str("", 10), "");
    }

    #[test]
    fn test_truncate_str_unicode() {
        let emoji_str = "🦀🐍🚀";
        assert_eq!(truncate_str(emoji_str, 2), "🦀🐍");
    }

    // ==================== parse_tags_from_metadata Tests ====================

    #[test]
    fn test_parse_tags_valid_json() {
        let metadata = r#"{"tags": ["rust", "cli", "testing"]}"#;
        let tags = parse_tags_from_metadata(metadata);
        assert_eq!(tags, vec!["rust", "cli", "testing"]);
    }

    #[test]
    fn test_parse_tags_empty_array() {
        let metadata = r#"{"tags": []}"#;
        let tags = parse_tags_from_metadata(metadata);
        assert!(tags.is_empty());
    }

    #[test]
    fn test_parse_tags_no_tags_field() {
        let metadata = r#"{"name": "test"}"#;
        let tags = parse_tags_from_metadata(metadata);
        assert!(tags.is_empty());
    }

    #[test]
    fn test_parse_tags_invalid_json() {
        let tags = parse_tags_from_metadata("not valid json");
        assert!(tags.is_empty());
    }

    // ==================== find_snippet Tests ====================

    #[test]
    fn test_find_snippet_simple_match() {
        let body = "This is a test of the search functionality.";
        let snippet = find_snippet(body, "search");
        assert!(snippet.is_some());
        assert!(snippet.unwrap().contains("search"));
    }

    #[test]
    fn test_find_snippet_no_match() {
        let body = "This is a test.";
        let snippet = find_snippet(body, "notfound");
        assert!(snippet.is_none());
    }

    #[test]
    fn test_find_snippet_case_insensitive() {
        let body = "This is a TEST of Search functionality.";
        let snippet = find_snippet(body, "search");
        assert!(snippet.is_some());
    }

    // ==================== Argument Parsing Tests ====================

    #[test]
    fn test_search_args_defaults() {
        use clap::Parser;

        #[derive(Parser)]
        struct TestCli {
            #[command(flatten)]
            args: SearchArgs,
        }

        let parsed = TestCli::parse_from(["test", "rust error handling"]);
        assert_eq!(parsed.args.query, "rust error handling");
        assert_eq!(parsed.args.limit, 20);
        assert_eq!(parsed.args.search_type, "hybrid");
    }

    #[test]
    fn test_search_args_with_options() {
        use clap::Parser;

        #[derive(Parser)]
        struct TestCli {
            #[command(flatten)]
            args: SearchArgs,
        }

        let parsed = TestCli::parse_from([
            "test",
            "query",
            "--limit",
            "10",
            "--tags",
            "rust",
            "--layer",
            "base",
            "--min-quality",
            "0.5",
            "--include-deprecated",
            "--snippets",
        ]);

        assert_eq!(parsed.args.limit, 10);
        assert_eq!(parsed.args.tags, Some("rust".to_string()));
        assert_eq!(parsed.args.layer, Some("base".to_string()));
        assert_eq!(parsed.args.min_quality, Some(0.5));
        assert!(parsed.args.include_deprecated);
        assert!(parsed.args.snippets);
    }

    #[test]
    fn test_search_args_search_types() {
        use clap::Parser;

        #[derive(Parser)]
        struct TestCli {
            #[command(flatten)]
            args: SearchArgs,
        }

        let bm25 = TestCli::parse_from(["test", "query", "--search-type", "bm25"]);
        assert_eq!(bm25.args.search_type, "bm25");

        let semantic = TestCli::parse_from(["test", "query", "--search-type", "semantic"]);
        assert_eq!(semantic.args.search_type, "semantic");
    }

    #[test]
    fn test_search_args_short_flags() {
        use clap::Parser;

        #[derive(Parser)]
        struct TestCli {
            #[command(flatten)]
            args: SearchArgs,
        }

        let parsed = TestCli::parse_from(["test", "query", "-l", "5", "-t", "testing"]);
        assert_eq!(parsed.args.limit, 5);
        assert_eq!(parsed.args.tags, Some("testing".to_string()));
    }

    #[test]
    fn test_find_snippet_unicode_expansion_bug() {
        // "İ" (U+0130) lowercases to "i\u{307}" (U+0069 U+0307)
        // Original: 1 char. Lower: 2 chars.

        // Create a string with enough expanding characters to offset the index
        // beyond the length of the original string.
        let mut body = String::new();
        for _ in 0..50 {
            body.push('İ');
        }
        body.push_str(" final");

        // body len: 50 + 6 = 56 chars.
        // body_lower len: 100 + 6 = 106 chars.

        // "final" found at char index 101 in lower.
        // But body only has 56 chars.
        // This should panic if the bug exists.

        let snippet = find_snippet(&body, "final");
        assert!(snippet.is_some());
        let s = snippet.unwrap();
        assert!(s.contains("final"), "Should contain 'final', found {:?}", s);
    }
}
