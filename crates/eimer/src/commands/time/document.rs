//! `eimer time report --customer|--invoice`: the time report document (Zeitbuchungen) for one
//! customer. Writes the data as YAML in the `time-report` format, renders it to PDF with
//! `eimer doc` (see `commands/doc`) and can attach it to the invoice draft in Haben.
//! Not billable entries are listed too, but kept out of the billed totals.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

use anyhow::{Context, Result, anyhow, bail};
use chrono::NaiveDate;
use serde::Serialize;

use super::haben::{self, Contact, HabenClient, ServiceEntry};
use super::plan::split_on_site;
use super::repo;
use super::report::{hours, round};
use super::setup::slug;
use crate::commands::doc;
use crate::core::error::HintExt;
use crate::core::ui;

const FILE_PREFIX: &str = "zeitbuchungen-";

pub struct DocumentRequest<'a> {
    pub customer: Option<&'a str>,
    pub invoice: Option<&'a str>,
    pub attach: bool,
    pub from: Option<NaiveDate>,
    pub to: Option<NaiveDate>,
    pub output: Option<&'a str>,
    pub json: bool,
}

#[derive(Debug, Serialize, PartialEq)]
pub struct TimeReportDocument {
    pub client: String,
    /// Project texts of the entries, comma-separated.
    pub project: String,
    pub period: Period,
    pub entries: Vec<Entry>,
}

#[derive(Debug, Serialize, PartialEq)]
pub struct Period {
    pub from: String,
    pub to: String,
}

#[derive(Debug, Serialize, PartialEq)]
pub struct Entry {
    pub date: String,
    /// `onsite` or `remote`
    pub location: &'static str,
    pub hours: f64,
    pub description: String,
    /// Whether the customer is charged for it.
    pub billed: bool,
}

/// The invoice a report is made for.
#[derive(Debug, Clone, PartialEq)]
struct Invoice {
    id: String,
    contact_id: String,
    draft: bool,
}

pub fn run(request: DocumentRequest) -> Result<()> {
    let client = HabenClient::create()?;
    let (document, invoice) = ui::spin_unless(request.json, "Loading time entries", || {
        load(&client, &request)
    })?;
    if request.json {
        return ui::print_json(&document);
    }
    if request.attach && !invoice.as_ref().is_some_and(|i| i.draft) {
        return Err(anyhow!(
            "The invoice is final; Haben only takes attachments for drafts"
        ))
        .hint("Leave out --attach to only write the PDF");
    }

    let pdf = render(request.output, &document)?;
    let sum = |billed: bool| -> f64 {
        let entries = document.entries.iter().filter(|e| e.billed == billed);
        round(entries.map(|e| e.hours).sum())
    };
    ui::print_success(&format!(
        "{} ({} entries, {} h billed, {} h not billed)",
        pdf.display(),
        document.entries.len(),
        sum(true),
        sum(false)
    ));
    if let Some(invoice) = invoice.filter(|_| request.attach) {
        attach(&client, &invoice.id, &pdf)?;
    }
    Ok(())
}

fn load(
    client: &HabenClient,
    request: &DocumentRequest,
) -> Result<(TimeReportDocument, Option<Invoice>)> {
    let contacts = client.contacts()?;
    let wanted = request
        .customer
        .map(|query| customer(&contacts, query))
        .transpose()?;
    let entries = client.entries(wanted.map(|c| c.id.as_str()), None, None)?;

    let Some(query) = request.invoice else {
        let contact = wanted.ok_or_else(|| anyhow!("Pass --customer or --invoice"))?;
        let document = build_document(&contact.name, &entries, request.from, request.to)?;
        return Ok((document, None));
    };
    let invoice = find_invoice(&entries, query)?;
    let name = contacts
        .iter()
        .find(|c| c.id == invoice.contact_id)
        .map(|c| c.name.as_str())
        .ok_or_else(|| anyhow!("The customer of the invoice is archived in Haben"))?;
    let document = build_document(name, &on_invoice(&entries, &invoice), None, None)?;
    Ok((document, Some(invoice)))
}

/// The customer behind an alias of this repo, a name or an id.
fn customer<'a>(contacts: &'a [Contact], query: &str) -> Result<&'a Contact> {
    // Outside a git repo, or without .time.json, there is no alias.
    let config = repo::read_config().ok().flatten();
    let id = config
        .into_iter()
        .flat_map(|c| c.projects)
        .find(|p| p.alias == query)
        .and_then(|p| p.contact_id);
    haben::find_contact(contacts, id.as_deref().unwrap_or(query))
}

