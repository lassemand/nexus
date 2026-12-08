//! A data request in a profile upload, read leniently.
//!
//! The Job lists requests in `data_requests` next to its facts:
//! `{source, url?, access_needed, fields, why, example, without_it}`. A request
//! without a `why`, without `fields` or without a source domain is **dropped
//! and logged**; it never rejects the upload. Everything is clipped, and
//! angle brackets are neutralised, because the text comes from a Job that reads
//! arbitrary web pages and ends up in a Linear issue.

use serde_json::Value;

/// The most requests one upload may carry; the rest are dropped.
pub const MAX_REQUESTS_PER_UPLOAD: usize = 10;
/// The most `fields` a request lists.
pub const MAX_FIELDS: usize = 20;
const MAX_SOURCE: usize = 200;
const MAX_URL: usize = 500;
const MAX_ACCESS: usize = 200;
const MAX_FIELD: usize = 100;
const MAX_WHY: usize = 2000;
const MAX_EXAMPLE: usize = 1000;
const MAX_WITHOUT: usize = 1000;

/// A data request that passed the checks.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DataRequest {
    /// The source: a name and a domain.
    pub source: String,
    /// The domain requests for the same source are filed under.
    pub source_domain: String,
    /// A link to the source, when it is a valid http(s) address.
    pub url: Option<String>,
    /// What access is needed: an account, an API key, a subscription, other.
    pub access_needed: String,
    /// The profile keys the source would fill.
    pub fields: Vec<String>,
    /// Why the information helps predict the share's reaction to reports.
    pub why: String,
    /// A concrete case of what it would have found.
    pub example: String,
    /// What the profile does now instead.
    pub without_it: String,
}

/// A request that was dropped, and why.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Dropped {
    /// Its position in `data_requests`.
    pub index: usize,
    /// Why it was dropped.
    pub reason: String,
}

/// The requests of one upload.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Parsed {
    /// The usable requests.
    pub requests: Vec<DataRequest>,
    /// The dropped ones.
    pub dropped: Vec<Dropped>,
}

fn clip(text: &str, max: usize) -> String {
    let cleaned: String = text
        .chars()
        .map(|c| match c {
            '<' => '‹',
            '>' => '›',
            '\r' => '\n',
            c if c.is_control() && c != '\n' && c != '\t' => ' ',
            c => c,
        })
        .collect();
    let mut out = String::new();
    let mut blank_lines = 0;
    for line in cleaned.trim().lines() {
        if line.trim().is_empty() {
            blank_lines += 1;
            if blank_lines > 1 {
                continue;
            }
        } else {
            blank_lines = 0;
        }
        out.push_str(line.trim_end());
        out.push('\n');
    }
    out.trim().chars().take(max).collect()
}

fn text(item: &Value, key: &str, max: usize) -> String {
    item.get(key)
        .and_then(Value::as_str)
        .map(|value| clip(value, max))
        .unwrap_or_default()
}

fn valid_host(host: &str) -> bool {
    let labels: Vec<&str> = host.split('.').collect();
    labels.len() >= 2
        && labels.iter().all(|label| {
            !label.is_empty() && label.chars().all(|c| c.is_ascii_alphanumeric() || c == '-')
        })
        && labels
            .last()
            .is_some_and(|tld| tld.len() >= 2 && tld.chars().all(|c| c.is_ascii_alphabetic()))
}

/// The domain a host's requests are filed under: the host without `www.`, cut
/// to its last two labels (three under a `co.xx` style second level).
pub fn registrable_domain(host: &str) -> Option<String> {
    let host = host.trim().trim_end_matches('.').to_lowercase();
    let host = host.strip_prefix("www.").unwrap_or(&host);
    if !valid_host(host) {
        return None;
    }
    let labels: Vec<&str> = host.split('.').collect();
    let keep = match labels.as_slice() {
        [.., second, last]
            if last.len() == 2
                && labels.len() >= 3
                && ["co", "com", "org", "net", "gov", "ac", "edu"].contains(second) =>
        {
            3
        }
        _ => 2,
    };
    Some(labels[labels.len().saturating_sub(keep)..].join("."))
}

fn host_of_url(url: &str) -> Option<String> {
    let rest = url
        .strip_prefix("https://")
        .or_else(|| url.strip_prefix("http://"))?;
    let authority = rest.split(['/', '?', '#']).next()?;
    let host = authority.rsplit('@').next()?;
    let host = host.split(':').next()?;
    Some(host.to_owned())
}

