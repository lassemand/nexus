//! `conductor architect guard`: the hook Claude Code runs before every tool
//! call of an architect session.
//!
//! The session reads logs and pull request text anyone upstream may have
//! written, so what it may do does not depend on what it is told. All that
//! passes is: reading files of the checkout and the job's context, a few
//! Linear read tools, and one write, either one new issue (team, Backlog,
//! assignee, labels and marker exactly as planned, no other field) or one
//! comment on the one issue. An issue in Todo or with a `session:` label would
//! start a coding agent, so it must never exist, not even for a moment.
//!
//! Settings and hook are root's files in the image; the session runs as a uid
//! that can change neither.

use std::io::{Read, Write};
use std::path::{Component, Path, PathBuf};

use serde::Deserialize;
use serde_json::{json, Map, Value};

use super::github::text;
use super::prompt::Plan;

/// Linear's MCP tool that creates an issue.
pub const CREATE: &str = "mcp__linear__CreateIssue";

/// Linear's MCP tool that comments.
pub const COMMENT: &str = "mcp__linear__PostComment";

/// The file tools a session has.
pub const READ_TOOLS: [&str; 3] = ["Read", "Grep", "Glob"];

/// The Linear tools a session may read with.
pub const LINEAR_READ_TOOLS: [&str; 5] = [
    "mcp__linear__SearchEntities",
    "mcp__linear__RetrieveEntities",
    "mcp__linear__DescribeEntityTypes",
    "mcp__linear__ListIssues",
    "mcp__linear__QueryIssueActivity",
];

const CREATE_FIELDS: [&str; 7] = [
    "title",
    "description",
    "team",
    "state",
    "assignee",
    "labels",
    "priority",
];

/// Names the job's folder, with `plan.json` in it.
pub const JOB_DIR_ENV: &str = "CONDUCTOR_ARCHITECT_JOB_DIR";

/// Names the session's own folder, where the write is claimed.
pub const STATE_DIR_ENV: &str = "CONDUCTOR_ARCHITECT_STATE_DIR";

#[derive(Debug, Deserialize)]
struct Event {
    hook_event_name: String,
    tool_name: String,
    #[serde(default)]
    tool_input: Map<String, Value>,
    #[serde(default)]
    tool_use_id: String,
}

/// Where `path` leads with every symlink of its existing part followed;
/// `None` for `..` and for a link that leads nowhere.
fn resolve(path: &Path) -> Option<PathBuf> {
    if path.components().any(|c| c == Component::ParentDir) {
        return None;
    }
    let mut existing = path;
    let mut rest = Vec::new();
    while existing.symlink_metadata().is_err() {
        rest.push(existing.file_name()?);
        existing = existing.parent()?;
    }
    let mut out = existing.canonicalize().ok()?;
    out.extend(rest.into_iter().rev());
    Some(out)
}

/// Grep and Glob expand `~` and strip spaces and U+FEFF themselves, after this
/// check. So only characters that nothing rewrites are allowed, enough for
/// every file of the repository.
fn plain(text: &str, extra: &str) -> bool {
    !text.is_empty()
        && text
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || "_./@+-".contains(c) || extra.contains(c))
}

fn path_problem(tool: &str, given: &Map<String, Value>, plan: &Plan) -> Option<String> {
    let roots: Vec<PathBuf> = [&plan.checkout, &plan.context]
        .iter()
        .filter_map(|root| Path::new(root).canonicalize().ok())
        .collect();
    for key in ["file_path", "path"] {
        let value = match given.get(key) {
            None | Some(Value::Null) => continue,
            Some(value) => value.as_str().unwrap_or_default(),
        };
        if !plain(value, "") {
            return Some(format!(
                "{key} may hold only letters, digits and _ . / @ + -"
            ));
        }
        let target = resolve(&Path::new(&plan.checkout).join(value));
        if !target.is_some_and(|t| roots.iter().any(|root| t.starts_with(root))) {
            return Some(format!("{value} is outside the checkout and the context"));
        }
    }
    let patterns = [
        given.get("glob"),
        given.get("pattern").filter(|_| tool == "Glob"),
    ];
    for pattern in patterns.into_iter().flatten().filter(|p| !p.is_null()) {
        let pattern = pattern.as_str().unwrap_or_default();
        let absolute = pattern.starts_with('/')
            || ["{/", ",/", "!/"]
                .iter()
                .any(|start| pattern.contains(start));
        if !plain(pattern, "*?{},[]!") || absolute || pattern.contains("..") {
            return Some(
                "a file pattern must be relative, without .. , spaces or unusual characters".into(),
            );
        }
    }
    None
}