/// Finds an invoice through its time entries: by number, by id, or the only draft.
fn find_invoice(entries: &[ServiceEntry], query: &str) -> Result<Invoice> {
    let mut found: Vec<Invoice> = Vec::new();
    for entry in entries {
        let Some(id) = &entry.invoice_id else {
            continue;
        };
        let draft = entry.invoice_status.as_deref() == Some("draft");
        let matches = match query {
            "draft" => draft,
            _ => id == query || entry.invoice_number.as_deref() == Some(query),
        };
        if matches && !found.iter().any(|i| i.id == *id) {
            found.push(Invoice {
                id: id.clone(),
                contact_id: entry.contact_id.clone(),
                draft,
            });
        }
    }
    match found.len() {
        1 => Ok(found.remove(0)),
        0 => Err(anyhow!("No invoice \"{query}\" with time entries in Haben"))
            .hint("Create the draft in Haben from the open time entries first"),
        n => Err(anyhow!("{n} invoices match \"{query}\""))
            .hint("Narrow it down with --customer, or pass the invoice id"),
    }
}

/// The entries of the invoice, plus the customer's not billable ones since the previous invoice.
/// They are on no invoice, so the days decide: each lands in exactly one report.
fn on_invoice(entries: &[ServiceEntry], invoice: &Invoice) -> Vec<ServiceEntry> {
    let on = |e: &&ServiceEntry| e.invoice_id.as_deref() == Some(&invoice.id);
    let last = entries
        .iter()
        .filter(on)
        .map(|e| e.worked_on.as_str())
        .max()
        .unwrap_or_default();
    // Invoices that end earlier are the previous ones.
    let mut ends: BTreeMap<&str, &str> = BTreeMap::new();
    for entry in entries
        .iter()
        .filter(|e| e.contact_id == invoice.contact_id)
    {
        if let Some(id) = entry.invoice_id.as_deref() {
            let end = ends.entry(id).or_default();
            *end = (*end).max(entry.worked_on.as_str());
        }
    }
    let previous = ends.values().copied().filter(|end| *end < last).max();
    entries
        .iter()
        .filter(|e| {
            on(e)
                || (e.non_billable
                    && e.contact_id == invoice.contact_id
                    && e.worked_on.as_str() <= last
                    && previous.is_none_or(|p| e.worked_on.as_str() > p))
        })
        .cloned()
        .collect()
}

/// Entries inside the window, sorted by date. Without --from/--to the window spans all of them.
fn build_document(
    client: &str,
    entries: &[ServiceEntry],
    from: Option<NaiveDate>,
    to: Option<NaiveDate>,
) -> Result<TimeReportDocument> {
    let (from, to) = (from.map(|d| d.to_string()), to.map(|d| d.to_string()));
    let mut inside: Vec<&ServiceEntry> = entries
        .iter()
        .filter(|e| from.as_ref().is_none_or(|f| e.worked_on >= *f))
        .filter(|e| to.as_ref().is_none_or(|t| e.worked_on <= *t))
        .collect();
    inside.sort_by_key(|e| &e.worked_on);
    let (Some(first), Some(last)) = (inside.first(), inside.last()) else {
        bail!(
            "No time entries for {client} in {} – {}",
            from.as_deref().unwrap_or("the beginning"),
            to.as_deref().unwrap_or("today"),
        );
    };
    let mut projects: Vec<&str> = Vec::new();
    for project in inside.iter().map(|e| e.project.trim()) {
        if !project.is_empty() && !projects.contains(&project) {
            projects.push(project);
        }
    }
    Ok(TimeReportDocument {
        client: client.to_string(),
        project: projects.join(", "),
        period: Period {
            from: from.unwrap_or_else(|| first.worked_on.clone()),
            to: to.unwrap_or_else(|| last.worked_on.clone()),
        },
        entries: inside.into_iter().flat_map(lines).collect(),
    })
}

