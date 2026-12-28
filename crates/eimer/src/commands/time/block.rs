//! The `Time: none (reason)` line in a PR body. Keep the accepted syntax in sync with the
//! `time-check` workflow in eimerreis/freelance-ops.

pub const BLOCK_START: &str = "<!-- tt:time -->";
pub const BLOCK_END: &str = "<!-- /tt:time -->";
const PREFIX: &str = "Time:";

pub fn format_line(reason: &str) -> String {
    format!("{PREFIX} none ({reason})")
}

/// The reason in `Time: none (reason)`.
pub fn parse_line(line: &str) -> Option<String> {
    let rest = line.trim().strip_prefix(PREFIX)?.trim();
    let reason = rest.strip_prefix("none")?.trim();
    let reason = reason.strip_prefix('(')?.strip_suffix(')')?.trim();
    (!reason.is_empty()).then(|| reason.to_string())
}

/// The first `Time:` line of the body and its reason (None when invalid).
pub fn find(body: &str) -> Option<(String, Option<String>)> {
    body.lines()
        .find(|line| line.starts_with(PREFIX))
        .map(|line| (line.to_string(), parse_line(line)))
}

/// Writes the line into the body: replaces the block, else the first `Time:` line, else appends.
pub fn upsert(body: &str, reason: &str) -> String {
    let block = format!("{BLOCK_START}\n{}\n{BLOCK_END}", format_line(reason));

    if let (Some(start), Some(end)) = (body.find(BLOCK_START), body.find(BLOCK_END))
        && end > start
    {
        return format!(
            "{}{block}{}",
            &body[..start],
            &body[end + BLOCK_END.len()..]
        );
    }
    if let Some((line, _)) = find(body) {
        return body.replacen(&line, &block, 1);
    }
    let trimmed = body.trim_end();
    let separator = if trimmed.is_empty() { "" } else { "\n\n" };
    format!("{trimmed}{separator}## Time\n\n{block}\n")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn round_trips_the_reason() {
        assert_eq!(format_line("refactor"), "Time: none (refactor)");
        assert_eq!(parse_line("Time: none (refactor)"), Some("refactor".into()));
        for line in ["Time: pending", "Time: none ()", "Time: none", "Time: 2h"] {
            assert_eq!(parse_line(line), None, "{line}");
        }
    }

    #[test]
    fn finds_first_time_line() {
        assert_eq!(
            find("intro\nTime: none (x)\n"),
            Some(("Time: none (x)".into(), Some("x".into())))
        );
        assert_eq!(find("Time: pending"), Some(("Time: pending".into(), None)));
        assert_eq!(find("nothing"), None);
    }

    #[test]
    fn upserts_block_line_or_appends() {
        let template = "## Time\n\n<!-- tt:time -->\nTime: pending\n<!-- /tt:time -->\n\nfooter";
        assert_eq!(
            upsert(template, "x"),
            "## Time\n\n<!-- tt:time -->\nTime: none (x)\n<!-- /tt:time -->\n\nfooter"
        );
        assert_eq!(
            upsert("a\nTime: pending\nb", "x"),
            "a\n<!-- tt:time -->\nTime: none (x)\n<!-- /tt:time -->\nb"
        );
        assert_eq!(
            upsert("summary", "x"),
            "summary\n\n## Time\n\n<!-- tt:time -->\nTime: none (x)\n<!-- /tt:time -->\n"
        );
    }
}
