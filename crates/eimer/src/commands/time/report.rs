//! `eimer time report`: hours per customer and project from Haben, for dashboards and scripts.
//!
//! Per project: hours in a date window (default: the current ISO week) and billable hours that
//! are on no invoice yet (with the oldest open day). With `--customer` or `--invoice` it renders
//! the time report document instead (see `document`).

use std::collections::{BTreeMap, HashMap};

use anyhow::{Result, anyhow};
use chrono::{Datelike, Duration, Local, NaiveDate};
use clap::Args;
use serde::Serialize;

use super::document::{self, DocumentRequest};
use super::haben::{Contact, HabenClient, ServiceEntry};
use crate::core::ui;

#[derive(Args)]
pub struct ReportArgs {
    /// Render the time report PDF (Zeitbuchungen) for this customer: name, id, or alias from .time.json
    #[arg(long, short = 'c')]
    customer: Option<String>,
    /// Render the time report PDF for this invoice: number or id, or `draft` for the only draft with time entries
    #[arg(long, conflicts_with_all = ["from", "to"])]
    invoice: Option<String>,
    /// Attach the PDF to the invoice draft in Haben (replaces an older report)
    #[arg(long, requires = "invoice", conflicts_with = "json")]
    attach: bool,
    /// Start of the window, yyyy-mm-dd (defaults to Monday of the current week; with --customer: the first entry)
    #[arg(long)]
    from: Option<String>,
    /// End of the window, yyyy-mm-dd, inclusive (defaults to today; with --customer: the last entry)
    #[arg(long)]
    to: Option<String>,
    /// PDF path (defaults to zeitbuchungen-<customer>-<from>-<to>.pdf); the YAML lands next to it
    #[arg(long, short = 'o')]
    output: Option<String>,
    /// Print machine-readable JSON (with --customer or --invoice: the document data instead of a PDF)
    #[arg(long, short = 'j')]
    json: bool,
}

#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct Report {
    pub from: String,
    pub to: String,
    pub projects: Vec<ProjectReport>,
    pub totals: Totals,
}

#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct Totals {
    pub period_hours: f64,
    pub unbilled_hours: f64,
}

#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ProjectReport {
    pub customer_id: String,
    pub customer: String,
    /// Project text on the entries; empty when they have none.
    pub project: String,
    /// Recorded hours inside the window, total and per day.
    pub period_hours: f64,
    pub days: Vec<DayHours>,
    /// Billable hours on no invoice, regardless of the window.
    pub unbilled_hours: f64,
    pub oldest_unbilled_date: Option<String>,
}

#[derive(Debug, Serialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct DayHours {
    pub date: String,
    pub hours: f64,
}

pub fn report(args: ReportArgs) -> Result<()> {
    if args.customer.is_some() || args.invoice.is_some() {
        let from = args.from.as_deref().map(parse_date).transpose()?;
        let to = args.to.as_deref().map(parse_date).transpose()?;
        if let (Some(f), Some(t)) = (from, to)
            && f > t
        {
            return Err(anyhow!("--from {f} is after --to {t}"));
        }
        return document::run(DocumentRequest {
            customer: args.customer.as_deref(),
            invoice: args.invoice.as_deref(),
            attach: args.attach,
            from,
            to,
            output: args.output.as_deref(),
            json: args.json,
        });
    }
    if args.output.is_some() {
        return Err(anyhow!("--output needs --customer or --invoice"));
    }
    let (from, to) = window(
        args.from.as_deref(),
        args.to.as_deref(),
        Local::now().date_naive(),
    )?;
    let client = HabenClient::create()?;
    let (contacts, entries) = ui::spin_unless(args.json, "Loading time entries", || {
        anyhow::Ok((client.contacts()?, client.entries(None, None, None)?))
    })?;
    let report = build(&contacts, &entries, from, to);
    if args.json {
        return ui::print_json(&report);
    }
    print_human(&report);
    Ok(())
}

fn build(contacts: &[Contact], entries: &[ServiceEntry], from: NaiveDate, to: NaiveDate) -> Report {
    let names: HashMap<&str, &str> = contacts
        .iter()
        .map(|c| (c.id.as_str(), c.name.as_str()))
        .collect();
    let mut groups: BTreeMap<(&str, &str), Vec<&ServiceEntry>> = BTreeMap::new();
    for entry in entries {
        groups
            .entry((&entry.contact_id, &entry.project))
            .or_default()
            .push(entry);
    }
    let mut projects: Vec<ProjectReport> = groups
        .into_iter()
        .map(|((contact_id, project), entries)| {
            let name = names.get(contact_id).copied().unwrap_or("(archived)");
            summarize(contact_id, name, project, &entries, from, to)
        })
        .filter(|p| p.period_hours > 0.0 || p.unbilled_hours > 0.0)
        .collect();
    projects.sort_by(|a, b| {
        b.unbilled_hours
            .total_cmp(&a.unbilled_hours)
            .then(b.period_hours.total_cmp(&a.period_hours))
    });
    let totals = Totals {
        period_hours: round(projects.iter().map(|p| p.period_hours).sum()),
        unbilled_hours: round(projects.iter().map(|p| p.unbilled_hours).sum()),
    };
    Report {
        from: from.to_string(),
        to: to.to_string(),
        projects,
        totals,
    }
}

