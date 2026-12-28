//! Haben REST client (self-hosted bookkeeping). Contract: `<url>/api/v1/openapi.json`.

use anyhow::{Context, Result, anyhow, bail};
use reqwest::Url;
use reqwest::blocking::multipart::{Form, Part};
use reqwest::blocking::{Client, RequestBuilder, Response};
use serde::de::DeserializeOwned;
use serde::{Deserialize, Serialize};

use super::store;
use crate::core::error::HintExt;

/// Marks the entries `eimer time book` created; Haben shows it as their origin.
pub const SOURCE: &str = "eimer";
pub const TOKEN_HINT: &str = "Create a token in Haben under Einstellungen → KI-Assistenten und API \
     (leistungen:schreiben, kontakte:lesen; for report --attach also rechnungen:lesen and \
     rechnungen:entwuerfe), then run `eimer time login --url <address>`.";
const PAGE_SIZE: usize = 500;

/// Address and token, stored by `eimer time login`.
#[derive(Clone, Deserialize, Serialize)]
pub struct Session {
    pub url: String,
    pub token: String,
}

impl Session {
    /// `EIMER_HABEN_URL` and `EIMER_HABEN_TOKEN` (both), else the stored login.
    fn load() -> Result<Self> {
        let var = |name| std::env::var(name).ok().filter(|v| !v.is_empty());
        if let (Some(url), Some(token)) = (var("EIMER_HABEN_URL"), var("EIMER_HABEN_TOKEN")) {
            return Ok(Self { url, token });
        }
        store::read()?
            .and_then(|raw| serde_json::from_str(&raw).ok())
            .ok_or_else(|| anyhow!("Not logged in to Haben"))
            .hint(TOKEN_HINT)
    }

    pub fn save(&self) -> Result<()> {
        store::write(&serde_json::to_string(self)?)
    }
}

#[derive(Debug, Clone, PartialEq, Deserialize, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct Contact {
    pub id: String,
    #[serde(default)]
    pub kundennummer: Option<String>,
    pub name: String,
}

#[derive(Debug, Clone, Default, PartialEq, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ServiceEntry {
    pub id: String,
    pub contact_id: String,
    /// yyyy-mm-dd
    pub worked_on: String,
    pub minutes: i64,
    pub description: String,
    pub non_billable: bool,
    /// Differs from `minutes` when only part of the time is charged.
    pub billable_minutes: Option<i64>,
    pub project: String,
    pub source: Option<String>,
    pub external_id: Option<String>,
    pub invoice_id: Option<String>,
    pub invoice_number: Option<String>,
    /// `draft` or `final`
    pub invoice_status: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct NewEntry {
    pub contact_id: String,
    pub worked_on: String,
    pub minutes: i64,
    pub description: String,
    pub non_billable: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub project: Option<String>,
    pub source: &'static str,
    pub external_id: String,
}

#[derive(Debug, Clone, Deserialize)]
pub struct Attachment {
    pub id: String,
    pub filename: String,
}

#[derive(Deserialize)]
struct Page<T> {
    data: Vec<T>,
    total: usize,
}

#[derive(Deserialize)]
struct Attachments {
    data: Vec<Attachment>,
}

#[derive(Deserialize)]
struct ErrorBody {
    error: ErrorDetail,
}

#[derive(Deserialize)]
struct ErrorDetail {
    message: String,
    #[serde(default)]
    issues: Vec<Issue>,
}

#[derive(Deserialize)]
struct Issue {
    path: String,
    message: String,
}

pub struct HabenClient {
    http: Client,
    base: String,
    token: String,
}

impl HabenClient {
    pub fn create() -> Result<Self> {
        Self::new(&Session::load()?)
    }

    pub fn new(session: &Session) -> Result<Self> {
        Ok(Self {
            http: crate::core::http::client(),
            base: format!("{}/api/v1", normalize_url(&session.url)?),
            token: session.token.clone(),
        })
    }

    /// All customers and suppliers that are not archived, by name.
    pub fn contacts(&self) -> Result<Vec<Contact>> {
        self.pages("/kontakte", &[])
            .context("Failed to load the customers from Haben")
    }

