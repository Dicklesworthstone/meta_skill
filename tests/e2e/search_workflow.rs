//! E2E Scenario: Hybrid Search Workflow
//!
//! Covers BM25, semantic, and hybrid search modes plus filters and caching.

use super::fixture::E2EFixture;
use ms::error::Result;
use ms::search::embeddings::HashEmbedder;
use ms::storage::Database;
use ms::storage::sqlite::EmbeddingRecord;

const SKILL_ALPHA: &str = r#"---
name: Alpha Search
description: Alpha skill for search tests
tags: [alpha, search, commonterm]
---

# Alpha Search

Alpha content with unique token zebradrive and commonterm once.

## Notes

zebradrive is unique to this skill.
"#;

const SKILL_BETA: &str = r#"---
name: Beta Search
description: Beta skill for search tests
tags: [beta, search, commonterm]
---

# Beta Search

Beta content with unique token bananacore and commonterm commonterm commonterm.

## Notes

bananacore is unique to this skill.
"#;

const SKILL_GAMMA: &str = r#"---
name: Gamma Search
description: Gamma skill for search tests
tags: [gamma, search, commonterm]
---

# Gamma Search

Gamma content with unique token citruscore and commonterm once.
"#;

fn setup_search_fixture(scenario: &str) -> Result<E2EFixture> {
    let mut fixture = E2EFixture::new(scenario);

    fixture.log_step("Initialize ms");
    let output = fixture.init();
    fixture.assert_success(&output, "init");

    fixture.log_step("Configure skill paths for global/local layers");
    let output = fixture.run_ms(&[
        "--robot",
        "config",
        "skill_paths.global",
        r#"["./global_skills"]"#,
    ]);
    fixture.assert_success(&output, "config skill_paths.global");
    let output = fixture.run_ms(&[
        "--robot",
        "config",
        "skill_paths.local",
        r#"["./local_skills"]"#,
    ]);
    fixture.assert_success(&output, "config skill_paths.local");

    fixture.log_step("Create skills in multiple layers");
    fixture.create_skill_in_layer("alpha-search", SKILL_ALPHA, "project")?;
    fixture.create_skill_in_layer("beta-search", SKILL_BETA, "global")?;
    fixture.create_skill_in_layer("gamma-search", SKILL_GAMMA, "local")?;

    fixture.log_step("Index skills");
    let output = fixture.run_ms(&["--robot", "index"]);
    fixture.assert_success(&output, "index");

    fixture.log_step("Seed embeddings for semantic search");
    seed_embeddings(&fixture)?;

    Ok(fixture)
}

fn seed_embeddings(fixture: &E2EFixture) -> Result<()> {
    let db_path = fixture.ms_root.join("ms.db");
    let db = Database::open(&db_path)?;
    let embedder = HashEmbedder::new(384);

    let skills = db.list_skills(50, 0)?;
    assert!(
        !skills.is_empty(),
        "Expected skills to be indexed before embeddings"
    );

    for skill in skills {
        let text = format!("{}\n{}\n{}", skill.name, skill.description, skill.body);
        let embedding = embedder.embed(&text);
        let record = EmbeddingRecord {
            skill_id: skill.id.clone(),
            embedding,
            dims: embedder.dims(),
            embedder_type: "hash".to_string(),
            content_hash: Some(skill.content_hash.clone()),
            computed_at: String::new(),
        };
        db.upsert_embedding(&record)?;
    }

    Ok(())
}

#[test]
fn test_search_bm25_only() -> Result<()> {
    let mut fixture = setup_search_fixture("search_bm25_only")?;

    fixture.log_step("BM25 search");
    let output = fixture.run_ms(&["--robot", "search", "zebradrive", "--search-type", "bm25"]);
    fixture.assert_success(&output, "search bm25");

    let json = output.json();
    let results = json["results"].as_array().expect("results array");
    assert!(!results.is_empty(), "BM25 search should return results");
    let top_id = results[0]["id"].as_str().unwrap_or_default();
    assert_eq!(top_id, "alpha-search", "BM25 should rank alpha first");

    Ok(())
}

#[test]
fn test_search_semantic_only() -> Result<()> {
    let mut fixture = setup_search_fixture("search_semantic_only")?;

    fixture.log_step("Semantic search");
    let output = fixture.run_ms(&[
        "--robot",
        "search",
        "bananacore",
        "--search-type",
        "semantic",
    ]);
    fixture.assert_success(&output, "search semantic");

    let json = output.json();
    let results = json["results"].as_array().expect("results array");
    assert!(!results.is_empty(), "Semantic search should return results");
    let top_id = results[0]["id"].as_str().unwrap_or_default();
    assert_eq!(
        top_id, "beta-search",
        "Semantic search should rank beta first"
    );

    Ok(())
}

#[test]
fn test_search_hybrid() -> Result<()> {
    let mut fixture = setup_search_fixture("search_hybrid")?;

    fixture.log_step("Hybrid search");
    let output = fixture.run_ms(&["--robot", "search", "zebradrive", "--search-type", "hybrid"]);
    fixture.assert_success(&output, "search hybrid");

    let json = output.json();
    let results = json["results"].as_array().expect("results array");
    assert!(!results.is_empty(), "Hybrid search should return results");
    let top_id = results[0]["id"].as_str().unwrap_or_default();
    assert_eq!(
        top_id, "alpha-search",
        "Hybrid search should rank alpha first"
    );

    Ok(())
}

