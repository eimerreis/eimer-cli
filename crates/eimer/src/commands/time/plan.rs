//! The booking plan: which Haben entries `eimer time book` creates from the pending files.
//!
//! Every entry carries the ids of its files in `externalId`, so a file that is already in Haben
//! is recognised on any machine and never booked twice. One file (or one set of files) may be
//! split into several entries, which are then numbered: `b2e56c#1/2`, `b2e56c#2/2`.

use std::collections::{BTreeMap, BTreeSet};

use anyhow::{Result, anyhow, bail};
use chrono::{Duration, NaiveDate};
use serde::{Deserialize, Serialize};

use super::duration;
use super::haben::{NewEntry, SOURCE, ServiceEntry};
use super::pending::PendingFile;
use super::repo::TimeConfig;
use crate::core::error::HintExt;

/// Haben has no field for on-site work, so the description starts with this.
const ON_SITE: &str = "Vor Ort:";
const MAX_DESCRIPTION: usize = 2000;
const MAX_EXTERNAL_ID: usize = 200;
/// File ids are short, so they only count for entries close to the file's date.
pub const ID_WINDOW_DAYS: i64 = 31;

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Plan {
    pub bookings: Vec<Booking>,
    /// Pending files that are already in Haben; `book` only deletes them.
    #[serde(default)]
    pub already_booked: Vec<String>,
    #[serde(default)]
    pub warnings: Vec<String>,
}

/// One entry to create in Haben.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct Booking {
    pub date: String,
    /// Alias from .time.json
    pub project: String,
    pub hours: f64,
    /// The customer reads this on the invoice and in the report. Empty until someone writes it.
    pub description: String,
    #[serde(default = "yes")]
    pub billable: bool,
    #[serde(default)]
    pub on_site: bool,
    /// Ids of the `.time` files this entry covers.
    pub files: Vec<String>,
    /// What the files say, e.g. commit titles; never sent to Haben.
    #[serde(default)]
    pub notes: Vec<String>,
}

fn yes() -> bool {
    true
}

/// Whether a pending file is in Haben.
#[derive(Debug, PartialEq)]
enum State {
    Open,
    /// Some entries of a split are missing.
    Partial,
    Booked,
}

/// `b2e56c` for `.time/2026-12-28-b2e56c.md`.
pub fn file_id(file: &PendingFile) -> Result<String> {
    let stem = file
        .path
        .file_stem()
        .map(|s| s.to_string_lossy().into_owned())
        .unwrap_or_default();
    let dated = stem
        .get(..10)
        .is_some_and(|d| NaiveDate::parse_from_str(d, "%Y-%m-%d").is_ok());
    let id = match stem.get(10..).and_then(|rest| rest.strip_prefix('-')) {
        Some(rest) if dated && !rest.is_empty() => rest.to_string(),
        _ => stem,
    };
    if id.contains(['+', '#']) {
        bail!("{}: the name must not contain + or #", file.name());
    }
    Ok(id)
}

struct ExternalId<'a> {
    files: Vec<&'a str>,
    part: usize,
    parts: usize,
}

fn parse_external_id(raw: &str) -> ExternalId<'_> {
    let (files, part) = raw.split_once('#').unwrap_or((raw, "1/1"));
    let (part, parts) = part
        .split_once('/')
        .and_then(|(p, n)| Some((p.parse().ok()?, n.parse().ok()?)))
        .unwrap_or((1, 1));
    ExternalId {
        files: files.split('+').collect(),
        part,
        parts,
    }
}

fn ours(entry: &ServiceEntry) -> Option<&str> {
    entry
        .external_id
        .as_deref()
        .filter(|_| entry.source.as_deref() == Some(SOURCE))
}

fn date(raw: &str) -> Result<NaiveDate> {
    NaiveDate::parse_from_str(raw, "%Y-%m-%d")
        .map_err(|_| anyhow!("Invalid date \"{raw}\", expected yyyy-mm-dd"))
}

fn near(a: &str, b: &str) -> bool {
    match (date(a), date(b)) {
        (Ok(a), Ok(b)) => (a - b).abs() <= Duration::days(ID_WINDOW_DAYS),
        _ => false,
    }
}

fn state(id: &str, day: &str, existing: &[ServiceEntry]) -> State {
    let (mut found, mut parts) = (BTreeSet::new(), 0);
    for entry in existing.iter().filter(|e| near(&e.worked_on, day)) {
        let Some(external) = ours(entry).map(parse_external_id) else {
            continue;
        };
        if external.files.contains(&id) {
            found.insert(external.part);
            parts = parts.max(external.parts);
        }
    }
    match found.len() {
        0 => State::Open,
        n if n < parts => State::Partial,
        _ => State::Booked,
    }
}