    /// Entries whose work day lies in the window (inclusive); `None` leaves that side open.
    pub fn entries(
        &self,
        contact_id: Option<&str>,
        from: Option<&str>,
        to: Option<&str>,
    ) -> Result<Vec<ServiceEntry>> {
        let query: Vec<_> = [("contactId", contact_id), ("from", from), ("to", to)]
            .into_iter()
            .filter_map(|(key, value)| Some((key, value?)))
            .collect();
        self.pages("/leistungen", &query)
            .context("Failed to load the time entries from Haben")
    }

    /// Checks the address and that the token may read what `eimer time` needs.
    pub fn check(&self) -> Result<()> {
        for path in ["/leistungen", "/kontakte"] {
            self.send(self.http.get(self.url(path, &[("limit", "1")])?))?;
        }
        Ok(())
    }

    pub fn create_entry(&self, entry: &NewEntry) -> Result<ServiceEntry> {
        self.json(self.http.post(self.url("/leistungen", &[])?).json(entry))
            .with_context(|| format!("Failed to book {}", entry.worked_on))
    }

    pub fn attachments(&self, invoice_id: &str) -> Result<Vec<Attachment>> {
        let url = self.url(&format!("/rechnungen/{invoice_id}/anhaenge"), &[])?;
        self.json::<Attachments>(self.http.get(url))
            .map(|a| a.data)
            .context("Failed to load the attachments of the invoice")
    }

    /// Attaches a PDF to an invoice draft. The same file again returns the existing attachment.
    pub fn attach(&self, invoice_id: &str, filename: &str, pdf: Vec<u8>) -> Result<Attachment> {
        let part = Part::bytes(pdf)
            .file_name(filename.to_string())
            .mime_str("application/pdf")?;
        let url = self.url(&format!("/rechnungen/{invoice_id}/anhaenge"), &[])?;
        self.json(
            self.http
                .post(url)
                .multipart(Form::new().part("datei", part)),
        )
        .with_context(|| format!("Failed to attach {filename} to the invoice"))
    }

    pub fn detach(&self, invoice_id: &str, attachment_id: &str) -> Result<()> {
        let path = format!("/rechnungen/{invoice_id}/anhaenge/{attachment_id}");
        self.send(self.http.delete(self.url(&path, &[])?))
            .map(|_| ())
            .context("Failed to remove the previous attachment")
    }

    fn pages<T: DeserializeOwned>(&self, path: &str, query: &[(&str, &str)]) -> Result<Vec<T>> {
        let mut out: Vec<T> = Vec::new();
        loop {
            let (limit, offset) = (PAGE_SIZE.to_string(), out.len().to_string());
            let mut query = query.to_vec();
            query.extend([("limit", limit.as_str()), ("offset", offset.as_str())]);
            let page: Page<T> = self.json(self.http.get(self.url(path, &query)?))?;
            let empty = page.data.is_empty();
            out.extend(page.data);
            if empty || out.len() >= page.total {
                return Ok(out);
            }
        }
    }

    fn url(&self, path: &str, query: &[(&str, &str)]) -> Result<Url> {
        let mut url = Url::parse(&format!("{}{path}", self.base))?;
        if !query.is_empty() {
            url.query_pairs_mut().extend_pairs(query);
        }
        Ok(url)
    }

    fn json<T: DeserializeOwned>(&self, request: RequestBuilder) -> Result<T> {
        self.send(request)?
            .json()
            .context("Unexpected answer from Haben")
    }

    fn send(&self, request: RequestBuilder) -> Result<Response> {
        let response = request
            .bearer_auth(&self.token)
            .send()
            .map_err(|err| anyhow!("Haben is not reachable: {}", err.without_url()))
            .hint("Haben may only be reachable from its own network (VPN).")?;
        let status = response.status();
        if status.is_success() {
            return Ok(response);
        }
        let error = anyhow!(error_message(
            status.as_u16(),
            &response.text().unwrap_or_default()
        ));
        match status.as_u16() {
            401 | 403 => Err(error).hint(TOKEN_HINT),
            _ => Err(error),
        }
    }
}

