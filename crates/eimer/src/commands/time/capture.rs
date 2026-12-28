//! `time suggest|add|pending|none|status`: record work in the repo. Works without Haben.

use anyhow::{Result, anyhow, bail};
use clap::Args;
use serde::Serialize;

use super::activity::{self, RepoIdentity};
use super::block;
use super::pending::{self, Entry};
use super::repo;
use super::{duration, suggest as suggestion};
use crate::core::error::SilentExit;
use crate::core::ui;

#[derive(Args)]
pub struct PrArg {
    /// PR number (defaults to the current branch's PR)
    #[arg(long)]
    pr: Option<u64>,
}

#[derive(Args)]
pub struct SuggestArgs {
    /// Start of the window: yyyy-mm-dd or RFC 3339 (defaults to the last `add`, else today)
    #[arg(long)]
    since: Option<String>,
    /// Prompts closer than this count as continuous focus, e.g. 10m
    #[arg(long, default_value = "10m")]
    gap: String,
    /// Also count sessions started in this folder, e.g. a scratch folder (repeatable)
    #[arg(long, value_name = "DIR")]
    include: Vec<std::path::PathBuf>,
    /// Print machine-readable JSON
    #[arg(long, short = 'j')]
    json: bool,
}

#[derive(Args)]
pub struct AddArgs {
    /// Duration, e.g. 1.5h, 90m, 1h30m, 1:30
    #[arg(required_unless_present = "auto", conflicts_with = "auto")]
    duration: Option<String>,
    /// Record the measured focus into this branch's entry, as the pre-push hook does
    #[arg(long, conflicts_with_all = ["description", "project", "date"])]
    auto: bool,
    /// With --auto: also commit the entry
    #[arg(long, requires = "auto")]
    commit: bool,
    /// With --auto: also count sessions started in this folder, e.g. a scratch folder (repeatable)
    #[arg(long, value_name = "DIR", requires = "auto")]
    include: Vec<std::path::PathBuf>,
    /// What was done, as the customer should read it
    #[arg(long, short = 'd')]
    description: Option<String>,
    /// Project alias from .time.json (required when it lists several)
    #[arg(long, short = 'p')]
    project: Option<String>,
    /// Work date (yyyy-mm-dd); defaults to today
    #[arg(long)]
    date: Option<String>,
}

#[derive(Args)]
pub struct PendingArgs {
    /// Print machine-readable JSON
    #[arg(long, short = 'j')]
    json: bool,
}

#[derive(Args)]
pub struct NoneArgs {
    /// Why no time is recorded
    #[arg(required = true, num_args = 1..)]
    reason: Vec<String>,
    #[command(flatten)]
    target: PrArg,
}

#[derive(Args)]
pub struct StatusArgs {
    #[command(flatten)]
    target: PrArg,
}

#[derive(Serialize)]
struct Suggestion {
    hours: f64,
    since: String,
    focus_minutes: i64,
    agent_minutes: i64,
    prompts: usize,
    days: Vec<DayActivity>,
}

#[derive(Serialize)]
struct DayActivity {
    date: String,
    focus_minutes: i64,
    agent_minutes: i64,
}