#[test]
fn hybrid_cache_settings_control_retention_without_changing_results() -> Result<()> {
    let mut fixture = setup_search_fixture("search_cache_policy")?;
    let args = [
        "--robot",
        "search",
        "zebradrive",
        "--search-type",
        "hybrid",
        "--explain",
    ];
    let retained = fixture.run_ms_with_env(
        &args,
        &[
            ("MS_CACHE_ENABLED", "true"),
            ("MS_CACHE_MAX_SIZE_MB", "1"),
            ("MS_CACHE_TTL_SECONDS", "60"),
        ],
    );
    fixture.assert_success(&retained, "cache a hybrid ranking");
    let baseline = retained.json();
    assert_eq!(baseline["results"][0]["id"], "alpha-search");
    assert_eq!(baseline["cache"]["sizes"]["query"], 1);
    assert_eq!(baseline["cache"]["sizes"]["embedding"], 1);
    for setting in [
        ("MS_CACHE_ENABLED", "false"),
        ("MS_CACHE_MAX_SIZE_MB", "0"),
        ("MS_CACHE_TTL_SECONDS", "0"),
    ] {
        let output = fixture.run_ms_with_env(&args, &[setting]);
        fixture.assert_success(&output, "search without retaining queries");
        let result = output.json();
        assert_eq!(result["results"], baseline["results"], "{setting:?}");
        assert_eq!(result["cache"]["sizes"]["query"], 0, "{setting:?}");
        assert_eq!(result["cache"]["sizes"]["embedding"], 0, "{setting:?}");
    }
    Ok(())
}

#[test]
fn test_search_filters_tags() -> Result<()> {
    let mut fixture = setup_search_fixture("search_filters_tags")?;

    fixture.log_step("Search with tag filter");
    let output = fixture.run_ms(&[
        "--robot",
        "search",
        "commonterm",
        "--search-type",
        "bm25",
        "--tags",
        "beta",
    ]);
    fixture.assert_success(&output, "search tag filter");

    let json = output.json();
    let results = json["results"].as_array().expect("results array");
    assert_eq!(results.len(), 1, "Tag filter should return one result");
    let top_id = results[0]["id"].as_str().unwrap_or_default();
    assert_eq!(top_id, "beta-search", "Tag filter should keep beta only");

    Ok(())
}

#[test]
fn test_search_filters_layers() -> Result<()> {
    let mut fixture = setup_search_fixture("search_filters_layers")?;

    fixture.log_step("Search with layer filter");
    let output = fixture.run_ms(&[
        "--robot",
        "search",
        "commonterm",
        "--search-type",
        "bm25",
        "--layer",
        "global",
    ]);
    fixture.assert_success(&output, "search layer filter");

    let json = output.json();
    let results = json["results"].as_array().expect("results array");
    assert_eq!(results.len(), 1, "Layer filter should return one result");
    let top_id = results[0]["id"].as_str().unwrap_or_default();
    let top_layer = results[0]["layer"].as_str().unwrap_or_default();
    assert_eq!(top_id, "beta-search", "Layer filter should keep beta only");
    assert_eq!(top_layer, "org", "Global skills should map to org layer");

    Ok(())
}

#[test]
fn test_search_ranking() -> Result<()> {
    let mut fixture = setup_search_fixture("search_ranking")?;

    fixture.log_step("Search ranking by term frequency");
    let output = fixture.run_ms(&["--robot", "search", "commonterm", "--search-type", "bm25"]);
    fixture.assert_success(&output, "search ranking");

    let json = output.json();
    let results = json["results"].as_array().expect("results array");
    assert!(!results.is_empty(), "Ranking search should return results");
    let top_id = results[0]["id"].as_str().unwrap_or_default();
    assert_eq!(
        top_id, "beta-search",
        "Repeated term should rank beta first"
    );

    Ok(())
}

#[test]
fn test_search_caching() -> Result<()> {
    let mut fixture = setup_search_fixture("search_caching")?;

    fixture.log_step("Search caching - first run");
    let output1 = fixture.run_ms(&["--robot", "search", "commonterm", "--search-type", "bm25"]);
    fixture.assert_success(&output1, "search caching run 1");

    fixture.log_step("Search caching - second run");
    let output2 = fixture.run_ms(&["--robot", "search", "commonterm", "--search-type", "bm25"]);
    fixture.assert_success(&output2, "search caching run 2");

    let results1 = output1.json()["results"].clone();
    let results2 = output2.json()["results"].clone();
    assert_eq!(results1, results2, "Repeated searches should be consistent");

    let max_allowed = output1.elapsed.mul_f32(5.0);
    assert!(
        output2.elapsed <= max_allowed,
        "Second search should not be drastically slower ({}ms vs {}ms)",
        output2.elapsed.as_millis(),
        output1.elapsed.as_millis()
    );

    Ok(())
}

// ==================== Relevance-ranking scenarios (issue #144) ====================
//
// These skills reproduce the corpus shape from issue #144: several skills that
// merely *mention* a term (and sort alphabetically before the on-topic skill)
// versus one skill that is actually *about* the term. The pre-#144 substring
// scan ordered results by `quality_score DESC, id ASC`, so the alphabetical
// decoys always won; real BM25 must rank the on-topic skill first.

const SKILL_DECOY_A: &str = r#"---
name: Aardvark CI Migration
description: Migrating CI runners between clouds
tags: [ci, migration]
---

# Aardvark CI Migration

Guide for migrating CI runner fleets. One step deploys the runner chart with
helm before switching traffic over to the new cloud.
"#;

