//! An n8n instance that keeps the workflows it is sent.
//!
//! It serves the workflow routes of the public API (`/api/v1`): cursor-paged
//! listing with at most 250 items a page, read, create, replace, delete,
//! activate and deactivate, plus the archive routes of the editor's internal API
//! (`/rest`). Any other route is recorded and fails the test.
//!
//! Taken from the repo and not verified against a live instance here:
//! - responses are bare workflow objects, lists are `{data, nextCursor}`;
//! - a write accepts only `name`, `nodes`, `connections` and `settings` (and
//!   requires all four), and rejects the settings in `REJECTED_SETTINGS`, unless
//!   `newer()` makes it ignore some and store the rest (both from the n8n source);
//! - a `PUT` keeps the stored value of a settings key it leaves out;
//! - a new workflow starts inactive, and a `PUT` leaves `active` as it was.
//!
//! The cursor is opaque to the CLI; here it is the offset of the next page.

use std::{
    fs,
    path::{Path, PathBuf},
    sync::{Arc, Mutex},
};

use assert_cmd::Command;
use serde_json::{Map, Value, json};
use tempfile::TempDir;
use wiremock::{Mock, MockServer, Request, Respond, ResponseTemplate, matchers::any};

const PAGE_CAP: usize = 250;
const TOKEN: &str = "test-token";
const WRITABLE: [&str; 4] = ["name", "nodes", "connections", "settings"];
/// Settings the API of n8n 2.32 does not know, so a request with one is refused.
const REJECTED_SETTINGS: [&str; 3] = ["binaryMode", "credentialResolverId", "timeSavedMode"];
/// The ones n8n 2.36 accepts in a request and then ignores.
const IGNORED_SETTINGS: [&str; 2] = ["binaryMode", "credentialResolverId"];

#[derive(Default)]
struct State {
    workflows: Vec<Value>,
    created: usize,
    newer: bool,
    unknown: Vec<String>,
    unlisted: Vec<String>,
    unreadable: Vec<String>,
}

impl State {
    fn position(&self, id: &str) -> Option<usize> {
        self.workflows.iter().position(|item| item["id"] == id)
    }
}

#[derive(Clone)]
struct Api(Arc<Mutex<State>>);

fn reply(status: u16, body: Value) -> ResponseTemplate {
    ResponseTemplate::new(status).set_body_json(body)
}

fn refuse(message: &str) -> ResponseTemplate {
    reply(400, json!({ "message": message }))
}

fn writable_body(request: &Request, newer: bool) -> Result<Map<String, Value>, &'static str> {
    let mut body: Map<String, Value> =
        serde_json::from_slice(&request.body).map_err(|_| "request body must be object")?;
    if body.keys().any(|key| !WRITABLE.contains(&key.as_str())) {
        return Err("request/body must NOT have additional or read-only properties");
    }
    if WRITABLE.iter().any(|key| !body.contains_key(*key)) {
        return Err("request/body is missing a required property");
    }
    let settings = body["settings"]
        .as_object_mut()
        .ok_or("settings must be object")?;
    if newer {
        settings.retain(|key, _| !IGNORED_SETTINGS.contains(&key.as_str()));
        return Ok(body);
    }
    if REJECTED_SETTINGS
        .iter()
        .any(|key| settings.contains_key(*key))
    {
        return Err("request/body/settings must NOT have additional properties");
    }
    Ok(body)
}

