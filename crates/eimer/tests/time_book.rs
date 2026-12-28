//! `eimer time book` against a real git repo and a fake Haben server.

use std::io::{BufRead, BufReader, Read, Write};
use std::net::{TcpListener, TcpStream};
use std::path::PathBuf;
use std::process::{Command, Output};
use std::sync::{Arc, Mutex};

use serde_json::{Value, json};

const CUSTOMER: &str = "11111111-1111-4111-8111-111111111111";
const TOKEN: &str = "hb_test";

#[derive(Default)]
struct State {
    entries: Vec<Value>,
    /// Answers POST with an error once this many entries exist.
    full_at: Option<usize>,
}

struct Haben {
    url: String,
    state: Arc<Mutex<State>>,
}

impl Haben {
    fn start(state: State) -> Self {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let url = format!("http://{}", listener.local_addr().unwrap());
        let state = Arc::new(Mutex::new(state));
        let shared = state.clone();
        std::thread::spawn(move || {
            for stream in listener.incoming().flatten() {
                answer(stream, &shared);
            }
        });
        Self { url, state }
    }

    fn entries(&self) -> Vec<Value> {
        self.state.lock().unwrap().entries.clone()
    }
}

fn answer(mut stream: TcpStream, state: &Mutex<State>) {
    let mut reader = BufReader::new(stream.try_clone().unwrap());
    let (mut request, mut length, mut authorized) = (String::new(), 0, false);
    reader.read_line(&mut request).unwrap();
    loop {
        let mut line = String::new();
        reader.read_line(&mut line).unwrap();
        let line = line.trim().to_lowercase();
        if line.is_empty() {
            break;
        }
        if let Some(value) = line.strip_prefix("content-length:") {
            length = value.trim().parse().unwrap();
        }
        authorized |= line == format!("authorization: bearer {TOKEN}");
    }
    let mut body = vec![0; length];
    reader.read_exact(&mut body).unwrap();

    let mut state = state.lock().unwrap();
    let (status, answer) = if !authorized {
        (
            401,
            json!({"error": {"code": "unauthorized", "message": "Kein gültiges Token"}}),
        )
    } else if request.starts_with("GET /api/v1/leistungen?") {
        (
            200,
            json!({"data": state.entries, "total": state.entries.len()}),
        )
    } else if request.starts_with("POST /api/v1/leistungen ") {
        if state.full_at == Some(state.entries.len()) {
            (
                500,
                json!({"error": {"code": "internal_error", "message": "Interner Fehler"}}),
            )
        } else {
            let mut entry: Value = serde_json::from_slice(&body).unwrap();
            entry["id"] = json!(format!("entry-{}", state.entries.len()));
            for key in [
                "billableMinutes",
                "invoiceId",
                "invoiceNumber",
                "invoiceStatus",
            ] {
                entry[key] = Value::Null;
            }
            state.entries.push(entry.clone());
            (201, entry)
        }
    } else {
        (
            404,
            json!({"error": {"code": "not_found", "message": request}}),
        )
    };
    let answer = answer.to_string();
    write!(
        stream,
        "HTTP/1.1 {status} x\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{answer}",
        answer.len()
    )
    .unwrap();
}

struct Repo {
    _dir: tempfile::TempDir,
    root: PathBuf,
}

impl Repo {
    fn new(files: &[(&str, &str)]) -> Self {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().join("repo");
        std::fs::create_dir_all(root.join(".time")).unwrap();
        let status = Command::new("git")
            .args(["init", "-q"])
            .current_dir(&root)
            .status()
            .unwrap();
        assert!(status.success());
        let config =
            json!({"projects": [{"alias": "web", "contactId": CUSTOMER, "project": "Website"}]});
        std::fs::write(root.join(".time.json"), config.to_string()).unwrap();
        for (name, content) in files {
            std::fs::write(root.join(".time").join(name), content).unwrap();
        }
        Self { _dir: dir, root }
    }