const SKILL_DECOY_B: &str = r#"---
name: Abacus Production Readiness
description: Production readiness review checklist
tags: [production, checklist]
---

# Abacus Production Readiness

Checklist for production readiness reviews. Confirm the service chart installs
cleanly with helm as part of the final sign-off pass.
"#;

const SKILL_HELM: &str = r#"---
name: Helm Validation
description: Validate helm charts before deploying to Kubernetes
tags: [helm, kubernetes, charts]
---

# Helm Validation

How to validate helm charts. Run helm lint on every chart, then helm template
to render manifests, and helm upgrade --dry-run against the target cluster.

## Notes

Helm chart validation catches schema errors before deploy.
"#;

const SKILL_SECRETS: &str = r#"---
name: Secrets Rotation
description: Rotate secrets stored in vault on a schedule
tags: [secrets, vault, security]
---

# Secrets Rotation

How to rotate secrets kept in vault. Rotate database credentials monthly and
API tokens weekly; vault leases enforce the rotation window.
"#;

fn setup_relevance_fixture(scenario: &str) -> Result<E2EFixture> {
    let mut fixture = E2EFixture::new(scenario);

    fixture.log_step("Initialize ms");
    let output = fixture.init();
    fixture.assert_success(&output, "init");

    fixture.log_step("Create relevance corpus (alphabetical decoys + on-topic skills)");
    fixture.create_skill_in_layer("aardvark-ci-migration", SKILL_DECOY_A, "project")?;
    fixture.create_skill_in_layer("abacus-production-readiness", SKILL_DECOY_B, "project")?;
    fixture.create_skill_in_layer("helm-validation", SKILL_HELM, "project")?;
    fixture.create_skill_in_layer("secrets-rotation", SKILL_SECRETS, "project")?;

    fixture.log_step("Index skills");
    let output = fixture.run_ms(&["--robot", "index"]);
    fixture.assert_success(&output, "index");

    fixture.log_step("Seed embeddings for hybrid search");
    seed_embeddings(&fixture)?;

    Ok(fixture)
}

/// Issue #144: a query term that several skills merely mention must rank the
/// skill that is actually *about* the term first — not whichever id sorts
/// alphabetically earliest.
#[test]
fn test_search_relevance_beats_alphabetical_order() -> Result<()> {
    let mut fixture = setup_relevance_fixture("search_relevance_alpha")?;

    for search_type in ["bm25", "hybrid"] {
        fixture.log_step(&format!("Relevance search ({search_type})"));
        let output = fixture.run_ms(&["--robot", "search", "helm", "--search-type", search_type]);
        fixture.assert_success(&output, "search helm");

        let json = output.json();
        let results = json["results"].as_array().expect("results array");
        assert!(
            !results.is_empty(),
            "{search_type}: 'helm' should return results"
        );
        let top_id = results[0]["id"].as_str().unwrap_or_default();
        assert_eq!(
            top_id,
            "helm-validation",
            "{search_type}: the skill about helm must outrank alphabetical decoys \
             that merely mention it (issue #144); got order {:?}",
            results
                .iter()
                .map(|r| r["id"].as_str().unwrap_or_default())
                .collect::<Vec<_>>()
        );
    }

    Ok(())
}

/// Issue #144: multi-word queries must not silently AND away to zero results.
/// "rotate secrets infisical vault" matched nothing under the substring scan
/// because no skill contains the literal token "infisical"; BM25 treats terms
/// as a disjunction and still surfaces the secrets/vault skill.
#[test]
fn test_search_multiword_query_partial_match() -> Result<()> {
    let mut fixture = setup_relevance_fixture("search_relevance_multiword")?;

    fixture.log_step("Multi-word query with one unmatched token");
    let output = fixture.run_ms(&[
        "--robot",
        "search",
        "rotate secrets infisical vault",
        "--search-type",
        "bm25",
    ]);
    fixture.assert_success(&output, "search multiword");

    let json = output.json();
    let results = json["results"].as_array().expect("results array");
    assert!(
        !results.is_empty(),
        "multi-word query must not AND away to zero results (issue #144)"
    );
    let top_id = results[0]["id"].as_str().unwrap_or_default();
    assert_eq!(
        top_id, "secrets-rotation",
        "the secrets/vault skill should top a rotate-secrets-vault query"
    );

    Ok(())
}

#[test]
fn test_search_no_results() -> Result<()> {
    let mut fixture = setup_search_fixture("search_no_results")?;

    fixture.log_step("Search with no results");
    let output = fixture.run_ms(&[
        "--robot",
        "search",
        "nonexistenttoken",
        "--search-type",
        "bm25",
    ]);
    fixture.assert_success(&output, "search no results");

    let json = output.json();
    let results = json["results"].as_array().expect("results array");
    assert!(
        results.is_empty(),
        "Search with no results should return empty list"
    );

    Ok(())
}