fn create_problem(given: &Map<String, Value>, plan: &Plan) -> Option<String> {
    let extra: Vec<_> = given
        .keys()
        .filter(|k| !CREATE_FIELDS.contains(&k.as_str()))
        .cloned()
        .collect();
    if !extra.is_empty() {
        return Some(format!(
            "these fields are not allowed: {}",
            extra.join(", ")
        ));
    }
    for (key, id) in [
        ("team", &plan.setup.team_id),
        ("state", &plan.setup.state_id),
        ("assignee", &plan.setup.assignee_id),
    ] {
        let want = json!({ "id": id });
        if given.get(key) != Some(&want) {
            return Some(format!("`{key}` must be {want}"));
        }
    }
    let sorted = |labels: &[Value]| {
        let mut out: Vec<_> = labels.iter().map(Value::to_string).collect();
        out.sort();
        out
    };
    let want = plan.label_ids();
    let got = match given.get("labels") {
        None | Some(Value::Null) => Some(Vec::new()),
        Some(Value::Array(labels)) => Some(labels.clone()),
        Some(_) => None,
    };
    if got.is_none_or(|got| sorted(&got) != sorted(&want)) {
        return Some(format!("`labels` must be {}", Value::Array(want)));
    }
    let description = given
        .get("description")
        .and_then(Value::as_str)
        .unwrap_or_default()
        .trim_end();
    if description.matches("architect-ticket:").count() != 1
        || description.lines().last() != Some(plan.marker.as_str())
    {
        return Some(format!(
            "the last line of `description` must be {}, and the marker must appear only there",
            plan.marker
        ));
    }
    None
}

fn comment_problem(given: &Map<String, Value>, issue_id: &str) -> Option<String> {
    let target = json!({ "type": "Issue", "id": issue_id });
    let exact =
        given.len() == 2 && given.contains_key("body") && given.get("target") == Some(&target);
    (!exact).then(|| format!("pass only `body` and `target` {target}"))
}

/// Why a tool call is refused, or `Ok(None)`. The one write is claimed before
/// it runs, so two calls at the same time cannot both pass. If the call that
/// holds the claim fails, the claim is given back; a refused call has none.
fn refusal(event: &Event, plan: &Plan, state: &Path) -> std::io::Result<Option<String>> {
    let tool = event.tool_name.as_str();
    let write = plan.write_tool();
    let claim = state.join("claimed");
    if event.hook_event_name != "PreToolUse" {
        if event.hook_event_name == "PostToolUseFailure"
            && std::fs::read_to_string(&claim).is_ok_and(|id| id == event.tool_use_id)
        {
            std::fs::remove_file(claim)?;
        }
        return Ok(None);
    }
    if READ_TOOLS.contains(&tool) {
        return Ok(path_problem(tool, &event.tool_input, plan));
    }
    if LINEAR_READ_TOOLS.contains(&tool) {
        return Ok(None);
    }
    if tool != write {
        let allowed = [&READ_TOOLS[..], &LINEAR_READ_TOOLS[..], &[write]].concat();
        return Ok(Some(format!(
            "only {} may be used in this run",
            allowed.join(", ")
        )));
    }
    let problem = match &plan.issue {
        Some(issue) => comment_problem(&event.tool_input, text(&issue["id"])),
        None => create_problem(&event.tool_input, plan),
    };
    if problem.is_some() {
        return Ok(problem);
    }
    match std::fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(claim)
    {
        Ok(mut file) => file.write_all(event.tool_use_id.as_bytes()).map(|()| None),
        Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => Ok(Some(
            "this run writes to Linear only once; finish now".into(),
        )),
        Err(e) => Err(e),
    }
}

