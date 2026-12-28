//! `eimer time`: record work in the repo and book it to Haben (self-hosted bookkeeping).
//!
//! Every PR adds a pending entry (`.time/*.md`, via `eimer time add`) or states
//! `Time: none (reason)` in its body; a required CI check blocks merging otherwise.
//! The pre-push hook (`eimer time hook install`, also run by `init`) writes and
//! updates the branch's entry from measured focus time.
//! `eimer time book` turns pending entries into Haben time entries and deletes the files.
//! Invoices are written in Haben; `eimer time report` adds the time report to them.

mod activity;
mod block;
mod book;
mod capture;
mod document;
mod duration;
mod haben;
mod hook;
mod pending;
mod plan;
mod repo;
mod report;
mod setup;
mod store;
mod suggest;

use anyhow::Result;
use clap::{Args, Subcommand};

#[derive(Args)]
pub struct TimeArgs {
    #[command(subcommand)]
    command: TimeCommand,
}

#[derive(Args)]
struct PreviewArgs {
    /// Print machine-readable JSON
    #[arg(long, short = 'j')]
    json: bool,
}

#[derive(Subcommand)]
enum TimeCommand {
    /// Connect to Haben with an API token
    Login(setup::LoginArgs),
    /// Remove the stored Haben token
    Logout,
    /// List the customers in Haben
    Customers(setup::CustomersArgs),
    /// Assign this repo to a Haben customer (.time.json) and install the hook
    Init(setup::InitArgs),
    /// Suggest a duration from agent activity (Claude Code, Codex) in this repo
    Suggest(capture::SuggestArgs),
    /// Record a pending time entry in .time/
    Add(capture::AddArgs),
    /// Show what the next push would record for this branch, without writing
    Preview(PreviewArgs),
    /// Manage the git pre-push hook that records focus time automatically
    Hook(hook::HookArgs),
    /// List pending entries
    Pending(capture::PendingArgs),
    /// Preview, edit and book pending entries to Haben
    Book(book::BookArgs),
    /// Mark the PR as not billable
    None(capture::NoneArgs),
    /// Check the PR adds a time entry or has a Time line (exit 1 otherwise)
    Status(capture::StatusArgs),
    /// Hours per project from Haben; with --customer or --invoice the time report PDF
    Report(report::ReportArgs),
}

pub fn run(args: TimeArgs) -> Result<()> {
    match args.command {
        TimeCommand::Login(a) => setup::login(a),
        TimeCommand::Logout => setup::logout(),
        TimeCommand::Customers(a) => setup::customers(a),
        TimeCommand::Init(a) => setup::init(a),
        TimeCommand::Suggest(a) => capture::suggest(a),
        TimeCommand::Add(a) => capture::add(a),
        TimeCommand::Preview(a) => hook::preview(a.json),
        TimeCommand::Hook(a) => hook::run(a),
        TimeCommand::Pending(a) => capture::pending(a),
        TimeCommand::Book(a) => book::book(a),
        TimeCommand::None(a) => capture::none(a),
        TimeCommand::Status(a) => capture::status(a),
        TimeCommand::Report(a) => report::report(a),
    }
}
