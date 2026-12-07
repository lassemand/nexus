//! The profile schema (`analyst/profile/schema.json`) and the validation of an
//! upload against it.
//!
//! A section is `static`, `dynamic` or `derived`. Static and dynamic sections
//! list their keys; each key has a value shape and says whether it is
//! `timeless` (an `as_of` is optional) or dated (an `as_of` is required).
//! Derived sections are read live from signal and never uploaded.
//!
//! A shape is a name (`string`, `number`, `integer`, `boolean`, `date` as
//! `YYYY-MM-DD`), a reference `#name` to an entry of the schema's `shapes`, or
//! an object: `{"type": "object", "fields": {...}, "required": [...]}` (a field
//! not listed is rejected, an optional field may be absent or `null`),
//! `{"type": "array", "items": shape}` or `{"type": "enum", "values": [...]}`.

use std::collections::BTreeMap;
use std::sync::OnceLock;

use chrono::{DateTime, NaiveDate, Utc};
use serde::{Deserialize, Serialize};
use serde_json::Value;

const SCHEMA_JSON: &str = include_str!("../../profile/schema.json");

/// Which part of the profile a section belongs to.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Part {
    /// Built at registration; timeless unless dated.
    Static,
    /// Refreshed on a schedule; always dated.
    Dynamic,
    /// Read live from signal; never stored.
    Derived,
}

/// One key of a section.
#[derive(Debug, Clone, PartialEq, Deserialize)]
pub struct KeySpec {
    /// Whether a fact of this key may come without `as_of`.
    pub timeless: bool,
    /// The value's shape.
    pub shape: Value,
}

/// One section of the profile.
#[derive(Debug, Clone, PartialEq, Deserialize)]
pub struct SectionSpec {
    /// Static, dynamic or derived.
    pub part: Part,
    /// Its keys; empty for a derived section.
    #[serde(default)]
    pub keys: BTreeMap<String, KeySpec>,
}

/// The profile schema.
#[derive(Debug, Clone, PartialEq, Deserialize)]
pub struct ProfileSchema {
    /// The schema's version.
    pub version: u32,
    /// Named shapes that keys refer to as `#name`.
    #[serde(default)]
    pub shapes: BTreeMap<String, Value>,
    /// The sections by name.
    pub sections: BTreeMap<String, SectionSpec>,
}