    fn book(&self, haben: &Haben, token: &str, args: &[&str]) -> Output {
        Command::new(env!("CARGO_BIN_EXE_eimer"))
            .current_dir(&self.root)
            .env("HOME", self.root.parent().unwrap())
            .env("EIMER_HABEN_URL", &haben.url)
            .env("EIMER_HABEN_TOKEN", token)
            .env_remove("GIT_DIR")
            .args(["time", "book"])
            .args(args)
            .stdin(std::process::Stdio::null())
            .output()
            .unwrap()
    }

    fn proposal(&self, haben: &Haben) -> Value {
        let output = self.book(haben, TOKEN, &["--json"]);
        assert!(output.status.success(), "{}", stderr(&output));
        serde_json::from_slice(&output.stdout).unwrap()
    }

    fn write_plan(&self, plan: &Value) -> String {
        let path = self.root.join("plan.json");
        std::fs::write(&path, plan.to_string()).unwrap();
        path.display().to_string()
    }

    fn pending(&self) -> Vec<String> {
        let mut names: Vec<_> = std::fs::read_dir(self.root.join(".time"))
            .unwrap()
            .map(|e| e.unwrap().file_name().into_string().unwrap())
            .collect();
        names.sort();
        names
    }
}

fn stderr(output: &Output) -> String {
    String::from_utf8_lossy(&output.stderr).into_owned()
}

const HOOKED: (&str, &str) = (
    "2026-12-01-aaaaaa.md",
    "---\nhours: 3\ndate: 2026-12-01\nfocus_minutes: 170\n---\n- feat: search\n",
);
const BY_HAND: (&str, &str) = (
    "2026-12-02-bbbbbb.md",
    "---\nhours: 0.5\ndate: 2026-12-02\n---\nTelefonat\n",
);

#[test]
fn books_an_edited_plan_and_deletes_the_files() {
    let haben = Haben::start(State::default());
    let repo = Repo::new(&[HOOKED, BY_HAND]);

    let mut plan = repo.proposal(&haben);
    assert_eq!(plan["bookings"][0]["description"], "");
    assert_eq!(plan["bookings"][0]["notes"], json!(["- feat: search"]));
    assert_eq!(repo.pending().len(), 2);

    plan["bookings"][0]["description"] = json!("Suche ergänzt");
    plan["bookings"][1]["onSite"] = json!(true);
    plan["bookings"][1]["billable"] = json!(false);
    let output = repo.book(&haben, TOKEN, &["--plan", &repo.write_plan(&plan), "--yes"]);
    assert!(output.status.success(), "{}", stderr(&output));

    let entries = haben.entries();
    assert_eq!(entries.len(), 2);
    assert_eq!(entries[0]["contactId"], CUSTOMER);
    assert_eq!(entries[0]["minutes"], 180);
    assert_eq!(entries[0]["description"], "Suche ergänzt");
    assert_eq!(entries[0]["project"], "Website");
    assert_eq!(entries[0]["source"], "eimer");
    assert_eq!(entries[0]["externalId"], "aaaaaa");
    assert_eq!(entries[1]["description"], "Vor Ort: Telefonat");
    assert_eq!(entries[1]["nonBillable"], true);
    assert!(repo.pending().is_empty());
}

#[test]
fn never_books_commit_titles_or_without_confirmation() {
    let haben = Haben::start(State::default());
    let repo = Repo::new(&[HOOKED]);

    let output = repo.book(&haben, TOKEN, &["--yes"]);
    assert!(!output.status.success());
    assert!(
        stderr(&output).contains("has no description"),
        "{}",
        stderr(&output)
    );

    let output = repo.book(&haben, TOKEN, &[]);
    assert!(!output.status.success());
    assert!(
        stderr(&output).contains("needs a confirmation"),
        "{}",
        stderr(&output)
    );

    assert!(haben.entries().is_empty());
    assert_eq!(repo.pending(), [HOOKED.0]);
}