#[test]
fn exact_alias_lookup_tracks_registry_and_respects_filters() -> Result<()> {
    let mut fixture = setup_search_fixture("search_live_alias")?;
    let alias = "opaque-lookup-key";
    let added = fixture.run_ms(&["--robot", "alias", "add", alias, "--target", "alpha-search"]);
    fixture.assert_success(&added, "add alias");

    for mode in ["bm25", "hybrid", "semantic"] {
        let output = fixture.run_ms(&[
            "--robot",
            "search",
            alias,
            "--search-type",
            mode,
            "--explain",
        ]);
        fixture.assert_success(&output, "lookup alias");
        let json = output.json();
        assert_eq!(json["search_type"], "exact_alias");
        assert_eq!(json["count"], 1);
        assert_eq!(json["results"][0]["id"], "alpha-search");
    }

    let filtered = fixture.run_ms(&["--robot", "search", alias, "--tags", "beta"]);
    fixture.assert_success(&filtered, "filter alias");
    assert_eq!(filtered.json()["count"], 0);

    let removed = fixture.run_ms(&["--robot", "alias", "remove", alias]);
    fixture.assert_success(&removed, "remove alias");
    let missing = fixture.run_ms(&["--robot", "search", alias, "--search-type", "bm25"]);
    fixture.assert_success(&missing, "search removed alias");
    assert_eq!(missing.json()["count"], 0);
    Ok(())
}

#[test]
fn search_and_task_suggestions_follow_replacements_to_the_loadable_skill() -> Result<()> {
    let mut fixture = setup_search_fixture("search_replacement_chain")?;
    let db_path = fixture.ms_root.join("ms.db");
    let db = Database::open(&db_path)?;
    // A previously valid shortcut and two successive retirements. Each
    // intermediate row still exists so past usage and evidence are preserved.
    db.upsert_alias("original-shortcut", "alpha-search", "short", "2025-01-01")?;
    for (old, new) in [
        ("alpha-search", "beta-search"),
        ("beta-search", "gamma-search"),
    ] {
        db.update_skill_deprecation(old, true, None)?;
        db.upsert_alias(old, new, "deprecated", "2025-01-01")?;
    }
    drop(db);

    for query in ["original-shortcut", "alpha-search", "beta-search"] {
        let search = fixture.run_ms(&["--robot", "search", query, "--explain"]);
        fixture.assert_success(&search, "search a retired reference");
        let json = search.json();
        assert_eq!(json["search_type"], "exact_alias", "{json}");
        assert_eq!(json["count"], 1, "{json}");
        assert_eq!(json["results"][0]["id"], "gamma-search", "{json}");

        let suggestion = fixture.run_ms(&[
            "--robot",
            "suggest",
            "--query",
            query,
            "--no-bandit",
            "--ignore-cooldowns",
        ]);
        fixture.assert_success(&suggestion, "suggest for a retired reference");
        let json = suggestion.json();
        let items = json["suggestions"].as_array().expect("suggestions");
        assert_eq!(items.len(), 1, "{json}");
        assert_eq!(items[0]["skill_id"], "gamma-search", "{json}");
    }
    let filtered = fixture.run_ms(&["--robot", "search", "original-shortcut", "--tags", "beta"]);
    fixture.assert_success(&filtered, "filter the replacement");
    assert_eq!(filtered.json()["count"], 0);

    let db = Database::open(&db_path)?;
    // An active ID takes precedence over a colliding mapping from an old
    // store. A cycle among retired records must surface as an error.
    db.upsert_alias("gamma-search", "beta-search", "short", "2025-01-01")?;
    db.upsert_alias("beta-search", "alpha-search", "deprecated", "2025-01-01")?;
    drop(db);
    let collision = fixture.run_ms(&["--robot", "search", "gamma-search", "--explain"]);
    fixture.assert_success(&collision, "search active skill with colliding alias");
    assert_eq!(collision.json()["results"][0]["id"], "gamma-search");

    for command in [
        vec!["--robot", "search", "original-shortcut"],
        vec!["--robot", "suggest", "--query", "original-shortcut"],
    ] {
        let invalid = fixture.run_ms(&command);
        assert!(!invalid.success, "cyclic references must fail");
        assert!(
            format!("{} {}", invalid.stdout, invalid.stderr).contains("cyclic skill alias chain"),
            "stdout={} stderr={}",
            invalid.stdout,
            invalid.stderr
        );
    }
    Ok(())
}

#[test]
fn hybrid_winner_is_independent_of_the_requested_page_size() -> Result<()> {
    let mut fixture = setup_search_fixture("search_full_hybrid_ranking")?;
    let term = "ornithology";
    let mut skills = Vec::new();
    let db = Database::open(fixture.ms_root.join("ms.db"))?;
    let mut skill = db.get_skill("alpha-search")?.unwrap();
    skill.body = term.to_string();
    for n in 0..51 {
        skill.id = format!("short-{n}");
        skills.push(skill.clone());
    }
    // This skill ranks last lexically because of length normalization. Only
    // this one has positive independent vector evidence for the query.
    skill.id = "combined-winner".into();
    skill.body = format!("{term} {}", "padding ".repeat(400));
    skills.push(skill.clone());
    let embedding = HashEmbedder::new(384).embed(term);
    db.with_transaction(|db| {
        for item in &skills {
            db.upsert_skill(item)?;
        }
        db.upsert_embedding(&EmbeddingRecord {
            skill_id: skill.id.clone(),
            embedding,
            dims: 384,
            embedder_type: "hash".into(),
            content_hash: Some(skill.content_hash.clone()),
            computed_at: String::new(),
        })
    })?;
    drop(db);
    let index = ms::search::SearchIndex::open(fixture.ms_root.join("index"))?;
    index.index_skills(&skills)?;
    assert_eq!(index.search(term, 52)?[51].skill_id, skill.id);
    drop(index);

    let mut winners = Vec::new();
    for limit in ["1", "2", "52"] {
        let output = fixture.run_ms(&["--robot", "search", term, "--explain", "--limit", limit]);
        fixture.assert_success(&output, "full hybrid ranking");
        let winner = output.json()["results"][0].clone();
        assert_eq!(winner["id"], skill.id);
        assert_eq!(winner["explanation"]["bm25_rank"], 52);
        assert_eq!(winner["explanation"]["semantic_rank"], 1);
        winners.push(winner);
    }
    assert!(winners.windows(2).all(|pair| pair[0] == pair[1]));
    Ok(())
}

