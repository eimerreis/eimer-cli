//! `time login|logout|customers|init`: connect to Haben and assign the repo to a customer.

use std::io::Read;

use anyhow::{Context, Result, bail};
use clap::Args;

use super::activity::RepoIdentity;
use super::haben::{self, HabenClient, Session, TOKEN_HINT};
use super::repo::{self, ProjectConfig};
use super::{hook, store};
use crate::core::{prompt, ui};

#[derive(Args)]
pub struct LoginArgs {
    /// Address of your Haben, e.g. https://haben.example.com
    #[arg(long)]
    url: String,
}

#[derive(Args)]
pub struct CustomersArgs {
    /// Print machine-readable JSON
    #[arg(long, short = 'j')]
    json: bool,
}

#[derive(Args)]
pub struct InitArgs {
    /// Customer in Haben: name, unique part of it, or id (see `eimer time customers`)
    customer: String,
    /// Project text on the Haben entries (defaults to the repo name)
    #[arg(long, short = 'p')]
    project: Option<String>,
    /// Alias used with --project of other commands (defaults to a slug of the customer)
    #[arg(long)]
    alias: Option<String>,
}

/// Reads the token from a hidden prompt, or from stdin when that is not a terminal.
pub fn login(args: LoginArgs) -> Result<()> {
    let url = haben::normalize_url(&args.url)?;
    let token = if prompt::is_interactive() {
        ui::print_info("Haben API token needed", Some(TOKEN_HINT));
        prompt::secret("Token")?
    } else {
        let mut raw = String::new();
        std::io::stdin()
            .read_to_string(&mut raw)
            .context("Failed to read the token from stdin")?;
        raw.trim().to_string()
    };
    if token.is_empty() {
        bail!("No token given");
    }
    let session = Session { url, token };
    HabenClient::new(&session)?.check()?;
    session.save()?;
    ui::print_success(&format!("Logged in to {}", session.url));
    Ok(())
}

pub fn logout() -> Result<()> {
    store::delete()?;
    ui::print_success("Removed the Haben token from this machine");
    ui::print_info("The token itself stays valid", Some("Delete it in Haben."));
    Ok(())
}

pub fn customers(args: CustomersArgs) -> Result<()> {
    let contacts = HabenClient::create()?.contacts()?;
    if args.json {
        return ui::print_json(&contacts);
    }
    let rows = contacts
        .into_iter()
        .map(|c| vec![c.kundennummer.unwrap_or_default(), c.name, c.id]);
    println!("{}", ui::render_table(["Number", "Name", "ID"], rows));
    Ok(())
}

pub fn init(args: InitArgs) -> Result<()> {
    let contacts = HabenClient::create()?.contacts()?;
    let contact = haben::find_contact(&contacts, &args.customer)?;
    let alias = args.alias.unwrap_or_else(|| slug(&contact.name));
    let project = match args.project {
        Some(project) => project,
        None => RepoIdentity::current()?.name().to_string(),
    };
    let mut config = repo::read_config()?.unwrap_or_default();
    config.projects.retain(|p| p.alias != alias);
    config.projects.push(ProjectConfig {
        alias: alias.clone(),
        contact_id: Some(contact.id.clone()),
        customer: Some(contact.name.clone()),
        project: Some(project.clone()),
    });
    repo::save_config(&config)?;
    ui::print_success(&format!(
        "Added @{alias} → {} ({project}) to {}",
        contact.name,
        repo::CONFIG_FILE
    ));
    if let Err(err) = hook::install(false) {
        ui::print_warning(&format!("Pre-push hook not installed: {err:#}"), None);
    }
    Ok(())
}

/// "Müller GmbH – Web" → "mueller-gmbh-web"
pub fn slug(value: &str) -> String {
    let mut out = String::new();
    for c in value.to_lowercase().chars() {
        match c {
            'ä' => out.push_str("ae"),
            'ö' => out.push_str("oe"),
            'ü' => out.push_str("ue"),
            'ß' => out.push_str("ss"),
            c if c.is_ascii_alphanumeric() => out.push(c),
            _ if !out.ends_with('-') && !out.is_empty() => out.push('-'),
            _ => {}
        }
    }
    let slug = out.trim_end_matches('-');
    if slug.is_empty() { "customer" } else { slug }.to_string()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn slugs_names() {
        assert_eq!(slug("Müller GmbH – Website"), "mueller-gmbh-website");
        assert_eq!(slug("Bürokram"), "buerokram");
        assert_eq!(slug("!!!"), "customer");
    }
}