/// The domain of a source: a domain in parentheses (`Name (example.com)`), else
/// the host of `url`, else a word of the source that is a domain.
pub fn source_domain(source: &str, url: Option<&str>) -> Option<String> {
    if let (Some(open), Some(close)) = (source.rfind('('), source.rfind(')')) {
        if open < close {
            let inner = source[open + 1..close].trim();
            let host = host_of_url(inner).unwrap_or_else(|| inner.to_owned());
            if let Some(domain) = registrable_domain(&host) {
                return Some(domain);
            }
        }
    }
    if let Some(domain) = url
        .and_then(host_of_url)
        .and_then(|host| registrable_domain(&host))
    {
        return Some(domain);
    }
    source
        .split(|c: char| c.is_whitespace() || "(),;<>[]".contains(c))
        .filter(|word| word.contains('.'))
        .find_map(|word| {
            let word = word.trim_matches(|c: char| !c.is_ascii_alphanumeric());
            registrable_domain(&host_of_url(word).unwrap_or_else(|| word.to_owned()))
        })
}

fn parse_one(index: usize, item: &Value) -> Result<DataRequest, Dropped> {
    let drop = |reason: &str| Dropped {
        index,
        reason: reason.to_owned(),
    };
    if !item.is_object() {
        return Err(drop("not an object"));
    }
    let why = text(item, "why", MAX_WHY);
    if why.is_empty() {
        return Err(drop("no why"));
    }
    let fields: Vec<String> = item
        .get("fields")
        .and_then(Value::as_array)
        .map(|fields| {
            fields
                .iter()
                .filter_map(Value::as_str)
                .map(|field| clip(field, MAX_FIELD))
                .filter(|field| !field.is_empty())
                .take(MAX_FIELDS)
                .collect()
        })
        .unwrap_or_default();
    if fields.is_empty() {
        return Err(drop("no fields"));
    }
    let source = text(item, "source", MAX_SOURCE);
    if source.is_empty() {
        return Err(drop("no source"));
    }
    let url = item
        .get("url")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|url| {
            url.len() <= MAX_URL && host_of_url(url).is_some_and(|h| valid_host(&h.to_lowercase()))
        })
        .map(str::to_owned);
    let Some(source_domain) = source_domain(&source, url.as_deref()) else {
        return Err(drop("no source domain"));
    };
    let access_needed = text(item, "access_needed", MAX_ACCESS);
    Ok(DataRequest {
        source,
        source_domain,
        url,
        access_needed: if access_needed.is_empty() {
            "other".to_owned()
        } else {
            access_needed
        },
        fields,
        why,
        example: text(item, "example", MAX_EXAMPLE),
        without_it: text(item, "without_it", MAX_WITHOUT),
    })
}