impl Respond for Api {
    fn respond(&self, request: &Request) -> ResponseTemplate {
        let mut state = self.0.lock().expect("state");
        let path = request.url.path().to_string();
        let parts: Vec<&str> = path.trim_start_matches('/').split('/').collect();
        // The internal routes authenticate with a session, not the API key.
        if let ("POST", ["rest", "workflows", id, verb @ ("archive" | "unarchive")]) =
            (request.method.as_str(), parts.as_slice())
        {
            let Some(at) = state.position(id) else {
                return reply(404, json!({ "message": "Not Found" }));
            };
            state.workflows[at]["isArchived"] = (*verb == "archive").into();
            if *verb == "archive" {
                state.workflows[at]["active"] = false.into();
            }
            return reply(200, json!({ "data": state.workflows[at] }));
        }
        if request
            .headers
            .get("x-n8n-api-key")
            .is_none_or(|key| key.as_bytes() != TOKEN.as_bytes())
        {
            return reply(401, json!({ "message": "unauthorized" }));
        }
        let method = request.method.as_str();
        let missing = || reply(404, json!({ "message": "Not Found" }));
        match (method, parts.as_slice()) {
            ("GET", ["api", "v1", "workflows"]) => {
                let (mut limit, mut offset, mut active) = (100, 0, None);
                for (key, value) in request.url.query_pairs() {
                    match key.as_ref() {
                        "limit" => limit = value.parse().expect("numeric limit"),
                        "cursor" => offset = value.parse().expect("cursor from this server"),
                        "active" => active = Some(value == "true"),
                        other => {
                            state.unknown.push(format!("query `{other}` on {path}"));
                        }
                    }
                }
                if limit > PAGE_CAP {
                    return refuse("request/query/limit must be <= 250");
                }
                let matches: Vec<&Value> = state
                    .workflows
                    .iter()
                    .filter(|item| active.is_none_or(|want| item["active"] == want))
                    .filter(|item| !state.unlisted.iter().any(|id| item["id"] == *id))
                    .collect();
                let page: Vec<&Value> = matches.iter().skip(offset).take(limit).copied().collect();
                let next = offset + page.len();
                let cursor = (next < matches.len()).then(|| next.to_string());
                reply(200, json!({ "data": page, "nextCursor": cursor }))
            }
            ("POST", ["api", "v1", "workflows"]) => match writable_body(request, state.newer) {
                Err(message) => refuse(message),
                Ok(mut body) => {
                    state.created += 1;
                    body.insert("id".into(), format!("new-{}", state.created).into());
                    body.insert("active".into(), false.into());
                    body.insert("tags".into(), json!([]));
                    let workflow = Value::Object(body);
                    state.workflows.push(workflow.clone());
                    reply(200, workflow)
                }
            },
            ("GET", ["api", "v1", "workflows", id]) if state.unreadable.iter().any(|x| x == id) => {
                reply(500, json!({ "message": "read failed" }))
            }
            ("GET", ["api", "v1", "workflows", id]) => match state.position(id) {
                Some(at) => reply(200, state.workflows[at].clone()),
                None => missing(),
            },
            ("PUT", ["api", "v1", "workflows", id]) => {
                let Some(at) = state.position(id) else {
                    return missing();
                };
                match writable_body(request, state.newer) {
                    Err(message) => refuse(message),
                    Ok(mut body) => {
                        let stored = &mut state.workflows[at];
                        let mut settings =
                            stored["settings"].as_object().cloned().unwrap_or_default();
                        settings.extend(body["settings"].as_object().cloned().unwrap_or_default());
                        body.insert("settings".into(), settings.into());
                        for (key, value) in body {
                            stored[key] = value;
                        }
                        reply(200, stored.clone())
                    }
                }
            }
            ("DELETE", ["api", "v1", "workflows", id]) => match state.position(id) {
                Some(at) => reply(200, state.workflows.remove(at)),
                None => missing(),
            },
            (
                "POST",
                [
                    "api",
                    "v1",
                    "workflows",
                    id,
                    verb @ ("activate" | "deactivate"),
                ],
            ) => match state.position(id) {
                Some(at) => {
                    state.workflows[at]["active"] = (*verb == "activate").into();
                    reply(200, state.workflows[at].clone())
                }
                None => missing(),
            },
            _ => {
                state.unknown.push(format!("{method} {path}"));
                reply(501, json!({ "message": "not implemented by the fake" }))
            }
        }
    }
}

pub struct Instance {
    state: Arc<Mutex<State>>,
    server: MockServer,
}

impl Instance {
    pub async fn start() -> Self {
        let state = Arc::new(Mutex::new(State::default()));
        let server = MockServer::start().await;
        Mock::given(any())
            .respond_with(Api(state.clone()))
            .mount(&server)
            .await;
        Self { state, server }
    }

    pub fn seed(&self, workflow: Value) {
        self.state.lock().expect("state").workflows.push(workflow);
    }

    pub fn workflows(&self) -> Vec<Value> {
        self.state.lock().expect("state").workflows.clone()
    }

    pub fn get(&self, id: &str) -> Value {
        self.workflows()
            .into_iter()
            .find(|item| item["id"] == id)
            .unwrap_or_else(|| panic!("instance holds no workflow `{id}`"))
    }

    /// An edit made by someone else, directly on the instance.
    pub fn edit(&self, id: &str, change: impl FnOnce(&mut Value)) {
        let mut state = self.state.lock().expect("state");
        let at = state.position(id).expect("workflow to edit");
        change(&mut state.workflows[at]);
    }

    /// Behave like n8n 2.36, which knows more settings than 2.32.
    pub fn newer(self) -> Self {
        self.state.lock().expect("state").newer = true;
        self
    }

    /// A listing that stops short: the workflow exists but no page holds it.
    pub fn leave_out_of_listing(&self, id: &str) {
        self.state.lock().expect("state").unlisted.push(id.into());
    }

    /// Reading this one workflow fails on the server.
    pub fn fail_reads_of(&self, id: &str) {
        self.state.lock().expect("state").unreadable.push(id.into());
    }

