//! Repo-level `.time.json` (the Haben customers this repo bills to) and the PR it acts on.

use std::collections::BTreeSet;
use std::path::PathBuf;

use anyhow::{Context, Result, anyhow, bail};
use serde::{Deserialize, Serialize};

use crate::core::error::HintExt;
use crate::core::process::{run_json, run_text, run_with_stdin, try_run_text};

pub const CONFIG_FILE: &str = ".time.json";

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct TimeConfig {
    pub projects: Vec<ProjectConfig>,
}

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ProjectConfig {
    pub alias: String,
    /// Haben contact. Only booking and reports need it; recording works without.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub contact_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub customer: Option<String>,
    /// Project text on the Haben entries.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub project: Option<String>,
}

/// Top level of the current worktree.
pub fn root() -> Result<PathBuf> {
    let root = run_text(["git", "rev-parse", "--show-toplevel"])
        .context("Failed to find the git repository")?;
    Ok(PathBuf::from(root.trim()))
}

fn config_path() -> Result<PathBuf> {
    Ok(root()?.join(CONFIG_FILE))
}

pub fn read_config() -> Result<Option<TimeConfig>> {
    let path = config_path()?;
    match std::fs::read_to_string(&path) {
        Ok(raw) => {
            Ok(Some(serde_json::from_str(&raw).with_context(|| {
                format!("Failed to parse {CONFIG_FILE}")
            })?))
        }
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(err) => Err(err).with_context(|| format!("Failed to read {CONFIG_FILE}")),
    }
}

pub fn load_config() -> Result<TimeConfig> {
    let config = read_config()?
        .ok_or_else(|| anyhow!("No {CONFIG_FILE} in this repo"))
        .hint("Run `eimer time customers`, then `eimer time init <customer>`.")?;
    if config.projects.is_empty() {
        bail!("{CONFIG_FILE} has no projects");
    }
    Ok(config)
}

pub fn save_config(config: &TimeConfig) -> Result<()> {
    let raw = serde_json::to_string_pretty(config)? + "\n";
    std::fs::write(config_path()?, raw).with_context(|| format!("Failed to write {CONFIG_FILE}"))
}

impl TimeConfig {
    /// With a single project the alias is optional; with several it is required.
    pub fn resolve(&self, alias: Option<&str>) -> Result<&ProjectConfig> {
        let known = || {
            self.projects
                .iter()
                .map(|p| p.alias.as_str())
                .collect::<Vec<_>>()
                .join(", ")
        };
        match (alias, self.projects.as_slice()) {
            (Some(alias), _) => self
                .projects
                .iter()
                .find(|p| p.alias == alias)
                .ok_or_else(|| anyhow!("Unknown project @{alias}"))
                .hint(format!("Known projects: {}", known())),
            (None, [only]) => Ok(only),
            (None, _) => Err(anyhow!("This repo bills to several projects"))
                .hint(format!("Pass --project <alias> ({})", known())),
        }
    }
}

/// `.time` files the default branch had and deleted: booked, even if this branch still has them.
pub fn deleted_entries() -> BTreeSet<String> {
    ["origin/HEAD", "origin/main", "origin/master"]
        .iter()
        .find_map(|branch| {
            try_run_text([
                "git",
                "log",
                "--diff-filter=D",
                "--no-renames",
                "--format=",
                "--name-only",
                branch,
                "--",
                ":(top).time",
            ])
        })
        .unwrap_or_default()
        .lines()
        .map(|line| line.trim().to_string())
        .filter(|line| !line.is_empty())
        .collect()
}

#[derive(Debug, Clone)]
pub struct PullRequest {
    pub number: u64,
    pub body: String,
    pub url: String,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct GhPr {
    number: u64,
    #[serde(default)]
    body: String,
    url: String,
}

/// The given PR, or the PR of the current branch.
pub fn pull_request(pr: Option<u64>) -> Result<PullRequest> {
    let mut cmd = vec!["gh".to_string(), "pr".into(), "view".into()];
    cmd.extend(pr.map(|n| n.to_string()));
    cmd.extend(["--json".into(), "number,body,url".into()]);
    let data: GhPr = run_json(&cmd)
        .context(match pr {
            Some(n) => format!("Failed to load PR #{n}"),
            None => "Failed to find a PR for the current branch".into(),
        })
        .hint("Open the PR first or pass --pr <number>.")?;
    Ok(PullRequest {
        number: data.number,
        body: data.body,
        url: data.url,
    })
}

#[derive(Debug, Deserialize)]
pub struct PrFile {
    pub filename: String,
    /// added, removed, modified, renamed, ...
    pub status: String,
}

pub fn pr_files(number: u64) -> Result<Vec<PrFile>> {
    let raw = run_text([
        "gh",
        "api",
        "--paginate",
        "--jq",
        ".[] | {filename, status}",
        &format!("repos/{{owner}}/{{repo}}/pulls/{number}/files"),
    ])
    .with_context(|| format!("Failed to list the files of PR #{number}"))?;
    raw.lines()
        .filter(|l| !l.trim().is_empty())
        .map(|l| serde_json::from_str(l).context("Failed to parse PR files"))
        .collect()
}

/// `.time/<name>.md` (not the README).
pub fn is_pending_entry(path: &str) -> bool {
    path.strip_prefix(".time/")
        .is_some_and(|name| name.ends_with(".md") && !name.contains('/') && name != "README.md")
}

/// Files a PR may touch without recording time.
pub fn is_booking_file(path: &str) -> bool {
    path.starts_with(".time/") || path.starts_with(".changeset/")
}

pub fn set_body(number: u64, body: &str) -> Result<()> {
    run_with_stdin(
        ["gh", "pr", "edit", &number.to_string(), "--body-file", "-"],
        body,
    )
    .with_context(|| format!("Failed to update the body of PR #{number}"))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn config(aliases: &[&str]) -> TimeConfig {
        TimeConfig {
            projects: aliases
                .iter()
                .map(|a| ProjectConfig {
                    alias: (*a).into(),
                    ..ProjectConfig::default()
                })
                .collect(),
        }
    }

    #[test]
    fn resolves_projects() {
        assert_eq!(config(&["web"]).resolve(None).unwrap().alias, "web");
        let two = config(&["web", "app"]);
        assert_eq!(two.resolve(Some("app")).unwrap().alias, "app");
        assert!(config(&["web", "app"]).resolve(None).is_err());
        assert!(config(&["web"]).resolve(Some("nope")).is_err());
    }

    #[test]
    fn reads_projects_without_a_customer() {
        let config: TimeConfig =
            serde_json::from_str(r#"{"projects":[{"alias":"web","id":7}]}"#).unwrap();
        assert_eq!(config.projects[0].contact_id, None);
    }

    #[test]
    fn classifies_time_files() {
        assert!(is_pending_entry(".time/2026-11-12-ab12cd.md"));
        assert!(!is_pending_entry(".time/README.md"));
        assert!(!is_pending_entry(".time/x/y.md"));
        assert!(!is_pending_entry("src/.time/a.md"));
        assert!(is_booking_file(".time/2026-11-12-ab12cd.md"));
        assert!(is_booking_file(".changeset/x.md"));
        assert!(!is_booking_file("src/main.rs"));
    }
}
