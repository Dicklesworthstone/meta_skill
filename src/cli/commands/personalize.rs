//! ms personalize - Adapt skills to user coding style
//!
//! Personalizes generic skills by adapting examples and terminology
//! to match user coding patterns extracted from CASS sessions.

use clap::{Args, Subcommand};
use colored::Colorize;

use crate::app::AppContext;
use crate::cass::CassClient;
use crate::cli::output::{OutputFormat, emit_json};
use crate::dedup::{
    CaseStyle, CodePattern, CommentStyle, NamingConvention, PersonalizedSkill, Personalizer,
    StyleProfile,
};
use crate::error::{MsError, Result};

#[derive(Args, Debug)]
pub struct PersonalizeArgs {
    #[command(subcommand)]
    pub command: PersonalizeCommand,
}

#[derive(Subcommand, Debug)]
pub enum PersonalizeCommand {
    /// Personalize a specific skill
    Skill(SkillArgs),
    /// Extract style profile from CASS sessions
    Extract(ExtractArgs),
    /// Show current style profile
    Show(ShowArgs),
}

#[derive(Args, Debug)]
pub struct SkillArgs {
    /// Skill ID to personalize
    pub skill_id: String,

    /// Output path for personalized skill (default: stdout)
    #[arg(long, short)]
    pub output: Option<String>,

    /// Style profile path (default: extract from recent sessions)
    #[arg(long)]
    pub style: Option<String>,
}

#[derive(Args, Debug)]
pub struct ExtractArgs {
    /// Number of recent CASS sessions to analyze
    #[arg(long, default_value = "10")]
    pub sessions: usize,

    /// CASS project filter
    #[arg(long)]
    pub project: Option<String>,

    /// Output path for style profile (default: ~/.config/ms/style.json)
    #[arg(long, short)]
    pub output: Option<String>,
}

#[derive(Args, Debug)]
pub struct ShowArgs {
    /// Style profile path (default: ~/.config/ms/style.json)
    #[arg(long)]
    pub style: Option<String>,
}

pub fn run(ctx: &AppContext, args: &PersonalizeArgs) -> Result<()> {
    match &args.command {
        PersonalizeCommand::Skill(skill_args) => run_skill(ctx, skill_args),
        PersonalizeCommand::Extract(extract_args) => run_extract(ctx, extract_args),
        PersonalizeCommand::Show(show_args) => run_show(ctx, show_args),
    }
}

fn run_skill(ctx: &AppContext, args: &SkillArgs) -> Result<()> {
    let db = ctx.db.as_ref();

    // Load the skill
    let skill = db.get_skill(&args.skill_id)?;
    let skill = skill.ok_or_else(|| {
        crate::error::MsError::SkillNotFound(format!("skill not found: {}", args.skill_id))
    })?;

    // Load style profile
    let style = load_style_profile(ctx, args.style.as_deref())?;

    // Create personalizer and adapt skill
    let personalizer = Personalizer::new(style);

    if !personalizer.should_personalize(&skill) {
        if ctx.output_format != OutputFormat::Human {
            let output = serde_json::json!({
                "status": "skipped",
                "skill_id": skill.id,
                "reason": "no style preferences to apply or skill not suitable for personalization"
            });
            println!("{}", serde_json::to_string_pretty(&output)?);
        } else {
            println!(
                "{} Skill '{}' does not need personalization (no style preferences to apply)",
                "⚠".yellow(),
                skill.name
            );
        }
        return Ok(());
    }

    let personalized = personalizer.personalize(&skill);

    if ctx.output_format != OutputFormat::Human {
        output_personalized_robot(&personalized)?;
    } else {
        output_personalized_human(&personalized, args.output.as_deref())?;
    }

    Ok(())
}