pub fn suggest(args: SuggestArgs) -> Result<()> {
    let repo = RepoIdentity::current()?.including(&args.include)?;
    let gap = (duration::parse(&args.gap)? * 3600.0).round() as i64;
    let since = match &args.since {
        Some(value) => parse_since(value)?,
        None => activity::covered_until(&repo)?.unwrap_or_else(start_of_today),
    };
    let now = chrono::Local::now().timestamp();
    let sessions = activity::collect(&repo, since)?;
    let focus = activity::focus_spans(&sessions, gap);
    let events: Vec<_> = sessions.iter().map(|s| s.events.clone()).collect();
    let agent = activity::spans(&events, gap);
    let within = |spans: &[activity::Span], from: i64, to: i64| {
        activity::seconds_within(spans, from.max(since), to.min(now))
    };

    let mut days = Vec::new();
    let mut day = local_date(since);
    while day <= chrono::Local::now().date_naive() {
        let (from, to) = day_bounds(day);
        let (focus_secs, agent_secs) = (within(&focus, from, to), within(&agent, from, to));
        if focus_secs > 0 || agent_secs > 0 {
            days.push(DayActivity {
                date: day.format("%Y-%m-%d").to_string(),
                focus_minutes: focus_secs / 60,
                agent_minutes: agent_secs / 60,
            });
        }
        day = day.succ_opt().expect("date in range");
    }
    let focus_secs = within(&focus, since, now);
    let s = Suggestion {
        hours: suggestion::round_up(focus_secs),
        since: format_local(since),
        focus_minutes: focus_secs / 60,
        agent_minutes: within(&agent, since, now) / 60,
        prompts: sessions
            .iter()
            .flat_map(|s| &s.prompts)
            .filter(|&&p| p >= since)
            .count(),
        days,
    };
    if args.json {
        return ui::print_json(&s);
    }
    if !s.days.is_empty() {
        let rows = s.days.iter().map(|d| {
            vec![
                d.date.clone(),
                format_minutes(d.focus_minutes),
                format_minutes(d.agent_minutes),
            ]
        });
        println!(
            "{}",
            ui::render_table(["Date", "Focus", "Agent active"], rows)
        );
    }
    ui::print_info(
        &format!(
            "Suggested: {} ({} focus over {} prompts since {}; agent active {})",
            duration::format(s.hours),
            format_minutes(s.focus_minutes),
            s.prompts,
            s.since,
            format_minutes(s.agent_minutes)
        ),
        Some(
            "Focus: from prompt to prompt when they are close, plus 2 min before each. A suggestion only; the user decides.",
        ),
    );
    Ok(())
}

pub fn add(args: AddArgs) -> Result<()> {
    let Some(duration_arg) = args.duration else {
        match super::hook::record(args.commit, &args.include)? {
            Some(message) => ui::print_success(&message),
            None => ui::print_info("No new focus time since the last entry", None),
        }
        return Ok(());
    };
    let hours = duration::parse(&duration_arg)?;
    let date = match args.date {
        Some(date) => {
            chrono::NaiveDate::parse_from_str(&date, "%Y-%m-%d")
                .map_err(|_| anyhow!("Invalid --date \"{date}\", expected yyyy-mm-dd"))?;
            date
        }
        None => chrono::Local::now().format("%Y-%m-%d").to_string(),
    };
    let description = args.description.unwrap_or_default();
    if description.contains("\n---") {
        bail!("The description must not contain a line starting with ---");
    }
    let config = repo::load_config()?;
    let project = config.resolve(args.project.as_deref())?;
    let entry = Entry {
        hours,
        date,
        project: (config.projects.len() > 1).then(|| project.alias.clone()),
        focus_minutes: None,
        description,
    };
    let root = repo::root()?;
    let path = pending::write(&root, &entry)?;
    activity::set_covered_until(&RepoIdentity::current()?, chrono::Local::now().timestamp())?;
    let relative = path.strip_prefix(&root).unwrap_or(&path);
    ui::print_success(&format!(
        "Recorded {} on {} in {}",
        duration::format(hours),
        entry.date,
        relative.display()
    ));
    ui::print_info(
        "Commit the file with your work",
        Some("`eimer time book` books all pending entries later."),
    );
    Ok(())
}

#[derive(Serialize)]
struct PendingSummary<'a> {
    entries: Vec<PendingRow<'a>>,
    total_hours: f64,
}

#[derive(Serialize)]
struct PendingRow<'a> {
    file: String,
    #[serde(flatten)]
    entry: &'a Entry,
}

pub fn pending(args: PendingArgs) -> Result<()> {
    let root = repo::root()?;
    let files = pending::list(&root)?;
    let summary = PendingSummary {
        entries: files
            .iter()
            .map(|f| PendingRow {
                file: f.name(),
                entry: &f.entry,
            })
            .collect(),
        total_hours: files.iter().map(|f| f.entry.hours).sum(),
    };
    if args.json {
        return ui::print_json(&summary);
    }
    if !summary.entries.is_empty() {
        let rows = summary.entries.iter().map(|r| {
            vec![
                r.entry.date.clone(),
                duration::format(r.entry.hours),
                r.entry.project.clone().unwrap_or_default(),
                r.entry.description.clone(),
            ]
        });
        println!(
            "{}",
            ui::render_table(["Date", "Hours", "Project", "Description"], rows)
        );
    }
    ui::print_info(
        &format!(
            "Pending: {} in {} entries",
            duration::format(summary.total_hours),
            summary.entries.len()
        ),
        Some("`eimer time book` books them to Haben."),
    );
    Ok(())
}