impl ProfileSchema {
    /// The schema compiled into the binary from `analyst/profile/schema.json`.
    pub fn bundled() -> &'static ProfileSchema {
        static SCHEMA: OnceLock<ProfileSchema> = OnceLock::new();
        SCHEMA.get_or_init(|| {
            ProfileSchema::parse(SCHEMA_JSON)
                .expect("analyst/profile/schema.json is checked by a unit test")
        })
    }

    /// Parses and checks a schema: every shape must be well formed.
    pub fn parse(json: &str) -> Result<ProfileSchema, String> {
        let schema: ProfileSchema = serde_json::from_str(json).map_err(|e| e.to_string())?;
        for (name, shape) in &schema.shapes {
            schema.check_shape(shape, &format!("shapes.{name}"))?;
        }
        for (section, spec) in &schema.sections {
            if spec.part == Part::Derived && !spec.keys.is_empty() {
                return Err(format!("sections.{section}: a derived section has no keys"));
            }
            if spec.part != Part::Derived && spec.keys.is_empty() {
                return Err(format!("sections.{section}: no keys"));
            }
            for (key, key_spec) in &spec.keys {
                if spec.part == Part::Dynamic && key_spec.timeless {
                    return Err(format!(
                        "sections.{section}.{key}: a dynamic key is always dated"
                    ));
                }
                schema.check_shape(&key_spec.shape, &format!("sections.{section}.{key}"))?;
            }
        }
        Ok(schema)
    }

    fn check_shape(&self, shape: &Value, at: &str) -> Result<(), String> {
        match shape {
            Value::String(name) => match name.strip_prefix('#') {
                Some(reference) if self.shapes.contains_key(reference) => Ok(()),
                Some(reference) => Err(format!("{at}: unknown shape #{reference}")),
                None if SCALARS.contains(&name.as_str()) => Ok(()),
                None => Err(format!("{at}: unknown type {name}")),
            },
            Value::Object(map) => match map.get("type").and_then(Value::as_str) {
                Some("object") => {
                    let fields = map
                        .get("fields")
                        .and_then(Value::as_object)
                        .ok_or_else(|| format!("{at}: an object needs fields"))?;
                    for (field, inner) in fields {
                        self.check_shape(inner, &format!("{at}.{field}"))?;
                    }
                    for required in map
                        .get("required")
                        .and_then(Value::as_array)
                        .into_iter()
                        .flatten()
                    {
                        let name = required.as_str().unwrap_or_default();
                        if !fields.contains_key(name) {
                            return Err(format!("{at}: required field {name} is not a field"));
                        }
                    }
                    Ok(())
                }
                Some("array") => self.check_shape(
                    map.get("items")
                        .ok_or_else(|| format!("{at}: an array needs items"))?,
                    &format!("{at}[]"),
                ),
                Some("enum") => match map.get("values").and_then(Value::as_array) {
                    Some(values) if !values.is_empty() => Ok(()),
                    _ => Err(format!("{at}: an enum needs values")),
                },
                Some(name) if SCALARS.contains(&name) => Ok(()),
                other => Err(format!("{at}: unknown type {other:?}")),
            },
            _ => Err(format!("{at}: a shape is a type name or an object")),
        }
    }

    /// The spec of `section/key`, when both exist and the section is stored.
    pub fn key(&self, section: &str, key: &str) -> Option<&KeySpec> {
        self.sections.get(section)?.keys.get(key)
    }

    /// The sections of `part`.
    pub fn sections_of(&self, part: Part) -> impl Iterator<Item = &str> {
        self.sections
            .iter()
            .filter(move |(_, spec)| spec.part == part)
            .map(|(name, _)| name.as_str())
    }

    fn value_problems(&self, shape: &Value, value: &Value, at: &str, problems: &mut Vec<Problem>) {
        let (kind, map) = match shape {
            Value::String(name) => match name.strip_prefix('#') {
                Some(reference) => {
                    if let Some(inner) = self.shapes.get(reference) {
                        self.value_problems(inner, value, at, problems);
                    }
                    return;
                }
                None => (name.as_str(), None),
            },
            Value::Object(map) => (
                map.get("type").and_then(Value::as_str).unwrap_or(""),
                Some(map),
            ),
            _ => return,
        };
        let wrong = |expected: &str| {
            Problem::new(at, format!("expected {expected}, got {}", type_name(value)))
        };
        match kind {
            "string" => {
                if !value.is_string() {
                    problems.push(wrong("a string"));
                }
            }
            "number" => {
                if !value.is_number() {
                    problems.push(wrong("a number"));
                }
            }
            "integer" => {
                if !(value.is_i64() || value.is_u64()) {
                    problems.push(wrong("an integer"));
                }
            }
            "boolean" => {
                if !value.is_boolean() {
                    problems.push(wrong("a boolean"));
                }
            }
            "date" => match value.as_str() {
                Some(text) if NaiveDate::parse_from_str(text, "%Y-%m-%d").is_ok() => {}
                _ => problems.push(wrong("a date (YYYY-MM-DD)")),
            },
            "enum" => {
                let values = map.and_then(|m| m.get("values")).and_then(Value::as_array);
                if !values.is_some_and(|values| values.contains(value)) {
                    let allowed = values
                        .map(|v| Value::Array(v.clone()).to_string())
                        .unwrap_or_default();
                    problems.push(Problem::new(
                        at,
                        format!("expected one of {allowed}, got {value}"),
                    ));
                }
            }
            "array" => {
                let Some(items) = value.as_array() else {
                    problems.push(wrong("an array"));
                    return;
                };
                let Some(item_shape) = map.and_then(|m| m.get("items")) else {
                    return;
                };
                for (index, item) in items.iter().enumerate() {
                    self.value_problems(item_shape, item, &format!("{at}[{index}]"), problems);
                }
            }
            "object" => {
                let Some(object) = value.as_object() else {
                    problems.push(wrong("an object"));
                    return;
                };
                let empty = serde_json::Map::new();
                let fields = map
                    .and_then(|m| m.get("fields"))
                    .and_then(Value::as_object)
                    .unwrap_or(&empty);
                for required in map
                    .and_then(|m| m.get("required"))
                    .and_then(Value::as_array)
                    .into_iter()
                    .flatten()
                {
                    let name = required.as_str().unwrap_or_default();
                    if object.get(name).is_none_or(Value::is_null) {
                        problems.push(Problem::new(
                            format!("{at}.{name}"),
                            "required field is missing",
                        ));
                    }
                }
                for (name, inner) in object {
                    match fields.get(name) {
                        None => {
                            problems.push(Problem::new(format!("{at}.{name}"), "unknown field"))
                        }
                        Some(_) if inner.is_null() => {}
                        Some(field_shape) => self.value_problems(
                            field_shape,
                            inner,
                            &format!("{at}.{name}"),
                            problems,
                        ),
                    }
                }
            }
            _ => {}
        }
    }
}