#[test]
fn files_that_come_back_are_not_booked_again() {
    let haben = Haben::start(State::default());
    let first = Repo::new(&[BY_HAND]);
    assert!(first.book(&haben, TOKEN, &["--yes"]).status.success());

    // Another clone where the deletion has not arrived yet.
    let second = Repo::new(&[BY_HAND]);
    let output = second.book(&haben, TOKEN, &["--yes"]);
    assert!(output.status.success(), "{}", stderr(&output));
    assert_eq!(haben.entries().len(), 1);
    assert!(second.pending().is_empty());
}

#[test]
fn an_outdated_branch_does_not_book_what_the_default_branch_deleted() {
    let haben = Haben::start(State::default());
    let repo = Repo::new(&[BY_HAND]);
    let git = |args: &[&str]| {
        let status = Command::new("git")
            .args(["-c", "user.name=t", "-c", "user.email=t@example.com"])
            .args(args)
            .current_dir(&repo.root)
            .env_remove("GIT_DIR")
            .status()
            .unwrap();
        assert!(status.success(), "git {args:?}");
    };
    git(&["add", "-A"]);
    git(&["commit", "-qm", "work"]);
    git(&["branch", "outdated"]);
    git(&["rm", "-q", ".time/2026-12-02-bbbbbb.md"]);
    git(&["commit", "-qm", "booked elsewhere"]);
    git(&["update-ref", "refs/remotes/origin/main", "HEAD"]);
    git(&["checkout", "-q", "outdated"]);
    assert_eq!(repo.pending(), [BY_HAND.0]);

    let plan = repo.proposal(&haben);
    assert_eq!(plan["bookings"], json!([]));
    assert_eq!(plan["warnings"].as_array().unwrap().len(), 1);
    let output = repo.book(&haben, TOKEN, &["--yes"]);
    assert!(output.status.success(), "{}", stderr(&output));
    assert!(haben.entries().is_empty());
    assert_eq!(repo.pending(), [BY_HAND.0]);
}

#[test]
fn an_interrupted_split_can_be_finished() {
    let haben = Haben::start(State {
        full_at: Some(1),
        ..State::default()
    });
    let repo = Repo::new(&[HOOKED]);
    let part = |hours: f64, text: &str| json!({"date": "2026-12-01", "project": "web", "hours": hours, "description": text, "files": ["aaaaaa"]});
    let plan = json!({"bookings": [part(2.0, "Suche"), part(1.0, "Kulanz")]});
    let output = repo.book(&haben, TOKEN, &["--plan", &repo.write_plan(&plan), "--yes"]);
    assert!(!output.status.success());
    assert!(
        stderr(&output).contains("eimer-time-plan.json"),
        "{}",
        stderr(&output)
    );
    assert_eq!(haben.entries().len(), 1);
    assert_eq!(repo.pending(), [HOOKED.0]);

    haben.state.lock().unwrap().full_at = None;
    let output = repo.book(
        &haben,
        TOKEN,
        &["--plan", ".git/eimer-time-plan.json", "--yes"],
    );
    assert!(output.status.success(), "{}", stderr(&output));
    let ids: Vec<_> = haben
        .entries()
        .iter()
        .map(|e| e["externalId"].clone())
        .collect();
    assert_eq!(ids, ["aaaaaa#1/2", "aaaaaa#2/2"]);
    assert!(repo.pending().is_empty());
}

#[test]
fn a_rejected_token_changes_nothing() {
    let haben = Haben::start(State::default());
    let repo = Repo::new(&[BY_HAND]);
    let output = repo.book(&haben, "hb_wrong", &["--yes"]);
    assert!(!output.status.success());
    assert!(
        stderr(&output).contains("Kein gültiges Token"),
        "{}",
        stderr(&output)
    );
    assert!(!stderr(&output).contains("hb_wrong"));
    assert_eq!(repo.pending(), [BY_HAND.0]);
}