fn summarize(
    contact_id: &str,
    customer: &str,
    project: &str,
    entries: &[&ServiceEntry],
    from: NaiveDate,
    to: NaiveDate,
) -> ProjectReport {
    let mut days: BTreeMap<&str, i64> = BTreeMap::new();
    let (mut unbilled, mut oldest) = (0_i64, None::<&str>);
    let (from, to) = (from.to_string(), to.to_string());
    for entry in entries {
        // yyyy-mm-dd compares like a date.
        let day = entry.worked_on.as_str();
        if day >= from.as_str() && day <= to.as_str() {
            *days.entry(day).or_default() += entry.minutes;
        }
        if !entry.non_billable && entry.invoice_id.is_none() {
            unbilled += entry.billable_minutes.unwrap_or(entry.minutes);
            oldest = Some(oldest.map_or(day, |o| o.min(day)));
        }
    }
    ProjectReport {
        customer_id: contact_id.to_string(),
        customer: customer.to_string(),
        project: project.to_string(),
        period_hours: hours(days.values().sum()),
        days: days
            .into_iter()
            .map(|(date, minutes)| DayHours {
                date: date.to_string(),
                hours: hours(minutes),
            })
            .collect(),
        unbilled_hours: hours(unbilled),
        oldest_unbilled_date: oldest.map(str::to_string),
    }
}

fn window(
    from: Option<&str>,
    to: Option<&str>,
    today: NaiveDate,
) -> Result<(NaiveDate, NaiveDate)> {
    let to = to.map(parse_date).transpose()?.unwrap_or(today);
    let from = match from {
        Some(v) => parse_date(v)?,
        None => to - Duration::days(i64::from(to.weekday().num_days_from_monday())),
    };
    if from > to {
        return Err(anyhow!("--from {from} is after --to {to}"));
    }
    Ok((from, to))
}

fn parse_date(value: &str) -> Result<NaiveDate> {
    NaiveDate::parse_from_str(value, "%Y-%m-%d")
        .map_err(|_| anyhow!("Invalid date \"{value}\", expected yyyy-mm-dd"))
}

pub fn hours(minutes: i64) -> f64 {
    round(minutes as f64 / 60.0)
}

pub fn round(value: f64) -> f64 {
    // `+ 0.0` turns -0.0 (the sum of no values) into 0.0.
    (value * 100.0).round() / 100.0 + 0.0
}

fn print_human(report: &Report) {
    println!("{}", ui::bold(&format!("{} – {}", report.from, report.to)));
    let rows = report.projects.iter().map(|p| {
        vec![
            p.customer.clone(),
            p.project.clone(),
            format!("{:.2}", p.period_hours),
            format!("{:.2}", p.unbilled_hours),
            p.oldest_unbilled_date.clone().unwrap_or_default(),
        ]
    });
    println!(
        "{}",
        ui::render_table(
            [
                "Customer",
                "Project",
                "Period h",
                "Unbilled h",
                "Oldest unbilled"
            ],
            rows
        )
    );
    println!(
        "{}",
        ui::dim(&format!(
            "Total: {:.2} h in period, {:.2} h unbilled",
            report.totals.period_hours, report.totals.unbilled_hours
        ))
    );
}

#[cfg(test)]
mod tests {
    use super::*;

    fn entry(date: &str, minutes: i64) -> ServiceEntry {
        ServiceEntry {
            contact_id: "c1".into(),
            project: "Website".into(),
            worked_on: date.into(),
            minutes,
            ..ServiceEntry::default()
        }
    }

    fn d(v: &str) -> NaiveDate {
        NaiveDate::parse_from_str(v, "%Y-%m-%d").unwrap()
    }

    #[test]
    fn window_defaults_to_current_week() {
        let (from, to) = window(None, None, d("2026-11-12")).unwrap();
        assert_eq!((from, to), (d("2026-11-09"), d("2026-11-12")));
    }

    #[test]
    fn window_rejects_inverted_range() {
        assert!(window(Some("2026-11-13"), Some("2026-11-12"), d("2026-11-12")).is_err());
    }

    #[test]
    fn no_entries_are_zero_hours() {
        let report = build(&[], &[], d("2026-11-09"), d("2026-11-15"));
        assert_eq!(format!("{:.2}", report.totals.period_hours), "0.00");
    }

    #[test]
    fn splits_period_and_unbilled_hours() {
        let mut invoiced = entry("2026-11-10", 90);
        invoiced.invoice_id = Some("i1".into());
        let mut goodwill = entry("2026-11-11", 60);
        goodwill.non_billable = true;
        let mut partly = entry("2026-11-11", 60);
        partly.billable_minutes = Some(30);
        let mut other = entry("2025-01-01", 60);
        other.contact_id = "gone".into();
        let mut settled = other.clone();
        settled.contact_id = "settled".into();
        settled.invoice_id = Some("i0".into());
        let entries = [
            entry("2026-10-20", 120),
            invoiced,
            goodwill,
            partly,
            other,
            settled,
        ];
        let contacts = [Contact {
            id: "c1".into(),
            kundennummer: None,
            name: "Beispiel GmbH".into(),
        }];

        let report = build(&contacts, &entries, d("2026-11-09"), d("2026-11-15"));

        assert_eq!(report.projects.len(), 2);
        let first = &report.projects[0];
        assert_eq!(
            (first.customer.as_str(), first.project.as_str()),
            ("Beispiel GmbH", "Website")
        );
        assert_eq!(first.period_hours, 3.5);
        assert_eq!(
            first.days,
            [
                DayHours {
                    date: "2026-11-10".into(),
                    hours: 1.5
                },
                DayHours {
                    date: "2026-11-11".into(),
                    hours: 2.0
                },
            ]
        );
        assert_eq!(first.unbilled_hours, 2.5);
        assert_eq!(first.oldest_unbilled_date.as_deref(), Some("2026-10-20"));
        assert_eq!(report.projects[1].customer, "(archived)");
        assert_eq!(report.totals.unbilled_hours, 3.5);
    }
}
