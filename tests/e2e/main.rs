//! E2E test suite entry point.

mod auto_load_workflow;
mod backup_workflow;
mod bundle_workflow;
mod cass_workflow;
#[path = "../common/mod.rs"]
mod common;
mod cross_project_workflow;
mod dedup_workflow;
mod doctor_workflow;
mod evidence_source_workflow;
mod experiment_workflow;
#[cfg(unix)]
mod feedback_workflow;
mod fixture;
mod fresh_install;
mod graph_workflow;
mod import_workflow;
mod index_workflow;
mod layer_conflict;
mod list_workflow;
mod load_workflow;
mod mcp_http_workflow;
mod mcp_workflow;
mod meta_skill_workflow;
mod prune_workflow;
mod requirements_workflow;
mod rich_output_workflow;
mod rule_learning;
mod safety_workflow;
mod search_workflow;
mod security_workflow;
mod show_workflow;
mod skill_creation;
mod skill_discovery;
mod skill_test_workflow;
mod suggestions_workflow;
mod swarm_workflow;
mod sync_workflow;
mod template_workflow;
mod uncertainty_workflow;
mod version_workflow;