/// "Haben (400): Ungültige Eingabe; minutes: zu groß"
fn error_message(status: u16, body: &str) -> String {
    let detail = serde_json::from_str::<ErrorBody>(body).map_or_else(
        |_| "no details".to_string(),
        |body| {
            let issues = body
                .error
                .issues
                .iter()
                .map(|i| format!("; {}: {}", i.path, i.message));
            body.error.message.clone() + &issues.collect::<String>()
        },
    );
    format!("Haben ({status}): {detail}")
}

/// The address without trailing slash or `/api/v1`. The token only travels over https,
/// except to this machine.
pub fn normalize_url(raw: &str) -> Result<String> {
    let url = Url::parse(raw.trim())
        .map_err(|_| anyhow!("Invalid address \"{raw}\""))
        .hint("Pass the full address, e.g. https://haben.example.com")?;
    let local = matches!(url.host_str(), Some("localhost" | "127.0.0.1" | "[::1]"));
    if url.scheme() != "https" && !(url.scheme() == "http" && local) {
        bail!("The Haben address must start with https://");
    }
    let url = url.as_str().trim_end_matches('/');
    Ok(url.strip_suffix("/api/v1").unwrap_or(url).to_string())
}

/// Finds a contact by id, exact name, or a unique name fragment (case-insensitive).
pub fn find_contact<'a>(contacts: &'a [Contact], query: &str) -> Result<&'a Contact> {
    let needle = query.to_lowercase();
    if let Some(contact) = contacts
        .iter()
        .find(|c| c.id == needle || c.name.to_lowercase() == needle)
    {
        return Ok(contact);
    }
    let matches: Vec<&Contact> = contacts
        .iter()
        .filter(|c| c.name.to_lowercase().contains(&needle))
        .collect();
    match matches.as_slice() {
        [contact] => Ok(contact),
        [] => Err(anyhow!("No customer in Haben matches \"{query}\""))
            .hint("List them with `eimer time customers`"),
        many => Err(anyhow!(
            "\"{query}\" matches several customers: {}",
            many.iter()
                .map(|c| c.name.as_str())
                .collect::<Vec<_>>()
                .join(", ")
        ))
        .hint("Pass a longer name or the id from `eimer time customers`"),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn contact(id: &str, name: &str) -> Contact {
        Contact {
            id: id.into(),
            kundennummer: None,
            name: name.into(),
        }
    }

    #[test]
    fn finds_contacts_by_id_name_or_unique_fragment() {
        let contacts = [contact("a1", "Shop GmbH"), contact("b2", "Shop GmbH Nord")];
        assert_eq!(find_contact(&contacts, "b2").unwrap().id, "b2");
        assert_eq!(find_contact(&contacts, "shop gmbh").unwrap().id, "a1");
        assert_eq!(find_contact(&contacts, "nord").unwrap().id, "b2");
        assert!(find_contact(&contacts, "nope").is_err());
        assert_eq!(
            find_contact(&contacts, "shop").unwrap_err().to_string(),
            "\"shop\" matches several customers: Shop GmbH, Shop GmbH Nord"
        );
    }

    #[test]
    fn accepts_https_and_local_addresses_only() {
        assert_eq!(
            normalize_url("https://haben.example.com/api/v1/").unwrap(),
            "https://haben.example.com"
        );
        assert_eq!(
            normalize_url("http://127.0.0.1:80").unwrap(),
            "http://127.0.0.1"
        );
        assert!(normalize_url("http://haben.example.com").is_err());
        assert!(normalize_url("haben.example.com").is_err());
    }

    #[test]
    fn error_messages_name_the_fields() {
        let body = r#"{"error":{"code":"validation_failed","message":"Ungültige Eingabe","issues":[{"path":"minutes","message":"zu groß"}]}}"#;
        assert_eq!(
            error_message(400, body),
            "Haben (400): Ungültige Eingabe; minutes: zu groß"
        );
        assert_eq!(error_message(502, "<html>"), "Haben (502): no details");
    }
}