/// Checks one hook event. `Err` is the reason the call is refused; a check
/// that cannot be made refuses.
pub fn check(event: &str, job_dir: &Path, state: &Path) -> Result<(), String> {
    let broken = |what: String| format!("the check of this tool call failed: {what}");
    let event: Event = serde_json::from_str(event).map_err(|e| broken(e.to_string()))?;
    let plan =
        std::fs::read(job_dir.join("plan.json")).map_err(|e| broken(format!("the plan: {e}")))?;
    let plan: Plan = serde_json::from_slice(&plan).map_err(|e| broken(format!("the plan: {e}")))?;
    match refusal(&event, &plan, state).map_err(|e| broken(e.to_string()))? {
        Some(reason) => Err(format!("Refused: {reason}.")),
        None => Ok(()),
    }
}

/// The hook: the event on stdin, the folders in the environment. Exit code 2
/// refuses the call and shows stderr to the session.
pub fn run() -> i32 {
    let dir = |name: &str| std::env::var_os(name).map(PathBuf::from);
    let (Some(job), Some(state)) = (dir(JOB_DIR_ENV), dir(STATE_DIR_ENV)) else {
        eprintln!("{JOB_DIR_ENV} and {STATE_DIR_ENV} must be set");
        return 2;
    };
    let mut event = String::new();
    if let Err(e) = std::io::stdin().read_to_string(&mut event) {
        eprintln!("the hook event could not be read: {e}");
        return 2;
    }
    match check(&event, &job, &state) {
        Ok(()) => 0,
        Err(reason) => {
            eprintln!("{reason}");
            2
        }
    }
}

#[cfg(test)]
mod tests {
    use super::super::prompt::tests::{plan, MARKER};
    use super::*;

    struct Setup {
        root: tempfile::TempDir,
    }

    impl Setup {
        fn new(issue: Option<&str>) -> Self {
            let root = tempfile::tempdir().unwrap();
            for dir in ["job", "state", "repo/src", "context", "home"] {
                std::fs::create_dir_all(root.path().join(dir)).unwrap();
            }
            std::fs::write(root.path().join("home/secret"), "x").unwrap();
            std::os::unix::fs::symlink(root.path().join("home"), root.path().join("repo/link"))
                .unwrap();
            std::os::unix::fs::symlink("/nowhere/x", root.path().join("repo/dangling")).unwrap();
            let mut plan = plan(issue);
            plan.checkout = root.path().join("repo").display().to_string();
            plan.context = root.path().join("context").display().to_string();
            std::fs::write(
                root.path().join("job/plan.json"),
                serde_json::to_vec(&plan).unwrap(),
            )
            .unwrap();
            Self { root }
        }

        fn at(&self, path: &str) -> String {
            self.root.path().join(path).display().to_string()
        }

        fn call_as(&self, event: &str, id: &str, tool: &str, given: Value) -> Result<(), String> {
            let event = json!({ "hook_event_name": event, "tool_name": tool, "tool_input": given,
                                "tool_use_id": id });
            check(
                &event.to_string(),
                &self.root.path().join("job"),
                &self.root.path().join("state"),
            )
        }

        fn call(&self, tool: &str, given: Value) -> Result<(), String> {
            self.call_as("PreToolUse", "t1", tool, given)
        }
    }