    fn assert_only_known_routes(&self) {
        let unknown = self.state.lock().expect("state").unknown.clone();
        assert!(unknown.is_empty(), "the fake does not serve: {unknown:?}");
    }
}

/// A repo directory configured for one or more instances. The first is the
/// default.
pub struct Repo<'a> {
    dir: TempDir,
    instances: Vec<(&'static str, &'a Instance)>,
}

impl<'a> Repo<'a> {
    pub fn new(instances: &[(&'static str, &'a Instance)]) -> Self {
        let dir = tempfile::tempdir().expect("tempdir");
        let mut config = format!(
            "schema_version = 1\ndefault_instance = \"{}\"\nworkflow_dir = \"workflows\"\n",
            instances[0].0
        );
        for (alias, instance) in instances {
            config.push_str(&format!(
                "\n[instances.{alias}]\nbase_url = \"{}\"\napi_version = \"v1\"\n",
                instance.server.uri()
            ));
        }
        fs::write(dir.path().join("n8n.toml"), config).expect("write n8n.toml");
        fs::create_dir(dir.path().join("workflows")).expect("workflow dir");
        Self {
            dir,
            instances: instances.to_vec(),
        }
    }

    fn command(&self, args: &[&str]) -> Command {
        let mut command = Command::cargo_bin("n8nc").expect("n8nc binary");
        command
            .env_clear()
            .env("HOME", self.dir.path())
            .env(
                "DBUS_SESSION_BUS_ADDRESS",
                format!("unix:path={}", self.dir.path().join("no-bus").display()),
            )
            .arg("--repo-root")
            .arg(self.dir.path())
            .args(args);
        for (alias, _) in &self.instances {
            let alias = alias.to_uppercase();
            command.env(format!("N8NC_TOKEN_{alias}"), TOKEN);
            command.env(format!("N8NC_SESSION_COOKIE_{alias}"), "n8n-auth=test");
            command.env(format!("N8NC_BROWSER_ID_{alias}"), "test-browser");
        }
        command
    }

    /// The human-readable output of a command that has to succeed.
    pub fn text(&self, args: &[&str]) -> String {
        let mut command = self.command(args);
        // Piped output is JSON unless text is asked for.
        command.args(["--output", "text"]);
        let output = command.output().expect("run n8nc");
        let stderr = String::from_utf8_lossy(&output.stderr);
        assert!(output.status.success(), "{args:?} failed: {stderr}");
        String::from_utf8(output.stdout).expect("utf8") + &stderr
    }

    fn run(&self, args: &[&str]) -> (bool, Value) {
        let mut command = self.command(args);
        command.arg("--json");
        let output = command.output().expect("run n8nc");
        for (_, instance) in &self.instances {
            instance.assert_only_known_routes();
        }
        let success = output.status.success();
        let stream = if success {
            &output.stdout
        } else {
            &output.stderr
        };
        let envelope = serde_json::from_slice(stream).unwrap_or_else(|err| {
            panic!(
                "{args:?} did not print one JSON document ({err}): {}",
                String::from_utf8_lossy(stream)
            )
        });
        (success, envelope)
    }

    pub fn ok(&self, args: &[&str]) -> Value {
        let (success, envelope) = self.run(args);
        assert!(success, "{args:?} failed: {envelope}");
        envelope["data"].clone()
    }

    /// The error object of a command that has to fail.
    pub fn fails(&self, args: &[&str]) -> Value {
        let (success, envelope) = self.run(args);
        assert!(!success, "{args:?} succeeded: {envelope}");
        envelope["error"].clone()
    }

    pub fn path(&self, name: &str) -> PathBuf {
        self.dir.path().join(name)
    }

    /// Every tracked file and cache snapshot, with its bytes.
    pub fn snapshot(&self) -> std::collections::BTreeMap<PathBuf, Vec<u8>> {
        ["workflows", ".n8n/cache"]
            .iter()
            .filter_map(|dir| fs::read_dir(self.path(dir)).ok())
            .flatten()
            .map(|entry| {
                let path = entry.expect("entry").path();
                let bytes = fs::read(&path).expect("read file");
                (path, bytes)
            })
            .collect()
    }

    /// Names of the files in `workflows/`, sorted.
    pub fn tracked(&self) -> Vec<String> {
        let mut names: Vec<String> = fs::read_dir(self.path("workflows"))
            .expect("read workflows")
            .map(|entry| {
                entry
                    .expect("entry")
                    .file_name()
                    .into_string()
                    .expect("utf8")
            })
            .collect();
        names.sort();
        names
    }
}

pub fn json_file(path: &Path) -> Value {
    serde_json::from_str(&fs::read_to_string(path).expect("read file")).expect("parse file")
}