fn run_extract(ctx: &AppContext, args: &ExtractArgs) -> Result<()> {
    if args.sessions == 0 {
        return Err(MsError::ValidationFailed(
            "--sessions must be greater than zero".into(),
        ));
    }
    let cass = CassClient::from_context(ctx);

    if !cass.is_available() {
        return Err(MsError::CassUnavailable(
            "CASS binary is unavailable; configure cass.cass_path or MS_CASS_PATH".into(),
        ));
    }

    if ctx.output_format == OutputFormat::Human {
        println!(
            "{}",
            "Extracting style profile from CASS sessions...".bold()
        );
        println!();
    }

    let query = args
        .project
        .as_deref()
        .map(str::trim)
        .filter(|query| !query.is_empty())
        .unwrap_or("*");
    let marks = super::cross_project::load_session_marks(&ctx.ms_root)?;
    let sources = super::cross_project::collect_sources(&cass, query, args.sessions, &marks)?;
    let extraction = extract_style_from_sessions(&cass, &sources, &marks)?;
    let style = &extraction.style;

    // Save or output the style profile
    let output_path = args
        .output
        .clone()
        .unwrap_or_else(|| ctx.ms_root.join("style.json").to_string_lossy().to_string());

    // Always persist the extracted style profile to disk
    let json = serde_json::to_string_pretty(&style)?;
    if let Some(parent) = std::path::Path::new(&output_path).parent() {
        if !parent.as_os_str().is_empty() {
            std::fs::create_dir_all(parent)?;
        }
    }
    crate::core::recovery::atomic_write(std::path::Path::new(&output_path), json.as_bytes())?;

    if ctx.output_format != OutputFormat::Human {
        let output = serde_json::json!({
            "status": "ok",
            "sessions_analyzed": extraction.sessions_analyzed,
            "code_samples": extraction.code_samples,
            "style": style,
            "output_path": output_path,
        });
        emit_json(&output)?;
    } else {
        println!(
            "{} Style profile extracted from {} sessions",
            "✓".green(),
            extraction.sessions_analyzed
        );
        println!("  Saved to: {output_path}");
        println!();
        print_style_summary(style);
    }

    Ok(())
}

fn run_show(ctx: &AppContext, args: &ShowArgs) -> Result<()> {
    let style = load_style_profile(ctx, args.style.as_deref())?;

    if ctx.output_format != OutputFormat::Human {
        let output = serde_json::json!({
            "status": "ok",
            "style": style,
        });
        println!("{}", serde_json::to_string_pretty(&output)?);
    } else {
        println!("{}", "Current Style Profile".bold());
        println!();
        print_style_summary(&style);
    }

    Ok(())
}

/// Load style profile from file or extract from sessions
fn load_style_profile(ctx: &AppContext, path: Option<&str>) -> Result<StyleProfile> {
    if let Some(path) = path {
        // Load from specified path
        let content = std::fs::read_to_string(path).map_err(|e| {
            crate::error::MsError::Config(format!("failed to read style profile: {e}"))
        })?;
        let style: StyleProfile = serde_json::from_str(&content).map_err(|e| {
            crate::error::MsError::Config(format!("failed to parse style profile: {e}"))
        })?;
        return Ok(style);
    }

    // Try ms_root/style.json first, then fallback to config_dir/ms/style.json
    let ms_root_style = ctx.ms_root.join("style.json");
    if ms_root_style.exists() {
        let content = std::fs::read_to_string(&ms_root_style).map_err(|e| {
            crate::error::MsError::Config(format!("failed to read style profile: {e}"))
        })?;
        let style: StyleProfile = serde_json::from_str(&content).map_err(|e| {
            crate::error::MsError::Config(format!("failed to parse style profile: {e}"))
        })?;
        return Ok(style);
    }

    // Try default path
    let default_path = dirs::config_dir()
        .unwrap_or_else(|| std::path::PathBuf::from("."))
        .join("ms")
        .join("style.json");

    if default_path.exists() {
        let content = std::fs::read_to_string(&default_path).map_err(|e| {
            crate::error::MsError::Config(format!("failed to read style profile: {e}"))
        })?;
        let style: StyleProfile = serde_json::from_str(&content).map_err(|e| {
            crate::error::MsError::Config(format!("failed to parse style profile: {e}"))
        })?;
        return Ok(style);
    }

    // Return default style if no profile exists
    if ctx.output_format == OutputFormat::Human {
        eprintln!("{} No style profile found, using defaults", "⚠".yellow());
        eprintln!("  Run 'ms personalize extract' to create a profile from CASS sessions");
    }

    Ok(StyleProfile::default())
}