    fn issue(changes: Value) -> Value {
        let mut out = json!({
            "title": "x", "description": format!("text\n\n{MARKER}\n"),
            "team": {"id": "t-nex"}, "state": {"id": "s-backlog"},
            "assignee": {"id": "u-backend"}, "labels": [{"id": "l-dep"}],
        });
        for (k, v) in changes.as_object().unwrap() {
            out[k] = v.clone();
        }
        out
    }

    #[test]
    fn only_the_planned_issue_can_be_created() {
        let s = Setup::new(None);
        for changes in [
            json!({"state": {"name": "Todo"}}),
            json!({"state": {"id": "s-todo"}}),
            json!({"state": null}),
            json!({"team": {"key": "OTH"}}),
            json!({"assignee": {"id": "u"}}),
            json!({"labels": [{"id": "l-dep"}, {"name": "session:x"}]}),
            json!({"labels": []}),
            json!({"labels": "l-dep"}),
            json!({"delegate": {"id": "u"}}),
            json!({"description": "no marker"}),
            json!({"description": format!("{MARKER}\ntext")}),
            json!({"description": format!("<!-- architect-ticket:other -->\n{MARKER}")}),
        ] {
            assert!(s.call(CREATE, issue(changes.clone())).is_err(), "{changes}");
        }
        let comment = json!({"body": "x", "target": {"type": "Issue", "id": "i-1"}});
        assert!(s.call(COMMENT, comment).is_err());
        s.call(CREATE, issue(json!({"priority": 3}))).unwrap();
    }

    #[test]
    fn one_write_and_a_failed_one_can_be_repeated() {
        let s = Setup::new(None);
        s.call(CREATE, issue(json!({}))).unwrap();
        let again = s.call(CREATE, issue(json!({}))).unwrap_err();
        assert!(again.contains("only once"), "{again}");
        let failed = |id| s.call_as("PostToolUseFailure", id, CREATE, issue(json!({})));
        failed("t2").unwrap();
        assert!(
            s.call(CREATE, issue(json!({}))).is_err(),
            "a refused call's failure frees nothing"
        );
        failed("t1").unwrap();
        s.call(CREATE, issue(json!({}))).unwrap();
        assert!(s.call(CREATE, issue(json!({}))).is_err());
    }

    #[test]
    fn only_the_open_ticket_can_be_commented_on() {
        let s = Setup::new(Some("5"));
        let on = |id: &str| json!({"body": "x", "target": {"type": "Issue", "id": id}});
        assert!(s.call(CREATE, issue(json!({}))).is_err());
        assert!(s.call(COMMENT, on("i-6")).is_err());
        let mut extra = on("i-5");
        extra["parent"] = json!("c");
        assert!(s.call(COMMENT, extra).is_err());
        s.call(COMMENT, on("i-5")).unwrap();
        assert!(s.call(COMMENT, on("i-5")).is_err());
    }