#[test]
fn semantic_search_excludes_negative_evidence_and_disabled_channels() -> Result<()> {
    let mut fixture = setup_search_fixture("search_disabled_channels")?;
    let db = Database::open(fixture.ms_root.join("ms.db"))?;
    let mut vector = db.get_embedding("alpha-search")?.unwrap();
    vector.embedding = HashEmbedder::new(384)
        .embed("zebradrive")
        .into_iter()
        .map(|v| -v)
        .collect();
    db.upsert_embedding(&vector)?;
    drop(db);

    let configured = fixture.run_ms(&["--robot", "config", "search.bm25_weight", "0.0"]);
    fixture.assert_success(&configured, "disable lexical evidence");
    for mode in ["semantic", "hybrid"] {
        let output = fixture.run_ms(&[
            "--robot",
            "search",
            "zebradrive",
            "--tags",
            "alpha",
            "--search-type",
            mode,
        ]);
        fixture.assert_success(&output, mode);
        assert_eq!(output.json()["count"], 0);
    }
    Ok(())
}

#[test]
fn hybrid_search_applies_context_before_truncating() -> Result<()> {
    let mut fixture = setup_search_fixture("search_context_before_limit")?;
    // Keep lexical ranks distinct and close enough that a recent load changes
    // the winner. The relative BM25 order itself is deliberately unconstrained.
    let configured = fixture.run_ms(&["--robot", "config", "search.semantic_weight", "0.0"]);
    fixture.assert_success(&configured, "select lexical RRF scores");
    let initial = fixture.run_ms(&[
        "--robot",
        "search",
        "commonterm",
        "--limit",
        "3",
        "--explain",
    ]);
    fixture.assert_success(&initial, "initial ranking");
    let initial = initial.json();
    let promoted = initial["results"][1]["id"]
        .as_str()
        .expect("second hit")
        .to_owned();

    let loaded = fixture.run_ms(&["--robot", "load", &promoted]);
    fixture.assert_success(&loaded, "record recent load");
    let limited = fixture.run_ms(&[
        "--robot",
        "search",
        "commonterm",
        "--limit",
        "1",
        "--explain",
    ]);
    fixture.assert_success(&limited, "contextual top hit");
    let json = limited.json();
    assert_eq!(json["results"][0]["id"], promoted);
    let why = &json["results"][0]["explanation"];
    let boost = why["context_boost"].as_f64().expect("context boost");
    let base = why["bm25_rrf_contribution"]
        .as_f64()
        .expect("lexical contribution");
    let score = json["results"][0]["score"].as_f64().expect("final score");
    assert!(boost > 0.0 && (score - base - boost).abs() < 1e-6);
    Ok(())
}