struct StyleExtraction {
    style: StyleProfile,
    sessions_analyzed: usize,
    code_samples: usize,
}

/// Extract from independent, allowed sources. A failed or empty scan must not
/// replace a learned profile with fabricated default preferences.
fn extract_style_from_sessions(
    cass: &CassClient,
    sources: &[super::cross_project::MatchedSource],
    marks: &[super::cross_project::SessionMarkRecord],
) -> Result<StyleExtraction> {
    let mut style = StyleProfile::default();
    let mut code_samples: Vec<String> = Vec::new();
    let mut sessions_analyzed = 0;

    for source in sources {
        if source.excludes_positive_evidence(marks) {
            continue;
        }
        let session = cass.get_session(&source.matched.path)?;
        if marks.iter().any(|mark| {
            mark.excludes_positive_evidence()
                && (mark.session_id == session.id || mark.session_id == session.path)
        }) {
            continue;
        }
        let clean = crate::cass::mining::without_tainted_messages(&session, false);
        let clean = crate::cass::mining::with_secrets_redacted(&clean);
        sessions_analyzed += 1;
        for msg in &clean.messages {
            if msg.role == "assistant" {
                code_samples.extend(
                    extract_code_blocks(&msg.content)
                        .into_iter()
                        .filter(|sample| !sample.trim().is_empty()),
                );
            }
        }
    }

    if code_samples.is_empty() {
        return Err(MsError::ValidationFailed(
            "No usable assistant code samples found in eligible CASS sessions; the style profile was not updated".into(),
        ));
    }
    style.naming = analyze_naming_conventions(&code_samples);
    style.patterns = analyze_code_patterns(&code_samples);
    style.comment_style = analyze_comment_style(&code_samples);
    style.language_prefs.insert(
        "default".to_string(),
        crate::dedup::LanguagePrefs {
            error_handling: style.patterns.first().map(|p| p.name.clone()),
            async_patterns: None,
            test_framework: None,
        },
    );

    Ok(StyleExtraction {
        style,
        sessions_analyzed,
        code_samples: code_samples.len(),
    })
}

/// Extract code blocks from markdown content
fn extract_code_blocks(content: &str) -> Vec<String> {
    let mut blocks = Vec::new();
    let mut in_block = false;
    let mut current_block = String::new();

    for line in content.lines() {
        if line.starts_with("```") {
            if in_block {
                blocks.push(current_block.clone());
                current_block.clear();
                in_block = false;
            } else {
                in_block = true;
            }
        } else if in_block {
            current_block.push_str(line);
            current_block.push('\n');
        }
    }

    blocks
}