/// One line, or two when only part of the time is charged.
fn lines(entry: &ServiceEntry) -> Vec<Entry> {
    let (on_site, description) = split_on_site(&entry.description);
    let billed = match (entry.non_billable, entry.billable_minutes) {
        (true, _) => 0,
        (false, billable) => billable.unwrap_or(entry.minutes),
    };
    [(billed, true), (entry.minutes - billed, false)]
        .into_iter()
        .filter(|(minutes, _)| *minutes > 0)
        .map(|(minutes, billed)| Entry {
            date: entry.worked_on.clone(),
            location: if on_site { "onsite" } else { "remote" },
            hours: hours(minutes),
            description: description.to_string(),
            billed,
        })
        .collect()
}

fn render(output: Option<&str>, document: &TimeReportDocument) -> Result<PathBuf> {
    let pdf = output_path(output, document);
    let yaml = pdf.with_extension("yaml");
    std::fs::write(&yaml, to_yaml(document))
        .with_context(|| format!("Failed to write {}", yaml.display()))?;
    doc::render::render(&doc::RenderOptions {
        data: &yaml,
        output: Some(&pdf),
        sender: None,
        watch: false,
        png: false,
    })
    .with_context(|| {
        format!(
            "Failed to render the time report; the data is in {}",
            yaml.display()
        )
    })
    .hint(format!(
        "Fix the YAML if needed, then `eimer doc render {}`.",
        yaml.display()
    ))?;
    Ok(pdf)
}

/// Attaches the PDF, then removes older reports. Their names differ when the period changed.
fn attach(client: &HabenClient, invoice_id: &str, pdf: &Path) -> Result<()> {
    let filename = pdf
        .file_name()
        .map(|n| n.to_string_lossy().into_owned())
        .unwrap_or_default();
    let bytes = std::fs::read(pdf).with_context(|| format!("Failed to read {}", pdf.display()))?;
    let before = client.attachments(invoice_id)?;
    let attached = client.attach(invoice_id, &filename, bytes)?;
    ui::print_success(&format!("Attached {filename} to the invoice draft"));
    for old in before
        .iter()
        .filter(|a| a.filename == filename || a.filename.starts_with(FILE_PREFIX))
        .filter(|a| a.id != attached.id)
    {
        client.detach(invoice_id, &old.id)?;
        ui::print_info(&format!("Removed the older {}", old.filename), None);
    }
    Ok(())
}

/// `--output`, or `zeitbuchungen-<client>-<from>-<to>.pdf` in the current directory.
fn output_path(output: Option<&str>, document: &TimeReportDocument) -> PathBuf {
    match output {
        Some(path) => Path::new(path).with_extension("pdf"),
        None => PathBuf::from(format!(
            "{FILE_PREFIX}{}-{}-{}.pdf",
            slug(&document.client),
            document.period.from,
            document.period.to
        )),
    }
}