#[test]
fn embedding_outage_preserves_lexical_search_and_recovers_on_retry() -> Result<()> {
    use httpmock::prelude::*;

    const KEY_ENV: &str = "MS_SEARCH_EMBEDDING_TEST_KEY";
    let env = [(KEY_ENV, "not-a-real-key"), ("NO_PROXY", "127.0.0.1")];
    let mut fixture = setup_search_fixture("search_embedding_outage")?;
    let server = MockServer::start();
    let mut available = server.mock(|when, then| {
        when.method(POST).path("/embeddings");
        then.status(200).json_body(serde_json::json!({
            "data": [{"embedding": [1, 0]}],
        }));
    });

    let mut config: toml::Table = std::fs::read_to_string(&fixture.config_path)?
        .parse()
        .expect("fixture configuration");
    let search = config["search"]
        .as_table_mut()
        .expect("search configuration");
    search.insert("embedding_backend".to_string(), "api".into());
    search.insert("embedding_dims".to_string(), 2_i64.into());
    search.insert("api_endpoint".to_string(), server.url("/embeddings").into());
    search.insert("api_model".to_string(), "test-model".into());
    search.insert("api_key_env".to_string(), KEY_ENV.into());
    search.insert("semantic_weight".to_string(), 0.0.into());
    std::fs::write(&fixture.config_path, config.to_string())?;
    let lexical = fixture.run_ms_with_env(&["--robot", "search", "zebradrive", "--explain"], &env);
    fixture.assert_success(&lexical, "zero-weight semantic channel");
    assert_eq!(lexical.json()["results"][0]["id"], "alpha-search");
    available.assert_calls(0);
    config["search"]["semantic_weight"] = 0.5.into();
    std::fs::write(&fixture.config_path, config.to_string())?;
    let indexed = fixture.run_ms_with_env(&["--robot", "index"], &env);
    fixture.assert_success(&indexed, "index with available embedding service");
    assert_eq!(indexed.json()["embeddings"]["written"], 3);

    fixture.log_step("Re-index repairs a zero vector even when its metadata says current");
    {
        let db = Database::open(fixture.ms_root.join("ms.db"))?;
        let mut broken = db
            .get_embedding("alpha-search")?
            .expect("initial embedding");
        broken.embedding = vec![0.0; broken.dims];
        db.upsert_embedding(&broken)?;
    }
    let repaired = fixture.run_ms_with_env(&["--robot", "index"], &env);
    fixture.assert_success(&repaired, "repair invalid stored embedding");
    assert_eq!(repaired.json()["embeddings"]["written"], 1);
    available.delete();

    fixture.log_step("Provider outage is an error for operations requiring vectors");
    let mut unavailable = server.mock(|when, then| {
        when.method(POST).path("/embeddings");
        then.status(503).body("private provider diagnostics");
    });
    for args in [
        vec![
            "--robot",
            "search",
            "zebradrive",
            "--search-type",
            "semantic",
        ],
        vec!["--robot", "embed", "zebradrive"],
        vec!["--robot", "dedup", "scan"],
    ] {
        let output = fixture.run_ms_with_env(&args, &env);
        assert!(
            !output.success,
            "{args:?} must not report fabricated success"
        );
        let json = output.json();
        assert_eq!(json["status"], "error");
        let message = json["message"].as_str().expect("error message");
        assert!(message.contains("Embedding failed") && message.contains("503"));
        assert!(!message.contains("private provider diagnostics"));
    }

    fixture.log_step("Hybrid mode still returns lexical matches during the outage");
    let fallback = fixture.run_ms_with_env(&["--robot", "search", "zebradrive", "--explain"], &env);
    fixture.assert_success(&fallback, "hybrid lexical fallback");
    let fallback = fallback.json();
    assert_eq!(fallback["search_type"], "bm25");
    assert_eq!(fallback["results"][0]["id"], "alpha-search");

    fixture.log_step("Index keeps updated text searchable and retires its obsolete vector");
    fixture.create_skill_in_layer(
        "alpha-search",
        &format!("{SKILL_ALPHA}\nFresh outagecanary instructions.\n"),
        "project",
    )?;
    let indexed = fixture.run_ms_with_env(&["--robot", "index"], &env);
    fixture.assert_success(&indexed, "lexical indexing during embedding outage");
    assert_eq!(indexed.json()["embeddings"]["written"], 0);
    {
        let db = Database::open(fixture.ms_root.join("ms.db"))?;
        assert!(db.get_embedding("alpha-search")?.is_none());
    }
    let refreshed = fixture.run_ms_with_env(
        &["--robot", "search", "outagecanary", "--search-type", "bm25"],
        &env,
    );
    fixture.assert_success(&refreshed, "updated lexical content");
    assert_eq!(refreshed.json()["results"][0]["id"], "alpha-search");

    fixture.log_step("An unchanged re-index backfills vectors after the service recovers");
    unavailable.delete();
    let _recovered = server.mock(|when, then| {
        when.method(POST).path("/embeddings");
        then.status(200).json_body(serde_json::json!({
            "data": [{"embedding": [1, 0]}],
        }));
    });
    let indexed = fixture.run_ms_with_env(&["--robot", "index"], &env);
    fixture.assert_success(&indexed, "retry after embedding service recovery");
    assert_eq!(indexed.json()["embeddings"]["written"], 1);
    let semantic = fixture.run_ms_with_env(
        &[
            "--robot",
            "search",
            "outagecanary",
            "--search-type",
            "semantic",
        ],
        &env,
    );
    fixture.assert_success(&semantic, "semantic search after recovery");
    assert!(!semantic.json()["results"].as_array().unwrap().is_empty());
    Ok(())
}

#[test]
fn subword_backend_reindexes_legacy_vectors_in_its_own_space() -> Result<()> {
    let mut fixture = setup_search_fixture("search_subword_identity")?;
    let configured = fixture.run_ms(&["--robot", "config", "search.embedding_backend", "subword"]);
    fixture.assert_success(&configured, "select explicit subword retrieval");

    // Old releases labeled subword vectors as local model output. Retain one
    // such row alongside hash rows; neither is valid in the new vector space.
    {
        let db = Database::open(fixture.ms_root.join("ms.db"))?;
        let mut legacy = db.get_embedding("alpha-search")?.unwrap();
        legacy.embedder_type = "local".into();
        db.upsert_embedding(&legacy)?;
    }
    let before = fixture.run_ms(&[
        "--robot",
        "search",
        "zebradrive",
        "--search-type",
        "semantic",
    ]);
    fixture.assert_success(&before, "ignore incompatible stored vectors");
    assert_eq!(before.json()["count"], 0);

    let embedded = fixture.run_ms(&["--robot", "embed", "refactoring rust modules", "--full"]);
    fixture.assert_success(&embedded, "explicit subword embedding");
    let embedded = embedded.json();
    assert_eq!(embedded["backend"], "subword");
    let identity = embedded["identity"]
        .as_str()
        .expect("vector space identity");
    assert!(identity.starts_with("subword:"));
    assert_eq!(embedded["dimensions"], 384);
    assert_eq!(embedded["embedding"].as_array().unwrap().len(), 384);

    // No force flag or content edit: a changed backend alone must backfill.
    let indexed = fixture.run_ms(&["--robot", "index"]);
    fixture.assert_success(&indexed, "reindex for the selected vector space");
    assert_eq!(indexed.json()["embeddings"]["backend"], "subword");
    assert_eq!(indexed.json()["embeddings"]["written"], 3);
    {
        let db = Database::open(fixture.ms_root.join("ms.db"))?;
        let vectors = db.get_embeddings_for(identity, 384)?;
        assert_eq!(vectors.len(), 3);
        assert!(db.get_embeddings_for("local", 384)?.is_empty());
        assert!(db.get_embeddings_for("hash", 384)?.is_empty());
    }
    let repeated = fixture.run_ms(&["--robot", "index"]);
    fixture.assert_success(&repeated, "reuse current subword vectors");
    assert_eq!(repeated.json()["embeddings"]["written"], 0);

    let after = fixture.run_ms(&[
        "--robot",
        "search",
        "zebradrive",
        "--search-type",
        "semantic",
    ]);
    fixture.assert_success(&after, "retrieve using subword vectors");
    assert_eq!(after.json()["results"][0]["id"], "alpha-search");
    Ok(())
}