/// Analyze code samples for naming conventions
fn analyze_naming_conventions(samples: &[String]) -> NamingConvention {
    let mut snake_count = 0;
    let mut camel_count = 0;

    // Simple heuristic: count underscore-separated vs camelCase identifiers
    for sample in samples {
        // Count snake_case patterns (word_word)
        snake_count += sample.matches('_').count();

        // Count camelCase patterns (lowercase followed by uppercase)
        let chars: Vec<char> = sample.chars().collect();
        for i in 1..chars.len() {
            if chars[i - 1].is_lowercase() && chars[i].is_uppercase() {
                camel_count += 1;
            }
        }
    }

    let mut pascal_count = 0usize;
    let mut kebab_count = 0usize;
    for sample in samples {
        for word in sample.split_whitespace() {
            if word.chars().next().is_some_and(char::is_uppercase)
                && word.contains(char::is_lowercase)
            {
                pascal_count += 1;
            }
            if word.contains('-') && !word.starts_with('-') {
                kebab_count += 1;
            }
        }
    }

    NamingConvention {
        variable_case: if snake_count > camel_count * 2 {
            CaseStyle::SnakeCase
        } else if camel_count > snake_count * 2 {
            CaseStyle::CamelCase
        } else if pascal_count > (snake_count + camel_count) * 2 {
            CaseStyle::PascalCase
        } else if kebab_count > (snake_count + camel_count) * 2 {
            CaseStyle::KebabCase
        } else {
            CaseStyle::SnakeCase // Default to snake_case
        },
        function_case: CaseStyle::SnakeCase,
        use_abbreviations: false,
        abbreviations: vec![],
    }
}

/// Analyze code samples for common patterns
fn analyze_code_patterns(samples: &[String]) -> Vec<CodePattern> {
    let mut patterns = Vec::new();

    let all_code = samples.join("\n");

    // Check for early return pattern
    let early_return_count = all_code.matches("return Err").count()
        + all_code.matches("return None").count()
        + all_code.matches("return;").count();
    if early_return_count > 2 {
        patterns.push(CodePattern {
            name: "early_return".to_string(),
            description: "Return early from functions on error/invalid cases".to_string(),
            example: Some("if !valid { return Err(...); }".to_string()),
            preference_strength: (early_return_count as f32 / samples.len() as f32).min(1.0),
        });
    }

    // Check for guard clause pattern
    let guard_count = all_code.matches("if !").count() + all_code.matches("if let Err").count();
    if guard_count > 2 {
        patterns.push(CodePattern {
            name: "guard_clause".to_string(),
            description: "Use guard clauses to handle edge cases first".to_string(),
            example: None,
            preference_strength: (guard_count as f32 / samples.len() as f32).min(1.0),
        });
    }

    // Check for Result/Option chaining
    let chain_count = all_code.matches(".map(").count()
        + all_code.matches(".and_then(").count()
        + all_code.matches(".ok_or").count();
    if chain_count > 3 {
        patterns.push(CodePattern {
            name: "method_chaining".to_string(),
            description: "Chain Result/Option methods instead of match expressions".to_string(),
            example: None,
            preference_strength: (chain_count as f32 / (samples.len() * 2) as f32).min(1.0),
        });
    }

    patterns
}

/// Analyze code samples for comment style
fn analyze_comment_style(samples: &[String]) -> CommentStyle {
    let all_code = samples.join("\n");

    let doc_comment_count = all_code.matches("///").count() + all_code.matches("//!").count();
    let todo_count = all_code.matches("TODO").count() + all_code.matches("FIXME").count();
    let block_comment_count = all_code.matches("/*").count();
    let slash_comment_count = all_code.matches("//").count();

    CommentStyle {
        use_doc_comments: doc_comment_count > 2,
        inline_style: if block_comment_count > slash_comment_count {
            crate::dedup::InlineCommentStyle::BlockComment
        } else {
            crate::dedup::InlineCommentStyle::DoubleSlash
        },
        use_todo_markers: todo_count > 0,
    }
}

fn output_personalized_robot(personalized: &PersonalizedSkill) -> Result<()> {
    let output = serde_json::json!({
        "status": "ok",
        "original_id": personalized.original_id,
        "original_name": personalized.original_name,
        "adaptations_applied": personalized.adaptations_applied,
        "adapted_content": personalized.adapted_content,
    });
    println!("{}", serde_json::to_string_pretty(&output)?);
    Ok(())
}

