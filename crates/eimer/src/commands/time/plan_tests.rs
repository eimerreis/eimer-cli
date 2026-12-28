use std::path::PathBuf;

use super::*;
use crate::commands::time::pending::Entry;
use crate::commands::time::repo::ProjectConfig;

const CUSTOMER: &str = "11111111-1111-4111-8111-111111111111";

fn config() -> TimeConfig {
    TimeConfig {
        projects: vec![ProjectConfig {
            alias: "web".into(),
            contact_id: Some(CUSTOMER.into()),
            customer: Some("Beispiel GmbH".into()),
            project: Some("Website".into()),
        }],
    }
}

fn file(name: &str, hours: f64, description: &str, focus_minutes: Option<i64>) -> PendingFile {
    PendingFile {
        path: PathBuf::from(format!(".time/{name}.md")),
        entry: Entry {
            hours,
            date: name[..10].into(),
            project: None,
            focus_minutes,
            description: description.into(),
        },
    }
}

fn booked(date: &str, external_id: Option<&str>) -> ServiceEntry {
    ServiceEntry {
        contact_id: CUSTOMER.into(),
        worked_on: date.into(),
        minutes: 90,
        description: "Abstimmung".into(),
        source: external_id.map(|_| SOURCE.into()),
        external_id: external_id.map(Into::into),
        ..ServiceEntry::default()
    }
}

fn booking(hours: f64, description: &str, files: &[&str]) -> Booking {
    Booking {
        date: "2026-12-01".into(),
        project: "web".into(),
        hours,
        description: description.into(),
        billable: true,
        on_site: false,
        files: files.iter().map(|f| f.to_string()).collect(),
        notes: vec![],
    }
}

fn plan(bookings: Vec<Booking>) -> Plan {
    Plan {
        bookings,
        ..Plan::default()
    }
}

#[test]
fn proposes_one_booking_per_day_without_text_for_commit_titles() {
    let files = [
        file("2026-12-01-aaaaaa", 1.5, "- feat: x", Some(85)),
        file("2026-12-01-bbbbbb", 0.5, "Telefonat", None),
        file("2026-12-02-cccccc", 1.0, "Telefonat", None),
    ];
    let plan = propose(&files, &config(), &[]).unwrap();
    assert_eq!(plan.bookings.len(), 2);
    assert_eq!(plan.bookings[0].hours, 2.0);
    assert_eq!(plan.bookings[0].files, ["aaaaaa", "bbbbbb"]);
    assert_eq!(plan.bookings[0].description, "");
    assert_eq!(plan.bookings[0].notes, ["- feat: x", "Telefonat"]);
    assert_eq!(plan.bookings[1].description, "Telefonat");
}

#[test]
fn leaves_out_files_that_are_in_haben() {
    let files = [
        file("2026-12-01-aaaaaa", 1.5, "a", None),
        file("2026-12-01-bbbbbb", 1.0, "b", None),
        file("2026-12-01-cccccc", 1.0, "c", None),
    ];
    let existing = [
        booked("2026-12-03", Some("aaaaaa+ffffff")),
        booked("2026-12-01", Some("bbbbbb#1/2")),
        // The same short id half a year earlier is another file.
        booked("2026-06-01", Some("cccccc")),
    ];
    let plan = propose(&files, &config(), &existing).unwrap();
    assert_eq!(plan.already_booked, ["aaaaaa"]);
    assert_eq!(plan.bookings.len(), 1);
    assert_eq!(plan.bookings[0].files, ["cccccc"]);
    assert_eq!(plan.warnings.len(), 1);
    assert!(plan.warnings[0].starts_with(".time/2026-12-01-bbbbbb.md is only partly in Haben"));
}

#[test]
fn ignores_ids_from_other_sources() {
    let files = [file("2026-12-01-aaaaaa", 1.5, "a", None)];
    let mut foreign = booked("2026-12-01", Some("aaaaaa"));
    foreign.source = Some("kimai".into());
    let plan = propose(&files, &config(), &[foreign]).unwrap();
    assert_eq!(plan.bookings.len(), 1);
}

#[test]
fn turns_bookings_into_entries() {
    let files = [
        file("2026-12-01-bbbbbb", 0.5, "", None),
        file("2026-12-01-aaaaaa", 1.0, "", None),
    ];
    let mut b = booking(1.5, " Termin im Haus ", &["bbbbbb", "aaaaaa"]);
    b.on_site = true;
    b.billable = false;
    let (steps, warnings) = check(&plan(vec![b]), &files, &config(), &[]).unwrap();
    assert_eq!(warnings, Vec::<String>::new());
    assert_eq!(
        steps[0].entry,
        NewEntry {
            contact_id: CUSTOMER.into(),
            worked_on: "2026-12-01".into(),
            minutes: 90,
            description: "Vor Ort: Termin im Haus".into(),
            non_billable: true,
            project: Some("Website".into()),
            source: "eimer",
            external_id: "aaaaaa+bbbbbb".into(),
        }
    );
}