#[test]
fn unavailable_local_models_do_not_fabricate_embedding_success() -> Result<()> {
    let mut fixture = setup_search_fixture("search_local_unavailable")?;
    let configured = fixture.run_ms(&["--robot", "config", "search.embedding_backend", "local"]);
    fixture.assert_success(&configured, "select local model inference");
    for args in [
        vec!["--robot", "embed", "zebradrive"],
        vec![
            "--robot",
            "search",
            "zebradrive",
            "--search-type",
            "semantic",
        ],
        vec![
            "--robot",
            "search",
            "zebradrive",
            "--search-type",
            "semantic",
            "--limit",
            "0",
        ],
    ] {
        let output = fixture.run_ms(&args);
        assert!(
            !output.success,
            "{args:?} must report unavailable inference"
        );
        let json = output.json();
        assert_eq!(json["status"], "error");
        let message = json["message"].as_str().expect("error message");
        assert!(message.contains("No model was loaded"));
        assert!(message.contains("subword"));
    }

    let hybrid_plain = fixture.run_ms(&["--robot", "search", "zebradrive"]);
    fixture.assert_success(&hybrid_plain, "plain hybrid lexical fallback");
    let plain_json = hybrid_plain.json();
    assert_eq!(plain_json["search_type"], "bm25");
    assert_eq!(plain_json["fallback"]["requested_mode"], "hybrid");
    assert_eq!(plain_json["fallback"]["requested_backend"], "local");
    assert!(
        plain_json["fallback"]["reason"]
            .as_str()
            .unwrap()
            .contains("No model was loaded")
    );

    let hybrid = fixture.run_ms(&["--robot", "search", "zebradrive", "--explain"]);
    fixture.assert_success(&hybrid, "explicitly labeled lexical fallback");
    let hybrid_json = hybrid.json();
    assert_eq!(hybrid_json["search_type"], "bm25");
    assert_eq!(hybrid_json["results"][0]["id"], "alpha-search");
    assert!(hybrid_json.get("embedding").is_none());
    assert_eq!(hybrid_json["fallback"]["requested_backend"], "local");

    let indexed = fixture.run_ms(&["--robot", "index"]);
    fixture.assert_success(&indexed, "lexical index without a model");
    let indexed_json = indexed.json();
    assert!(indexed_json["embeddings"]["backend"].is_null());
    assert_eq!(indexed_json["embeddings"]["written"], 0);
    assert_eq!(indexed_json["embeddings"]["status"], "unavailable");
    assert_eq!(indexed_json["embeddings"]["requested_backend"], "local");
    assert!(indexed_json["embeddings"]["error_code"].is_string());

    let db = Database::open(fixture.ms_root.join("ms.db"))?;
    for skill in db.list_skills(100, 0)? {
        if let Some(record) = db.get_embedding(&skill.id)? {
            assert!(
                !record.embedder_type.starts_with("local"),
                "no vector may be cached as local model output: {}",
                record.embedder_type
            );
        }
    }
    Ok(())
}

