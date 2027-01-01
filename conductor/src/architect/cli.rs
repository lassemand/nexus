//! `conductor architect`: the operator's view of the queue, and the hook the
//! sessions run.

use std::io::Write;

use clap::Subcommand;
use sqlx::PgPool;

use super::store;

/// `conductor architect <...>`
#[derive(Debug, Subcommand)]
pub enum ArchitectCommand {
    /// Show the queue: open jobs first, then the latest finished ones.
    List {
        /// Print JSON instead of a table.
        #[arg(long)]
        json: bool,
        /// How many jobs to show.
        #[arg(long, default_value_t = 20)]
        limit: u32,
    },
    /// Check a tool call of an architect session (Claude Code hook; the event
    /// is read from stdin).
    #[command(hide = true)]
    Guard,
}

/// Prints the queue.
pub async fn list(
    json: bool,
    limit: u32,
    pool: &PgPool,
    out: &mut dyn Write,
) -> Result<(), Box<dyn std::error::Error>> {
    let jobs = store::list(pool, i64::from(limit)).await?;
    if json {
        writeln!(out, "{}", serde_json::to_string_pretty(&jobs)?)?;
        return Ok(());
    }
    writeln!(
        out,
        "{:<22} {:<21} {:<14} {:<8} {:>8} {:<9} {:<20} NOTE",
        "KEY", "KIND", "SUBJECT", "STATE", "ATTEMPTS", "TICKET", "UPDATED"
    )?;
    for job in &jobs {
        writeln!(
            out,
            "{:<22} {:<21} {:<14} {:<8} {:>8} {:<9} {:<20} {}",
            job.dedupe_key,
            job.kind.as_str(),
            job.subject.chars().take(14).collect::<String>(),
            job.state,
            job.attempts,
            job.issue_identifier.as_deref().unwrap_or("-"),
            job.updated_at.format("%Y-%m-%d %H:%M:%S"),
            job.note.as_deref().unwrap_or("-"),
        )?;
    }
    Ok(())
}