/// YAML for `eimer doc render`. Strings are JSON-quoted, which YAML reads as double-quoted scalars.
fn to_yaml(document: &TimeReportDocument) -> String {
    let quote = |s: &str| serde_json::to_string(s).expect("string serializes");
    let mut out = format!("type: time-report\nclient: {}\n", quote(&document.client));
    if !document.project.is_empty() {
        out.push_str(&format!("project: {}\n", quote(&document.project)));
    }
    out.push_str(&format!(
        "period: {{ from: {}, to: {} }}\nentries:\n",
        document.period.from, document.period.to
    ));
    for entry in &document.entries {
        out.push_str(&format!(
            "  - date: {}\n    location: {}\n    hours: {}\n    description: {}\n",
            entry.date,
            entry.location,
            entry.hours,
            quote(&entry.description)
        ));
        if !entry.billed {
            out.push_str("    billed: false\n");
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    fn entry(date: &str, minutes: i64, description: &str) -> ServiceEntry {
        ServiceEntry {
            contact_id: "c1".into(),
            project: "Website".into(),
            worked_on: date.into(),
            minutes,
            description: description.into(),
            ..ServiceEntry::default()
        }
    }

    fn invoiced(date: &str, invoice: &str, status: &str) -> ServiceEntry {
        ServiceEntry {
            invoice_id: Some(invoice.into()),
            invoice_status: Some(status.into()),
            invoice_number: (status == "final").then(|| format!("RE-{invoice}")),
            ..entry(date, 60, invoice)
        }
    }

    fn goodwill(date: &str) -> ServiceEntry {
        ServiceEntry {
            non_billable: true,
            ..entry(date, 60, date)
        }
    }

    fn line(date: &str, location: &'static str, hours: f64, text: &str, billed: bool) -> Entry {
        Entry {
            date: date.into(),
            location,
            hours,
            description: text.into(),
            billed,
        }
    }

    #[test]
    fn lists_entries_in_the_window_by_date() {
        let mut partly = entry("2026-07-31", 180, "Umbau");
        partly.billable_minutes = Some(120);
        let entries = [
            partly,
            entry("2026-07-30", 60, "Vor Ort: Einrichtung\nLizenz klären"),
            goodwill("2026-03-27"),
            entry("2026-03-26", 30, "Fernwartung"),
            entry("2026-02-01", 240, "outside the window"),
        ];
        let from = NaiveDate::from_ymd_opt(2026, 3, 1);
        let document = build_document("Beispiel GmbH", &entries, from, None).unwrap();
        assert_eq!(
            document,
            TimeReportDocument {
                client: "Beispiel GmbH".into(),
                project: "Website".into(),
                period: Period {
                    from: "2026-03-01".into(),
                    to: "2026-07-31".into()
                },
                entries: vec![
                    line("2026-03-26", "remote", 0.5, "Fernwartung", true),
                    line("2026-03-27", "remote", 1.0, "2026-03-27", false),
                    line(
                        "2026-07-30",
                        "onsite",
                        1.0,
                        "Einrichtung\nLizenz klären",
                        true
                    ),
                    line("2026-07-31", "remote", 2.0, "Umbau", true),
                    line("2026-07-31", "remote", 1.0, "Umbau", false),
                ],
            }
        );
    }

    #[test]
    fn fails_without_entries_in_the_window() {
        let from = NaiveDate::from_ymd_opt(2026, 4, 1);
        let err = build_document("P", &[entry("2026-03-26", 30, "x")], from, None).unwrap_err();
        assert_eq!(
            err.to_string(),
            "No time entries for P in 2026-04-01 – today"
        );
    }

    #[test]
    fn finds_invoices_by_number_id_or_the_only_draft() {
        let mut entries = vec![
            invoiced("2026-10-01", "i1", "final"),
            invoiced("2026-11-01", "i2", "draft"),
            invoiced("2026-11-02", "i2", "draft"),
        ];
        assert_eq!(find_invoice(&entries, "RE-i1").unwrap().id, "i1");
        assert_eq!(find_invoice(&entries, "i2").unwrap().id, "i2");
        let draft = find_invoice(&entries, "draft").unwrap();
        assert_eq!((draft.id.as_str(), draft.draft), ("i2", true));
        assert!(find_invoice(&entries, "RE-9").is_err());
        entries.push(invoiced("2026-11-03", "i3", "draft"));
        assert_eq!(
            find_invoice(&entries, "draft").unwrap_err().to_string(),
            "2 invoices match \"draft\""
        );
    }

    #[test]
    fn lists_unbilled_work_since_the_previous_invoice_exactly_once() {
        let entries = [
            goodwill("2026-09-30"),
            invoiced("2026-10-01", "i1", "final"),
            goodwill("2026-10-02"),
            invoiced("2026-11-01", "i2", "draft"),
            goodwill("2026-11-01"),
            goodwill("2026-11-02"),
            entry("2026-10-15", 60, "open"),
        ];
        let days = |id: &str| -> Vec<String> {
            let invoice = find_invoice(&entries, id).unwrap();
            on_invoice(&entries, &invoice)
                .into_iter()
                .map(|e| e.worked_on)
                .collect()
        };
        assert_eq!(days("i1"), ["2026-09-30", "2026-10-01"]);
        assert_eq!(days("i2"), ["2026-10-02", "2026-11-01", "2026-11-01"]);
    }

    #[test]
    fn writes_the_time_report_format() {
        let document = TimeReportDocument {
            client: "Beispiel GmbH".into(),
            project: String::new(),
            period: Period {
                from: "2026-03-26".into(),
                to: "2026-07-30".into(),
            },
            entries: vec![line(
                "2026-07-30",
                "onsite",
                1.5,
                "Einrichtung \"OneDrive\"\nLizenz",
                false,
            )],
        };
        assert_eq!(
            to_yaml(&document),
            "type: time-report\nclient: \"Beispiel GmbH\"\nperiod: { from: 2026-03-26, to: 2026-07-30 }\nentries:\n  - date: 2026-07-30\n    location: onsite\n    hours: 1.5\n    description: \"Einrichtung \\\"OneDrive\\\"\\nLizenz\"\n    billed: false\n"
        );
    }
}