    #[test]
    fn files_only_from_the_checkout_and_the_context() {
        let s = Setup::new(None);
        for (tool, given) in [
            ("Read", json!({"file_path": s.at("home/secret")})),
            ("Read", json!({"file_path": s.at("job/plan.json")})),
            ("Read", json!({"file_path": "../home/secret"})),
            ("Read", json!({"file_path": "link/secret"})),
            ("Read", json!({"file_path": "link/missing"})),
            ("Read", json!({"file_path": "dangling"})),
            ("Read", json!({"file_path": "/proc/self/environ"})),
            ("Read", json!({"file_path": 5})),
            ("Grep", json!({"pattern": "x", "path": "/"})),
            ("Glob", json!({"pattern": "../**"})),
            ("Grep", json!({"pattern": "x", "glob": "/etc/*"})),
        ] {
            assert!(s.call(tool, given.clone()).is_err(), "{tool} {given}");
        }
        for path in [
            "~/x",
            " ~/x",
            "~",
            "~root/x",
            "$HOME/x",
            "${HOME}/x",
            " /etc",
            "\u{feff}/etc",
            "\u{feff}/proc/self/environ",
            "\u{a0}/etc",
            "\u{200b}/etc",
            "/etc\u{feff}",
            "\0/etc",
            "/etc\n",
            "",
        ] {
            for (tool, given) in [
                ("Read", json!({"file_path": path})),
                ("Grep", json!({"pattern": "Bearer", "path": path})),
                ("Glob", json!({"pattern": "*", "path": path})),
            ] {
                assert!(s.call(tool, given).is_err(), "{tool} {path:?}");
            }
        }
        for pattern in [
            "~/x/*",
            " ~/x/*",
            " /etc/*",
            "{~/x,y}/*",
            "\u{feff}/etc/*",
            "\u{a0}/etc/*",
            "{/etc,x}/*",
            "{x,/etc}/*",
            "!/etc/*",
        ] {
            assert!(s.call("Glob", json!({"pattern": pattern})).is_err());
            assert!(s
                .call("Grep", json!({"pattern": "x", "glob": pattern}))
                .is_err());
        }
        for (tool, given) in [
            ("Read", json!({"file_path": s.at("repo/Cargo.toml")})),
            ("Read", json!({"file_path": s.at("context/1-log.txt")})),
            ("Read", json!({"file_path": ".github/ci.yml", "limit": 5})),
            ("Grep", json!({"pattern": "/a/../b"})),
            (
                "Grep",
                json!({"pattern": "~ \u{feff} any", "path": ".", "glob": "!target/**"}),
            ),
            ("Glob", json!({"pattern": "**/*.rs"})),
            (
                "Glob",
                json!({"pattern": "**/*.{toml,lock}", "path": "src"}),
            ),
        ] {
            s.call(tool, given.clone())
                .unwrap_or_else(|e| panic!("{tool} {given}: {e}"));
        }
    }

    #[test]
    fn no_other_tool() {
        let s = Setup::new(None);
        for tool in [
            "Bash",
            "Write",
            "Edit",
            "WebFetch",
            "Task",
            "mcp__linear__UpdateIssue",
        ] {
            assert!(s.call(tool, json!({})).is_err(), "{tool}");
        }
        s.call("mcp__linear__ListIssues", json!({})).unwrap();
    }

    #[test]
    fn a_broken_check_refuses() {
        let s = Setup::new(None);
        let (job, state) = (s.root.path().join("job"), s.root.path().join("state"));
        assert!(check("not json", &job, &state).is_err());
        assert!(check(r#"{"tool_name": "Read"}"#, &job, &state).is_err());
        let read = r#"{"hook_event_name":"PreToolUse","tool_name":"mcp__linear__ListIssues"}"#;
        assert!(check(read, &state, &state).is_err(), "no plan");
        check(read, &job, &state).unwrap();
        std::fs::remove_dir(&state).unwrap();
        assert!(
            s.call(CREATE, issue(json!({}))).is_err(),
            "no place for the claim"
        );
    }

    /// The settings the image installs must name exactly what the guard
    /// allows, and must run it on every tool.
    #[test]
    fn the_installed_settings_match_the_guard() {
        let settings: Value =
            serde_json::from_str(include_str!("../../deploy/architect-settings.json")).unwrap();
        let mut allow: Vec<&str> = settings["permissions"]["allow"]
            .as_array()
            .unwrap()
            .iter()
            .filter_map(Value::as_str)
            .collect();
        let mut want = [&READ_TOOLS[..], &LINEAR_READ_TOOLS[..], &[CREATE, COMMENT]].concat();
        allow.sort_unstable();
        want.sort_unstable();
        assert_eq!(allow, want);
        assert_eq!(settings["permissions"]["defaultMode"], "dontAsk");
        assert_eq!(settings["hooks"]["PreToolUse"][0]["matcher"], "*");
        for event in ["PreToolUse", "PostToolUseFailure"] {
            assert_eq!(
                settings["hooks"][event][0]["hooks"][0]["command"],
                "/usr/local/bin/conductor architect guard || exit 2"
            );
        }
    }
}