/// One booking per day and project from the files that are not in Haben yet.
pub fn propose(
    files: &[PendingFile],
    config: &TimeConfig,
    existing: &[ServiceEntry],
) -> Result<Plan> {
    let mut plan = Plan::default();
    let mut groups: BTreeMap<(&str, &str), Vec<(String, &PendingFile)>> = BTreeMap::new();
    let mut seen = BTreeSet::new();
    for file in files {
        let id = file_id(file)?;
        if !seen.insert(id.clone()) {
            bail!(
                "Two files in .time/ share the id {id}; rename {}",
                file.name()
            );
        }
        match state(&id, &file.entry.date, existing) {
            State::Booked => plan.already_booked.push(id),
            State::Partial => plan.warnings.push(format!(
                "{} is only partly in Haben. Finish it there by hand and delete the file, or repeat the interrupted plan with --plan.",
                file.name()
            )),
            State::Open => {
                let project = config
                    .resolve(file.entry.project.as_deref())
                    .map_err(|e| anyhow!("{}: {e}", file.name()))?;
                groups
                    .entry((&file.entry.date, &project.alias))
                    .or_default()
                    .push((id, file));
            }
        }
    }
    for ((date, project), files) in groups {
        let mut notes: Vec<String> = Vec::new();
        for (_, file) in &files {
            let note = file.entry.description.trim();
            if !note.is_empty() && !notes.iter().any(|n| n == note) {
                notes.push(note.to_string());
            }
        }
        // The hook writes commit titles, which are not meant for the customer.
        let by_hand = files.iter().all(|(_, f)| f.entry.focus_minutes.is_none());
        plan.bookings.push(Booking {
            date: date.to_string(),
            project: project.to_string(),
            hours: files.iter().map(|(_, f)| f.entry.hours).sum(),
            description: if by_hand {
                notes.join("\n")
            } else {
                String::new()
            },
            billable: true,
            on_site: false,
            files: files.into_iter().map(|(id, _)| id).collect(),
            notes,
        });
    }
    Ok(plan)
}

/// A checked booking, ready to send.
#[derive(Debug)]
pub struct Step {
    pub booking: Booking,
    pub entry: NewEntry,
    /// Already in Haben from an interrupted run of the same plan.
    pub done: bool,
}

/// Checks an edited plan against the pending files and turns it into Haben entries.
/// Also returns warnings the user should see before booking.
pub fn check(
    plan: &Plan,
    files: &[PendingFile],
    config: &TimeConfig,
    existing: &[ServiceEntry],
) -> Result<(Vec<Step>, Vec<String>)> {
    let mut pending = BTreeMap::new();
    for file in files {
        pending.insert(file_id(file)?, file);
    }
    let sets: Vec<BTreeSet<&str>> = plan
        .bookings
        .iter()
        .map(|b| b.files.iter().map(String::as_str).collect())
        .collect();

    let (mut steps, mut warnings) = (Vec::new(), Vec::new());
    for (index, booking) in plan.bookings.iter().enumerate() {
        let label = label(index, booking);
        let set = &sets[index];
        date(&booking.date).map_err(|e| anyhow!("{label}: {e}"))?;
        let project = config
            .resolve(Some(&booking.project))
            .map_err(|e| anyhow!("{label}: {e}"))?;
        let contact_id = project
            .contact_id
            .clone()
            .ok_or_else(|| anyhow!("@{} has no Haben customer in .time.json", project.alias))
            .hint(format!(
                "Run `eimer time init <customer> --alias {}`.",
                project.alias
            ))?;
        if set.is_empty() {
            bail!("{label}: name at least one file id in \"files\"");
        }
        for id in set {
            if !pending.contains_key(*id) {
                bail!("{label}: no pending file with the id {id}");
            }
        }
        if let Some(other) = sets.iter().position(|s| s != set && !s.is_disjoint(set)) {
            bail!(
                "{label} and booking {} share only some of their files; to split time, list the same files in both",
                other + 1
            );
        }
        let minutes = (booking.hours * 60.0).round() as i64;
        if !(1..=1440).contains(&minutes) {
            bail!("{label}: hours must be between 0 and 24");
        }
        let text = booking.description.trim();
        if text.is_empty() {
            return Err(anyhow!("{label} has no description"))
                .hint("The customer reads it: write what was done, not commit titles.");
        }
        let description = match (booking.on_site, split_on_site(text).0) {
            (true, false) => format!("{ON_SITE} {text}"),
            _ => text.to_string(),
        };
        if description.chars().count() > MAX_DESCRIPTION {
            bail!("{label}: the description is longer than {MAX_DESCRIPTION} characters");
        }

        let same: Vec<usize> = (0..sets.len()).filter(|&i| sets[i] == *set).collect();
        let mut external_id = set.iter().copied().collect::<Vec<_>>().join("+");
        if same.len() > 1 {
            let part = same.iter().position(|&i| i == index).unwrap_or_default() + 1;
            external_id.push_str(&format!("#{part}/{}", same.len()));
        }
        if external_id.len() > MAX_EXTERNAL_ID {
            bail!("{label} covers too many files; split it into bookings with different files");
        }
        let done = existing
            .iter()
            .any(|e| ours(e) == Some(&external_id) && near(&e.worked_on, &booking.date));
        if !done {
            for id in set {
                let mixed = existing.iter().any(|e| {
                    near(&e.worked_on, &pending[*id].entry.date)
                        && ours(e).map(parse_external_id).is_some_and(|x| {
                            x.files.contains(id)
                                && (x.parts != same.len()
                                    || x.files.iter().copied().collect::<BTreeSet<_>>() != *set)
                        })
                });
                if mixed {
                    bail!("{label}: {} is already in Haben", pending[*id].name());
                }
            }
            warnings.extend(by_hand_warning(
                &label,
                &contact_id,
                &booking.date,
                existing,
            ));
        }
        if same[0] == index {
            let planned: f64 = same.iter().map(|&i| plan.bookings[i].hours).sum();
            let recorded: f64 = set.iter().map(|id| pending[*id].entry.hours).sum();
            if (planned - recorded).abs() >= 0.01 {
                warnings.push(format!(
                    "{label}: {} planned, {} recorded",
                    duration::format(planned),
                    duration::format(recorded)
                ));
            }
        }
        steps.push(Step {
            entry: NewEntry {
                contact_id,
                worked_on: booking.date.clone(),
                minutes,
                description,
                non_billable: !booking.billable,
                project: project.project.clone(),
                source: SOURCE,
                external_id,
            },
            booking: booking.clone(),
            done,
        });
    }
    Ok((steps, warnings))
}

