//! How the headless CLI prints a failed run: the provider's error as one
//! readable line (the same line the app shows), with the full text kept
//! behind `--verbose` (printed under the line as `  raw: ...`).

/// The error as the CLI prints it after `error: `. Each link of the anyhow
/// chain goes through [`modron_view::provider_error_line`]; the links under
/// the first one it shortens are dropped (they are that error's transport
/// detail). Without `verbose` a hint names `--verbose` when anything was
/// hidden; with it the whole chain follows on a `  raw: ` line. An error
/// nothing shortens prints as the whole chain either way.
pub fn error_text(err: &(dyn std::error::Error + 'static), verbose: bool) -> String {
    let links: Vec<String> = std::iter::successors(Some(err), |e| e.source())
        .map(ToString::to_string)
        .collect();
    // The same text anyhow's `{:#}` prints.
    let full = links.join(": ");
    let mut parts: Vec<String> = Vec::new();
    let mut shortened = false;
    for raw in links {
        // A link can carry the provider's text after words of its own
        // (`run failed: provider `x` error: HTTP 429 ...`): keep those words
        // and read the provider's part on its own.
        let (lead, tail) = match raw.find("provider `").filter(|at| *at > 0) {
            Some(at) => (
                raw[..at].trim_end().trim_end_matches(':').trim_end(),
                &raw[at..],
            ),
            None => ("", raw.as_str()),
        };
        let line = modron_view::provider_error_line(tail);
        if line != tail.trim() {
            if !lead.is_empty() {
                parts.push(lead.to_string());
            }
            parts.push(line);
            shortened = true;
            break;
        }
        parts.push(raw);
    }
    if !shortened {
        return full;
    }
    if verbose {
        return format!("{}\n  raw: {full}", parts.join(": "));
    }
    format!(
        "{}\n(run again with --verbose for the full error)",
        parts.join(": ")
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    const BODY: &str = "provider `anthropic` error: HTTP 429 Too Many Requests: \
        {\"type\":\"error\",\"error\":{\"type\":\"rate_limit_error\",\
        \"message\":\"This request would exceed your rate limit.\"},\
        \"request_id\":\"req_011CABC\"}";

    #[test]
    fn a_provider_error_prints_as_one_line_with_a_verbose_hint() {
        let err = anyhow::anyhow!(BODY.to_string()).context("model turn failed");
        let text = error_text(err.as_ref(), false);
        let first = text.lines().next().unwrap();
        assert!(
            first.starts_with("model turn failed: anthropic: "),
            "{text}"
        );
        assert!(first.contains("(429)"), "{text}");
        assert!(first.contains("req_011CABC"), "{text}");
        assert!(!text.contains("{\""), "no raw JSON: {text}");
        assert!(text.ends_with("(run again with --verbose for the full error)"));
    }

    #[test]
    fn provider_text_inside_a_context_link_keeps_the_context_words() {
        let err = anyhow::anyhow!(format!("run failed: {BODY}"));
        let text = error_text(err.as_ref(), false);
        assert!(text.starts_with("run failed: anthropic: "), "{text}");
        assert!(!text.contains("{\""), "{text}");
    }

    #[test]
    fn verbose_keeps_the_whole_chain_under_the_line() {
        let err = anyhow::anyhow!(BODY.to_string()).context("model turn failed");
        let text = error_text(err.as_ref(), true);
        let (first, raw) = text.split_once("\n  raw: ").expect("a raw line");
        assert!(
            first.starts_with("model turn failed: anthropic: "),
            "{text}"
        );
        assert!(!first.contains("{\""), "{text}");
        assert!(
            raw.starts_with("model turn failed: provider `anthropic`"),
            "{text}"
        );
        assert!(raw.contains("rate_limit_error"), "{text}");
        assert!(!text.contains("--verbose"));
    }

    #[test]
    fn a_not_found_provider_error_is_one_line() {
        let err = anyhow::anyhow!(
            "provider `anthropic` error: HTTP 404 Not Found: model: claude-nope-9-9"
        );
        assert_eq!(
            error_text(err.as_ref(), false).lines().next().unwrap(),
            "anthropic: not found (404) - model: claude-nope-9-9"
        );
    }

    #[test]
    fn an_ordinary_error_is_the_same_verbose_or_not() {
        let err = anyhow::anyhow!("no such file: x.txt");
        assert_eq!(error_text(err.as_ref(), true), "no such file: x.txt");
    }

    #[test]
    fn an_ordinary_error_is_printed_as_before() {
        let err = anyhow::anyhow!("no such file: plan.md").context("reading the plan");
        assert_eq!(error_text(err.as_ref(), false), format!("{err:#}"));
    }
}
