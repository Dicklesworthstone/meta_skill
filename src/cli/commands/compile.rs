//! Compile a standalone canonical skill without opening an index or archive.

use std::io::{self, Write};
use std::path::PathBuf;

use clap::Args;
use serde_json::json;

use crate::cli::output::{OutputFormat, emit_json_for_format};
use crate::core::recovery::write_source_files;
use crate::core::spec_lens::compile_markdown;
use crate::core::validation::parse_canonical_spec;
use crate::error::{MsError, Result};

#[derive(Args, Debug)]
pub struct CompileArgs {
    /// Path to skill.spec.json
    pub spec: PathBuf,

    /// Destination file (default: write the document to stdout)
    #[arg(long, value_name = "FILE")]
    pub out: Option<PathBuf>,
}

pub fn run(format: OutputFormat, args: &CompileArgs) -> Result<()> {
    let raw = std::fs::read_to_string(&args.spec)
        .map_err(|err| MsError::InvalidSkill(format!("read {}: {err}", args.spec.display())))?;
    let spec = parse_canonical_spec(&args.spec, &raw)?;
    let document = compile_markdown(&spec);
    if let Some(out) = &args.out {
        if out.try_exists()? && out.canonicalize()? == args.spec.canonicalize()? {
            return Err(MsError::ValidationFailed(
                "output would overwrite the input specification".into(),
            ));
        }
        write_source_files(&[(std::path::absolute(out)?, document.as_bytes())])?;
    }
    if matches!(format, OutputFormat::Human | OutputFormat::Plain) {
        if args.out.is_none() {
            io::stdout().lock().write_all(document.as_bytes())?;
        }
        return Ok(());
    }
    let mut report = json!({
        "status": "ok",
        "skill_id": spec.metadata.id,
        "bytes": document.len()
    });
    if let Some(path) = &args.out {
        report["output"] = json!(path);
    } else {
        report["markdown"] = json!(document);
    }
    emit_json_for_format(&report, format)
}