/// How far in the future an uploaded `as_of` may be, for clock differences.
pub const MAX_CLOCK_SKEW: chrono::Duration = chrono::Duration::minutes(5);

const SCALARS: [&str; 5] = ["string", "number", "integer", "boolean", "date"];

fn type_name(value: &Value) -> &'static str {
    match value {
        Value::Null => "null",
        Value::Bool(_) => "a boolean",
        Value::Number(_) => "a number",
        Value::String(_) => "a string",
        Value::Array(_) => "an array",
        Value::Object(_) => "an object",
    }
}

/// One thing wrong with an upload.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct Problem {
    /// Where, as a JSON path into the upload (`facts[2].value.members[0].role`).
    pub path: String,
    /// What is wrong.
    pub problem: String,
}

impl Problem {
    fn new(path: impl Into<String>, problem: impl Into<String>) -> Problem {
        Problem {
            path: path.into(),
            problem: problem.into(),
        }
    }
}

/// How precise an `as_of` is.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Precision {
    /// An exact instant.
    Instant,
    /// A calendar day; known only from its end.
    Day,
}

impl Precision {
    /// As stored.
    pub fn as_str(self) -> &'static str {
        match self {
            Precision::Instant => "instant",
            Precision::Day => "day",
        }
    }
}

/// An uploaded `as_of`, parsed.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct AsOf {
    /// The instant, or the UTC midnight that starts the day.
    pub at: DateTime<Utc>,
    /// Instant or day.
    pub precision: Precision,
}

impl AsOf {
    /// Parses an RFC 3339 instant or a `YYYY-MM-DD` day.
    pub fn parse(text: &str) -> Option<AsOf> {
        if let Ok(day) = NaiveDate::parse_from_str(text, "%Y-%m-%d") {
            return Some(AsOf {
                at: day.and_hms_opt(0, 0, 0)?.and_utc(),
                precision: Precision::Day,
            });
        }
        DateTime::parse_from_rfc3339(text).ok().map(|at| AsOf {
            at: at.with_timezone(&Utc),
            precision: Precision::Instant,
        })
    }

    /// The instant from which a point-in-time read may see the fact: the
    /// instant itself, or the end of the day (the next UTC midnight), so a fact
    /// dated with a day is never visible earlier on that day.
    pub fn known_from(self) -> DateTime<Utc> {
        match self.precision {
            Precision::Instant => self.at,
            Precision::Day => self.at + chrono::Duration::days(1),
        }
    }
}

/// One fact as a Job uploads it.
#[derive(Debug, Clone, PartialEq, Deserialize)]
pub struct UploadedFact {
    /// The section.
    pub section: String,
    /// The key within the section.
    pub key: String,
    /// The value, of the key's shape.
    pub value: Value,
    /// Where the fact comes from (a register, a report, the company's site).
    pub source_name: String,
    /// A link to the source, when it has one.
    #[serde(default)]
    pub source_url: Option<String>,
    /// When the fact was published or true: an RFC 3339 instant or a day.
    #[serde(default)]
    pub as_of: Option<String>,
}

/// A fact that passed validation, ready to store.
#[derive(Debug, Clone, PartialEq)]
pub struct ValidFact {
    /// The section.
    pub section: String,
    /// The key.
    pub key: String,
    /// The value.
    pub value: Value,
    /// The source's name, trimmed.
    pub source_name: String,
    /// The source's link.
    pub source_url: Option<String>,
    /// The parsed `as_of`.
    pub as_of: Option<AsOf>,
    /// Whether the schema marks the key timeless.
    pub timeless: bool,
}

/// Which sections a run may upload.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Scope {
    /// Every static section.
    Static,
    /// Every dynamic section.
    Dynamic,
    /// One section.
    Section(String),
}

impl Scope {
    fn describe(&self) -> String {
        match self {
            Scope::Static => "static".to_owned(),
            Scope::Dynamic => "dynamic".to_owned(),
            Scope::Section(section) => format!("{section} section"),
        }
    }

