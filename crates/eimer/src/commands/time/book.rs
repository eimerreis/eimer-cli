//! `eimer time book`: preview, edit and book the pending files to Haben.

use std::collections::BTreeSet;
use std::io::Read;
use std::path::{Path, PathBuf};

use anyhow::{Context, Result, anyhow};
use clap::Args;

use super::duration;
use super::haben::{HabenClient, ServiceEntry};
use super::pending::{self, PendingFile};
use super::plan::{self, Booking, Plan, Step};
use super::repo::{self, TimeConfig};
use crate::core::error::HintExt;
use crate::core::process::run_text;
use crate::core::{prompt, ui};

const PLAN_HINT: &str = "Get the proposal with `eimer time book --json`, write the descriptions, \
     then run `eimer time book --plan <file> --yes`.";

#[derive(Args)]
pub struct BookArgs {
    /// Book this edited plan (from --json); - reads stdin
    #[arg(long, value_name = "FILE", conflicts_with = "json")]
    plan: Option<String>,
    /// Print the proposed plan as JSON without booking
    #[arg(long, short = 'j')]
    json: bool,
    /// Show what would be booked without booking
    #[arg(long, short = 'n')]
    dry_run: bool,
    /// Book without asking
    #[arg(long, short = 'y', conflicts_with_all = ["json", "dry_run"])]
    yes: bool,
}

struct Input {
    files: Vec<PendingFile>,
    config: TimeConfig,
    existing: Vec<ServiceEntry>,
}

pub fn book(args: BookArgs) -> Result<()> {
    let deleted = repo::deleted_entries();
    let (stale, files): (Vec<_>, Vec<_>) = pending::list(&repo::root()?)?
        .into_iter()
        .partition(|f| deleted.contains(&f.name()));
    let skipped = (!stale.is_empty()).then(|| {
        format!(
            "Skipped {} files that the default branch has already deleted: they count as booked. Update this branch to get rid of them.",
            stale.len()
        )
    });
    if let Some(warning) = skipped.as_deref().filter(|_| !args.json) {
        ui::print_warning(warning, None);
    }
    if files.is_empty() {
        if args.json {
            return ui::print_json(&Plan {
                warnings: skipped.into_iter().collect(),
                ..Plan::default()
            });
        }
        ui::print_info(
            "Nothing pending",
            Some("Record work with `eimer time add`."),
        );
        return Ok(());
    }
    let given = args.plan.as_deref().map(read_plan).transpose()?;
    let config = repo::load_config()?;
    let client = HabenClient::create()?;
    let (from, to) = plan::window(&files, given.as_ref())?;
    let existing = ui::spin_unless(args.json, "Checking Haben", || {
        client.entries(None, Some(&from), Some(&to))
    })?;
    let input = Input {
        files,
        config,
        existing,
    };

    let mut proposal = plan::propose(&input.files, &input.config, &input.existing)?;
    if args.json {
        proposal.warnings.extend(skipped);
        proposal.warnings.extend(plan::by_hand_warnings(
            &proposal,
            &input.config,
            &input.existing,
        ));
        return ui::print_json(&proposal);
    }
    for warning in &proposal.warnings {
        ui::print_warning(warning, None);
    }
    let already_booked = proposal.already_booked.clone();
    let chosen = given.unwrap_or(proposal);

    if args.dry_run {
        show(&chosen, &already_booked);
        ui::print_info("Dry run; nothing booked", None);
        return Ok(());
    }
    let ask = !args.yes;
    if ask && !prompt::is_interactive() {
        return Err(anyhow!("Booking needs a confirmation")).hint(PLAN_HINT);
    }
    let Some((chosen, steps)) = confirm(chosen, &already_booked, &input, ask)? else {
        ui::print_info("Nothing booked", None);
        return Ok(());
    };
    run(&client, &chosen, steps, &input.files, &already_booked)
}

fn read_plan(source: &str) -> Result<Plan> {
    let raw = if source == "-" {
        let mut raw = String::new();
        std::io::stdin()
            .read_to_string(&mut raw)
            .context("Failed to read the plan from stdin")?;
        raw
    } else {
        std::fs::read_to_string(source).with_context(|| format!("Failed to read {source}"))?
    };
    serde_json::from_str(&raw).context("Invalid booking plan")
}