pub fn none(args: NoneArgs) -> Result<()> {
    let reason = args.reason.join(" ").trim().to_string();
    if reason.is_empty() || reason.contains(['(', ')', '\n']) {
        bail!("Give a short reason without parentheses or line breaks");
    }
    let pr = repo::pull_request(args.target.pr)?;
    repo::set_body(pr.number, &block::upsert(&pr.body, &reason))?;
    ui::print_info(&block::format_line(&reason), Some(&pr.url));
    Ok(())
}

/// Mirrors the `time-check` workflow in eimerreis/freelance-ops.
pub fn status(args: StatusArgs) -> Result<()> {
    let pr = repo::pull_request(args.target.pr)?;
    let changes = repo::pr_files(pr.number)?;
    let added: Vec<_> = changes
        .iter()
        .filter(|f| f.status == "added" && repo::is_pending_entry(&f.filename))
        .collect();
    if !added.is_empty() {
        for f in added {
            ui::print_success(&format!("Time entry {}", f.filename));
        }
        return Ok(());
    }
    if !changes.is_empty() && changes.iter().all(|f| repo::is_booking_file(&f.filename)) {
        ui::print_success("Only .time/ and changesets");
        return Ok(());
    }
    match block::find(&pr.body) {
        Some((line, Some(_))) => {
            ui::print_success(&line);
            Ok(())
        }
        Some((line, None)) => {
            ui::print_warning(&format!("Invalid: {line}"), Some(STATUS_HINT));
            Err(SilentExit(1).into())
        }
        None => {
            ui::print_warning("No time entry and no Time line", Some(STATUS_HINT));
            Err(SilentExit(1).into())
        }
    }
}

const STATUS_HINT: &str =
    "Run `eimer time add <duration>` and commit the entry, or `eimer time none <reason>`.";

fn parse_since(value: &str) -> Result<i64> {
    if let Ok(dt) = chrono::DateTime::parse_from_rfc3339(value) {
        return Ok(dt.timestamp());
    }
    let date = chrono::NaiveDate::parse_from_str(value, "%Y-%m-%d")
        .map_err(|_| anyhow!("Invalid --since \"{value}\", expected yyyy-mm-dd or RFC 3339"))?;
    Ok(day_bounds(date).0)
}

pub(super) fn start_of_today() -> i64 {
    day_bounds(chrono::Local::now().date_naive()).0
}

/// Local midnight of `day` and of the next day, as unix seconds.
fn day_bounds(day: chrono::NaiveDate) -> (i64, i64) {
    let midnight = |d: chrono::NaiveDate| {
        d.and_hms_opt(0, 0, 0)
            .and_then(|t| t.and_local_timezone(chrono::Local).earliest())
            .map_or(0, |t| t.timestamp())
    };
    (
        midnight(day),
        midnight(day.succ_opt().expect("date in range")),
    )
}

fn local_date(ts: i64) -> chrono::NaiveDate {
    chrono::DateTime::from_timestamp(ts, 0)
        .expect("valid timestamp")
        .with_timezone(&chrono::Local)
        .date_naive()
}

fn format_local(ts: i64) -> String {
    chrono::DateTime::from_timestamp(ts, 0)
        .expect("valid timestamp")
        .with_timezone(&chrono::Local)
        .format("%Y-%m-%d %H:%M")
        .to_string()
}

fn format_minutes(minutes: i64) -> String {
    format!("{}h{:02}m", minutes / 60, minutes % 60)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_since() {
        assert_eq!(parse_since("2026-11-12T10:00:00Z").unwrap(), 1_794_477_600);
        assert!(parse_since("2026-11-12").is_ok());
        assert!(parse_since("yesterday").is_err());
        assert_eq!(format_minutes(85), "1h25m");
    }
}