/// Reads the `data_requests` of an upload: the usable requests and the dropped.
pub fn parse_data_requests(value: Option<&Value>) -> Parsed {
    let mut parsed = Parsed::default();
    let Some(value) = value.filter(|value| !value.is_null()) else {
        return parsed;
    };
    let Some(items) = value.as_array() else {
        parsed.dropped.push(Dropped {
            index: 0,
            reason: "data_requests is not an array".to_owned(),
        });
        return parsed;
    };
    for (index, item) in items.iter().enumerate() {
        if index >= MAX_REQUESTS_PER_UPLOAD {
            parsed.dropped.push(Dropped {
                index,
                reason: "too many requests in one upload".to_owned(),
            });
            continue;
        }
        match parse_one(index, item) {
            Ok(request) => parsed.requests.push(request),
            Err(dropped) => parsed.dropped.push(dropped),
        }
    }
    parsed
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn good() -> Value {
        json!({
            "source": "Reddit r/aktier (reddit.com)",
            "url": "https://www.reddit.com/r/aktier/",
            "access_needed": "account",
            "fields": ["shareholders/top_holders", "announcements_summary/items"],
            "why": "Retail sentiment moves small caps on reports.",
            "example": "A thread before the last report flagged the margin risk.",
            "without_it": "The profile has the reports and news only."
        })
    }

    #[test]
    fn a_complete_request_is_read() {
        let parsed = parse_data_requests(Some(&json!([good()])));
        assert!(parsed.dropped.is_empty());
        let request = &parsed.requests[0];
        assert_eq!(request.source_domain, "reddit.com");
        assert_eq!(
            request.url.as_deref(),
            Some("https://www.reddit.com/r/aktier/")
        );
        assert_eq!(request.fields.len(), 2);
        assert_eq!(request.access_needed, "account");
        assert_eq!(
            request.without_it,
            "The profile has the reports and news only."
        );
    }

    #[test]
    fn a_request_without_a_why_or_fields_is_dropped_not_the_upload() {
        let mut no_why = good();
        no_why["why"] = json!("   ");
        let mut missing_why = good();
        missing_why.as_object_mut().expect("object").remove("why");
        let mut no_fields = good();
        no_fields["fields"] = json!([]);
        let mut blank_fields = good();
        blank_fields["fields"] = json!(["", "  "]);
        let mut wrong_fields = good();
        wrong_fields["fields"] = json!("shareholders");
        let parsed = parse_data_requests(Some(&json!([
            no_why,
            good(),
            missing_why,
            no_fields,
            blank_fields,
            wrong_fields
        ])));
        assert_eq!(parsed.requests.len(), 1, "only the complete one is kept");
        let reasons: Vec<(usize, &str)> = parsed
            .dropped
            .iter()
            .map(|d| (d.index, d.reason.as_str()))
            .collect();
        assert_eq!(
            reasons,
            vec![
                (0, "no why"),
                (2, "no why"),
                (3, "no fields"),
                (4, "no fields"),
                (5, "no fields")
            ]
        );
    }

    #[test]
    fn other_malformed_requests_are_dropped_too() {
        let parsed = parse_data_requests(Some(&json!([
            "reddit", 7, null,
            {"why": "x", "fields": ["a"]},
            {"source": "A site without a domain", "why": "x", "fields": ["a"]}
        ])));
        assert!(parsed.requests.is_empty());
        let reasons: Vec<&str> = parsed.dropped.iter().map(|d| d.reason.as_str()).collect();
        assert_eq!(
            reasons,
            vec![
                "not an object",
                "not an object",
                "not an object",
                "no source",
                "no source domain"
            ]
        );
        assert!(parse_data_requests(None).requests.is_empty());
        assert!(parse_data_requests(Some(&Value::Null)).dropped.is_empty());
        assert_eq!(
            parse_data_requests(Some(&json!({"source": "x"})))
                .dropped
                .len(),
            1
        );
    }

    #[test]
    fn the_domain_comes_from_the_source_then_the_url_then_a_word_of_it() {
        let domain = |source: &str, url: Option<&str>| source_domain(source, url);
        assert_eq!(
            domain("Reddit r/aktier (reddit.com)", None).as_deref(),
            Some("reddit.com")
        );
        assert_eq!(
            domain("Reddit (https://old.reddit.com/r/aktier)", None).as_deref(),
            Some("reddit.com")
        );
        assert_eq!(
            domain("Avanza forum (www.avanza.se)", None).as_deref(),
            Some("avanza.se")
        );
        assert_eq!(
            domain("The data provider", Some("https://api.example.co.uk/v1")).as_deref(),
            Some("example.co.uk")
        );
        assert_eq!(
            domain("Provider", Some("http://user@data.example.com:8443/x")).as_deref(),
            Some("example.com")
        );
        assert_eq!(
            domain("Shorts register fi.se, no API", None).as_deref(),
            Some("fi.se")
        );
        assert_eq!(domain("Registry (a name, not a domain)", None), None);
        assert_eq!(domain("Provider (localhost)", None), None);
        assert_eq!(domain("Provider (1.2.3.4)", None), None);
        assert_eq!(domain("Provider (reddit.c)", None), None);
        assert_eq!(
            registrable_domain("WWW.Reddit.COM.").as_deref(),
            Some("reddit.com")
        );
        assert_eq!(
            registrable_domain("a.b.c.example.org").as_deref(),
            Some("example.org")
        );
        assert_eq!(
            registrable_domain("example.com.au").as_deref(),
            Some("example.com.au")
        );
    }

    #[test]
    fn a_bad_url_is_ignored_but_the_request_stays() {
        let mut request = good();
        request["url"] = json!("javascript:alert(1)");
        let parsed = parse_data_requests(Some(&json!([request])));
        assert_eq!(parsed.requests.len(), 1);
        assert_eq!(parsed.requests[0].url, None);
        assert_eq!(parsed.requests[0].source_domain, "reddit.com");
    }

    #[test]
    fn text_is_clipped_and_cannot_mention_users() {
        let mut request = good();
        request["why"] = json!(format!("<user id=\"x\" notify /> {}", "w".repeat(5000)));
        request["fields"] = json!((0..40)
            .map(|n| format!("section/key{n}"))
            .collect::<Vec<_>>());
        let parsed = parse_data_requests(Some(&json!([request])));
        let request = &parsed.requests[0];
        assert!(request.why.chars().count() <= 2000);
        assert!(
            !request.why.contains('<') && !request.why.contains('>'),
            "{}",
            request.why
        );
        assert_eq!(request.fields.len(), 20);
    }

    #[test]
    fn at_most_ten_requests_are_read_from_one_upload() {
        let many: Vec<Value> = (0..14).map(|_| good()).collect();
        let parsed = parse_data_requests(Some(&json!(many)));
        assert_eq!((parsed.requests.len(), parsed.dropped.len()), (10, 4));
    }

    #[test]
    fn missing_optional_texts_get_defaults() {
        let parsed = parse_data_requests(Some(&json!([
            {"source": "Forum (example.com)", "why": "w", "fields": ["a/b"]}
        ])));
        let request = &parsed.requests[0];
        assert_eq!(request.access_needed, "other");
        assert_eq!(
            (request.example.as_str(), request.without_it.as_str()),
            ("", "")
        );
    }
}
