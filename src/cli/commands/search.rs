//! ms search - Search for skills
//!
//! Provides hybrid search combining BM25 full-text and semantic vector
//! similarity via RRF fusion.

use clap::Args;
use tracing::debug;

use crate::storage::sqlite::SkillRecord;

use crate::app::AppContext;
use crate::cli::formatters::SearchResults;
use crate::cli::output::{Formattable, OutputFormat};
use crate::core::resolution::resolve_skill_reference;
use crate::error::{MsError, Result};
use crate::search::hybrid::TaskMatch;
use crate::search::{
    FilterResult, HybridResult, RrfConfig, SearchContext, SearchFilters, SearchLayer, VectorIndex,
    admit_semantic_candidates, build_embedder, fuse_results, matches_skill_record,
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

struct RankedSearch {
    results: Vec<(SkillRecord, f32)>,
    explanations: Vec<HybridResult>,
    config: RrfConfig,
    filter_audit: FilterResult,
    search_ctx: SearchContext,
    search_type: &'static str,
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
        });
    }

    // A rare tag or a large set of deprecated skills can hide every eligible
    // hit in the initial window. Expand only when that window was exhausted.
    let mut fetch_limit = args.limit.saturating_mul(50);
    loop {
        let ranked = match args.search_type.as_str() {
            "semantic" => search_semantic(ctx, args, filters, fetch_limit, cwd)?,
            "bm25" => search_bm25(ctx, args, filters, fetch_limit, cwd)?,
            _ if ctx.config.search.use_embeddings => {
                search_hybrid(ctx, args, filters, fetch_limit, cwd)?
            }
            _ => search_bm25(ctx, args, filters, fetch_limit, cwd)?,
        };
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
        && let Some(hits) = hybrid_candidates(ctx, query, None, catalog_size, &config)?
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
    layer: Option<&str>,
    fetch_limit: usize,
    config: &RrfConfig,
) -> Result<Option<Vec<HybridResult>>> {
    // Lexical retrieval is layer-scoped, so cached candidates must be as well.
    let query_cache_key = format!("{}\0{query}", layer.unwrap_or_default());

    let fused: Vec<HybridResult> = if let Some(cached) =
        ctx.cache.get_query(&query_cache_key, fetch_limit)
    {
        cached
    } else {
        // Hybrid callers can still search the lexical index when the
        // configured vector backend is unavailable. Explicit semantic
        // searches continue to surface the underlying error.
        let backend = build_embedder(&ctx.config.search).and_then(|embedder| {
            let embeddings = ctx
                .db
                .get_embeddings_for(embedder.identity(), embedder.dims())?;
            Ok((embedder, embeddings))
        });
        let (embedder, all_embeddings) = match backend {
            Ok(backend) => backend,
            Err(err) => {
                debug!(target: "search", error = %err, "semantic backend unavailable; using BM25");
                return Ok(None);
            }
        };

        // BM25 search (Tantivy, with substring-scan fallback)
        let bm25_results = bm25_ranked(ctx, query, layer, fetch_limit)?;

        let query_embedding = match ctx.cache.embed_query(embedder.as_ref(), query) {
            Ok(embedding) => embedding,
            Err(err) => {
                // An available provider can still fail for this request. Do
                // not cache its failure or a lexical-only result as hybrid:
                // the next request must be able to recover automatically.
                debug!(target: "search", error = %err, "semantic request failed; using BM25");
                return Ok(None);
            }
        };

        // Load the embeddings that live in the query vector's space
        let mut vector_index = VectorIndex::new(embedder.dims());
        for (id, embedding) in all_embeddings {
            let _ = vector_index.insert(id, embedding);
        }

        // Semantic search. Only candidates with relevance evidence reach RRF; the
        // feature-hash embedder is lexical, so it re-ranks but never adds hits.
        let semantic_results = admit_semantic_candidates(
            &bm25_results,
            vector_index.search(&query_embedding, fetch_limit),
            embedder.name() == "hash",
        );

        let fused = fuse_results(&bm25_results, &semantic_results, config);
        ctx.cache
            .put_query(&query_cache_key, fetch_limit, fused.clone());
        fused
    };
    Ok(Some(fused))
}

fn search_hybrid(
    ctx: &AppContext,
    args: &SearchArgs,
    filters: &SearchFilters,
    fetch_limit: usize,
    cwd: Option<&std::path::Path>,
) -> Result<RankedSearch> {
    let config = RrfConfig::with_weights(
        ctx.config.search.bm25_weight,
        ctx.config.search.semantic_weight,
    );
    let Some(fused) = hybrid_candidates(
        ctx,
        &args.query,
        filters.layer.map(|layer| layer.as_str()),
        fetch_limit,
        &config,
    )?
    else {
        return search_bm25(ctx, args, filters, fetch_limit, cwd);
    };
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
    })
}

fn search_bm25(
    ctx: &AppContext,
    args: &SearchArgs,
    filters: &SearchFilters,
    fetch_limit: usize,
    cwd: Option<&std::path::Path>,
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
    })
}

fn search_semantic(
    ctx: &AppContext,
    args: &SearchArgs,
    filters: &SearchFilters,
    fetch_limit: usize,
    cwd: Option<&std::path::Path>,
) -> Result<RankedSearch> {
    let embedder = build_embedder(&ctx.config.search)?;
    let query_embedding = ctx.cache.embed_query(embedder.as_ref(), &args.query)?;

    // Load the embeddings that live in the query vector's space
    let mut vector_index = VectorIndex::new(embedder.dims());
    let all_embeddings = ctx
        .db
        .get_embeddings_for(embedder.identity(), embedder.dims())?;

    for (id, embedding) in all_embeddings {
        if let Some(q) = ctx.cache.get_embedding_quantized(&id, embedder.identity()) {
            let _ = vector_index.insert_quantized(id, &q);
        } else {
            let _ = vector_index.insert(id.clone(), embedding);
            if let Some(q) = vector_index.get_quantized(&id) {
                ctx.cache
                    .put_embedding_quantized(&id, embedder.identity(), q);
            }
        }
    }

    // Search more to allow filtering
    let search_results = vector_index.search(&query_embedding, fetch_limit);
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
    serde_json::json!({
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
    })
}

fn display_explained_results(ctx: &AppContext, args: &SearchArgs, ranked: &RankedSearch) {
    let RankedSearch {
        results,
        explanations,
        config,
        filter_audit,
        search_type,
        ..
    } = ranked;

    let cache_stats = ctx.cache.stats();
    let (query_cache_size, embedding_cache_size, fingerprint_cache_size) = ctx.cache.sizes();
    println!(
        "Search Explain for '{}' (mode: {}, k={}, bm25_w={:.2}, sem_w={:.2}):",
        args.query, search_type, config.k, config.bm25_weight, config.semantic_weight
    );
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