    fn allows(&self, section: &str, part: Part) -> bool {
        match self {
            Scope::Static => part == Part::Static,
            Scope::Dynamic => part == Part::Dynamic,
            Scope::Section(only) => only == section,
        }
    }
}

/// Validates an upload's `facts` array against `schema` for a run of
/// `scope`, received at `now`: every problem is listed, and only an upload
/// without problems yields facts. An `as_of` after `now` (plus
/// [`MAX_CLOCK_SKEW`]) is a problem: a fact cannot be published in the future.
pub fn validate(
    schema: &ProfileSchema,
    scope: &Scope,
    facts: &Value,
    now: DateTime<Utc>,
) -> Result<Vec<ValidFact>, Vec<Problem>> {
    let mut problems = Vec::new();
    let Some(items) = facts.as_array() else {
        return Err(vec![Problem::new("facts", "expected an array of facts")]);
    };
    if items.is_empty() {
        return Err(vec![Problem::new("facts", "no facts")]);
    }
    let mut valid = Vec::with_capacity(items.len());
    for (index, item) in items.iter().enumerate() {
        let at = format!("facts[{index}]");
        let fact: UploadedFact = match serde_json::from_value(item.clone()) {
            Ok(fact) => fact,
            Err(err) => {
                problems.push(Problem::new(&at, format!("not a fact: {err}")));
                continue;
            }
        };
        if let Some(fact) = validate_fact(schema, scope, fact, now, &at, &mut problems) {
            valid.push(fact);
        }
    }
    if problems.is_empty() {
        Ok(valid)
    } else {
        Err(problems)
    }
}