fn output_personalized_human(
    personalized: &PersonalizedSkill,
    output_path: Option<&str>,
) -> Result<()> {
    if personalized.adaptations_applied.is_empty() {
        println!(
            "{} No adaptations were applied to '{}'",
            "⚠".yellow(),
            personalized.original_name
        );
        return Ok(());
    }

    println!(
        "{} Personalized: {}",
        "✓".green(),
        personalized.original_name.bold()
    );
    println!();
    println!("{}", "Adaptations applied:".dimmed());
    for adaptation in &personalized.adaptations_applied {
        println!("  • {adaptation}");
    }
    println!();

    if let Some(path) = output_path {
        std::fs::write(path, &personalized.adapted_content)?;
        println!("Saved to: {path}");
    } else {
        println!("{}", "Adapted content:".dimmed());
        println!("{}", "-".repeat(40));
        println!("{}", personalized.adapted_content);
    }

    Ok(())
}

fn print_style_summary(style: &StyleProfile) {
    println!("{}", "Naming Conventions:".cyan());
    println!("  Variable case: {:?}", style.naming.variable_case);
    println!("  Function case: {:?}", style.naming.function_case);
    println!("  Use abbreviations: {}", style.naming.use_abbreviations);
    println!();

    println!("{}", "Code Patterns:".cyan());
    if style.patterns.is_empty() {
        println!("  (none detected)");
    } else {
        for pattern in &style.patterns {
            println!(
                "  • {} (strength: {:.0}%)",
                pattern.name,
                pattern.preference_strength * 100.0
            );
            println!("    {}", pattern.description.dimmed());
        }
    }
    println!();

    println!("{}", "Comment Style:".cyan());
    println!(
        "  Doc comments: {}",
        if style.comment_style.use_doc_comments {
            "yes"
        } else {
            "no"
        }
    );
    println!("  Inline style: {:?}", style.comment_style.inline_style);
    println!(
        "  TODO markers: {}",
        if style.comment_style.use_todo_markers {
            "yes"
        } else {
            "no"
        }
    );
    println!();

    println!("{}", "Tech Preferences:".cyan());
    if style.tech_preferences.is_empty() {
        println!("  (none detected)");
    } else {
        for tech in &style.tech_preferences {
            println!("  • {tech}");
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use clap::Parser;

    #[derive(Parser)]
    struct TestCli {
        #[command(subcommand)]
        command: PersonalizeCommand,
    }

    #[test]
    fn test_skill_args_parse() {
        let cli = TestCli::parse_from(["test", "skill", "my-skill"]);
        if let PersonalizeCommand::Skill(args) = cli.command {
            assert_eq!(args.skill_id, "my-skill");
        } else {
            panic!("Expected Skill command");
        }
    }

    #[test]
    fn test_extract_args_parse() {
        let cli = TestCli::parse_from(["test", "extract", "--sessions", "20"]);
        if let PersonalizeCommand::Extract(args) = cli.command {
            assert_eq!(args.sessions, 20);
        } else {
            panic!("Expected Extract command");
        }
    }

    #[test]
    fn test_extract_code_blocks() {
        let content = r#"Here is some code:

```rust
fn main() {
    println!("Hello");
}
```

And more text.

```python
def foo():
    pass
```
"#;
        let blocks = extract_code_blocks(content);
        assert_eq!(blocks.len(), 2);
        assert!(blocks[0].contains("fn main()"));
        assert!(blocks[1].contains("def foo()"));
    }

    #[test]
    fn test_analyze_naming_conventions_snake() {
        let samples = vec![
            "let user_name = get_user_name();".to_string(),
            "fn calculate_total_price() {}".to_string(),
        ];
        let naming = analyze_naming_conventions(&samples);
        assert_eq!(naming.variable_case, CaseStyle::SnakeCase);
    }

    #[test]
    fn test_analyze_naming_conventions_camel() {
        let samples = vec![
            "let userName = getUserName();".to_string(),
            "function calculateTotalPrice() {}".to_string(),
        ];
        let naming = analyze_naming_conventions(&samples);
        assert_eq!(naming.variable_case, CaseStyle::CamelCase);
    }
}