/// Warnings about hand-made entries for a plan that is not checked yet.
pub fn by_hand_warnings(
    plan: &Plan,
    config: &TimeConfig,
    existing: &[ServiceEntry],
) -> Vec<String> {
    plan.bookings
        .iter()
        .enumerate()
        .filter_map(|(i, b)| {
            let contact_id = config.resolve(Some(&b.project)).ok()?.contact_id.clone()?;
            by_hand_warning(&label(i, b), &contact_id, &b.date, existing)
        })
        .collect()
}

fn label(index: usize, booking: &Booking) -> String {
    format!("Booking {} ({})", index + 1, booking.date)
}

/// Entries of that customer and day which did not come from `eimer`: maybe the same work.
fn by_hand_warning(
    label: &str,
    contact_id: &str,
    day: &str,
    existing: &[ServiceEntry],
) -> Option<String> {
    let found: Vec<String> = existing
        .iter()
        .filter(|e| e.contact_id == contact_id && e.worked_on == day && ours(e).is_none())
        .map(|e| {
            format!(
                "{} \"{}\"",
                duration::format(e.minutes as f64 / 60.0),
                e.description.lines().next().unwrap_or_default()
            )
        })
        .collect();
    (!found.is_empty()).then(|| {
        format!(
            "{label}: Haben already has a hand-made entry that day: {}",
            found.join(", ")
        )
    })
}

/// Whether the description marks on-site work, and the text without the mark.
pub fn split_on_site(description: &str) -> (bool, &str) {
    let text = description.trim();
    match text.get(..ON_SITE.len()) {
        Some(start) if start.eq_ignore_ascii_case(ON_SITE) => {
            (true, text[ON_SITE.len()..].trim_start())
        }
        _ => (false, text),
    }
}

/// The window of Haben entries that matter for these files and bookings.
pub fn window(files: &[PendingFile], plan: Option<&Plan>) -> Result<(String, String)> {
    let mut days = files
        .iter()
        .map(|f| date(&f.entry.date))
        .collect::<Result<Vec<_>>>()?;
    for booking in plan.iter().flat_map(|p| &p.bookings) {
        days.push(date(&booking.date)?);
    }
    let (Some(first), Some(last)) = (days.iter().min(), days.iter().max()) else {
        bail!("Nothing pending");
    };
    let margin = Duration::days(ID_WINDOW_DAYS);
    Ok(((*first - margin).to_string(), (*last + margin).to_string()))
}

#[cfg(test)]
#[path = "plan_tests.rs"]
mod tests;