fn validate_fact(
    schema: &ProfileSchema,
    scope: &Scope,
    fact: UploadedFact,
    now: DateTime<Utc>,
    at: &str,
    problems: &mut Vec<Problem>,
) -> Option<ValidFact> {
    let before = problems.len();
    let Some(section) = schema.sections.get(&fact.section) else {
        problems.push(Problem::new(
            format!("{at}.section"),
            format!("unknown section {}", fact.section),
        ));
        return None;
    };
    if section.part == Part::Derived {
        problems.push(Problem::new(
            format!("{at}.section"),
            format!(
                "{} is derived from signal at read time and is never uploaded",
                fact.section
            ),
        ));
        return None;
    }
    if !scope.allows(&fact.section, section.part) {
        problems.push(Problem::new(
            format!("{at}.section"),
            format!(
                "a {} run cannot upload section {}",
                scope.describe(),
                fact.section
            ),
        ));
    }
    let Some(spec) = section.keys.get(&fact.key) else {
        problems.push(Problem::new(
            format!("{at}.key"),
            format!("unknown key {} in section {}", fact.key, fact.section),
        ));
        return None;
    };
    schema.value_problems(&spec.shape, &fact.value, &format!("{at}.value"), problems);
    let source_name = fact.source_name.trim().to_owned();
    if source_name.is_empty() {
        problems.push(Problem::new(format!("{at}.source_name"), "empty"));
    }
    let source_url = fact
        .source_url
        .map(|u| u.trim().to_owned())
        .filter(|u| !u.is_empty());
    let as_of = match fact.as_of.as_deref().map(str::trim) {
        None | Some("") if spec.timeless => None,
        None | Some("") => {
            problems.push(Problem::new(
                format!("{at}.as_of"),
                format!("{}/{} is dated: as_of is required", fact.section, fact.key),
            ));
            None
        }
        Some(text) => match AsOf::parse(text) {
            Some(as_of) if as_of.at > now + MAX_CLOCK_SKEW => {
                problems.push(Problem::new(
                    format!("{at}.as_of"),
                    format!("{text} is in the future"),
                ));
                None
            }
            Some(as_of) => Some(as_of),
            None => {
                problems.push(Problem::new(
                    format!("{at}.as_of"),
                    format!("expected an RFC 3339 instant or a YYYY-MM-DD day, got {text:?}"),
                ));
                None
            }
        },
    };
    (problems.len() == before).then_some(ValidFact {
        section: fact.section,
        key: fact.key,
        value: fact.value,
        source_name,
        source_url,
        as_of,
        timeless: spec.timeless,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn now() -> DateTime<Utc> {
        AsOf::parse("2026-06-01T12:00:00Z").expect("instant").at
    }

    fn paths(problems: &[Problem]) -> Vec<&str> {
        problems.iter().map(|p| p.path.as_str()).collect()
    }

    #[test]
    fn the_bundled_schema_parses() {
        let schema = ProfileSchema::parse(SCHEMA_JSON).expect("schema");
        let statics: Vec<_> = schema.sections_of(Part::Static).collect();
        let dynamics: Vec<_> = schema.sections_of(Part::Dynamic).collect();
        let derived: Vec<_> = schema.sections_of(Part::Derived).collect();
        for section in [
            "identity",
            "classification",
            "business",
            "competitors",
            "dependencies",
            "watched_kpis",
        ] {
            assert!(statics.contains(&section), "{section}");
        }
        for section in [
            "board",
            "management",
            "shareholders",
            "guidance",
            "announcements_summary",
            "short_positions",
        ] {
            assert!(dynamics.contains(&section), "{section}");
        }
        assert_eq!(derived, vec!["insider_transactions", "upcoming_events"]);
        assert!(schema.key("identity", "names").expect("key").timeless);
        assert!(!schema.key("board", "members").expect("key").timeless);
    }

    #[test]
    fn a_broken_schema_is_refused() {
        assert!(ProfileSchema::parse(r##"{"version":1,"sections":{"a":{"part":"static","keys":{"k":{"timeless":true,"shape":"#nope"}}}}}"##).is_err());
        assert!(ProfileSchema::parse(r#"{"version":1,"sections":{"a":{"part":"dynamic","keys":{"k":{"timeless":true,"shape":"string"}}}}}"#).is_err());
        assert!(ProfileSchema::parse(r#"{"version":1,"sections":{"a":{"part":"static","keys":{"k":{"timeless":true,"shape":"text"}}}}}"#).is_err());
        assert!(ProfileSchema::parse(r#"{"version":1,"sections":{"a":{"part":"static","keys":{"k":{"timeless":true,"shape":{"type":"object","fields":{},"required":["x"]}}}}}}"#).is_err());
    }

    #[test]
    fn nested_shapes_report_every_path() {
        let schema = ProfileSchema::bundled();
        let facts = json!([{
            "section": "board", "key": "members", "source_name": "annual report", "as_of": "2026-03-01",
            "value": [{"person": "A", "role": 3}, {"role": "Chair", "extra": true}, {"person": "B", "role": "Member", "since": "2020-13-01"}]
        }]);
        let problems = validate(schema, &Scope::Dynamic, &facts, now()).expect_err("invalid");
        assert_eq!(
            paths(&problems),
            vec![
                "facts[0].value[0].role",
                "facts[0].value[1].person",
                "facts[0].value[1].extra",
                "facts[0].value[2].since",
            ]
        );
    }

    #[test]
    fn optional_fields_may_be_null_and_enums_are_checked() {
        let schema = ProfileSchema::bundled();
        let ok = json!([{
            "section": "short_positions", "key": "positions", "source_name": "FI register", "as_of": "2026-03-01T16:00:00Z",
            "value": [{"holder": "H", "share": 0.6, "date": "2026-03-01", "register": "SE"}]
        }]);
        let valid = validate(schema, &Scope::Dynamic, &ok, now()).expect("valid");
        assert_eq!(valid[0].as_of.expect("as_of").precision, Precision::Instant);
        let bad = json!([{
            "section": "short_positions", "key": "positions", "source_name": "register", "as_of": "2026-03-01",
            "value": [{"holder": "H", "share": 0.6, "date": "2026-03-01", "register": "NO"}]
        }]);
        let problems = validate(schema, &Scope::Dynamic, &bad, now()).expect_err("invalid");
        assert_eq!(paths(&problems), vec!["facts[0].value[0].register"]);
        let null_optional = json!([{
            "section": "competitors", "key": "competitors", "source_name": "site",
            "value": [{"name": "C", "ticker": null, "why": "same market"}]
        }]);
        assert!(validate(schema, &Scope::Static, &null_optional, now()).is_ok());
    }

    #[test]
    fn a_day_is_known_from_its_end() {
        let day = AsOf::parse("2026-03-01").expect("day");
        assert_eq!(day.precision, Precision::Day);
        assert_eq!(day.known_from().to_rfc3339(), "2026-03-02T00:00:00+00:00");
        let instant = AsOf::parse("2026-03-01T08:30:00+01:00").expect("instant");
        assert_eq!(
            instant.known_from().to_rfc3339(),
            "2026-03-01T07:30:00+00:00"
        );
        assert!(AsOf::parse("March 1").is_none());
    }
}