/// Shows the plan until the user books or cancels it. Without `ask` it only has to be valid.
fn confirm(
    mut chosen: Plan,
    already_booked: &[String],
    input: &Input,
    ask: bool,
) -> Result<Option<(Plan, Vec<Step>)>> {
    loop {
        show(&chosen, already_booked);
        let checked = plan::check(&chosen, &input.files, &input.config, &input.existing);
        if let Ok((_, warnings)) = &checked {
            for warning in warnings {
                ui::print_warning(warning, None);
            }
        }
        if !ask {
            return checked
                .hint(PLAN_HINT)
                .map(|(steps, _)| Some((chosen, steps)));
        }
        let mut actions = vec!["Edit".to_string(), "Cancel".to_string()];
        match &checked {
            Ok(_) => actions.insert(0, "Book".into()),
            Err(err) => ui::print_warning(&format!("Not ready to book: {err:#}"), None),
        }
        let choice = prompt::select("What next?", &actions, 0)?;
        match (actions[choice].as_str(), checked) {
            ("Book", Ok((steps, _))) => return Ok(Some((chosen, steps))),
            ("Edit", _) => {
                let text = serde_json::to_string_pretty(&chosen)?;
                match prompt::edit(&text, ".json")?.map(|t| serde_json::from_str(&t)) {
                    Some(Ok(edited)) => chosen = edited,
                    Some(Err(err)) => {
                        ui::print_warning(&format!("Edit not used: {err}"), None);
                    }
                    None => {}
                }
            }
            _ => return Ok(None),
        }
    }
}

fn show(plan: &Plan, already_booked: &[String]) {
    if !plan.bookings.is_empty() {
        let rows = plan.bookings.iter().map(|b| {
            vec![
                b.date.clone(),
                b.project.clone(),
                duration::format(b.hours),
                kind(b).to_string(),
                if b.description.trim().is_empty() {
                    format!("(no description) {}", b.notes.join("\n"))
                } else {
                    b.description.trim().to_string()
                },
            ]
        });
        println!(
            "{}",
            ui::render_table(["Date", "Project", "Hours", "", "Description"], rows)
        );
    }
    if !already_booked.is_empty() {
        ui::print_info(
            &format!("Already in Haben: {}", already_booked.join(", ")),
            Some("Only the files are deleted."),
        );
    }
}

fn kind(booking: &Booking) -> &'static str {
    match (booking.on_site, booking.billable) {
        (false, true) => "",
        (true, true) => "on site",
        (false, false) => "not billable",
        (true, false) => "on site, not billable",
    }
}

/// Creates the entries and deletes a file as soon as every entry that covers it is in Haben.
fn run(
    client: &HabenClient,
    chosen: &Plan,
    steps: Vec<Step>,
    files: &[PendingFile],
    already_booked: &[String],
) -> Result<()> {
    let mut finished: BTreeSet<String> = already_booked.iter().cloned().collect();
    let mut failure = None;
    let mut open: BTreeSet<String> = BTreeSet::new();
    for step in &steps {
        let booking = &step.booking;
        if failure.is_none() && !step.done {
            match client.create_entry(&step.entry) {
                Ok(_) => ui::print_success(&format!(
                    "Booked {} on {} for @{}",
                    duration::format(booking.hours),
                    booking.date,
                    booking.project
                )),
                Err(err) => failure = Some(err),
            }
        }
        if failure.is_some() && !step.done {
            open.extend(booking.files.iter().cloned());
        } else {
            finished.extend(booking.files.iter().cloned());
        }
    }
    let mut deleted = 0;
    for file in files {
        let id = plan::file_id(file)?;
        if finished.contains(&id) && !open.contains(&id) {
            std::fs::remove_file(&file.path)
                .with_context(|| format!("Booked, but failed to delete {}", file.name()))?;
            deleted += 1;
        }
    }
    let left = files.len() - deleted;
    if let Some(err) = failure {
        let rest = save_rest(chosen, &open)?;
        return Err(err).hint(format!(
            "The rest is still open. Run `eimer time book --plan {}` to finish; nothing is booked twice.",
            rest.display()
        ));
    }
    ui::print_info(
        &format!("Deleted {deleted} files from {}/", pending::DIR),
        Some("Commit that with your next PR. Correct entries in Haben."),
    );
    if left > 0 {
        ui::print_info(&format!("{left} files are still pending"), None);
    }
    Ok(())
}

/// Keeps the unfinished bookings inside `.git`, with all parts of a split so it can resume.
fn save_rest(chosen: &Plan, open: &BTreeSet<String>) -> Result<PathBuf> {
    let rest = Plan {
        bookings: chosen
            .bookings
            .iter()
            .filter(|b| b.files.iter().any(|id| open.contains(id)))
            .cloned()
            .collect(),
        ..Plan::default()
    };
    let path = run_text(["git", "rev-parse", "--git-path", "eimer-time-plan.json"])?;
    let path = Path::new(path.trim()).to_path_buf();
    std::fs::write(&path, serde_json::to_string_pretty(&rest)?)
        .with_context(|| format!("Failed to write {}", path.display()))?;
    Ok(path)
}