#[test]
fn numbers_the_parts_of_a_split_and_resumes_it() {
    let files = [file("2026-12-01-aaaaaa", 3.0, "", None)];
    let split = plan(vec![
        booking(2.0, "Umbau", &["aaaaaa"]),
        booking(1.0, "Kulanz", &["aaaaaa"]),
    ]);
    let ids = |steps: &[Step]| -> Vec<(String, bool)> {
        steps
            .iter()
            .map(|s| (s.entry.external_id.clone(), s.done))
            .collect()
    };
    let (steps, warnings) = check(&split, &files, &config(), &[]).unwrap();
    assert!(warnings.is_empty());
    assert_eq!(
        ids(&steps),
        [("aaaaaa#1/2".into(), false), ("aaaaaa#2/2".into(), false)]
    );

    let existing = [booked("2026-12-01", Some("aaaaaa#1/2"))];
    let (steps, _) = check(&split, &files, &config(), &existing).unwrap();
    assert_eq!(
        ids(&steps),
        [("aaaaaa#1/2".into(), true), ("aaaaaa#2/2".into(), false)]
    );
}

#[test]
fn rejects_plans_that_would_book_twice_or_lose_time() {
    let files = [
        file("2026-12-01-aaaaaa", 1.0, "", None),
        file("2026-12-01-bbbbbb", 1.0, "", None),
    ];
    let error = |bookings: Vec<Booking>, existing: &[ServiceEntry]| {
        check(&plan(bookings), &files, &config(), existing)
            .unwrap_err()
            .to_string()
    };
    assert_eq!(
        error(vec![booking(1.0, "x", &["nope"])], &[]),
        "Booking 1 (2026-12-01): no pending file with the id nope"
    );
    assert!(
        error(
            vec![
                booking(1.0, "x", &["aaaaaa", "bbbbbb"]),
                booking(1.0, "y", &["bbbbbb"])
            ],
            &[]
        )
        .contains("share only some of their files")
    );
    assert_eq!(
        error(
            vec![booking(2.0, "x", &["aaaaaa", "bbbbbb"])],
            &[booked("2026-12-01", Some("aaaaaa"))]
        ),
        "Booking 1 (2026-12-01): .time/2026-12-01-aaaaaa.md is already in Haben"
    );
    assert_eq!(
        error(vec![booking(1.0, " ", &["aaaaaa"])], &[]),
        "Booking 1 (2026-12-01) has no description"
    );
    assert!(error(vec![booking(0.0, "x", &["aaaaaa"])], &[]).contains("hours must be"));
}

#[test]
fn needs_a_customer_to_book() {
    let mut config = config();
    config.projects[0].contact_id = None;
    let files = [file("2026-12-01-aaaaaa", 1.0, "", None)];
    let err = check(
        &plan(vec![booking(1.0, "x", &["aaaaaa"])]),
        &files,
        &config,
        &[],
    )
    .unwrap_err();
    assert_eq!(err.to_string(), "@web has no Haben customer in .time.json");
}

#[test]
fn warns_about_hand_made_entries_and_changed_hours() {
    let files = [file("2026-12-01-aaaaaa", 1.0, "", None)];
    let mut other_customer = booked("2026-12-01", None);
    other_customer.contact_id = "other".into();
    let existing = [
        booked("2026-12-01", None),
        booked("2026-12-02", None),
        other_customer,
    ];
    let (_, warnings) = check(
        &plan(vec![booking(0.5, "x", &["aaaaaa"])]),
        &files,
        &config(),
        &existing,
    )
    .unwrap();
    assert_eq!(
        warnings,
        [
            "Booking 1 (2026-12-01): Haben already has a hand-made entry that day: 1.5h \"Abstimmung\"",
            "Booking 1 (2026-12-01): 0.5h planned, 1h recorded",
        ]
    );
}

#[test]
fn reads_plans_and_rejects_unknown_keys() {
    let raw = r#"{"bookings":[{"date":"2026-12-01","project":"web","hours":1,"description":"x","files":["aaaaaa"]}]}"#;
    let plan: Plan = serde_json::from_str(raw).unwrap();
    assert_eq!(plan.bookings, [booking(1.0, "x", &["aaaaaa"])]);
    assert!(
        serde_json::from_str::<Plan>(&raw.replace("\"hours\"", "\"onsite\":true,\"hours\""))
            .is_err()
    );
}

#[test]
fn recognises_on_site_work() {
    assert_eq!(split_on_site("Vor Ort: Termin"), (true, "Termin"));
    assert_eq!(split_on_site("vor ort: Termin"), (true, "Termin"));
    assert_eq!(split_on_site("Termin vor Ort"), (false, "Termin vor Ort"));
    assert_eq!(split_on_site("Über"), (false, "Über"));
}

#[test]
fn looks_a_month_around_the_work() {
    let files = [file("2026-12-01-aaaaaa", 1.0, "", None)];
    assert_eq!(
        window(&files, None).unwrap(),
        ("2026-10-31".into(), "2027-01-01".into())
    );
}