#[test]
fn missing_or_incompatible_local_model_via_config_and_cli_makes_no_network_fetch() -> Result<()> {
    use httpmock::prelude::*;

    let mut fixture = setup_search_fixture("search_local_missing_incompatible")?;
    let server = MockServer::start();
    let model_mock = server.mock(|when, then| {
        when.path("/model.onnx");
        then.status(200).body("unexpected-network-fetch");
    });
    let tok_mock = server.mock(|when, then| {
        when.path("/tokenizer.json");
        then.status(200).body("unexpected-network-fetch");
    });

    let assets = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/embeddings");
    let missing_model = fixture.ms_root.join("missing-model.onnx");
    let bad_tokenizer = fixture.ms_root.join("bad-tokenizer.json");
    std::fs::write(&bad_tokenizer, "{not-valid-json")?;
    let model_url = server.url("/model.onnx");
    let tok_url = server.url("/tokenizer.json");

    // 1. CLI overrides requesting missing, external-weights, corrupt, or URL models.
    for (label, model_arg, tok_arg) in [
        (
            "missing file via CLI",
            missing_model.to_string_lossy().into_owned(),
            assets.join("tokenizer.json").to_string_lossy().into_owned(),
        ),
        (
            "external-weights ONNX via CLI",
            assets.join("external.onnx").to_string_lossy().into_owned(),
            assets.join("tokenizer.json").to_string_lossy().into_owned(),
        ),
        (
            "invalid tokenizer via CLI",
            assets.join("model.onnx").to_string_lossy().into_owned(),
            bad_tokenizer.to_string_lossy().into_owned(),
        ),
        (
            "URL model/tokenizer via CLI",
            model_url.clone(),
            tok_url.clone(),
        ),
    ] {
        let output = fixture.run_ms(&[
            "--robot",
            "embed",
            "zebradrive",
            "--backend",
            "local",
            "--model-path",
            &model_arg,
            "--tokenizer-path",
            &tok_arg,
            "--dimensions",
            "3",
            "--max-tokens",
            "8",
        ]);
        assert!(!output.success, "{label} must fail cleanly");
        let json = output.json();
        assert_eq!(json["status"], "error", "{label}: {json}");
        let msg = json["message"].as_str().unwrap_or("");
        assert!(msg.contains("No model was loaded"), "{label}: {msg}");
    }

    // 2. Config requesting missing/URL/incompatible models.
    let base_config = std::fs::read_to_string(&fixture.config_path)?;
    for (label, model_cfg, tok_cfg) in [
        (
            "missing model in config",
            missing_model.to_string_lossy().into_owned(),
            assets.join("tokenizer.json").to_string_lossy().into_owned(),
        ),
        ("URL model in config", model_url, tok_url),
        (
            "external weights in config",
            assets.join("external.onnx").to_string_lossy().into_owned(),
            assets.join("tokenizer.json").to_string_lossy().into_owned(),
        ),
    ] {
        let mut config: toml::Table = base_config.parse().expect("parse base config");
        let search = config["search"].as_table_mut().expect("search table");
        search.insert("embedding_backend".into(), "local".into());
        search.insert("embedding_dims".into(), 3_i64.into());
        search.insert("model_path".into(), model_cfg.into());
        search.insert("tokenizer_path".into(), tok_cfg.into());
        search.insert("local_max_tokens".into(), 8_i64.into());
        std::fs::write(&fixture.config_path, config.to_string())?;

        let semantic = fixture.run_ms(&[
            "--robot",
            "search",
            "zebradrive",
            "--search-type",
            "semantic",
        ]);
        assert!(!semantic.success, "{label}: semantic search must fail");
        assert_eq!(semantic.json()["status"], "error");

        let hybrid = fixture.run_ms(&["--robot", "search", "zebradrive", "--explain"]);
        fixture.assert_success(&hybrid, label);
        let hybrid_json = hybrid.json();
        assert_eq!(hybrid_json["search_type"], "bm25", "{label}: {hybrid_json}");
        assert_eq!(hybrid_json["fallback"]["requested_backend"], "local");
        assert!(hybrid_json.get("embedding").is_none());

        let indexed = fixture.run_ms(&["--robot", "index"]);
        fixture.assert_success(&indexed, label);
        let indexed_json = indexed.json();
        assert!(indexed_json["embeddings"]["backend"].is_null());
        assert_eq!(indexed_json["embeddings"]["written"], 0);
        assert_eq!(indexed_json["embeddings"]["status"], "unavailable");
    }

    // Zero implicit network requests must have occurred across every CLI/config attempt.
    model_mock.assert_calls(0);
    tok_mock.assert_calls(0);

    // No lexical/stale entry may have been written under a local model identity.
    let db = Database::open(fixture.ms_root.join("ms.db"))?;
    for skill in db.list_skills(100, 0)? {
        if let Some(record) = db.get_embedding(&skill.id)? {
            assert!(
                !record.embedder_type.starts_with("local"),
                "unexpected local embedding row for {}: {}",
                skill.id,
                record.embedder_type
            );
        }
    }
    Ok(())
}

#[test]
fn prune_similarity_does_not_mix_incompatible_vector_spaces() -> Result<()> {
    let mut fixture = setup_search_fixture("prune_vector_space_isolation")?;
    let unit = {
        let mut v = vec![0.0f32; 384];
        v[0] = 1.0;
        v
    };
    {
        let db = Database::open(fixture.ms_root.join("ms.db"))?;
        // Place identical 384-d vectors into two different vector spaces (`hash` vs `subword`).
        let mut alpha = db.get_embedding("alpha-search")?.unwrap();
        alpha.embedding = unit.clone();
        alpha.embedder_type = "hash".into();
        db.upsert_embedding(&alpha)?;

        let mut beta = db.get_embedding("beta-search")?.unwrap();
        beta.embedding = unit;
        beta.embedder_type = "subword:fnv1a:char3-4:word1-2:v1".into();
        db.upsert_embedding(&beta)?;

        db.delete_embedding("gamma-search")?;
    }

    // Under default `hash`, only one `hash` vector exists so no cross-space pair is emitted.
    let analysis = fixture.run_ms(&["--robot", "prune", "analyze", "--similarity", "0.99"]);
    fixture.assert_success(&analysis, "prune analyze under hash");
    let pairs = analysis.json()["candidates"]["high_similarity"]
        .as_array()
        .expect("high_similarity array")
        .clone();
    assert!(
        pairs.is_empty(),
        "prune must not compare vectors across different backend identities: {pairs:?}"
    );

    // Under unavailable `local` backend, stale `hash`/`subword` vectors are never used.
    let cfg = fixture.run_ms(&["--robot", "config", "search.embedding_backend", "local"]);
    fixture.assert_success(&cfg, "select unavailable local backend");
    let analysis_local = fixture.run_ms(&["--robot", "prune", "analyze", "--similarity", "0.0"]);
    fixture.assert_success(
        &analysis_local,
        "prune analyze with unavailable local backend",
    );
    let pairs_local = analysis_local.json()["candidates"]["high_similarity"]
        .as_array()
        .expect("high_similarity array")
        .clone();
    assert!(
        pairs_local.is_empty(),
        "prune must not reuse stale vectors when local backend is unavailable: {pairs_local:?}"
    );
    Ok(())
}
