mod common;

use common::{
    base_command, mark_as_pulled, parse_json, workflow_fixture, write_repo, write_repo_with_alias,
    write_tracked_workflow,
};

use std::{
    collections::BTreeSet,
    fs,
    path::{Path, PathBuf},
    sync::{
        Arc,
        atomic::{AtomicUsize, Ordering},
    },
};

#[cfg(unix)]
use std::os::unix::fs::PermissionsExt;

use assert_cmd::Command;
use base64::{Engine as _, engine::general_purpose::URL_SAFE_NO_PAD};
use serde_json::{Value, json};
use tempfile::tempdir;
use wiremock::{
    Match, Mock, MockServer, Request, Respond, ResponseTemplate,
    matchers::{body_json, header, method, path, query_param},
};

#[derive(Debug)]
struct MissingQueryParam(&'static str);

impl Match for MissingQueryParam {
    fn matches(&self, request: &Request) -> bool {
        !request
            .url
            .query_pairs()
            .any(|(key, _)| key.as_ref() == self.0)
    }
}

#[derive(Debug)]
struct WorkflowWebhookPayloadMatcher {
    path: &'static str,
    webhook_id: &'static str,
    type_version: f64,
}

impl Match for WorkflowWebhookPayloadMatcher {
    fn matches(&self, request: &Request) -> bool {
        let Ok(payload) = serde_json::from_slice::<Value>(&request.body) else {
            return false;
        };
        let Some(node) = payload
            .get("nodes")
            .and_then(Value::as_array)
            .and_then(|nodes| nodes.first())
        else {
            return false;
        };
        node.get("type").and_then(Value::as_str) == Some("n8n-nodes-base.webhook")
            && node.get("typeVersion").and_then(Value::as_f64) == Some(self.type_version)
            && node.get("webhookId").and_then(Value::as_str) == Some(self.webhook_id)
            && node
                .get("parameters")
                .and_then(Value::as_object)
                .and_then(|parameters| parameters.get("path"))
                .and_then(Value::as_str)
                == Some(self.path)
    }
}

#[derive(Debug)]
struct WorkflowSettingsMatcher;

impl Match for WorkflowSettingsMatcher {
    fn matches(&self, request: &Request) -> bool {
        let Ok(payload) = serde_json::from_slice::<Value>(&request.body) else {
            return false;
        };
        let settings = payload.get("settings").and_then(Value::as_object);
        settings
            .and_then(|settings| settings.get("executionOrder"))
            .and_then(Value::as_str)
            == Some("v1")
            && settings
                .and_then(|settings| settings.get("saveDataSuccessExecution"))
                .and_then(Value::as_str)
                == Some("all")
            && settings
                .and_then(|settings| settings.get("saveDataErrorExecution"))
                .and_then(Value::as_str)
                == Some("all")
            && settings
                .and_then(|settings| settings.get("saveManualExecutions"))
                .and_then(Value::as_bool)
                == Some(true)
            && settings
                .and_then(|settings| settings.get("saveExecutionProgress"))
                .and_then(Value::as_bool)
                == Some(true)
    }
}

#[derive(Debug)]
struct WorkflowUpdatePayloadMatcher {
    expected_name: &'static str,
    expected_path: &'static str,
}

impl Match for WorkflowUpdatePayloadMatcher {
    fn matches(&self, request: &Request) -> bool {
        let Ok(payload) = serde_json::from_slice::<Value>(&request.body) else {
            return false;
        };
        let Some(object) = payload.as_object() else {
            return false;
        };
        let keys = object.keys().cloned().collect::<BTreeSet<_>>();
        if keys
            != BTreeSet::from([
                "connections".to_string(),
                "name".to_string(),
                "nodes".to_string(),
                "settings".to_string(),
            ])
        {
            return false;
        }
        if payload.get("name").and_then(Value::as_str) != Some(self.expected_name) {
            return false;
        }
        payload
            .get("nodes")
            .and_then(Value::as_array)
            .and_then(|nodes| nodes.first())
            .and_then(|node| node.get("parameters"))
            .and_then(Value::as_object)
            .and_then(|parameters| parameters.get("path"))
            .and_then(Value::as_str)
            == Some(self.expected_path)
    }
}

#[derive(Debug)]
struct EchoJsonResponder;

impl Respond for EchoJsonResponder {
    fn respond(&self, request: &Request) -> ResponseTemplate {
        let body = serde_json::from_slice::<Value>(&request.body).unwrap_or_else(|_| json!({}));
        ResponseTemplate::new(200).set_body_json(body)
    }
}

#[derive(Debug)]
struct SequenceResponder {
    calls: Arc<AtomicUsize>,
}

impl Respond for SequenceResponder {
    fn respond(&self, _request: &Request) -> ResponseTemplate {
        let call = self.calls.fetch_add(1, Ordering::SeqCst);
        let body = if call == 0 {
            json!({
                "data": [
                    {
                        "id": "100",
                        "workflowId": "wf-1",
                        "status": "success",
                        "mode": "trigger",
                        "startedAt": "2026-03-26T12:00:00.000Z",
                        "stoppedAt": "2026-03-26T12:00:00.100Z"
                    }
                ]
            })
        } else {
            json!({
                "data": [
                    {
                        "id": "101",
                        "workflowId": "wf-1",
                        "status": "success",
                        "mode": "trigger",
                        "startedAt": "2026-03-26T12:00:01.000Z",
                        "stoppedAt": "2026-03-26T12:00:01.150Z"
                    },
                    {
                        "id": "100",
                        "workflowId": "wf-1",
                        "status": "success",
                        "mode": "trigger",
                        "startedAt": "2026-03-26T12:00:00.000Z",
                        "stoppedAt": "2026-03-26T12:00:00.100Z"
                    }
                ]
            })
        };
        ResponseTemplate::new(200).set_body_json(body)
    }
}

#[derive(Debug)]
struct JsonSequenceResponder {
    calls: Arc<AtomicUsize>,
    responses: Vec<Value>,
}

impl Respond for JsonSequenceResponder {
    fn respond(&self, _request: &Request) -> ResponseTemplate {
        let call = self.calls.fetch_add(1, Ordering::SeqCst);
        let index = call.min(self.responses.len().saturating_sub(1));
        ResponseTemplate::new(200).set_body_json(self.responses[index].clone())
    }
}

#[tokio::test]
async fn ls_json_honors_limit_across_pages() {
    let server = MockServer::start().await;
    let repo = tempdir().expect("tempdir");
    write_repo(repo.path(), &server.uri());

    Mock::given(method("GET"))
        .and(path("/api/v1/workflows"))
        .and(header("x-n8n-api-key", "test-token"))
        .and(query_param("limit", "3"))
        .and(MissingQueryParam("cursor"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "data": [
                {"id": "wf-1", "name": "Alpha"},
                {"id": "wf-2", "name": "Beta"}
            ],
            "nextCursor": "next-1"
        })))
        .mount(&server)
        .await;

    Mock::given(method("GET"))
        .and(path("/api/v1/workflows"))
        .and(header("x-n8n-api-key", "test-token"))
        .and(query_param("limit", "3"))
        .and(query_param("cursor", "next-1"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "data": [
                {"id": "wf-3", "name": "Gamma"},
                {"id": "wf-4", "name": "Delta"}
            ]
        })))
        .mount(&server)
        .await;

    let output = base_command(repo.path())
        .arg("ls")
        .arg("--instance")
        .arg("mock")
        .arg("--limit")
        .arg("3")
        .output()
        .expect("run ls");

    assert!(output.status.success());
    let envelope = parse_json(&output.stdout);
    assert_eq!(envelope["ok"], true);
    assert_eq!(envelope["command"], "ls");
    assert_eq!(envelope["data"]["total"], 3);
    assert_eq!(envelope["data"]["items"].as_array().map(Vec::len), Some(3));
    assert_eq!(envelope["data"]["items"][2]["id"], "wf-3");
}

#[tokio::test]
async fn runs_ls_json_resolves_workflow_name() {
    let server = MockServer::start().await;
    let repo = tempdir().expect("tempdir");
    write_repo(repo.path(), &server.uri());

    Mock::given(method("GET"))
        .and(path("/api/v1/executions"))
        .and(header("x-n8n-api-key", "test-token"))
        .and(query_param("limit", "2"))
        .and(query_param("workflowId", "wf-1"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "data": [
                {
                    "id": "101",
                    "workflowId": "wf-1",
                    "status": "success",
                    "mode": "trigger",
                    "startedAt": "2026-03-26T12:00:00.000Z",
                    "stoppedAt": "2026-03-26T12:00:00.250Z"
                },
                {
                    "id": "100",
                    "workflowId": "wf-1",
                    "status": "error",
                    "mode": "manual",
                    "startedAt": "2026-03-26T11:59:00.000Z",
                    "stoppedAt": "2026-03-26T11:59:01.000Z"
                }
            ]
        })))
        .mount(&server)
        .await;

    Mock::given(method("GET"))
        .and(path("/api/v1/workflows/wf-1"))
        .and(header("x-n8n-api-key", "test-token"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "data": {
                "id": "wf-1",
                "name": "Alpha Workflow"
            }
        })))
        .mount(&server)
        .await;

    let output = base_command(repo.path())
        .arg("runs")
        .arg("ls")
        .arg("--instance")
        .arg("mock")
        .arg("--workflow")
        .arg("wf-1")
        .arg("--limit")
        .arg("2")
        .output()
        .expect("run runs ls");

    assert!(output.status.success());
    let envelope = parse_json(&output.stdout);
    assert_eq!(envelope["ok"], true);
    assert_eq!(envelope["command"], "runs");
    assert_eq!(envelope["data"]["total"], 2);
    assert_eq!(
        envelope["data"]["items"][0]["workflow_name"],
        "Alpha Workflow"
    );
    assert_eq!(envelope["data"]["items"][0]["duration_ms"], 250);
}

#[tokio::test]
async fn runs_ls_json_since_filters_across_pages() {
    let server = MockServer::start().await;
    let repo = tempdir().expect("tempdir");
    write_repo(repo.path(), &server.uri());

    Mock::given(method("GET"))
        .and(path("/api/v1/executions"))
        .and(header("x-n8n-api-key", "test-token"))
        .and(query_param("limit", "3"))
        .and(MissingQueryParam("cursor"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "data": [
                {
                    "id": "102",
                    "status": "success",
                    "mode": "trigger",
                    "startedAt": "2026-03-26T12:02:00.000Z"
                },
                {
                    "id": "101",
                    "status": "success",
                    "mode": "trigger",
                    "startedAt": "2026-03-26T12:01:00.000Z"
                }
            ],
            "nextCursor": "next-1"
        })))
        .mount(&server)
        .await;

    Mock::given(method("GET"))
        .and(path("/api/v1/executions"))
        .and(header("x-n8n-api-key", "test-token"))
        .and(query_param("limit", "3"))
        .and(query_param("cursor", "next-1"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "data": [
                {
                    "id": "100",
                    "status": "success",
                    "mode": "trigger",
                    "waitTill": "2026-03-26T12:00:30.000Z"
                },
                {
                    "id": "099",
                    "status": "success",
                    "mode": "trigger",
                    "startedAt": "2026-03-26T11:59:00.000Z"
                }
            ]
        })))
        .mount(&server)
        .await;

    let output = base_command(repo.path())
        .arg("runs")
        .arg("ls")
        .arg("--instance")
        .arg("mock")
        .arg("--limit")
        .arg("3")
        .arg("--since")
        .arg("2026-03-26T12:00:00Z")
        .output()
        .expect("run runs ls since");

    assert!(output.status.success());
    let envelope = parse_json(&output.stdout);
    assert_eq!(envelope["ok"], true);
    assert_eq!(envelope["data"]["total"], 3);
    assert_eq!(envelope["data"]["items"][0]["id"], "102");
    assert_eq!(envelope["data"]["items"][1]["id"], "101");
    assert_eq!(envelope["data"]["items"][2]["id"], "100");
}

#[tokio::test]
async fn doctor_json_reports_success() {
    let server = MockServer::start().await;
    let repo = tempdir().expect("tempdir");
    write_repo(repo.path(), &server.uri());

    Mock::given(method("GET"))
        .and(path("/api/v1/workflows"))
        .and(header("x-n8n-api-key", "test-token"))
        .and(query_param("limit", "1"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "data": [
                {"id": "wf-1", "name": "Alpha Workflow"}
            ]
        })))
        .mount(&server)
        .await;

    let output = base_command(repo.path())
        .arg("doctor")
        .arg("--instance")
        .arg("mock")
        .output()
        .expect("run doctor");

    assert!(output.status.success());
    let envelope = parse_json(&output.stdout);
    assert_eq!(envelope["ok"], true);
    assert_eq!(envelope["command"], "doctor");
    assert_eq!(envelope["data"]["selected_instance"], "mock");
    assert_eq!(envelope["data"]["summary"]["fail"], 0);

    let checks = envelope["data"]["checks"].as_array().expect("check list");
    assert!(
        checks
            .iter()
            .any(|check| check["name"] == "token" && check["status"] == "ok")
    );
    assert!(
        checks
            .iter()
            .any(|check| check["name"] == "api" && check["status"] == "ok")
    );
}

#[tokio::test]
async fn doctor_json_fails_for_missing_execute_backend_program() {
    let repo = tempdir().expect("tempdir");
    write_repo_with_execute_command(
        repo.path(),
        "https://example.test",
        "mock",
        Path::new("scripts/missing-execute-backend.sh"),
        &[],
        false,
    );

    let output = base_command(repo.path())
        .arg("doctor")
        .arg("--skip-network")
        .output()
        .expect("run doctor with missing execute backend");

    assert_eq!(output.status.code(), Some(13));
    let envelope = parse_json(&output.stdout);
    assert_eq!(envelope["ok"], true);
    assert_eq!(envelope["command"], "doctor");
    assert!(
        envelope["data"]["checks"]
            .as_array()
            .expect("doctor checks")
            .iter()
            .any(|check| { check["name"] == "workflow_execute" && check["status"] == "fail" })
    );
}

#[tokio::test]
async fn auth_list_json_reports_session_sources_from_env() {
    let repo = tempdir().expect("tempdir");
    write_repo(repo.path(), "https://example.test");

    let output = base_command(repo.path())
        .env("N8NC_SESSION_COOKIE_MOCK", "n8n-auth=session-cookie")
        .env("N8NC_BROWSER_ID_MOCK", "browser-123")
        .arg("auth")
        .arg("list")
        .output()
        .expect("run auth list");

    assert!(output.status.success());
    let envelope = parse_json(&output.stdout);
    assert_eq!(envelope["ok"], true);
    assert_eq!(envelope["command"], "auth");
    assert_eq!(envelope["data"]["instances"][0]["alias"], "mock");
    assert_eq!(envelope["data"]["instances"][0]["token_source"], "env");
    assert_eq!(
        envelope["data"]["instances"][0]["session_cookie_source"],
        "env"
    );
    assert_eq!(envelope["data"]["instances"][0]["browser_id_source"], "env");
    assert_eq!(envelope["data"]["instances"][0]["session_ready"], true);
}

#[tokio::test]
async fn auth_session_test_json_checks_internal_rest_inventory() {
    let server = MockServer::start().await;
    let repo = tempdir().expect("tempdir");
    write_repo(repo.path(), &server.uri());
    let session_cookie = "n8n-auth=session-cookie";

    Mock::given(method("GET"))
        .and(path("/rest/credentials"))
        .and(header("cookie", session_cookie))
        .and(header("browser-id", "browser-123"))
        .and(query_param("includeData", "false"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "data": [
                {"id": "cred-1", "name": "Primary Basic Auth", "type": "httpBasicAuth"}
            ]
        })))
        .mount(&server)
        .await;

    let output = base_command(repo.path())
        .env("N8NC_SESSION_COOKIE_MOCK", session_cookie)
        .env("N8NC_BROWSER_ID_MOCK", "browser-123")
        .arg("auth")
        .arg("session")
        .arg("test")
        .arg("mock")
        .output()
        .expect("run auth session test");

    assert!(output.status.success());
    let envelope = parse_json(&output.stdout);
    assert_eq!(envelope["ok"], true);
    assert_eq!(envelope["command"], "auth");
    assert_eq!(envelope["data"]["alias"], "mock");
    assert_eq!(envelope["data"]["session_cookie_source"], "env");
    assert_eq!(envelope["data"]["browser_id_source"], "env");
    assert_eq!(envelope["data"]["reachable"], true);
    assert_eq!(envelope["data"]["sample_count"], 1);
}

#[tokio::test]
async fn validate_json_reports_sensitive_warnings_without_failing() {
    let server = MockServer::start().await;
    let repo = tempdir().expect("tempdir");
    write_repo(repo.path(), &server.uri());
    fs::write(
        repo.path()
            .join("workflows")
            .join("sensitive.workflow.json"),
        serde_json::to_string_pretty(&workflow_with_sensitive_literal())
            .expect("serialize workflow"),
    )
    .expect("write workflow");

    let output = base_command(repo.path())
        .arg("validate")
        .output()
        .expect("run validate");

    assert!(output.status.success());
    let envelope = parse_json(&output.stdout);
    assert_eq!(envelope["ok"], true);
    assert_eq!(envelope["command"], "validate");
    assert_eq!(envelope["data"]["error_count"], 0);
    assert_eq!(envelope["data"]["warning_count"], 1);
    assert_eq!(envelope["data"]["diagnostics"][0]["severity"], "warning");
}

#[tokio::test]
async fn runs_get_json_details_returns_execution_payload() {
    let server = MockServer::start().await;
    let repo = tempdir().expect("tempdir");
    write_repo(repo.path(), &server.uri());

    Mock::given(method("GET"))
        .and(path("/api/v1/executions/42"))
        .and(header("x-n8n-api-key", "test-token"))
        .and(query_param("includeData", "true"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "id": "42",
            "workflowId": "wf-1",
            "status": "success",
            "data": {
                "resultData": {
                    "runData": {
                        "Node A": []
                    }
                }
            },
            "workflowData": {
                "id": "wf-1",
                "name": "Alpha Workflow"
            }
        })))
        .mount(&server)
        .await;

    let output = base_command(repo.path())
        .arg("runs")
        .arg("get")
        .arg("--instance")
        .arg("mock")
        .arg("42")
        .arg("--details")
        .output()
        .expect("run runs get");

    assert!(output.status.success());
    let envelope = parse_json(&output.stdout);
    assert_eq!(envelope["ok"], true);
    assert_eq!(envelope["data"]["execution"]["id"], "42");
    assert_eq!(
        envelope["data"]["execution"]["workflowData"]["name"],
        "Alpha Workflow"
    );
    assert_eq!(envelope["data"]["run_data"]["Node A"], json!([]));
    assert_eq!(envelope["data"]["node_executions"], json!([]));
    // `run_data` is canonical; `execution.data` no longer duplicates it.
    assert!(
        envelope["data"]["execution"]["data"].is_null(),
        "execution.data should be stripped in favour of run_data"
    );
}

#[tokio::test]
async fn runs_get_json_details_exposes_node_execution_summary() {
    let server = MockServer::start().await;
    let repo = tempdir().expect("tempdir");
    write_repo(repo.path(), &server.uri());

    Mock::given(method("GET"))
        .and(path("/api/v1/executions/43"))
        .and(header("x-n8n-api-key", "test-token"))
        .and(query_param("includeData", "true"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "id": "43",
            "workflowId": "wf-1",
            "status": "success",
            "data": {
                "resultData": {
                    "runData": {
                        "Node A": [{
                            "executionStatus": "success",
                            "executionTime": 42,
                            "data": {
                                "main": [[{"json": {"ok": true}}, {"json": {"ok": true}}]]
                            }
                        }],
                        "Node B": [{
                            "status": "error",
                            "executionTime": 7,
                            "data": {
                                "main": [[{"json": {"ok": false}}]]
                            }
                        }]
                    }
                }
            }
        })))
        .mount(&server)
        .await;

    let output = base_command(repo.path())
        .arg("runs")
        .arg("get")
        .arg("--instance")
        .arg("mock")
        .arg("43")
        .arg("--details")
        .output()
        .expect("run runs get");

    assert!(output.status.success());
    let envelope = parse_json(&output.stdout);
    assert_eq!(
        envelope["data"]["node_executions"],
        json!([
            {
                "name": "Node A",
                "status": "success",
                "execution_time_ms": 42,
                "output_items": 2
            },
            {
                "name": "Node B",
                "status": "error",
                "execution_time_ms": 7,
                "output_items": 1
            }
        ])
    );
}

#[tokio::test]
async fn runs_get_json_not_found_emits_error_envelope() {
    let server = MockServer::start().await;
    let repo = tempdir().expect("tempdir");
    write_repo(repo.path(), &server.uri());

    Mock::given(method("GET"))
        .and(path("/api/v1/executions/missing"))
        .and(header("x-n8n-api-key", "test-token"))
        .respond_with(ResponseTemplate::new(404))
        .mount(&server)
        .await;

    let output = base_command(repo.path())
        .arg("runs")
        .arg("get")
        .arg("--instance")
        .arg("mock")
        .arg("missing")
        .output()
        .expect("run missing runs get");

    assert_eq!(output.status.code(), Some(11));
    let envelope = parse_json(&output.stderr);
    assert_eq!(envelope["error"]["kind"], "not_found");
    assert!(
        envelope["error"]["message"]
            .as_str()
            .unwrap_or_default()
            .contains("Execution `missing` was not found.")
    );
}

#[tokio::test]
async fn runs_watch_json_emits_snapshot_for_single_iteration() {
    let server = MockServer::start().await;
    let repo = tempdir().expect("tempdir");
    write_repo(repo.path(), &server.uri());

    Mock::given(method("GET"))
        .and(path("/api/v1/executions"))
        .and(header("x-n8n-api-key", "test-token"))
        .and(query_param("limit", "2"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "data": [
                {
                    "id": "101",
                    "workflowId": "wf-1",
                    "status": "success",
                    "mode": "trigger",
                    "startedAt": "2026-03-26T12:00:00.000Z",
                    "stoppedAt": "2026-03-26T12:00:00.250Z"
                }
            ]
        })))
        .mount(&server)
        .await;

    Mock::given(method("GET"))
        .and(path("/api/v1/workflows/wf-1"))
        .and(header("x-n8n-api-key", "test-token"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "data": {
                "id": "wf-1",
                "name": "Alpha Workflow"
            }
        })))
        .mount(&server)
        .await;

    let output = base_command(repo.path())
        .arg("runs")
        .arg("watch")
        .arg("--instance")
        .arg("mock")
        .arg("--limit")
        .arg("2")
        .arg("--iterations")
        .arg("1")
        .output()
        .expect("run runs watch");

    assert!(output.status.success());
    let events = parse_json_lines(&output.stdout);
    assert_eq!(events.len(), 1);
    assert_eq!(events[0]["ok"], true);
    assert_eq!(events[0]["command"], "runs");
    assert_eq!(events[0]["data"]["event"], "snapshot");
    assert_eq!(events[0]["data"]["new_count"], 1);
    assert_eq!(
        events[0]["data"]["executions"][0]["workflow_name"],
        "Alpha Workflow"
    );
}

#[tokio::test]
async fn runs_watch_json_since_filters_snapshot() {
    let server = MockServer::start().await;
    let repo = tempdir().expect("tempdir");
    write_repo(repo.path(), &server.uri());

    Mock::given(method("GET"))
        .and(path("/api/v1/executions"))
        .and(header("x-n8n-api-key", "test-token"))
        .and(query_param("limit", "2"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "data": [
                {
                    "id": "101",
                    "status": "success",
                    "mode": "trigger",
                    "startedAt": "2026-03-26T12:00:00.000Z"
                },
                {
                    "id": "100",
                    "status": "success",
                    "mode": "trigger",
                    "startedAt": "2026-03-26T11:59:59.000Z"
                }
            ]
        })))
        .mount(&server)
        .await;

    let output = base_command(repo.path())
        .arg("runs")
        .arg("watch")
        .arg("--instance")
        .arg("mock")
        .arg("--limit")
        .arg("2")
        .arg("--since")
        .arg("2026-03-26T12:00:00Z")
        .arg("--iterations")
        .arg("1")
        .output()
        .expect("run runs watch since");

    assert!(output.status.success());
    let events = parse_json_lines(&output.stdout);
    assert_eq!(events.len(), 1);
    assert_eq!(events[0]["data"]["event"], "snapshot");
    assert_eq!(events[0]["data"]["count"], 1);
    assert_eq!(events[0]["data"]["new_count"], 1);
    assert_eq!(events[0]["data"]["executions"][0]["id"], "101");
}

#[tokio::test]
async fn runs_watch_json_emits_update_for_new_execution() {
    let server = MockServer::start().await;
    let repo = tempdir().expect("tempdir");
    write_repo(repo.path(), &server.uri());

    Mock::given(method("GET"))
        .and(path("/api/v1/executions"))
        .and(header("x-n8n-api-key", "test-token"))
        .and(query_param("limit", "2"))
        .respond_with(SequenceResponder {
            calls: Arc::new(AtomicUsize::new(0)),
        })
        .mount(&server)
        .await;

    Mock::given(method("GET"))
        .and(path("/api/v1/workflows/wf-1"))
        .and(header("x-n8n-api-key", "test-token"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "data": {
                "id": "wf-1",
                "name": "Alpha Workflow"
            }
        })))
        .mount(&server)
        .await;

    let output = base_command(repo.path())
        .arg("runs")
        .arg("watch")
        .arg("--instance")
        .arg("mock")
        .arg("--limit")
        .arg("2")
        .arg("--interval")
        .arg("1")
        .arg("--iterations")
        .arg("2")
        .output()
        .expect("run runs watch update");

    assert!(output.status.success());
    let events = parse_json_lines(&output.stdout);
    assert_eq!(events.len(), 2);
    assert_eq!(events[0]["data"]["event"], "snapshot");
    assert_eq!(events[0]["data"]["new_count"], 1);
    assert_eq!(events[1]["data"]["event"], "update");
    assert_eq!(events[1]["data"]["new_count"], 1);
    assert_eq!(events[1]["data"]["new_executions"][0]["id"], "101");
}

#[tokio::test]
async fn status_refresh_json_degrades_when_remote_lookup_fails() {
    let setup_server = MockServer::start().await;
    let error_server = MockServer::start().await;
    let repo = tempdir().expect("tempdir");
    write_repo(repo.path(), &setup_server.uri());

    Mock::given(method("GET"))
        .and(path("/api/v1/workflows/wf-1"))
        .and(header("x-n8n-api-key", "test-token"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "data": workflow_fixture("wf-1", "Alpha Workflow", false)
        })))
        .mount(&setup_server)
        .await;

    let pull_output = base_command(repo.path())
        .arg("pull")
        .arg("--instance")
        .arg("mock")
        .arg("wf-1")
        .output()
        .expect("pull workflow for refresh status test");
    assert!(pull_output.status.success());

    fs::write(
        repo.path()
            .join("workflows")
            .join("untracked--wf-local.workflow.json"),
        serde_json::to_string_pretty(&workflow_fixture("wf-local", "Local Only", false))
            .expect("serialize untracked workflow"),
    )
    .expect("write untracked workflow");

    write_repo(repo.path(), &error_server.uri());
    Mock::given(method("GET"))
        .and(path("/api/v1/workflows/wf-1"))
        .and(header("x-n8n-api-key", "test-token"))
        .respond_with(
            ResponseTemplate::new(500).set_body_json(json!({"message": "backend unavailable"})),
        )
        .mount(&error_server)
        .await;

    let output = base_command(repo.path())
        .arg("status")
        .arg("--refresh")
        .output()
        .expect("run status refresh");

    assert!(output.status.success());
    let envelope = parse_json(&output.stdout);
    assert_eq!(envelope["ok"], true);
    assert_eq!(envelope["command"], "status");
    assert_eq!(envelope["data"]["summary"]["clean"], 1);
    assert_eq!(envelope["data"]["summary"]["untracked"], 1);
    assert_eq!(envelope["data"]["sync_summary"]["unavailable"], 1);

    let workflows = envelope["data"]["workflows"]
        .as_array()
        .expect("workflow list");
    let tracked = workflows
        .iter()
        .find(|row| row["workflow_id"] == "wf-1")
        .expect("tracked workflow row");
    assert_eq!(tracked["state"], "clean");
    assert!(tracked.get("sync_state").is_none());
    assert!(
        tracked["remote_detail"]
            .as_str()
            .unwrap_or_default()
            .contains("backend unavailable")
    );

    let untracked = workflows
        .iter()
        .find(|row| row["workflow_id"] == "wf-local")
        .expect("untracked workflow row");
    assert_eq!(untracked["state"], "untracked");
    assert!(untracked.get("remote_detail").is_none());
}

#[tokio::test]
async fn diff_refresh_json_preserves_local_diff_when_remote_lookup_fails() {
    let setup_server = MockServer::start().await;
    let error_server = MockServer::start().await;
    let repo = tempdir().expect("tempdir");
    write_repo(repo.path(), &setup_server.uri());

    Mock::given(method("GET"))
        .and(path("/api/v1/workflows/wf-1"))
        .and(header("x-n8n-api-key", "test-token"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "data": workflow_fixture("wf-1", "Alpha Workflow", false)
        })))
        .mount(&setup_server)
        .await;

    let pull_output = base_command(repo.path())
        .arg("pull")
        .arg("--instance")
        .arg("mock")
        .arg("wf-1")
        .output()
        .expect("pull workflow for refresh diff test");
    assert!(pull_output.status.success());
    let pull_envelope = parse_json(&pull_output.stdout);
    let workflow_path = pull_envelope["data"]["workflow_path"]
        .as_str()
        .expect("workflow path");

    fs::write(
        workflow_path,
        serde_json::to_string_pretty(&workflow_fixture("wf-1", "Alpha Workflow", true))
            .expect("serialize modified workflow"),
    )
    .expect("write modified workflow");

    write_repo(repo.path(), &error_server.uri());
    Mock::given(method("GET"))
        .and(path("/api/v1/workflows/wf-1"))
        .and(header("x-n8n-api-key", "test-token"))
        .respond_with(
            ResponseTemplate::new(500).set_body_json(json!({"message": "backend unavailable"})),
        )
        .mount(&error_server)
        .await;

    let output = base_command(repo.path())
        .arg("diff")
        .arg("--refresh")
        .arg(workflow_path)
        .output()
        .expect("run diff refresh");

    assert!(output.status.success());
    let envelope = parse_json(&output.stdout);
    assert_eq!(envelope["ok"], true);
    assert_eq!(envelope["command"], "diff");
    assert_eq!(envelope["data"]["status"]["state"], "modified");
    assert_eq!(envelope["data"]["remote_comparison_available"], false);
    assert_eq!(envelope["data"]["base_snapshot_available"], true);
    assert!(
        envelope["data"]["patch"]
            .as_str()
            .unwrap_or_default()
            .contains("--- base")
    );
    assert!(
        envelope["data"]["status"]["remote_detail"]
            .as_str()
            .unwrap_or_default()
            .contains("backend unavailable")
    );
    assert!(envelope["data"].get("remote_patch").is_none());
}

#[tokio::test]
async fn runs_ls_json_rejects_invalid_last_window() {
    let server = MockServer::start().await;
    let repo = tempdir().expect("tempdir");
    write_repo(repo.path(), &server.uri());

    let output = base_command(repo.path())
        .arg("runs")
        .arg("ls")
        .arg("--instance")
        .arg("mock")
        .arg("--last")
        .arg("10x")
        .output()
        .expect("run runs ls invalid last");

    assert_eq!(output.status.code(), Some(2));
    let envelope = parse_json(&output.stderr);
    assert_eq!(envelope["error"]["kind"], "usage");
    assert!(
        envelope["error"]["message"]
            .as_str()
            .unwrap_or_default()
            .contains("`--last` must use one of these units")
    );
}

#[tokio::test]
async fn doctor_json_reports_failure_with_attached_data() {
    let server = MockServer::start().await;
    let repo = tempdir().expect("tempdir");
    let alias = "doctor-missing-token-alias-7f5a1c";
    write_repo_with_alias(repo.path(), &server.uri(), alias);

    let output = base_command(repo.path())
        .arg("doctor")
        .arg("--instance")
        .arg(alias)
        .env_remove("N8NC_TOKEN_DOCTOR_MISSING_TOKEN_ALIAS_7F5A1C")
        .output()
        .expect("run doctor failure");

    assert_eq!(output.status.code(), Some(13));
    let envelope = parse_json(&output.stdout);
    assert_eq!(envelope["ok"], true);
    assert_eq!(envelope["command"], "doctor");
    assert_eq!(envelope["data"]["selected_instance"], alias);
    assert_eq!(envelope["data"]["summary"]["fail"], 1);
    assert_eq!(envelope["data"]["summary"]["skip"], 2);

    let error_envelope = parse_json(&output.stderr);
    assert_eq!(error_envelope["error"]["kind"], "doctor.failed");

    let checks = envelope["data"]["checks"].as_array().expect("check list");
    let token_check = checks
        .iter()
        .find(|check| check["name"] == "token")
        .expect("token check");
    assert_eq!(token_check["status"], "fail");
    let detail = token_check["detail"].as_str().unwrap_or_default();
    // Test runs on Linux have no reachable keyring (see base_command), so the
    // token cannot be looked up rather than being absent.
    if cfg!(target_os = "linux") {
        assert!(detail.contains("Failed to read token"), "detail: {detail}");
        let suggestion = token_check["suggestion"].as_str().unwrap_or_default();
        assert!(
            suggestion.contains("N8NC_TOKEN_DOCTOR_MISSING_TOKEN_ALIAS_7F5A1C"),
            "suggestion: {suggestion}"
        );
    } else {
        assert!(detail.contains("No token configured"), "detail: {detail}");
    }
    let api_check = checks
        .iter()
        .find(|check| check["name"] == "api")
        .expect("api check");
    assert_eq!(api_check["status"], "skip");
}

#[tokio::test]
async fn doctor_json_fails_for_sensitive_workflow_literals() {
    let server = MockServer::start().await;
    let repo = tempdir().expect("tempdir");
    write_repo(repo.path(), &server.uri());
    fs::write(
        repo.path()
            .join("workflows")
            .join("sensitive.workflow.json"),
        serde_json::to_string_pretty(&workflow_with_sensitive_literal())
            .expect("serialize workflow"),
    )
    .expect("write workflow");

    Mock::given(method("GET"))
        .and(path("/api/v1/workflows"))
        .and(header("x-n8n-api-key", "test-token"))
        .and(query_param("limit", "1"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "data": [
                {"id": "wf-1", "name": "Alpha Workflow"}
            ]
        })))
        .mount(&server)
        .await;

    let output = base_command(repo.path())
        .arg("doctor")
        .arg("--instance")
        .arg("mock")
        .output()
        .expect("run doctor sensitive");

    assert_eq!(output.status.code(), Some(13));
    let envelope = parse_json(&output.stdout);
    assert_eq!(envelope["ok"], true);
    let error_envelope = parse_json(&output.stderr);
    assert_eq!(error_envelope["error"]["kind"], "doctor.failed");
    let checks = envelope["data"]["checks"].as_array().expect("check list");
    let sensitive_check = checks
        .iter()
        .find(|check| check["name"] == "sensitive_data")
        .expect("sensitive data check");
    assert_eq!(sensitive_check["status"], "fail");
    assert!(
        sensitive_check["detail"]
            .as_str()
            .unwrap_or_default()
            .contains("potential sensitive-data warning")
    );
}

#[tokio::test]
async fn workflow_new_json_creates_local_draft_file() {
    let server = MockServer::start().await;
    let repo = tempdir().expect("tempdir");
    write_repo(repo.path(), &server.uri());

    let output = base_command(repo.path())
        .arg("workflow")
        .arg("new")
        .arg("Order Alert")
        .arg("--id")
        .arg("wf-draft")
        .output()
        .expect("run workflow new");

    assert!(output.status.success());
    let envelope = parse_json(&output.stdout);
    assert_eq!(envelope["ok"], true);
    assert_eq!(envelope["command"], "workflow");
    assert_eq!(envelope["data"]["changed"], true);
    let workflow_path = envelope["data"]["workflow_path"]
        .as_str()
        .expect("workflow path");
    let workflow = read_json_file(Path::new(workflow_path));
    assert_eq!(workflow["id"], "wf-draft");
    assert_eq!(workflow["name"], "Order Alert");
    assert_eq!(workflow["settings"]["executionOrder"], "v1");
    assert_eq!(workflow["settings"]["saveDataSuccessExecution"], "all");
    assert_eq!(workflow["settings"]["saveDataErrorExecution"], "all");
    assert_eq!(workflow["settings"]["saveManualExecutions"], true);
    assert_eq!(workflow["settings"]["saveExecutionProgress"], true);
    assert_eq!(workflow["nodes"], json!([]));
}

#[tokio::test]
async fn workflow_create_json_promotes_draft_to_tracked_workflow() {
    let server = MockServer::start().await;
    let repo = tempdir().expect("tempdir");
    write_repo(repo.path(), &server.uri());
    let draft_path = repo
        .path()
        .join("workflows")
        .join("order-alert--wf-draft.workflow.json");
    fs::write(
        &draft_path,
        serde_json::to_string_pretty(&workflow_fixture("wf-draft", "Order Alert", false))
            .expect("serialize draft"),
    )
    .expect("write draft");

    Mock::given(method("POST"))
        .and(path("/api/v1/workflows"))
        .and(header("x-n8n-api-key", "test-token"))
        .and(WorkflowSettingsMatcher)
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "data": {
                "id": "wf-remote",
                "name": "Order Alert",
                "nodes": [],
                "connections": {},
                "settings": {},
                "active": false
            }
        })))
        .expect(1)
        .mount(&server)
        .await;

    Mock::given(method("GET"))
        .and(path("/api/v1/workflows/wf-remote"))
        .and(header("x-n8n-api-key", "test-token"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "data": {
                "id": "wf-remote",
                "name": "Order Alert",
                "nodes": [],
                "connections": {},
                "settings": {},
                "active": false,
                "tags": []
            }
        })))
        .expect(1)
        .mount(&server)
        .await;

    let output = base_command(repo.path())
        .arg("workflow")
        .arg("create")
        .arg("--instance")
        .arg("mock")
        .arg("workflows/order-alert--wf-draft.workflow.json")
        .output()
        .expect("run workflow create");

    assert!(output.status.success());
    let envelope = parse_json(&output.stdout);
    assert_eq!(envelope["ok"], true);
    assert_eq!(envelope["command"], "workflow");
    assert_eq!(envelope["data"]["workflow_id"], "wf-remote");
    assert_eq!(envelope["data"]["source_removed"], true);

    let workflow_path = envelope["data"]["workflow_path"]
        .as_str()
        .expect("workflow path");
    let meta_path = envelope["data"]["meta_path"].as_str().expect("meta path");
    assert!(!draft_path.exists());
    assert!(Path::new(workflow_path).exists());
    assert!(Path::new(meta_path).exists());

    let meta = read_json_file(Path::new(meta_path));
    assert_eq!(meta["workflow_id"], "wf-remote");
    assert_eq!(meta["instance"], "mock");

    let workflow = read_json_file(Path::new(workflow_path));
    assert_eq!(workflow["tags"], json!([]));
}

#[tokio::test]
async fn workflow_create_activate_json_fetches_active_remote_workflow() {
    let server = MockServer::start().await;
    let repo = tempdir().expect("tempdir");
    write_repo(repo.path(), &server.uri());
    fs::write(
        repo.path()
            .join("workflows")
            .join("activate-me--wf-draft.workflow.json"),
        serde_json::to_string_pretty(&workflow_fixture("wf-draft", "Activate Me", false))
            .expect("serialize draft"),
    )
    .expect("write draft");

    Mock::given(method("POST"))
        .and(path("/api/v1/workflows"))
        .and(header("x-n8n-api-key", "test-token"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "data": {
                "id": "wf-created",
                "name": "Activate Me",
                "nodes": [],
                "connections": {},
                "settings": {}
            }
        })))
        .mount(&server)
        .await;

    Mock::given(method("POST"))
        .and(path("/api/v1/workflows/wf-created/activate"))
        .and(header("x-n8n-api-key", "test-token"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({})))
        .mount(&server)
        .await;

    Mock::given(method("GET"))
        .and(path("/api/v1/workflows/wf-created"))
        .and(header("x-n8n-api-key", "test-token"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "data": {
                "id": "wf-created",
                "name": "Activate Me",
                "active": true,
                "nodes": [],
                "connections": {},
                "settings": {}
            }
        })))
        .mount(&server)
        .await;

    let output = base_command(repo.path())
        .arg("workflow")
        .arg("create")
        .arg("--instance")
        .arg("mock")
        .arg("--activate")
        .arg("workflows/activate-me--wf-draft.workflow.json")
        .output()
        .expect("run workflow create activate");

    assert!(output.status.success());
    let envelope = parse_json(&output.stdout);
    assert_eq!(envelope["ok"], true);
    assert_eq!(envelope["data"]["workflow_id"], "wf-created");
    assert_eq!(envelope["data"]["active"], true);
}

#[tokio::test]
async fn workflow_create_json_emits_webhook_urls_and_normalizes_payload() {
    let server = MockServer::start().await;
    let repo = tempdir().expect("tempdir");
    write_repo(repo.path(), &server.uri());
    let draft_path = repo
        .path()
        .join("workflows")
        .join("incoming-webhook--wf-draft.workflow.json");
    fs::write(
        &draft_path,
        serde_json::to_string_pretty(&json!({
            "id": "wf-draft",
            "name": "Incoming Webhook",
            "nodes": [
                {
                    "id": "node-1",
                    "name": "Webhook",
                    "type": "n8n-nodes-base.webhook",
                    "typeVersion": 1,
                    "position": [0, 0],
                    "parameters": {
                        "path": "/orders/new/",
                        "httpMethod": "POST"
                    }
                }
            ],
            "connections": {},
            "settings": {}
        }))
        .expect("serialize webhook draft"),
    )
    .expect("write draft");

    Mock::given(method("POST"))
        .and(path("/api/v1/workflows"))
        .and(header("x-n8n-api-key", "test-token"))
        .and(WorkflowWebhookPayloadMatcher {
            path: "orders/new",
            webhook_id: "orders/new",
            type_version: 2.0,
        })
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "data": {
                "id": "wf-webhook",
                "name": "Incoming Webhook",
                "active": false,
                "nodes": [
                    {
                        "id": "node-1",
                        "name": "Webhook",
                        "type": "n8n-nodes-base.webhook",
                        "typeVersion": 2,
                        "position": [0, 0],
                        "webhookId": "orders/new",
                        "parameters": {
                            "path": "orders/new",
                            "httpMethod": "POST"
                        }
                    }
                ],
                "connections": {},
                "settings": {}
            }
        })))
        .expect(1)
        .mount(&server)
        .await;

    Mock::given(method("GET"))
        .and(path("/api/v1/workflows/wf-webhook"))
        .and(header("x-n8n-api-key", "test-token"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "data": {
                "id": "wf-webhook",
                "name": "Incoming Webhook",
                "active": false,
                "nodes": [
                    {
                        "id": "node-1",
                        "name": "Webhook",
                        "type": "n8n-nodes-base.webhook",
                        "typeVersion": 2,
                        "position": [0, 0],
                        "webhookId": "orders/new",
                        "parameters": {
                            "path": "orders/new",
                            "httpMethod": "POST"
                        }
                    }
                ],
                "connections": {},
                "settings": {}
            }
        })))
        .expect(1)
        .mount(&server)
        .await;

    let output = base_command(repo.path())
        .arg("workflow")
        .arg("create")
        .arg("--instance")
        .arg("mock")
        .arg("workflows/incoming-webhook--wf-draft.workflow.json")
        .output()
        .expect("run workflow create webhook");

    assert!(output.status.success());
    let envelope = parse_json(&output.stdout);
    assert_eq!(envelope["ok"], true);
    assert_eq!(envelope["data"]["workflow_id"], "wf-webhook");
    assert_eq!(
        envelope["data"]["webhooks"][0]["production_url"],
        format!("{}/webhook/orders/new", server.uri())
    );
    assert_eq!(
        envelope["data"]["webhooks"][0]["test_url"],
        format!("{}/webhook-test/orders/new", server.uri())
    );
}

#[tokio::test]
async fn workflow_execute_json_runs_configured_command_backend() {
    let server = MockServer::start().await;
    let repo = tempdir().expect("tempdir");
    let capture_path = repo.path().join("execute-input.json");
    let script_path = write_execute_backend_script(repo.path());
    write_repo_with_execute_command(
        repo.path(),
        &server.uri(),
        "mock",
        &script_path,
        &["execute_workflow", "{workflow_id}", "{instance_alias}"],
        true,
    );

    Mock::given(method("GET"))
        .and(path("/api/v1/workflows/wf-1"))
        .and(header("x-n8n-api-key", "test-token"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "data": {
                "id": "wf-1",
                "name": "Nightly Import",
                "active": false,
                "nodes": [],
                "connections": {},
                "settings": {}
            }
        })))
        .mount(&server)
        .await;

    let output = base_command(repo.path())
        .env("N8NC_TEST_CAPTURE", &capture_path)
        .arg("workflow")
        .arg("execute")
        .arg("--instance")
        .arg("mock")
        .arg("--input")
        .arg("{\"hello\":\"world\"}")
        .arg("wf-1")
        .output()
        .expect("run workflow execute");

    assert!(output.status.success());
    let envelope = parse_json(&output.stdout);
    assert_eq!(envelope["ok"], true);
    assert_eq!(envelope["command"], "workflow");
    assert_eq!(envelope["data"]["action"], "execute");
    assert_eq!(envelope["data"]["workflow_id"], "wf-1");
    assert_eq!(envelope["data"]["workflow_name"], "Nightly Import");
    assert_eq!(envelope["data"]["execution"]["backend"], "command");
    assert_eq!(
        envelope["data"]["execution"]["output"]["workflow_id"],
        "wf-1"
    );
    assert_eq!(
        envelope["data"]["execution"]["output"]["workflow_name"],
        "Nightly Import"
    );
    assert_eq!(
        envelope["data"]["execution"]["output"]["instance_alias"],
        "mock"
    );
    assert_eq!(
        envelope["data"]["execution"]["output"]["argv"],
        json!(["execute_workflow", "wf-1", "mock"])
    );

    let captured = read_json_file(&capture_path);
    assert_eq!(captured["tool"], "execute_workflow");
    assert_eq!(captured["workflow"]["id"], "wf-1");
    assert_eq!(captured["workflow"]["name"], "Nightly Import");
    assert_eq!(captured["instance_alias"], "mock");
    assert_eq!(captured["input"], json!({"hello":"world"}));
}

#[tokio::test]
async fn workflow_execute_json_requires_configured_backend() {
    let server = MockServer::start().await;
    let repo = tempdir().expect("tempdir");
    write_repo(repo.path(), &server.uri());

    let output = base_command(repo.path())
        .arg("workflow")
        .arg("execute")
        .arg("--instance")
        .arg("mock")
        .arg("wf-1")
        .output()
        .expect("run workflow execute without backend");

    assert_eq!(output.status.code(), Some(3));
    let envelope = parse_json(&output.stderr);
    assert_eq!(envelope["error"]["kind"], "config");
    assert!(
        envelope["error"]["hint"]
            .as_str()
            .unwrap_or_default()
            .contains("[instances.mock.execute]")
    );
}

#[tokio::test]
async fn workflow_show_json_reports_webhook_urls() {
    let server = MockServer::start().await;
    let repo = tempdir().expect("tempdir");
    write_repo(repo.path(), &server.uri());
    fs::write(
        repo.path().join("workflows").join("webhook.workflow.json"),
        serde_json::to_string_pretty(&json!({
            "id": "wf-1",
            "name": "Incoming Webhook",
            "active": true,
            "nodes": [
                {
                    "id": "node-1",
                    "name": "Webhook",
                    "type": "n8n-nodes-base.webhook",
                    "typeVersion": 2,
                    "position": [0, 0],
                    "webhookId": "orders/new",
                    "parameters": {
                        "path": "orders/new",
                        "httpMethod": "POST"
                    }
                }
            ],
            "connections": {},
            "settings": {}
        }))
        .expect("serialize workflow"),
    )
    .expect("write workflow");

    let output = base_command(repo.path())
        .arg("workflow")
        .arg("show")
        .arg("--instance")
        .arg("mock")
        .arg("workflows/webhook.workflow.json")
        .output()
        .expect("run workflow show");

    assert!(output.status.success());
    let envelope = parse_json(&output.stdout);
    assert_eq!(envelope["ok"], true);
    assert_eq!(envelope["data"]["node_count"], 1);
    assert_eq!(
        envelope["data"]["webhooks"][0]["production_url"],
        format!("{}/webhook/orders/new", server.uri())
    );
}

#[tokio::test]
async fn workflow_show_json_reports_credentials() {
    let server = MockServer::start().await;
    let repo = tempdir().expect("tempdir");
    write_repo(repo.path(), &server.uri());
    fs::write(
        repo.path()
            .join("workflows")
            .join("credential.workflow.json"),
        serde_json::to_string_pretty(&json!({
            "id": "wf-1",
            "name": "Credential Example",
            "active": false,
            "nodes": [
                {
                    "id": "node-1",
                    "name": "HTTP Request",
                    "type": "n8n-nodes-base.httpRequest",
                    "typeVersion": 4.2,
                    "position": [0, 0],
                    "parameters": {},
                    "credentials": {
                        "httpBasicAuth": {
                            "id": "cred-123",
                            "name": "Primary Basic Auth"
                        }
                    }
                }
            ],
            "connections": {},
            "settings": {}
        }))
        .expect("serialize workflow"),
    )
    .expect("write workflow");

    let output = base_command(repo.path())
        .arg("workflow")
        .arg("show")
        .arg("workflows/credential.workflow.json")
        .output()
        .expect("run workflow show credentials");

    assert!(output.status.success());
    let envelope = parse_json(&output.stdout);
    assert_eq!(envelope["ok"], true);
    assert_eq!(envelope["data"]["credential_count"], 1);
    assert_eq!(
        envelope["data"]["nodes"][0]["credentials"][0]["credential_type"],
        "httpBasicAuth"
    );
    assert_eq!(
        envelope["data"]["credentials"][0]["credential_id"],
        "cred-123"
    );
}

#[tokio::test]
async fn workflow_show_uses_default_instance_for_local_draft_urls() {
    let server = MockServer::start().await;
    let repo = tempdir().expect("tempdir");
    write_repo(repo.path(), &server.uri());
    fs::write(
        repo.path().join("workflows").join("draft.workflow.json"),
        serde_json::to_string_pretty(&json!({
            "id": "wf-draft",
            "name": "Draft Webhook",
            "active": false,
            "settings": {},
            "nodes": [
                {
                    "id": "node-1",
                    "name": "Webhook",
                    "type": "n8n-nodes-base.webhook",
                    "typeVersion": 2,
                    "position": [0, 0],
                    "webhookId": "draft-url",
                    "parameters": {
                        "path": "draft-url",
                        "httpMethod": "POST"
                    }
                }
            ],
            "connections": {}
        }))
        .expect("serialize workflow"),
    )
    .expect("write workflow");

    let output = base_command(repo.path())
        .arg("workflow")
        .arg("show")
        .arg("workflows/draft.workflow.json")
        .output()
        .expect("run workflow show default instance");

    assert!(output.status.success());
    let envelope = parse_json(&output.stdout);
    assert_eq!(envelope["ok"], true);
    assert_eq!(envelope["data"]["instance"], "mock");
    assert_eq!(
        envelope["data"]["webhooks"][0]["production_url"],
        format!("{}/webhook/draft-url", server.uri())
    );
}

#[tokio::test]
async fn workflow_show_tree_json() {
    let dir = tempdir().unwrap();
    write_repo(dir.path(), "http://localhost:9999");

    let wf_path = dir
        .path()
        .join("workflows")
        .join("test--wf-1.workflow.json");
    fs::write(
        &wf_path,
        serde_json::to_string_pretty(&json!({
            "id": "wf-1",
            "name": "Test",
            "active": false,
            "settings": {},
            "nodes": [
                {"name": "Webhook", "type": "n8n-nodes-base.webhook", "typeVersion": 2, "position": [0, 0], "parameters": {}},
                {"name": "Set", "type": "n8n-nodes-base.set", "typeVersion": 1, "position": [200, 0], "parameters": {}}
            ],
            "connections": {
                "Webhook": {
                    "main": [[{"node": "Set", "type": "main", "index": 0}]]
                }
            }
        }))
        .unwrap(),
    )
    .expect("write workflow");

    let output = base_command(dir.path())
        .arg("workflow")
        .arg("show")
        .arg("--tree")
        .arg(&wf_path)
        .output()
        .expect("run workflow show --tree");

    assert!(output.status.success());
    let json = parse_json(&output.stdout);
    assert_eq!(json["ok"], true);
    assert!(json["data"]["tree"].is_object());
    assert_eq!(json["data"]["tree"]["roots"], json!(["Webhook"]));
    assert!(json["data"]["tree"]["edges"].is_array());
    assert_eq!(json["data"]["tree"]["edges"][0]["from"], "Webhook");
    assert_eq!(json["data"]["tree"]["edges"][0]["to"], "Set");
}

#[tokio::test]
async fn push_json_sanitizes_update_payload_and_refetches_remote() {
    let server = MockServer::start().await;
    let repo = tempdir().expect("tempdir");
    write_repo(repo.path(), &server.uri());
    let calls = Arc::new(AtomicUsize::new(0));

    Mock::given(method("GET"))
        .and(path("/api/v1/workflows/wf-1"))
        .and(header("x-n8n-api-key", "test-token"))
        .respond_with(JsonSequenceResponder {
            calls: calls.clone(),
            responses: vec![
                json!({
                    "data": {
                        "id": "wf-1",
                        "name": "Incoming Webhook",
                        "active": false,
                        "tags": [],
                        "nodes": [
                            {
                                "id": "node-1",
                                "name": "Webhook",
                                "type": "n8n-nodes-base.webhook",
                                "typeVersion": 2,
                                "position": [0, 0],
                                "webhookId": "orders/new",
                                "parameters": {
                                    "path": "orders/new",
                                    "httpMethod": "POST"
                                }
                            }
                        ],
                        "connections": {},
                        "settings": {}
                    }
                }),
                json!({
                    "data": {
                        "id": "wf-1",
                        "name": "Incoming Webhook",
                        "active": false,
                        "tags": [],
                        "nodes": [
                            {
                                "id": "node-1",
                                "name": "Webhook",
                                "type": "n8n-nodes-base.webhook",
                                "typeVersion": 2,
                                "position": [0, 0],
                                "webhookId": "orders/new",
                                "parameters": {
                                    "path": "orders/new",
                                    "httpMethod": "POST"
                                }
                            }
                        ],
                        "connections": {},
                        "settings": {}
                    }
                }),
                json!({
                    "data": {
                        "id": "wf-1",
                        "name": "Incoming Webhook",
                        "active": false,
                        "tags": [],
                        "nodes": [
                            {
                                "id": "node-1",
                                "name": "Webhook",
                                "type": "n8n-nodes-base.webhook",
                                "typeVersion": 2,
                                "position": [0, 0],
                                "webhookId": "orders/new-2",
                                "parameters": {
                                    "path": "orders/new-2",
                                    "httpMethod": "POST"
                                }
                            }
                        ],
                        "connections": {},
                        "settings": {}
                    }
                }),
            ],
        })
        .mount(&server)
        .await;

    Mock::given(method("PUT"))
        .and(path("/api/v1/workflows/wf-1"))
        .and(header("x-n8n-api-key", "test-token"))
        .and(WorkflowUpdatePayloadMatcher {
            expected_name: "Incoming Webhook",
            expected_path: "orders/new-2",
        })
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "data": {
                "id": "wf-1",
                "name": "Incoming Webhook",
                "active": false,
                "tags": [],
                "nodes": [
                    {
                        "id": "node-1",
                        "name": "Webhook",
                        "type": "n8n-nodes-base.webhook",
                        "typeVersion": 2,
                        "position": [0, 0],
                        "webhookId": "orders/new-2",
                        "parameters": {
                            "path": "orders/new-2",
                            "httpMethod": "POST"
                        }
                    }
                ],
                "connections": {},
                "settings": {}
            }
        })))
        .expect(1)
        .mount(&server)
        .await;

    let pull_output = base_command(repo.path())
        .arg("pull")
        .arg("wf-1")
        .output()
        .expect("run pull");
    assert!(pull_output.status.success());
    let pull_envelope = parse_json(&pull_output.stdout);
    let workflow_path = pull_envelope["data"]["workflow_path"]
        .as_str()
        .expect("workflow path");

    let edit_output = base_command(repo.path())
        .arg("node")
        .arg("set")
        .arg("workflows/incoming-webhook--wf-1.workflow.json")
        .arg("Webhook")
        .arg("parameters.path")
        .arg("orders/new-2")
        .output()
        .expect("run node set before push");
    assert!(edit_output.status.success());

    let push_output = base_command(repo.path())
        .arg("push")
        .arg("workflows/incoming-webhook--wf-1.workflow.json")
        .output()
        .expect("run push");
    assert!(push_output.status.success());
    let envelope = parse_json(&push_output.stdout);
    assert_eq!(envelope["ok"], true);
    assert_eq!(envelope["data"]["changed"], true);

    let workflow = read_json_file(Path::new(workflow_path));
    assert_eq!(workflow["nodes"][0]["parameters"]["path"], "orders/new-2");
    assert_eq!(workflow["tags"], json!([]));
}

#[tokio::test]
async fn push_json_rejects_unsupported_top_level_changes() {
    let server = MockServer::start().await;
    let repo = tempdir().expect("tempdir");
    write_repo(repo.path(), &server.uri());

    Mock::given(method("GET"))
        .and(path("/api/v1/workflows/wf-1"))
        .and(header("x-n8n-api-key", "test-token"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "data": {
                "id": "wf-1",
                "name": "Example",
                "active": false,
                "nodes": [],
                "connections": {},
                "settings": {}
            }
        })))
        .mount(&server)
        .await;

    let pull_output = base_command(repo.path())
        .arg("pull")
        .arg("wf-1")
        .output()
        .expect("run pull");
    assert!(pull_output.status.success());

    let workflow_path = repo
        .path()
        .join("workflows")
        .join("example--wf-1.workflow.json");
    let mut workflow = read_json_file(&workflow_path);
    workflow["active"] = json!(true);
    fs::write(
        &workflow_path,
        serde_json::to_string_pretty(&workflow).expect("serialize modified workflow"),
    )
    .expect("write modified workflow");

    let push_output = base_command(repo.path())
        .arg("push")
        .arg("workflows/example--wf-1.workflow.json")
        .output()
        .expect("run push unsupported field");

    assert_eq!(push_output.status.code(), Some(10));
    let envelope = parse_json(&push_output.stderr);
    assert!(
        envelope["error"]["message"]
            .as_str()
            .unwrap_or_default()
            .contains("unsupported field(s): active")
    );
}

#[tokio::test]
async fn push_all_json_pushes_modified_workflows() {
    let server = MockServer::start().await;
    let repo = tempdir().expect("tempdir");
    write_repo(repo.path(), &server.uri());

    let wf1_calls = Arc::new(AtomicUsize::new(0));
    let wf2_calls = Arc::new(AtomicUsize::new(0));

    let wf1_fixture = workflow_fixture("wf-1", "Alpha", false);
    let wf2_fixture = workflow_fixture("wf-2", "Beta", false);

    // wf-1: will be modified, so GET is called during pull, then during push (check + re-fetch)
    Mock::given(method("GET"))
        .and(path("/api/v1/workflows/wf-1"))
        .and(header("x-n8n-api-key", "test-token"))
        .respond_with(JsonSequenceResponder {
            calls: wf1_calls.clone(),
            responses: vec![
                // pull
                json!({"data": wf1_fixture}),
                // push: check remote state
                json!({"data": wf1_fixture}),
                // push: re-fetch after update
                json!({"data": {
                    "id": "wf-1",
                    "name": "Alpha Renamed",
                    "active": false,
                    "nodes": [],
                    "connections": {}
                }}),
            ],
        })
        .mount(&server)
        .await;

    // wf-2: not modified, so GET is called during pull only;
    // push --all sees it as clean so no remote calls needed
    Mock::given(method("GET"))
        .and(path("/api/v1/workflows/wf-2"))
        .and(header("x-n8n-api-key", "test-token"))
        .respond_with(JsonSequenceResponder {
            calls: wf2_calls.clone(),
            responses: vec![json!({"data": wf2_fixture})],
        })
        .mount(&server)
        .await;

    Mock::given(method("PUT"))
        .and(path("/api/v1/workflows/wf-1"))
        .and(header("x-n8n-api-key", "test-token"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "data": {
                "id": "wf-1",
                "name": "Alpha Renamed",
                "active": false,
                "nodes": [],
                "connections": {}
            }
        })))
        .expect(1)
        .mount(&server)
        .await;

    // Pull both workflows
    let pull1 = base_command(repo.path())
        .arg("pull")
        .arg("wf-1")
        .output()
        .expect("pull wf-1");
    assert!(pull1.status.success(), "pull wf-1 failed");

    let pull2 = base_command(repo.path())
        .arg("pull")
        .arg("wf-2")
        .output()
        .expect("pull wf-2");
    assert!(pull2.status.success(), "pull wf-2 failed");

    // Modify wf-1's name locally
    let wf1_path = repo
        .path()
        .join("workflows")
        .join("alpha--wf-1.workflow.json");
    let mut wf1 = read_json_file(&wf1_path);
    wf1["name"] = json!("Alpha Renamed");
    fs::write(
        &wf1_path,
        serde_json::to_string_pretty(&wf1).expect("serialize"),
    )
    .expect("write modified wf-1");

    // Push --all
    let push_output = base_command(repo.path())
        .arg("push")
        .arg("--all")
        .output()
        .expect("push --all");

    assert!(
        push_output.status.success(),
        "push --all failed: {}",
        String::from_utf8_lossy(&push_output.stdout)
    );
    let envelope = parse_json(&push_output.stdout);
    assert_eq!(envelope["ok"], true);
    assert_eq!(envelope["command"], "push");
    assert_eq!(envelope["data"]["pushed"], 1);
    assert_eq!(envelope["data"]["unchanged"], 1);
    assert_eq!(envelope["data"]["failed"], 0);
    assert_eq!(envelope["data"]["total"], 2);

    let results = envelope["data"]["results"]
        .as_array()
        .expect("results array");
    let statuses: BTreeSet<&str> = results
        .iter()
        .map(|r| r["status"].as_str().unwrap())
        .collect();
    assert!(statuses.contains("pushed"));
    assert!(statuses.contains("unchanged"));
}

#[tokio::test]
async fn push_all_json_skips_clean_workflows() {
    let server = MockServer::start().await;
    let repo = tempdir().expect("tempdir");
    write_repo(repo.path(), &server.uri());

    let wf1_fixture = workflow_fixture("wf-1", "Alpha", false);
    let wf2_fixture = workflow_fixture("wf-2", "Beta", false);

    Mock::given(method("GET"))
        .and(path("/api/v1/workflows/wf-1"))
        .and(header("x-n8n-api-key", "test-token"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({"data": wf1_fixture})))
        .mount(&server)
        .await;

    Mock::given(method("GET"))
        .and(path("/api/v1/workflows/wf-2"))
        .and(header("x-n8n-api-key", "test-token"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({"data": wf2_fixture})))
        .mount(&server)
        .await;

    // Pull both workflows without modifying
    let pull1 = base_command(repo.path())
        .arg("pull")
        .arg("wf-1")
        .output()
        .expect("pull wf-1");
    assert!(pull1.status.success());

    let pull2 = base_command(repo.path())
        .arg("pull")
        .arg("wf-2")
        .output()
        .expect("pull wf-2");
    assert!(pull2.status.success());

    // Push --all with no modifications
    let push_output = base_command(repo.path())
        .arg("push")
        .arg("--all")
        .output()
        .expect("push --all");

    assert!(
        push_output.status.success(),
        "push --all failed: {}",
        String::from_utf8_lossy(&push_output.stdout)
    );
    let envelope = parse_json(&push_output.stdout);
    assert_eq!(envelope["ok"], true);
    assert_eq!(envelope["command"], "push");
    assert_eq!(envelope["data"]["pushed"], 0);
    assert_eq!(envelope["data"]["unchanged"], 2);
    assert_eq!(envelope["data"]["failed"], 0);
    assert_eq!(envelope["data"]["total"], 2);

    let results = envelope["data"]["results"]
        .as_array()
        .expect("results array");
    assert!(results.iter().all(|r| r["status"] == "unchanged"));
}

#[tokio::test]
async fn deactivate_json_waits_for_remote_state_and_updates_tracked_file() {
    let server = MockServer::start().await;
    let repo = tempdir().expect("tempdir");
    write_repo(repo.path(), &server.uri());
    let tracked_path = write_tracked_workflow(repo.path(), "mock", "wf-1", "Deactivate Me");
    fs::write(
        &tracked_path,
        serde_json::to_string_pretty(&json!({
            "id": "wf-1",
            "name": "Deactivate Me",
            "active": true,
            "settings": {},
            "nodes": [],
            "connections": {}
        }))
        .expect("serialize tracked workflow"),
    )
    .expect("write tracked workflow");
    mark_as_pulled(repo.path(), &tracked_path);

    let calls = Arc::new(AtomicUsize::new(0));
    Mock::given(method("GET"))
        .and(path("/api/v1/workflows/wf-1"))
        .and(header("x-n8n-api-key", "test-token"))
        .respond_with(JsonSequenceResponder {
            calls: calls.clone(),
            responses: vec![
                json!({
                    "data": {
                        "id": "wf-1",
                        "name": "Deactivate Me",
                        "active": true,
                        "settings": {},
                        "nodes": [],
                        "connections": {}
                    }
                }),
                json!({
                    "data": {
                        "id": "wf-1",
                        "name": "Deactivate Me",
                        "active": true,
                        "settings": {},
                        "nodes": [],
                        "connections": {}
                    }
                }),
                json!({
                    "data": {
                        "id": "wf-1",
                        "name": "Deactivate Me",
                        "active": false,
                        "settings": {},
                        "nodes": [],
                        "connections": {}
                    }
                }),
            ],
        })
        .mount(&server)
        .await;

    Mock::given(method("POST"))
        .and(path("/api/v1/workflows/wf-1/deactivate"))
        .and(header("x-n8n-api-key", "test-token"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({})))
        .expect(1)
        .mount(&server)
        .await;

    let output = base_command(repo.path())
        .arg("deactivate")
        .arg("wf-1")
        .output()
        .expect("run deactivate");

    assert!(output.status.success());
    let envelope = parse_json(&output.stdout);
    assert_eq!(envelope["ok"], true);
    assert_eq!(envelope["data"]["active"], false);

    let tracked = read_json_file(&tracked_path);
    assert_eq!(tracked["active"], false);
}

#[tokio::test]
async fn node_add_and_set_json_update_local_workflow() {
    let server = MockServer::start().await;
    let repo = tempdir().expect("tempdir");
    write_repo(repo.path(), &server.uri());
    fs::write(
        repo.path().join("workflows").join("example.workflow.json"),
        serde_json::to_string_pretty(&workflow_fixture("wf-1", "Example", false))
            .expect("serialize workflow"),
    )
    .expect("write workflow");

    let add_output = base_command(repo.path())
        .arg("node")
        .arg("add")
        .arg("workflows/example.workflow.json")
        .arg("--name")
        .arg("HTTP Request")
        .arg("--type")
        .arg("n8n-nodes-base.httpRequest")
        .arg("--type-version")
        .arg("4.2")
        .arg("--x")
        .arg("120")
        .arg("--y")
        .arg("240")
        .output()
        .expect("run node add");
    assert!(add_output.status.success());

    let set_output = base_command(repo.path())
        .arg("node")
        .arg("set")
        .arg("workflows/example.workflow.json")
        .arg("HTTP Request")
        .arg("url")
        .arg("https://example.com")
        .output()
        .expect("run node set");
    assert!(set_output.status.success());
    let envelope = parse_json(&set_output.stdout);
    assert_eq!(envelope["ok"], true);
    assert_eq!(envelope["data"]["changed"], true);

    let workflow = read_json_file(&repo.path().join("workflows").join("example.workflow.json"));
    let node = workflow["nodes"]
        .as_array()
        .and_then(|nodes| nodes.first())
        .expect("node");
    assert_eq!(node["name"], "HTTP Request");
    assert_eq!(node["position"], json!([120, 240]));
    assert_eq!(node["parameters"]["url"], "https://example.com");
}

#[tokio::test]
async fn expr_set_json_wraps_expression_and_credential_set_updates_reference() {
    let server = MockServer::start().await;
    let repo = tempdir().expect("tempdir");
    write_repo(repo.path(), &server.uri());
    fs::write(
        repo.path().join("workflows").join("example.workflow.json"),
        serde_json::to_string_pretty(&json!({
            "id": "wf-1",
            "name": "Example",
            "nodes": [
                {
                    "id": "node-1",
                    "name": "HTTP Request",
                    "type": "n8n-nodes-base.httpRequest",
                    "typeVersion": 4.2,
                    "position": [0, 0],
                    "parameters": {}
                }
            ],
            "connections": {}
        }))
        .expect("serialize workflow"),
    )
    .expect("write workflow");

    let expr_output = base_command(repo.path())
        .arg("expr")
        .arg("set")
        .arg("workflows/example.workflow.json")
        .arg("HTTP Request")
        .arg("authentication")
        .arg("$json.auth.mode")
        .output()
        .expect("run expr set");
    assert!(expr_output.status.success());

    let credential_output = base_command(repo.path())
        .arg("credential")
        .arg("set")
        .arg("workflows/example.workflow.json")
        .arg("HTTP Request")
        .arg("--type")
        .arg("httpBasicAuth")
        .arg("--id")
        .arg("cred-123")
        .arg("--name")
        .arg("Primary Basic Auth")
        .output()
        .expect("run credential set");
    assert!(credential_output.status.success());
    let credential_envelope = parse_json(&credential_output.stdout);
    assert!(
        credential_envelope["data"]["credential_discovery"]
            .as_str()
            .unwrap_or_default()
            .contains("credential ls")
    );

    let workflow = read_json_file(&repo.path().join("workflows").join("example.workflow.json"));
    let node = workflow["nodes"]
        .as_array()
        .and_then(|nodes| nodes.first())
        .expect("node");
    assert_eq!(node["parameters"]["authentication"], "={{$json.auth.mode}}");
    assert_eq!(node["credentials"]["httpBasicAuth"]["id"], "cred-123");
    assert_eq!(
        node["credentials"]["httpBasicAuth"]["name"],
        "Primary Basic Auth"
    );
}

#[tokio::test]
async fn credential_ls_json_discovers_referenced_credentials() {
    let server = MockServer::start().await;
    let repo = tempdir().expect("tempdir");
    write_repo(repo.path(), &server.uri());

    Mock::given(method("GET"))
        .and(path("/api/v1/workflows"))
        .and(header("x-n8n-api-key", "test-token"))
        .and(query_param("limit", "250"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "data": [
                {"id": "wf-1", "name": "Orders"},
                {"id": "wf-2", "name": "Alerts"}
            ]
        })))
        .mount(&server)
        .await;

    Mock::given(method("GET"))
        .and(path("/api/v1/workflows/wf-1"))
        .and(header("x-n8n-api-key", "test-token"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "data": {
                "id": "wf-1",
                "name": "Orders",
                "nodes": [
                    {
                        "name": "Fetch Orders",
                        "credentials": {
                            "httpBasicAuth": {
                                "id": "cred-123",
                                "name": "Primary Basic Auth"
                            }
                        }
                    },
                    {
                        "name": "Post Alert",
                        "credentials": {
                            "slackApi": {
                                "id": "cred-999",
                                "name": "Slack Primary"
                            }
                        }
                    }
                ],
                "connections": {}
            }
        })))
        .mount(&server)
        .await;

    Mock::given(method("GET"))
        .and(path("/api/v1/workflows/wf-2"))
        .and(header("x-n8n-api-key", "test-token"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "data": {
                "id": "wf-2",
                "name": "Alerts",
                "nodes": [
                    {
                        "name": "Send Alert",
                        "credentials": {
                            "httpBasicAuth": {
                                "id": "cred-123",
                                "name": "Primary Basic Auth"
                            }
                        }
                    }
                ],
                "connections": {}
            }
        })))
        .mount(&server)
        .await;

    let output = base_command(repo.path())
        .arg("credential")
        .arg("ls")
        .arg("--instance")
        .arg("mock")
        .output()
        .expect("run credential ls");

    assert!(output.status.success());
    let envelope = parse_json(&output.stdout);
    assert_eq!(envelope["ok"], true);
    assert_eq!(envelope["data"]["count"], 2);
    assert_eq!(envelope["data"]["coverage"], "workflow_references_only");
    assert!(
        envelope["data"]["note"]
            .as_str()
            .unwrap_or_default()
            .contains("Unused credentials")
    );
    assert_eq!(
        envelope["data"]["credentials"][0]["credential_type"],
        "httpBasicAuth"
    );
    assert_eq!(envelope["data"]["credentials"][0]["usage_count"], 2);
    assert_eq!(envelope["data"]["credentials"][0]["workflow_count"], 2);
}

#[tokio::test]
async fn credential_ls_json_uses_public_inventory_when_available() {
    let server = MockServer::start().await;
    let repo = tempdir().expect("tempdir");
    write_repo(repo.path(), &server.uri());

    Mock::given(method("GET"))
        .and(path("/api/v1/credentials"))
        .and(header("x-n8n-api-key", "test-token"))
        .and(query_param("limit", "250"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "data": [
                {"id": "cred-123", "name": "Primary Basic Auth", "type": "httpBasicAuth"},
                {"id": "cred-999", "name": "Unused Slack", "type": "slackApi"}
            ]
        })))
        .mount(&server)
        .await;

    Mock::given(method("GET"))
        .and(path("/api/v1/workflows"))
        .and(header("x-n8n-api-key", "test-token"))
        .and(query_param("limit", "250"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "data": [
                {"id": "wf-1", "name": "Orders"}
            ]
        })))
        .mount(&server)
        .await;

    Mock::given(method("GET"))
        .and(path("/api/v1/workflows/wf-1"))
        .and(header("x-n8n-api-key", "test-token"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "data": {
                "id": "wf-1",
                "name": "Orders",
                "nodes": [
                    {
                        "name": "Fetch Orders",
                        "credentials": {
                            "httpBasicAuth": {
                                "id": "cred-123",
                                "name": "Primary Basic Auth"
                            }
                        }
                    }
                ],
                "connections": {}
            }
        })))
        .mount(&server)
        .await;

    let output = base_command(repo.path())
        .arg("credential")
        .arg("ls")
        .arg("--instance")
        .arg("mock")
        .output()
        .expect("run credential ls");

    assert!(output.status.success());
    let envelope = parse_json(&output.stdout);
    assert_eq!(envelope["ok"], true);
    assert_eq!(envelope["data"]["requested_source"], "auto");
    assert_eq!(envelope["data"]["resolved_source"], "public_api");
    assert_eq!(envelope["data"]["coverage"], "full_instance");
    assert_eq!(envelope["data"]["count"], 2);
    assert_eq!(
        envelope["data"]["credentials"][0]["credential_type"],
        "httpBasicAuth"
    );
    assert_eq!(envelope["data"]["credentials"][0]["usage_count"], 1);
    assert_eq!(
        envelope["data"]["credentials"][1]["credential_type"],
        "slackApi"
    );
    assert_eq!(envelope["data"]["credentials"][1]["usage_count"], 0);
}

#[tokio::test]
async fn credential_ls_json_auto_falls_back_to_rest_session_when_configured() {
    let server = MockServer::start().await;
    let repo = tempdir().expect("tempdir");
    write_repo(repo.path(), &server.uri());
    let session_cookie = rest_session_cookie("browser-123");

    Mock::given(method("GET"))
        .and(path("/api/v1/credentials"))
        .and(header("x-n8n-api-key", "test-token"))
        .and(query_param("limit", "250"))
        .respond_with(ResponseTemplate::new(405).set_body_json(json!({
            "message": "GET method not allowed"
        })))
        .mount(&server)
        .await;

    Mock::given(method("GET"))
        .and(path("/rest/credentials"))
        .and(header("cookie", &session_cookie))
        .and(header("browser-id", "browser-123"))
        .and(query_param("includeData", "false"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "data": [
                {"id": "cred-123", "name": "Primary Basic Auth", "type": "httpBasicAuth"}
            ]
        })))
        .mount(&server)
        .await;

    Mock::given(method("GET"))
        .and(path("/api/v1/workflows"))
        .and(header("x-n8n-api-key", "test-token"))
        .and(query_param("limit", "250"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "data": [
                {"id": "wf-1", "name": "Orders"}
            ]
        })))
        .mount(&server)
        .await;

    Mock::given(method("GET"))
        .and(path("/api/v1/workflows/wf-1"))
        .and(header("x-n8n-api-key", "test-token"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "data": {
                "id": "wf-1",
                "name": "Orders",
                "nodes": [
                    {
                        "name": "Fetch Orders",
                        "credentials": {
                            "httpBasicAuth": {
                                "id": "cred-123",
                                "name": "Primary Basic Auth"
                            }
                        }
                    }
                ],
                "connections": {}
            }
        })))
        .mount(&server)
        .await;

    let output = base_command(repo.path())
        .env("N8NC_SESSION_COOKIE_MOCK", &session_cookie)
        .env("N8NC_BROWSER_ID_MOCK", "browser-123")
        .arg("credential")
        .arg("ls")
        .arg("--instance")
        .arg("mock")
        .output()
        .expect("run credential ls");

    assert!(output.status.success());
    let envelope = parse_json(&output.stdout);
    assert_eq!(envelope["ok"], true);
    assert_eq!(envelope["data"]["requested_source"], "auto");
    assert_eq!(envelope["data"]["resolved_source"], "rest_session");
    assert_eq!(envelope["data"]["coverage"], "full_instance");
    assert!(
        envelope["data"]["fallback_reason"]
            .as_str()
            .unwrap_or_default()
            .contains("GET method not allowed")
    );
}

#[tokio::test]
async fn credential_ls_json_forced_public_reports_inventory_unavailable() {
    let server = MockServer::start().await;
    let repo = tempdir().expect("tempdir");
    write_repo(repo.path(), &server.uri());

    Mock::given(method("GET"))
        .and(path("/api/v1/credentials"))
        .and(header("x-n8n-api-key", "test-token"))
        .and(query_param("limit", "250"))
        .respond_with(ResponseTemplate::new(405).set_body_json(json!({
            "message": "GET method not allowed"
        })))
        .mount(&server)
        .await;

    let output = base_command(repo.path())
        .arg("credential")
        .arg("ls")
        .arg("--instance")
        .arg("mock")
        .arg("--source")
        .arg("public")
        .output()
        .expect("run credential ls");

    assert!(!output.status.success());
    assert!(output.stdout.is_empty(), "errors go to stderr, not stdout");
    let envelope = parse_json(&output.stderr);
    assert_eq!(envelope["error"]["kind"], "api");
    assert!(
        envelope["error"]["hint"]
            .as_str()
            .unwrap_or_default()
            .contains("--source auto")
    );
}

#[tokio::test]
async fn credential_schema_json_returns_schema_payload() {
    let server = MockServer::start().await;
    let repo = tempdir().expect("tempdir");
    write_repo(repo.path(), &server.uri());

    Mock::given(method("GET"))
        .and(path("/api/v1/credentials/schema/httpBasicAuth"))
        .and(header("x-n8n-api-key", "test-token"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "type": "object",
            "properties": {
                "user": {"type": "string"},
                "password": {"type": "string"}
            }
        })))
        .mount(&server)
        .await;

    let output = base_command(repo.path())
        .arg("credential")
        .arg("schema")
        .arg("--instance")
        .arg("mock")
        .arg("httpBasicAuth")
        .output()
        .expect("run credential schema");

    assert!(output.status.success());
    let envelope = parse_json(&output.stdout);
    assert_eq!(envelope["ok"], true);
    assert_eq!(envelope["data"]["credential_type"], "httpBasicAuth");
    assert_eq!(
        envelope["data"]["schema"]["properties"]["user"]["type"],
        "string"
    );
}

#[tokio::test]
async fn conn_add_json_creates_connection_branch() {
    let server = MockServer::start().await;
    let repo = tempdir().expect("tempdir");
    write_repo(repo.path(), &server.uri());
    fs::write(
        repo.path().join("workflows").join("example.workflow.json"),
        serde_json::to_string_pretty(&json!({
            "id": "wf-1",
            "name": "Example",
            "nodes": [
                {
                    "id": "node-1",
                    "name": "Start",
                    "type": "n8n-nodes-base.manualTrigger",
                    "typeVersion": 1,
                    "position": [0, 0],
                    "parameters": {}
                },
                {
                    "id": "node-2",
                    "name": "HTTP Request",
                    "type": "n8n-nodes-base.httpRequest",
                    "typeVersion": 4.2,
                    "position": [200, 0],
                    "parameters": {}
                }
            ],
            "connections": {}
        }))
        .expect("serialize workflow"),
    )
    .expect("write workflow");

    let output = base_command(repo.path())
        .arg("conn")
        .arg("add")
        .arg("workflows/example.workflow.json")
        .arg("--from")
        .arg("Start")
        .arg("--to")
        .arg("HTTP Request")
        .arg("--kind")
        .arg("main")
        .output()
        .expect("run conn add");

    assert!(output.status.success());
    let envelope = parse_json(&output.stdout);
    assert_eq!(envelope["ok"], true);
    assert_eq!(envelope["command"], "conn");

    let workflow = read_json_file(&repo.path().join("workflows").join("example.workflow.json"));
    assert_eq!(
        workflow["connections"]["Start"]["main"][0][0],
        json!({
            "node": "HTTP Request",
            "type": "main",
            "index": 0
        })
    );
}

#[tokio::test]
async fn node_rename_json_rewrites_connections() {
    let server = MockServer::start().await;
    let repo = tempdir().expect("tempdir");
    write_repo(repo.path(), &server.uri());
    fs::write(
        repo.path().join("workflows").join("example.workflow.json"),
        serde_json::to_string_pretty(&json!({
            "id": "wf-1",
            "name": "Example",
            "nodes": [
                {
                    "id": "node-1",
                    "name": "Start",
                    "type": "n8n-nodes-base.manualTrigger",
                    "typeVersion": 1,
                    "position": [0, 0],
                    "parameters": {}
                },
                {
                    "id": "node-2",
                    "name": "HTTP Request",
                    "type": "n8n-nodes-base.httpRequest",
                    "typeVersion": 4.2,
                    "position": [200, 0],
                    "parameters": {}
                }
            ],
            "connections": {
                "Start": {
                    "main": [[{"node": "HTTP Request", "type": "main", "index": 0}]]
                }
            }
        }))
        .expect("serialize workflow"),
    )
    .expect("write workflow");

    let output = base_command(repo.path())
        .arg("node")
        .arg("rename")
        .arg("workflows/example.workflow.json")
        .arg("HTTP Request")
        .arg("Fetch Orders")
        .output()
        .expect("run node rename");

    assert!(output.status.success());
    let envelope = parse_json(&output.stdout);
    assert_eq!(envelope["ok"], true);
    let workflow = read_json_file(&repo.path().join("workflows").join("example.workflow.json"));
    assert_eq!(workflow["nodes"][1]["name"], "Fetch Orders");
    assert_eq!(
        workflow["connections"]["Start"]["main"][0][0]["node"],
        "Fetch Orders"
    );
}

#[tokio::test]
async fn node_rm_json_removes_connections() {
    let server = MockServer::start().await;
    let repo = tempdir().expect("tempdir");
    write_repo(repo.path(), &server.uri());
    fs::write(
        repo.path().join("workflows").join("example.workflow.json"),
        serde_json::to_string_pretty(&json!({
            "id": "wf-1",
            "name": "Example",
            "nodes": [
                {
                    "id": "node-1",
                    "name": "Start",
                    "type": "n8n-nodes-base.manualTrigger",
                    "typeVersion": 1,
                    "position": [0, 0],
                    "parameters": {}
                },
                {
                    "id": "node-2",
                    "name": "HTTP Request",
                    "type": "n8n-nodes-base.httpRequest",
                    "typeVersion": 4.2,
                    "position": [200, 0],
                    "parameters": {}
                }
            ],
            "connections": {
                "Start": {
                    "main": [[{"node": "HTTP Request", "type": "main", "index": 0}]]
                }
            }
        }))
        .expect("serialize workflow"),
    )
    .expect("write workflow");

    let output = base_command(repo.path())
        .arg("node")
        .arg("rm")
        .arg("workflows/example.workflow.json")
        .arg("HTTP Request")
        .output()
        .expect("run node rm");

    assert!(output.status.success());
    let workflow = read_json_file(&repo.path().join("workflows").join("example.workflow.json"));
    assert_eq!(workflow["nodes"].as_array().map(Vec::len), Some(1));
    assert_eq!(workflow["connections"]["Start"]["main"][0], json!([]));
}

#[tokio::test]
async fn conn_rm_json_removes_single_edge() {
    let server = MockServer::start().await;
    let repo = tempdir().expect("tempdir");
    write_repo(repo.path(), &server.uri());
    fs::write(
        repo.path().join("workflows").join("example.workflow.json"),
        serde_json::to_string_pretty(&json!({
            "id": "wf-1",
            "name": "Example",
            "nodes": [
                {
                    "id": "node-1",
                    "name": "Start",
                    "type": "n8n-nodes-base.manualTrigger",
                    "typeVersion": 1,
                    "position": [0, 0],
                    "parameters": {}
                },
                {
                    "id": "node-2",
                    "name": "HTTP Request",
                    "type": "n8n-nodes-base.httpRequest",
                    "typeVersion": 4.2,
                    "position": [200, 0],
                    "parameters": {}
                },
                {
                    "id": "node-3",
                    "name": "Slack",
                    "type": "n8n-nodes-base.slack",
                    "typeVersion": 2,
                    "position": [400, 0],
                    "parameters": {}
                }
            ],
            "connections": {
                "Start": {
                    "main": [[
                        {"node": "HTTP Request", "type": "main", "index": 0},
                        {"node": "Slack", "type": "main", "index": 0}
                    ]]
                }
            }
        }))
        .expect("serialize workflow"),
    )
    .expect("write workflow");

    let output = base_command(repo.path())
        .arg("conn")
        .arg("rm")
        .arg("workflows/example.workflow.json")
        .arg("--from")
        .arg("Start")
        .arg("--to")
        .arg("HTTP Request")
        .arg("--kind")
        .arg("main")
        .arg("--output-index")
        .arg("0")
        .arg("--input-index")
        .arg("0")
        .output()
        .expect("run conn rm");

    assert!(output.status.success());
    let workflow = read_json_file(&repo.path().join("workflows").join("example.workflow.json"));
    let branch = workflow["connections"]["Start"]["main"][0]
        .as_array()
        .expect("connection branch");
    assert_eq!(branch.len(), 1);
    assert_eq!(branch[0]["node"], "Slack");
}

#[tokio::test]
async fn trigger_json_404_includes_webhook_guidance() {
    let server = MockServer::start().await;
    let repo = tempdir().expect("tempdir");
    write_repo(repo.path(), &server.uri());

    Mock::given(method("POST"))
        .and(path("/webhook/orders/new"))
        .respond_with(
            ResponseTemplate::new(404).set_body_json(json!({"message": "Webhook not registered"})),
        )
        .mount(&server)
        .await;

    let output = base_command(repo.path())
        .arg("trigger")
        .arg("--instance")
        .arg("mock")
        .arg("/webhook/orders/new")
        .output()
        .expect("run trigger");

    assert_eq!(output.status.code(), Some(6));
    let envelope = parse_json(&output.stderr);
    assert_eq!(envelope["error"]["kind"], "api");
    assert!(
        envelope["error"]["message"]
            .as_str()
            .unwrap_or_default()
            .contains("/webhook/orders/new")
    );
    assert!(
        envelope["error"]["message"]
            .as_str()
            .unwrap_or_default()
            .contains("Webhook not registered")
    );
    assert!(
        envelope["error"]["hint"]
            .as_str()
            .unwrap_or_default()
            .contains("workflow show")
    );
}

// An instance served under a path has its webhooks beneath it, and a 404
// there gets the same guidance as one at the root.
#[tokio::test]
async fn trigger_404_guidance_applies_beneath_an_instance_path() {
    let server = MockServer::start().await;
    let repo = tempdir().expect("tempdir");
    write_repo(repo.path(), &format!("{}/team/", server.uri()));

    for (target, request_path, guidance) in [
        (
            "webhook-test/orders/new",
            "/team/webhook-test/orders/new",
            "test mode",
        ),
        (
            "webhook/orders/new",
            "/team/webhook/orders/new",
            "workflow show",
        ),
        // A `/`-rooted target already names the prefix; it is not doubled.
        (
            "/team/webhook/orders/new",
            "/team/webhook/orders/new",
            "workflow show",
        ),
    ] {
        Mock::given(method("POST"))
            .and(path(request_path))
            .respond_with(
                ResponseTemplate::new(404).set_body_json(json!({"message": "not registered"})),
            )
            .mount(&server)
            .await;

        let output = base_command(repo.path())
            .arg("trigger")
            .arg("--instance")
            .arg("mock")
            .arg(target)
            .output()
            .expect("run trigger");

        assert_eq!(output.status.code(), Some(6), "{target}");
        let envelope = parse_json(&output.stderr);
        let message = envelope["error"]["message"].as_str().unwrap_or_default();
        assert!(message.contains(request_path), "{target}: {message}");
        let hint = envelope["error"]["hint"].as_str().unwrap_or_default();
        assert!(hint.contains(guidance), "{target}: {hint}");
    }
}

#[tokio::test]
async fn trigger_json_defaults_content_type_for_json_data() {
    let server = MockServer::start().await;
    let repo = tempdir().expect("tempdir");
    write_repo(repo.path(), &server.uri());

    Mock::given(method("POST"))
        .and(path("/webhook/echo"))
        .and(header("content-type", "application/json"))
        .respond_with(EchoJsonResponder)
        .mount(&server)
        .await;

    let output = base_command(repo.path())
        .arg("trigger")
        .arg("--instance")
        .arg("mock")
        .arg("/webhook/echo")
        .arg("--data")
        .arg("{\"hello\":\"world\"}")
        .output()
        .expect("run trigger echo");

    assert!(output.status.success());
    let envelope = parse_json(&output.stdout);
    assert_eq!(envelope["ok"], true);
    assert_eq!(envelope["data"]["status"], 200);
    assert_eq!(envelope["data"]["body"]["hello"], "world");
}

#[tokio::test]
async fn runs_ls_json_reports_note_when_successful_executions_are_not_saved() {
    let server = MockServer::start().await;
    let repo = tempdir().expect("tempdir");
    write_repo(repo.path(), &server.uri());

    Mock::given(method("GET"))
        .and(path("/api/v1/workflows/wf-1"))
        .and(header("x-n8n-api-key", "test-token"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "data": {
                "id": "wf-1",
                "name": "No Saved Runs",
                "active": true,
                "settings": {},
                "nodes": [],
                "connections": {}
            }
        })))
        .mount(&server)
        .await;

    Mock::given(method("GET"))
        .and(path("/api/v1/executions"))
        .and(header("x-n8n-api-key", "test-token"))
        .and(query_param("limit", "5"))
        .and(query_param("workflowId", "wf-1"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "data": []
        })))
        .mount(&server)
        .await;

    let output = base_command(repo.path())
        .arg("runs")
        .arg("ls")
        .arg("--instance")
        .arg("mock")
        .arg("--workflow")
        .arg("wf-1")
        .arg("--limit")
        .arg("5")
        .output()
        .expect("run runs ls note");

    assert!(output.status.success());
    let envelope = parse_json(&output.stdout);
    assert_eq!(envelope["ok"], true);
    assert_eq!(envelope["data"]["total"], 0);
    assert!(
        envelope["data"]["note"]
            .as_str()
            .unwrap_or_default()
            .contains("saveDataSuccessExecution = unset")
    );
}

#[tokio::test]
async fn workflow_rm_by_id_deletes_remote_and_local_artifacts() {
    let server = MockServer::start().await;
    let repo = tempdir().expect("tempdir");
    write_repo(repo.path(), &server.uri());
    let tracked_path = write_tracked_workflow(repo.path(), "mock", "wf-1", "Delete Me");

    Mock::given(method("GET"))
        .and(path("/api/v1/workflows/wf-1"))
        .and(header("x-n8n-api-key", "test-token"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "data": workflow_fixture("wf-1", "Delete Me", false)
        })))
        .mount(&server)
        .await;

    Mock::given(method("DELETE"))
        .and(path("/api/v1/workflows/wf-1"))
        .and(header("x-n8n-api-key", "test-token"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({})))
        .mount(&server)
        .await;

    let output = base_command(repo.path())
        .arg("workflow")
        .arg("rm")
        .arg("wf-1")
        .arg("--yes")
        .output()
        .expect("run workflow rm by id");

    assert!(output.status.success());
    let envelope = parse_json(&output.stdout);
    assert_eq!(envelope["ok"], true);
    assert_eq!(envelope["data"]["remote_removed"], true);
    assert_eq!(envelope["data"]["local_removed"], true);
    assert!(!tracked_path.exists());
    assert!(
        !tracked_path
            .with_file_name("delete-me--wf-1.meta.json")
            .exists()
    );
    assert!(
        !repo
            .path()
            .join(".n8n")
            .join("cache")
            .join("mock--wf-1.workflow.json")
            .exists()
    );
}

#[tokio::test]
async fn workflow_rm_local_draft_removes_file_without_remote_delete() {
    let server = MockServer::start().await;
    let repo = tempdir().expect("tempdir");
    write_repo(repo.path(), &server.uri());
    let draft_path = repo
        .path()
        .join("workflows")
        .join("draft-only.workflow.json");
    fs::write(
        &draft_path,
        serde_json::to_string_pretty(&workflow_fixture("wf-draft", "Draft Only", false))
            .expect("serialize draft"),
    )
    .expect("write draft");

    let output = base_command(repo.path())
        .arg("workflow")
        .arg("rm")
        .arg("workflows/draft-only.workflow.json")
        .arg("--yes")
        .output()
        .expect("run workflow rm local draft");

    assert!(output.status.success());
    let envelope = parse_json(&output.stdout);
    assert_eq!(envelope["ok"], true);
    assert_eq!(envelope["data"]["remote_removed"], false);
    assert_eq!(envelope["data"]["local_removed"], true);
    assert!(!draft_path.exists());
}

#[tokio::test]
async fn pull_all_json_pulls_all_workflows() {
    let server = MockServer::start().await;
    let repo = tempdir().expect("tempdir");
    write_repo(repo.path(), &server.uri());

    Mock::given(method("GET"))
        .and(path("/api/v1/workflows"))
        .and(header("x-n8n-api-key", "test-token"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "data": [
                {"id": "wf-1", "name": "Alpha"},
                {"id": "wf-2", "name": "Beta"}
            ]
        })))
        .mount(&server)
        .await;

    Mock::given(method("GET"))
        .and(path("/api/v1/workflows/wf-1"))
        .and(header("x-n8n-api-key", "test-token"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "data": workflow_fixture("wf-1", "Alpha", false)
        })))
        .mount(&server)
        .await;

    Mock::given(method("GET"))
        .and(path("/api/v1/workflows/wf-2"))
        .and(header("x-n8n-api-key", "test-token"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "data": workflow_fixture("wf-2", "Beta", true)
        })))
        .mount(&server)
        .await;

    let output = base_command(repo.path())
        .arg("pull")
        .arg("--all")
        .output()
        .expect("pull --all");

    assert!(
        output.status.success(),
        "stdout: {}",
        String::from_utf8_lossy(&output.stdout)
    );
    let envelope = parse_json(&output.stdout);
    assert_eq!(envelope["ok"], true);
    assert_eq!(envelope["command"], "pull");
    assert_eq!(envelope["data"]["total"], 2);
    assert_eq!(envelope["data"]["pulled"], 2);
    assert_eq!(envelope["data"]["unchanged"], 0);
    assert_eq!(envelope["data"]["failed"], 0);

    let results = envelope["data"]["results"]
        .as_array()
        .expect("results array");
    assert_eq!(results.len(), 2);
    assert_eq!(results[0]["status"], "pulled");
    assert_eq!(results[1]["status"], "pulled");
}

#[tokio::test]
async fn pull_all_json_skips_unchanged_workflows() {
    let server = MockServer::start().await;
    let repo = tempdir().expect("tempdir");
    write_repo(repo.path(), &server.uri());

    Mock::given(method("GET"))
        .and(path("/api/v1/workflows"))
        .and(header("x-n8n-api-key", "test-token"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "data": [
                {"id": "wf-1", "name": "Alpha"},
                {"id": "wf-2", "name": "Beta"}
            ]
        })))
        .expect(2)
        .mount(&server)
        .await;

    Mock::given(method("GET"))
        .and(path("/api/v1/workflows/wf-1"))
        .and(header("x-n8n-api-key", "test-token"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "data": workflow_fixture("wf-1", "Alpha", false)
        })))
        .mount(&server)
        .await;

    Mock::given(method("GET"))
        .and(path("/api/v1/workflows/wf-2"))
        .and(header("x-n8n-api-key", "test-token"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "data": workflow_fixture("wf-2", "Beta", true)
        })))
        .mount(&server)
        .await;

    // First pull: everything is new
    let first = base_command(repo.path())
        .arg("pull")
        .arg("--all")
        .output()
        .expect("first pull --all");
    assert!(first.status.success());
    let first_envelope = parse_json(&first.stdout);
    assert_eq!(first_envelope["data"]["pulled"], 2);

    // Second pull: nothing changed, both should be unchanged
    let second = base_command(repo.path())
        .arg("pull")
        .arg("--all")
        .output()
        .expect("second pull --all");
    assert!(second.status.success());
    let second_envelope = parse_json(&second.stdout);
    assert_eq!(second_envelope["data"]["pulled"], 0);
    assert_eq!(second_envelope["data"]["unchanged"], 2);
}

#[tokio::test]
async fn pull_all_json_reports_partial_failure() {
    let server = MockServer::start().await;
    let repo = tempdir().expect("tempdir");
    write_repo(repo.path(), &server.uri());

    Mock::given(method("GET"))
        .and(path("/api/v1/workflows"))
        .and(header("x-n8n-api-key", "test-token"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "data": [
                {"id": "wf-1", "name": "Alpha"},
                {"id": "wf-2", "name": "Beta"}
            ]
        })))
        .mount(&server)
        .await;

    Mock::given(method("GET"))
        .and(path("/api/v1/workflows/wf-1"))
        .and(header("x-n8n-api-key", "test-token"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "data": workflow_fixture("wf-1", "Alpha", false)
        })))
        .mount(&server)
        .await;

    Mock::given(method("GET"))
        .and(path("/api/v1/workflows/wf-2"))
        .and(header("x-n8n-api-key", "test-token"))
        .respond_with(ResponseTemplate::new(500).set_body_json(json!({
            "message": "internal error"
        })))
        .mount(&server)
        .await;

    let output = base_command(repo.path())
        .arg("pull")
        .arg("--all")
        .output()
        .expect("pull --all partial failure");

    assert_eq!(output.status.code(), Some(6));
    let envelope = parse_json(&output.stdout);
    assert_eq!(envelope["ok"], true);
    assert_eq!(envelope["data"]["pulled"], 1);
    assert_eq!(envelope["data"]["failed"], 1);

    let results = envelope["data"]["results"].as_array().expect("results");
    let failed = results
        .iter()
        .find(|r| r["status"] == "failed")
        .expect("failed result");
    assert_eq!(failed["workflow_id"], "wf-2");
    assert!(!failed["error"].as_str().unwrap_or_default().is_empty());
}

#[tokio::test]
async fn pull_all_json_respects_active_filter() {
    let server = MockServer::start().await;
    let repo = tempdir().expect("tempdir");
    write_repo(repo.path(), &server.uri());

    Mock::given(method("GET"))
        .and(path("/api/v1/workflows"))
        .and(header("x-n8n-api-key", "test-token"))
        .and(query_param("active", "true"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "data": [
                {"id": "wf-1", "name": "Alpha"}
            ]
        })))
        .mount(&server)
        .await;

    Mock::given(method("GET"))
        .and(path("/api/v1/workflows/wf-1"))
        .and(header("x-n8n-api-key", "test-token"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "data": workflow_fixture("wf-1", "Alpha", true)
        })))
        .mount(&server)
        .await;

    let output = base_command(repo.path())
        .arg("pull")
        .arg("--all")
        .arg("--active")
        .output()
        .expect("pull --all --active");

    assert!(output.status.success());
    let envelope = parse_json(&output.stdout);
    assert_eq!(envelope["data"]["total"], 1);
    assert_eq!(envelope["data"]["pulled"], 1);
}

#[tokio::test]
async fn pull_without_identifier_or_all_returns_usage_error() {
    let server = MockServer::start().await;
    let repo = tempdir().expect("tempdir");
    write_repo(repo.path(), &server.uri());

    let output = base_command(repo.path())
        .arg("pull")
        .output()
        .expect("pull without args");

    assert_eq!(output.status.code(), Some(2));
    let envelope = parse_json(&output.stderr);
    assert_eq!(envelope["error"]["kind"], "usage");
}

#[tokio::test]
async fn pull_all_prune_removes_locally_tracked_workflows_deleted_remotely() {
    let server = MockServer::start().await;
    let repo = tempdir().expect("tempdir");
    write_repo(repo.path(), &server.uri());

    // Pre-populate two tracked workflows locally
    let wf1_path = write_tracked_workflow(repo.path(), "mock", "wf-1", "Alpha");
    // wf-2 is pulled for real, so its sidecar records the hash of what is on
    // disk; only an unedited file may be pruned.
    Mock::given(method("GET"))
        .and(path("/api/v1/workflows/wf-2"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "data": workflow_fixture("wf-2", "Beta", false)
        })))
        .up_to_n_times(1)
        .mount(&server)
        .await;
    base_command(repo.path())
        .arg("pull")
        .arg("wf-2")
        .assert()
        .success();
    let wf2_path = repo
        .path()
        .join("workflows")
        .join("beta--wf-2.workflow.json");
    assert!(wf1_path.exists());
    assert!(wf2_path.exists());

    // Remote only has wf-1; wf-2 has been deleted remotely
    Mock::given(method("GET"))
        .and(path("/api/v1/workflows"))
        .and(header("x-n8n-api-key", "test-token"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "data": [
                {"id": "wf-1", "name": "Alpha"}
            ]
        })))
        .mount(&server)
        .await;

    Mock::given(method("GET"))
        .and(path("/api/v1/workflows/wf-1"))
        .and(header("x-n8n-api-key", "test-token"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "data": workflow_fixture("wf-1", "Alpha", false)
        })))
        .mount(&server)
        .await;

    let output = base_command(repo.path())
        .arg("pull")
        .arg("--all")
        .arg("--prune")
        .output()
        .expect("pull --all --prune");

    assert!(
        output.status.success(),
        "stdout: {}",
        String::from_utf8_lossy(&output.stdout)
    );
    let envelope = parse_json(&output.stdout);
    assert_eq!(envelope["ok"], true);
    assert_eq!(envelope["data"]["pruned"], 1);

    let pruned = envelope["data"]["pruned_results"]
        .as_array()
        .expect("pruned_results array");
    assert_eq!(pruned.len(), 1);
    assert_eq!(pruned[0]["workflow_id"], "wf-2");

    // wf-2 files should be removed
    assert!(!wf2_path.exists());
    let wf2_meta = repo.path().join("workflows").join("beta--wf-2.meta.json");
    assert!(!wf2_meta.exists());
    let wf2_cache = repo
        .path()
        .join(".n8n")
        .join("cache")
        .join("mock--wf-2.workflow.json");
    assert!(!wf2_cache.exists());

    // wf-1 should still exist
    assert!(wf1_path.exists());
}

#[tokio::test]
async fn pull_all_without_prune_keeps_locally_tracked_workflows_deleted_remotely() {
    let server = MockServer::start().await;
    let repo = tempdir().expect("tempdir");
    write_repo(repo.path(), &server.uri());

    // Pre-populate two tracked workflows locally
    let wf1_path = write_tracked_workflow(repo.path(), "mock", "wf-1", "Alpha");
    let wf2_path = write_tracked_workflow(repo.path(), "mock", "wf-2", "Beta");
    assert!(wf1_path.exists());
    assert!(wf2_path.exists());

    // Remote only has wf-1; wf-2 has been deleted remotely
    Mock::given(method("GET"))
        .and(path("/api/v1/workflows"))
        .and(header("x-n8n-api-key", "test-token"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "data": [
                {"id": "wf-1", "name": "Alpha"}
            ]
        })))
        .mount(&server)
        .await;

    Mock::given(method("GET"))
        .and(path("/api/v1/workflows/wf-1"))
        .and(header("x-n8n-api-key", "test-token"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "data": workflow_fixture("wf-1", "Alpha", false)
        })))
        .mount(&server)
        .await;

    let output = base_command(repo.path())
        .arg("pull")
        .arg("--all")
        .output()
        .expect("pull --all without prune");

    assert!(
        output.status.success(),
        "stdout: {}",
        String::from_utf8_lossy(&output.stdout)
    );
    let envelope = parse_json(&output.stdout);
    assert_eq!(envelope["ok"], true);
    assert_eq!(envelope["data"]["pruned"], 0);
    assert_eq!(
        envelope["data"]["pruned_results"]
            .as_array()
            .expect("pruned_results array")
            .len(),
        0
    );

    // wf-2 files should still exist
    assert!(wf2_path.exists());
    let wf2_meta = repo.path().join("workflows").join("beta--wf-2.meta.json");
    assert!(wf2_meta.exists());
}

#[tokio::test]
async fn auth_test_json_verifies_token_against_api() {
    let server = MockServer::start().await;
    let repo = tempdir().expect("tempdir");
    write_repo(repo.path(), &server.uri());

    Mock::given(method("GET"))
        .and(path("/api/v1/workflows"))
        .and(header("x-n8n-api-key", "test-token"))
        .and(query_param("limit", "1"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "data": [
                {"id": "wf-1", "name": "Example Workflow", "active": true}
            ],
            "nextCursor": null
        })))
        .mount(&server)
        .await;

    let output = base_command(repo.path())
        .arg("auth")
        .arg("test")
        .arg("mock")
        .output()
        .expect("run auth test");

    assert!(output.status.success());
    let envelope = parse_json(&output.stdout);
    assert_eq!(envelope["ok"], true);
    assert_eq!(envelope["command"], "auth");
    assert_eq!(envelope["data"]["alias"], "mock");
    assert_eq!(envelope["data"]["token_source"], "env");
    assert_eq!(envelope["data"]["reachable"], true);
    assert_eq!(envelope["data"]["sample_count"], 1);
}

#[tokio::test]
async fn auth_test_json_verifies_token_with_empty_workflow_list() {
    let server = MockServer::start().await;
    let repo = tempdir().expect("tempdir");
    write_repo(repo.path(), &server.uri());

    Mock::given(method("GET"))
        .and(path("/api/v1/workflows"))
        .and(header("x-n8n-api-key", "test-token"))
        .and(query_param("limit", "1"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "data": [],
            "nextCursor": null
        })))
        .mount(&server)
        .await;

    let output = base_command(repo.path())
        .arg("auth")
        .arg("test")
        .arg("mock")
        .output()
        .expect("run auth test empty");

    assert!(output.status.success());
    let envelope = parse_json(&output.stdout);
    assert_eq!(envelope["ok"], true);
    assert_eq!(envelope["data"]["reachable"], true);
    assert_eq!(envelope["data"]["sample_count"], 0);
}

#[tokio::test]
async fn auth_test_json_fails_when_api_returns_unauthorized() {
    let server = MockServer::start().await;
    let repo = tempdir().expect("tempdir");
    write_repo(repo.path(), &server.uri());

    Mock::given(method("GET"))
        .and(path("/api/v1/workflows"))
        .respond_with(ResponseTemplate::new(401).set_body_json(json!({
            "code": 401,
            "message": "Unauthorized"
        })))
        .mount(&server)
        .await;

    let output = base_command(repo.path())
        .arg("auth")
        .arg("test")
        .arg("mock")
        .output()
        .expect("run auth test unauthorized");

    assert!(!output.status.success());
    let envelope = parse_json(&output.stderr);
    assert!(envelope["error"]["kind"].as_str().is_some());
}

// Without a reachable keyring the store cannot tell absent from present, so
// "missing" is only observable where a keyring answers; the macOS keychain
// always does.
#[cfg(target_os = "macos")]
#[tokio::test]
async fn auth_list_json_reports_token_missing_when_no_env_var_set() {
    let repo = tempdir().expect("tempdir");
    write_repo(repo.path(), "https://example.test");

    // Run without the default N8NC_TOKEN_MOCK env var by clearing it.
    let output = base_command(repo.path())
        .env_remove("N8NC_TOKEN_MOCK")
        .arg("auth")
        .arg("list")
        .output()
        .expect("run auth list without token env");

    assert!(output.status.success());
    let envelope = parse_json(&output.stdout);
    assert_eq!(envelope["ok"], true);
    assert_eq!(envelope["data"]["instances"][0]["token_source"], "missing");
    assert_eq!(
        envelope["data"]["instances"][0]["session_cookie_source"],
        "missing"
    );
    assert_eq!(
        envelope["data"]["instances"][0]["browser_id_source"],
        "missing"
    );
    assert_eq!(envelope["data"]["instances"][0]["session_ready"], false);
}

#[tokio::test]
async fn auth_list_json_reports_token_source_as_env() {
    let repo = tempdir().expect("tempdir");
    write_repo(repo.path(), "https://example.test");

    // base_command sets N8NC_TOKEN_MOCK=test-token, so token_source must be "env".
    let output = base_command(repo.path())
        .arg("auth")
        .arg("list")
        .output()
        .expect("run auth list with token");

    assert!(output.status.success());
    let envelope = parse_json(&output.stdout);
    assert_eq!(envelope["ok"], true);
    assert_eq!(envelope["data"]["instances"][0]["alias"], "mock");
    assert_eq!(envelope["data"]["instances"][0]["token_source"], "env");
    // Test runs on Linux have no reachable keyring (see base_command).
    let unset = if cfg!(target_os = "linux") {
        "unavailable"
    } else {
        "missing"
    };
    assert_eq!(
        envelope["data"]["instances"][0]["session_cookie_source"],
        unset
    );
    assert_eq!(envelope["data"]["instances"][0]["session_ready"], false);
}

#[tokio::test]
async fn auth_session_test_json_fails_without_session_credentials() {
    let repo = tempdir().expect("tempdir");
    write_repo(repo.path(), "https://example.test");

    let output = base_command(repo.path())
        .arg("auth")
        .arg("session")
        .arg("test")
        .arg("mock")
        .output()
        .expect("run auth session test without creds");

    assert!(!output.status.success());
    let envelope = parse_json(&output.stderr);
    assert!(envelope["error"]["kind"].as_str().is_some());
}

#[tokio::test]
async fn init_creates_repo_layout_and_config() {
    let dir = tempdir().expect("tempdir");
    let root = dir.path();

    let output = Command::cargo_bin("n8nc")
        .expect("n8nc binary")
        .arg("--json")
        .arg("--repo-root")
        .arg(root)
        .arg("init")
        .arg("--instance")
        .arg("prod")
        .arg("--url")
        .arg("https://example.com")
        .output()
        .expect("run init");

    assert!(output.status.success(), "init failed: {:?}", output);
    let envelope = parse_json(&output.stdout);
    assert_eq!(envelope["ok"], true);
    assert_eq!(envelope["command"], "init");

    let config_path = root.join("n8n.toml");
    assert!(config_path.exists(), "n8n.toml should exist");
    let config_content = fs::read_to_string(&config_path).expect("read n8n.toml");
    assert!(
        config_content.contains("prod"),
        "config should reference the instance name"
    );
    assert!(
        config_content.contains("https://example.com"),
        "config should contain the base URL"
    );

    assert!(
        root.join("workflows").is_dir(),
        "workflows/ directory should exist"
    );
    assert!(
        root.join(".n8n").join("cache").is_dir(),
        ".n8n/cache/ directory should exist"
    );
}

#[test]
fn init_keeps_a_query_that_ends_in_a_slash() {
    let dir = tempdir().expect("tempdir");

    let output = Command::cargo_bin("n8nc")
        .expect("n8nc binary")
        .arg("--json")
        .arg("--repo-root")
        .arg(dir.path())
        .arg("init")
        .arg("--instance")
        .arg("prod")
        .arg("--url")
        .arg("https://example.com/team/?tenant=team/")
        .output()
        .expect("run init");

    assert!(output.status.success(), "init failed: {:?}", output);
    let config = fs::read_to_string(dir.path().join("n8n.toml")).expect("read n8n.toml");
    assert!(
        config.contains("base_url = \"https://example.com/team?tenant=team/\""),
        "{config}"
    );
}

#[tokio::test]
async fn get_json_returns_workflow_data() {
    let server = MockServer::start().await;
    let repo = tempdir().expect("tempdir");
    write_repo(repo.path(), &server.uri());

    Mock::given(method("GET"))
        .and(path("/api/v1/workflows/wf-42"))
        .and(header("x-n8n-api-key", "test-token"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "data": {
                "id": "wf-42",
                "name": "My Workflow",
                "active": false,
                "nodes": [],
                "connections": {}
            }
        })))
        .mount(&server)
        .await;

    let output = base_command(repo.path())
        .arg("get")
        .arg("wf-42")
        .arg("--instance")
        .arg("mock")
        .output()
        .expect("run get");

    assert!(output.status.success());
    let envelope = parse_json(&output.stdout);
    assert_eq!(envelope["ok"], true);
    assert_eq!(envelope["command"], "get");
    assert_eq!(envelope["data"]["workflow"]["id"], "wf-42");
    assert_eq!(envelope["data"]["workflow"]["name"], "My Workflow");
}

#[tokio::test]
async fn activate_json_waits_for_remote_state_and_updates_tracked_file() {
    let server = MockServer::start().await;
    let repo = tempdir().expect("tempdir");
    write_repo(repo.path(), &server.uri());
    let tracked_path = write_tracked_workflow(repo.path(), "mock", "wf-1", "Activate Me");
    fs::write(
        &tracked_path,
        serde_json::to_string_pretty(&json!({
            "id": "wf-1",
            "name": "Activate Me",
            "active": false,
            "settings": {},
            "nodes": [],
            "connections": {}
        }))
        .expect("serialize tracked workflow"),
    )
    .expect("write tracked workflow");
    mark_as_pulled(repo.path(), &tracked_path);

    let calls = Arc::new(AtomicUsize::new(0));
    Mock::given(method("GET"))
        .and(path("/api/v1/workflows/wf-1"))
        .and(header("x-n8n-api-key", "test-token"))
        .respond_with(JsonSequenceResponder {
            calls: calls.clone(),
            responses: vec![
                json!({
                    "data": {
                        "id": "wf-1",
                        "name": "Activate Me",
                        "active": false,
                        "settings": {},
                        "nodes": [],
                        "connections": {}
                    }
                }),
                json!({
                    "data": {
                        "id": "wf-1",
                        "name": "Activate Me",
                        "active": false,
                        "settings": {},
                        "nodes": [],
                        "connections": {}
                    }
                }),
                json!({
                    "data": {
                        "id": "wf-1",
                        "name": "Activate Me",
                        "active": true,
                        "settings": {},
                        "nodes": [],
                        "connections": {}
                    }
                }),
            ],
        })
        .mount(&server)
        .await;

    Mock::given(method("POST"))
        .and(path("/api/v1/workflows/wf-1/activate"))
        .and(header("x-n8n-api-key", "test-token"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({})))
        .expect(1)
        .mount(&server)
        .await;

    let output = base_command(repo.path())
        .arg("activate")
        .arg("wf-1")
        .output()
        .expect("run activate");

    assert!(output.status.success());
    let envelope = parse_json(&output.stdout);
    assert_eq!(envelope["ok"], true);
    assert_eq!(envelope["data"]["active"], true);
    assert_eq!(envelope["data"]["workflow_id"], "wf-1");

    let tracked = read_json_file(&tracked_path);
    assert_eq!(tracked["active"], true);
}

#[tokio::test]
async fn fmt_json_formats_workflow_files_in_place() {
    let repo = tempdir().expect("tempdir");
    write_repo(repo.path(), "https://example.test");

    // Write a workflow file with non-canonical key ordering and no trailing newline.
    let workflow_path = repo.path().join("workflows").join("example.workflow.json");
    fs::write(
        &workflow_path,
        r#"{"connections":{},"active":false,"nodes":[],"name":"Example","id":"wf-1"}"#,
    )
    .expect("write workflow");

    let output = base_command(repo.path())
        .arg("fmt")
        .output()
        .expect("run fmt");

    assert!(output.status.success());
    let envelope = parse_json(&output.stdout);
    assert_eq!(envelope["ok"], true);
    assert_eq!(envelope["command"], "fmt");
    let changed = envelope["data"]["changed"]
        .as_array()
        .expect("changed array");
    assert_eq!(changed.len(), 1, "one file should have been formatted");

    let reformatted = fs::read_to_string(&workflow_path).expect("read formatted file");
    assert!(
        reformatted.ends_with('\n'),
        "formatted file should end with a newline"
    );
    // After formatting the file content must be valid JSON.
    let _: Value = serde_json::from_str(&reformatted).expect("formatted file should be valid JSON");
}

#[tokio::test]
async fn fmt_check_returns_nonzero_when_formatting_needed() {
    let repo = tempdir().expect("tempdir");
    write_repo(repo.path(), "https://example.test");

    let workflow_path = repo
        .path()
        .join("workflows")
        .join("unformatted.workflow.json");
    fs::write(
        &workflow_path,
        r#"{"connections":{},"nodes":[],"name":"Unformatted","id":"wf-2","active":false}"#,
    )
    .expect("write unformatted workflow");

    let output = base_command(repo.path())
        .arg("fmt")
        .arg("--check")
        .output()
        .expect("run fmt --check");

    assert!(
        !output.status.success(),
        "fmt --check should fail when files need formatting"
    );
    let envelope = parse_json(&output.stderr);
    assert!(envelope["error"]["kind"].as_str().is_some());

    // The file must be unchanged — --check must not modify files.
    let content_after = fs::read_to_string(&workflow_path).expect("read file after check");
    assert_eq!(
        content_after,
        r#"{"connections":{},"nodes":[],"name":"Unformatted","id":"wf-2","active":false}"#,
        "fmt --check must not modify files"
    );
}

#[tokio::test]
async fn archive_success() {
    let server = MockServer::start().await;
    let dir = tempdir().unwrap();
    write_repo(dir.path(), &server.uri());

    Mock::given(method("GET"))
        .and(path("/api/v1/workflows/wf-1"))
        .and(header("X-N8N-API-KEY", "test-token"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "id": "wf-1",
            "name": "Test Workflow",
            "active": true,
            "isArchived": false,
            "settings": {},
            "nodes": [],
            "connections": {}
        })))
        .mount(&server)
        .await;

    Mock::given(method("POST"))
        .and(path("/rest/workflows/wf-1/archive"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({})))
        .mount(&server)
        .await;

    let output = base_command(dir.path())
        .env("N8NC_SESSION_COOKIE_MOCK", "test-session-cookie")
        .env("N8NC_BROWSER_ID_MOCK", "test-browser-id")
        .arg("archive")
        .arg("wf-1")
        .output()
        .expect("run archive");

    assert!(output.status.success());
    let json = parse_json(&output.stdout);
    assert_eq!(json["ok"], true);
    assert_eq!(json["data"]["action"], "archive");
    assert_eq!(json["data"]["workflow_id"], "wf-1");
    assert_eq!(json["data"]["active_before"], true);
}

#[tokio::test]
async fn unarchive_success() {
    let server = MockServer::start().await;
    let dir = tempdir().unwrap();
    write_repo(dir.path(), &server.uri());

    Mock::given(method("GET"))
        .and(path("/api/v1/workflows/wf-1"))
        .and(header("X-N8N-API-KEY", "test-token"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "id": "wf-1",
            "name": "Test Workflow",
            "active": false,
            "isArchived": true,
            "settings": {},
            "nodes": [],
            "connections": {}
        })))
        .mount(&server)
        .await;

    Mock::given(method("POST"))
        .and(path("/rest/workflows/wf-1/unarchive"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({})))
        .mount(&server)
        .await;

    let output = base_command(dir.path())
        .env("N8NC_SESSION_COOKIE_MOCK", "test-session-cookie")
        .env("N8NC_BROWSER_ID_MOCK", "test-browser-id")
        .arg("unarchive")
        .arg("wf-1")
        .output()
        .expect("run unarchive");

    assert!(output.status.success());
    let json = parse_json(&output.stdout);
    assert_eq!(json["ok"], true);
    assert_eq!(json["data"]["action"], "unarchive");
    assert_eq!(json["data"]["workflow_id"], "wf-1");
    assert_eq!(json["data"]["active_before"], false);
}

#[tokio::test]
async fn archive_requires_session_auth() {
    let server = MockServer::start().await;
    let dir = tempdir().unwrap();
    write_repo(dir.path(), &server.uri());

    Mock::given(method("GET"))
        .and(path("/api/v1/workflows/wf-1"))
        .and(header("X-N8N-API-KEY", "test-token"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "id": "wf-1",
            "name": "Test Workflow",
            "active": true,
            "isArchived": false,
            "settings": {},
            "nodes": [],
            "connections": {}
        })))
        .mount(&server)
        .await;

    // No session cookie env vars set — should fail with auth error
    let output = base_command(dir.path())
        .arg("archive")
        .arg("wf-1")
        .output()
        .expect("run archive");

    assert!(!output.status.success());
    let json = parse_json(&output.stderr);
    assert!(
        json["error"]["message"]
            .as_str()
            .unwrap()
            .to_lowercase()
            .contains("session")
    );
}

#[tokio::test]
async fn archive_not_found() {
    let server = MockServer::start().await;
    let dir = tempdir().unwrap();
    write_repo(dir.path(), &server.uri());

    Mock::given(method("GET"))
        .and(path("/api/v1/workflows/wf-missing"))
        .respond_with(ResponseTemplate::new(404))
        .mount(&server)
        .await;

    Mock::given(method("GET"))
        .and(path("/api/v1/workflows"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "data": [],
            "nextCursor": null
        })))
        .mount(&server)
        .await;

    let output = base_command(dir.path())
        .env("N8NC_SESSION_COOKIE_MOCK", "test-session-cookie")
        .env("N8NC_BROWSER_ID_MOCK", "test-browser-id")
        .arg("archive")
        .arg("wf-missing")
        .output()
        .expect("run archive");

    assert!(!output.status.success());
    assert!(output.stdout.is_empty(), "errors go to stderr, not stdout");
    let json = parse_json(&output.stderr);
    assert!(json["error"]["kind"].as_str().is_some());
}

#[tokio::test]
async fn archive_already_archived() {
    let server = MockServer::start().await;
    let dir = tempdir().unwrap();
    write_repo(dir.path(), &server.uri());

    Mock::given(method("GET"))
        .and(path("/api/v1/workflows/wf-1"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "id": "wf-1",
            "name": "Test",
            "active": false,
            "isArchived": true,
            "settings": {},
            "nodes": [],
            "connections": {}
        })))
        .mount(&server)
        .await;

    let output = base_command(dir.path())
        .env("N8NC_SESSION_COOKIE_MOCK", "test-session-cookie")
        .env("N8NC_BROWSER_ID_MOCK", "test-browser-id")
        .arg("archive")
        .arg("wf-1")
        .output()
        .expect("run archive");

    assert!(output.status.success());
    let json = parse_json(&output.stdout);
    assert_eq!(json["ok"], true);
    assert_eq!(json["data"]["already_archived"], true);
}

fn write_repo_with_execute_command(
    root: &Path,
    base_url: &str,
    alias: &str,
    program: &Path,
    args: &[&str],
    stdin_json: bool,
) {
    fs::create_dir_all(root.join("workflows")).expect("workflow dir");
    fs::create_dir_all(root.join(".n8n").join("cache")).expect("cache dir");
    let args = args
        .iter()
        .map(|value| format!("\"{}\"", value.replace('\\', "\\\\").replace('"', "\\\"")))
        .collect::<Vec<_>>()
        .join(", ");
    let config = format!(
        r#"schema_version = 1
default_instance = "{alias}"
workflow_dir = "workflows"

[instances.{alias}]
base_url = "{base_url}"
api_version = "v1"

[instances.{alias}.execute]
backend = "command"
program = "{program}"
stdin_json = {stdin_json}
args = [{args}]
"#,
        program = program.display(),
    );
    fs::write(root.join("n8n.toml"), config).expect("write n8n.toml");
}

fn rest_session_cookie(browser_id: &str) -> String {
    let payload = json!({ "browserId": browser_id }).to_string();
    format!(
        "n8n-auth=header.{}.sig",
        URL_SAFE_NO_PAD.encode(payload.as_bytes())
    )
}

fn write_execute_backend_script(root: &Path) -> PathBuf {
    let script_path = root.join("mock-execute-backend.sh");
    let script = r#"#!/bin/sh
set -eu
if [ -n "${N8NC_TEST_CAPTURE:-}" ]; then
  cat > "$N8NC_TEST_CAPTURE"
else
  cat > /dev/null
fi
printf '{"workflow_id":"%s","workflow_name":"%s","instance_alias":"%s","argv":["%s","%s","%s"]}\n' \
  "${N8NC_EXECUTE_WORKFLOW_ID:-}" \
  "${N8NC_EXECUTE_WORKFLOW_NAME:-}" \
  "${N8NC_EXECUTE_INSTANCE_ALIAS:-}" \
  "${1:-}" \
  "${2:-}" \
  "${3:-}"
"#;
    fs::write(&script_path, script).expect("write execute backend script");
    #[cfg(unix)]
    {
        let mut permissions = fs::metadata(&script_path)
            .expect("script metadata")
            .permissions();
        permissions.set_mode(0o755);
        fs::set_permissions(&script_path, permissions).expect("chmod execute backend script");
    }
    script_path
}

fn workflow_with_sensitive_literal() -> Value {
    json!({
        "id": "wf-sensitive",
        "name": "Sensitive Workflow",
        "nodes": [
            {
                "name": "HTTP Request",
                "parameters": {
                    "password": "super-secret-value"
                }
            }
        ],
        "connections": {}
    })
}

fn read_json_file(path: &Path) -> Value {
    serde_json::from_str(&fs::read_to_string(path).expect("read json file"))
        .expect("parse json file")
}

fn parse_json_lines(bytes: &[u8]) -> Vec<Value> {
    std::str::from_utf8(bytes)
        .expect("utf8 output")
        .lines()
        .map(|line| serde_json::from_str(line).expect("valid json line"))
        .collect()
}

// ---------------------------------------------------------------------------
// search
// ---------------------------------------------------------------------------

fn write_workflow_file(root: &Path, filename: &str, workflow: &Value) {
    let workflow_dir = root.join("workflows");
    fs::create_dir_all(&workflow_dir).expect("create workflows dir");
    fs::write(
        workflow_dir.join(filename),
        serde_json::to_string_pretty(workflow).expect("serialize workflow"),
    )
    .expect("write workflow file");
}

#[test]
fn search_text_finds_matching_node() {
    let dir = tempdir().unwrap();
    write_repo(dir.path(), "http://localhost:1234");

    let workflow = json!({
        "id": "wf-42",
        "name": "Order Processor",
        "active": false,
        "nodes": [
            {
                "name": "HTTP Request",
                "type": "n8n-nodes-base.httpRequest",
                "parameters": {
                    "url": "https://api.example.com/orders",
                    "method": "GET"
                }
            }
        ],
        "connections": {}
    });
    write_workflow_file(
        dir.path(),
        "order-processor--wf-42.workflow.json",
        &workflow,
    );

    let output = base_command(dir.path())
        .args(["search", "example.com"])
        .output()
        .expect("run search");

    assert!(output.status.success(), "exit 0");
    let json = parse_json(output.stdout.as_slice());
    assert_eq!(json["ok"], true);
    assert_eq!(json["command"], "search");
    assert_eq!(json["data"]["workflows_matched"], 1);
    assert!(json["data"]["total_matches"].as_u64().unwrap() >= 1);

    let results = json["data"]["results"].as_array().unwrap();
    assert_eq!(results.len(), 1);
    assert_eq!(results[0]["workflow_name"], "Order Processor");

    let matches = results[0]["matches"].as_array().unwrap();
    assert!(
        matches
            .iter()
            .any(|m| m["value"].as_str().unwrap().contains("example.com")),
        "should find example.com in matches"
    );
}

#[test]
fn search_node_type_filter() {
    let dir = tempdir().unwrap();
    write_repo(dir.path(), "http://localhost:1234");

    let workflow = json!({
        "id": "wf-10",
        "name": "Webhook Flow",
        "active": false,
        "nodes": [
            {
                "name": "Webhook",
                "type": "n8n-nodes-base.webhook",
                "parameters": {"path": "/hook"}
            },
            {
                "name": "Code",
                "type": "n8n-nodes-base.code",
                "parameters": {}
            }
        ],
        "connections": {}
    });
    write_workflow_file(dir.path(), "webhook-flow--wf-10.workflow.json", &workflow);

    let output = base_command(dir.path())
        .args(["search", "--node-type", "webhook"])
        .output()
        .expect("run search");

    assert!(output.status.success(), "exit 0");
    let json = parse_json(output.stdout.as_slice());
    assert_eq!(json["data"]["total_matches"], 1);

    let matches = json["data"]["results"][0]["matches"].as_array().unwrap();
    assert_eq!(matches[0]["node_name"], "Webhook");
    assert_eq!(matches[0]["node_type"], "n8n-nodes-base.webhook");
}

#[test]
fn search_credential_filter() {
    let dir = tempdir().unwrap();
    write_repo(dir.path(), "http://localhost:1234");

    let workflow = json!({
        "id": "wf-20",
        "name": "Slack Notifier",
        "active": false,
        "nodes": [
            {
                "name": "Send Message",
                "type": "n8n-nodes-base.slack",
                "parameters": {"channel": "#general"},
                "credentials": {
                    "slackApi": {
                        "id": "cred-1",
                        "name": "Slack Production"
                    }
                }
            }
        ],
        "connections": {}
    });
    write_workflow_file(dir.path(), "slack-notifier--wf-20.workflow.json", &workflow);

    let output = base_command(dir.path())
        .args(["search", "--credential", "Slack"])
        .output()
        .expect("run search");

    assert!(output.status.success(), "exit 0");
    let json = parse_json(output.stdout.as_slice());
    assert_eq!(json["data"]["total_matches"], 1);
    assert_eq!(
        json["data"]["results"][0]["matches"][0]["node_name"],
        "Send Message"
    );
}

#[test]
fn search_expression_filter() {
    let dir = tempdir().unwrap();
    write_repo(dir.path(), "http://localhost:1234");

    let workflow = json!({
        "id": "wf-30",
        "name": "Expression Flow",
        "active": false,
        "nodes": [
            {
                "name": "Set",
                "type": "n8n-nodes-base.set",
                "parameters": {
                    "email": "={{ $json.email }}",
                    "static_field": "hello"
                }
            }
        ],
        "connections": {}
    });
    write_workflow_file(
        dir.path(),
        "expression-flow--wf-30.workflow.json",
        &workflow,
    );

    let output = base_command(dir.path())
        .args(["search", "--expression", "json.email"])
        .output()
        .expect("run search");

    assert!(output.status.success(), "exit 0");
    let json = parse_json(output.stdout.as_slice());
    assert_eq!(json["data"]["total_matches"], 1);
    assert_eq!(json["data"]["results"][0]["matches"][0]["node_name"], "Set");
}

#[test]
fn search_no_matches_exit_11() {
    let dir = tempdir().unwrap();
    write_repo(dir.path(), "http://localhost:1234");

    let workflow = json!({
        "id": "wf-1",
        "name": "Simple",
        "active": false,
        "nodes": [],
        "connections": {}
    });
    write_workflow_file(dir.path(), "simple--wf-1.workflow.json", &workflow);

    let output = base_command(dir.path())
        .args(["search", "nonexistent-xyz-pattern"])
        .output()
        .expect("run search");

    assert_eq!(output.status.code(), Some(11));
    let json = parse_json(output.stderr.as_slice());
    assert_eq!(json["error"]["kind"], "not_found");
}

#[test]
fn search_no_query_or_filters_exit_2() {
    let dir = tempdir().unwrap();
    write_repo(dir.path(), "http://localhost:1234");

    let output = base_command(dir.path())
        .args(["search"])
        .output()
        .expect("run search");

    assert_eq!(output.status.code(), Some(2));
    let json = parse_json(output.stderr.as_slice());
    assert_eq!(json["error"]["kind"], "usage");
}

#[test]
fn search_combined_filters() {
    let dir = tempdir().unwrap();
    write_repo(dir.path(), "http://localhost:1234");

    let workflow = json!({
        "id": "wf-50",
        "name": "Multi Filter",
        "active": false,
        "nodes": [
            {
                "name": "HTTP Node",
                "type": "n8n-nodes-base.httpRequest",
                "parameters": {
                    "url": "https://api.example.com"
                }
            },
            {
                "name": "Webhook Node",
                "type": "n8n-nodes-base.webhook",
                "parameters": {
                    "path": "/api.example.com"
                }
            }
        ],
        "connections": {}
    });
    write_workflow_file(dir.path(), "multi-filter--wf-50.workflow.json", &workflow);

    // Searching for "example.com" + --node-type "httpRequest" should only match the HTTP node
    let output = base_command(dir.path())
        .args(["search", "example.com", "--node-type", "httpRequest"])
        .output()
        .expect("run search");

    assert!(output.status.success(), "exit 0");
    let json = parse_json(output.stdout.as_slice());
    let matches = json["data"]["results"][0]["matches"].as_array().unwrap();
    assert!(
        matches
            .iter()
            .all(|m| m["node_type"].as_str().unwrap().contains("httpRequest")),
        "all matches should be httpRequest nodes"
    );
}

#[test]
fn search_case_sensitive() {
    let dir = tempdir().unwrap();
    write_repo(dir.path(), "http://localhost:1234");

    let workflow = json!({
        "id": "wf-60",
        "name": "Case Test",
        "active": false,
        "nodes": [
            {
                "name": "HTTP Request",
                "type": "n8n-nodes-base.httpRequest",
                "parameters": {
                    "url": "https://API.Example.COM/data"
                }
            }
        ],
        "connections": {}
    });
    write_workflow_file(dir.path(), "case-test--wf-60.workflow.json", &workflow);

    // Case-insensitive (default) should match
    let output = base_command(dir.path())
        .args(["search", "api.example.com"])
        .output()
        .expect("run search case insensitive");
    assert!(output.status.success(), "case-insensitive should match");

    // Case-sensitive should NOT match (wrong case)
    let output = base_command(dir.path())
        .args(["search", "api.example.com", "--case-sensitive"])
        .output()
        .expect("run search case sensitive");
    assert_eq!(
        output.status.code(),
        Some(11),
        "case-sensitive should not match lowercase query against uppercase URL"
    );

    // Case-sensitive with correct case SHOULD match
    let output = base_command(dir.path())
        .args(["search", "API.Example.COM", "--case-sensitive"])
        .output()
        .expect("run search case sensitive exact");
    assert!(
        output.status.success(),
        "case-sensitive with exact case should match"
    );
}

// ---------------------------------------------------------------------------
// runs stats
// ---------------------------------------------------------------------------

#[tokio::test]
async fn runs_stats_basic() {
    let server = MockServer::start().await;
    let repo = tempdir().expect("tempdir");
    write_repo(repo.path(), &server.uri());

    Mock::given(method("GET"))
        .and(path("/api/v1/executions"))
        .and(header("x-n8n-api-key", "test-token"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "data": [
                {
                    "id": "101",
                    "workflowId": "wf-1",
                    "status": "success",
                    "mode": "trigger",
                    "startedAt": "2026-03-26T12:00:00.000Z",
                    "stoppedAt": "2026-03-26T12:00:00.250Z"
                },
                {
                    "id": "102",
                    "workflowId": "wf-1",
                    "status": "success",
                    "mode": "trigger",
                    "startedAt": "2026-03-26T12:01:00.000Z",
                    "stoppedAt": "2026-03-26T12:01:00.750Z"
                },
                {
                    "id": "103",
                    "workflowId": "wf-1",
                    "status": "error",
                    "mode": "manual",
                    "startedAt": "2026-03-26T12:02:00.000Z",
                    "stoppedAt": "2026-03-26T12:02:01.000Z"
                }
            ]
        })))
        .mount(&server)
        .await;

    let output = base_command(repo.path())
        .arg("runs")
        .arg("stats")
        .arg("--instance")
        .arg("mock")
        .arg("--since")
        .arg("2026-03-26T00:00:00Z")
        .output()
        .expect("run runs stats");

    assert!(output.status.success());
    let envelope = parse_json(&output.stdout);
    assert_eq!(envelope["ok"], true);
    assert_eq!(envelope["command"], "runs");
    assert_eq!(envelope["data"]["total"], 3);
    assert_eq!(envelope["data"]["succeeded"], 2);
    assert_eq!(envelope["data"]["failed"], 1);
    assert_eq!(envelope["data"]["running"], 0);
    assert_eq!(envelope["data"]["waiting"], 0);
    assert_eq!(envelope["data"]["capped"], false);
    assert_eq!(
        envelope["data"]["period"],
        "since 2026-03-26T00:00:00+00:00"
    );

    let rate = envelope["data"]["success_rate"].as_f64().unwrap();
    assert!((rate - 66.666).abs() < 1.0, "success_rate should be ~66.7%");

    let duration = &envelope["data"]["duration_ms"];
    assert_eq!(duration["min"], 250);
    assert_eq!(duration["max"], 1000);
    assert_eq!(duration["avg"], 666);
}

#[tokio::test]
async fn runs_stats_empty() {
    let server = MockServer::start().await;
    let repo = tempdir().expect("tempdir");
    write_repo(repo.path(), &server.uri());

    Mock::given(method("GET"))
        .and(path("/api/v1/executions"))
        .and(header("x-n8n-api-key", "test-token"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "data": []
        })))
        .mount(&server)
        .await;

    let output = base_command(repo.path())
        .arg("runs")
        .arg("stats")
        .arg("--instance")
        .arg("mock")
        .output()
        .expect("run runs stats empty");

    assert!(output.status.success());
    let envelope = parse_json(&output.stdout);
    assert_eq!(envelope["ok"], true);
    assert_eq!(envelope["data"]["total"], 0);
    assert_eq!(envelope["data"]["succeeded"], 0);
    assert_eq!(envelope["data"]["failed"], 0);
    assert_eq!(envelope["data"]["success_rate"], 0.0);
    assert!(envelope["data"]["duration_ms"].is_null());
    assert_eq!(envelope["data"]["period"], "last 24h");
}

#[tokio::test]
async fn runs_stats_for_workflow() {
    let server = MockServer::start().await;
    let repo = tempdir().expect("tempdir");
    write_repo(repo.path(), &server.uri());

    Mock::given(method("GET"))
        .and(path("/api/v1/executions"))
        .and(header("x-n8n-api-key", "test-token"))
        .and(query_param("workflowId", "wf-42"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "data": [
                {
                    "id": "200",
                    "workflowId": "wf-42",
                    "status": "success",
                    "mode": "trigger",
                    "startedAt": "2026-03-26T12:00:00.000Z",
                    "stoppedAt": "2026-03-26T12:00:02.000Z"
                }
            ]
        })))
        .mount(&server)
        .await;

    Mock::given(method("GET"))
        .and(path("/api/v1/workflows/wf-42"))
        .and(header("x-n8n-api-key", "test-token"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "data": {
                "id": "wf-42",
                "name": "Test Workflow"
            }
        })))
        .mount(&server)
        .await;

    let output = base_command(repo.path())
        .arg("runs")
        .arg("stats")
        .arg("--instance")
        .arg("mock")
        .arg("--since")
        .arg("2026-03-26T00:00:00Z")
        .arg("wf-42")
        .output()
        .expect("run runs stats for workflow");

    assert!(output.status.success());
    let envelope = parse_json(&output.stdout);
    assert_eq!(envelope["ok"], true);
    assert_eq!(envelope["data"]["total"], 1);
    assert_eq!(envelope["data"]["succeeded"], 1);
    assert_eq!(envelope["data"]["workflow_id"], "wf-42");
    assert_eq!(envelope["data"]["workflow_name"], "Test Workflow");
    assert_eq!(envelope["data"]["duration_ms"]["min"], 2000);
    assert_eq!(envelope["data"]["duration_ms"]["max"], 2000);
    assert_eq!(envelope["data"]["duration_ms"]["avg"], 2000);
}

// ---------------------------------------------------------------------------
// Lint
// ---------------------------------------------------------------------------

#[test]
fn lint_clean_workflow() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    write_repo(root, "http://unused:5678");

    let wf_path = root.join("workflows").join("clean--wf-1.workflow.json");
    std::fs::write(
        &wf_path,
        serde_json::to_string_pretty(&serde_json::json!({
            "id": "wf-1",
            "name": "Clean Workflow",
            "active": false,
            "nodes": [
                {
                    "name": "Start",
                    "type": "n8n-nodes-base.start",
                    "parameters": {}
                }
            ],
            "connections": {}
        }))
        .unwrap(),
    )
    .unwrap();

    let output = base_command(root).arg("lint").output().expect("run lint");

    assert!(output.status.success());
    let envelope = parse_json(&output.stdout);
    assert_eq!(envelope["ok"], true);
    assert_eq!(envelope["data"]["error_count"], 0);
}

#[test]
fn lint_with_warnings() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    write_repo(root, "http://unused:5678");

    let wf_path = root.join("workflows").join("warn--wf-2.workflow.json");
    std::fs::write(
        &wf_path,
        serde_json::to_string_pretty(&serde_json::json!({
            "id": "wf-2",
            "name": "Warn Workflow",
            "active": false,
            "nodes": [
                {
                    "name": "Paused Node",
                    "type": "n8n-nodes-base.set",
                    "disabled": true,
                    "parameters": {}
                }
            ],
            "connections": {}
        }))
        .unwrap(),
    )
    .unwrap();

    let output = base_command(root).arg("lint").output().expect("run lint");

    // Warnings don't cause failure
    assert!(output.status.success());
    let envelope = parse_json(&output.stdout);
    assert_eq!(envelope["ok"], true);
    assert_eq!(envelope["data"]["warning_count"], 1);
    assert_eq!(envelope["data"]["error_count"], 0);
}

#[test]
fn lint_with_errors() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();

    // Write repo with lint config that elevates no-disabled-nodes to error
    std::fs::create_dir_all(root.join("workflows")).unwrap();
    std::fs::create_dir_all(root.join(".n8n").join("cache")).unwrap();
    let config = r#"schema_version = 1
default_instance = "mock"
workflow_dir = "workflows"

[instances.mock]
base_url = "http://unused:5678"
api_version = "v1"

[lint]
no-disabled-nodes = "error"
"#;
    std::fs::write(root.join("n8n.toml"), config).unwrap();

    let wf_path = root.join("workflows").join("err--wf-3.workflow.json");
    std::fs::write(
        &wf_path,
        serde_json::to_string_pretty(&serde_json::json!({
            "id": "wf-3",
            "name": "Error Workflow",
            "active": false,
            "nodes": [
                {
                    "name": "Disabled",
                    "type": "n8n-nodes-base.set",
                    "disabled": true,
                    "parameters": {}
                }
            ],
            "connections": {}
        }))
        .unwrap(),
    )
    .unwrap();

    let output = base_command(root).arg("lint").output().expect("run lint");

    assert!(!output.status.success());
    let envelope = parse_json(&output.stdout);
    assert_eq!(envelope["ok"], true);
    assert_eq!(envelope["data"]["error_count"], 1);
}

#[test]
fn lint_rule_filter() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    write_repo(root, "http://unused:5678");

    let wf_path = root.join("workflows").join("multi--wf-4.workflow.json");
    std::fs::write(
        &wf_path,
        serde_json::to_string_pretty(&serde_json::json!({
            "id": "wf-4",
            "name": "Multi Issue",
            "active": false,
            "nodes": [
                {
                    "name": "HTTP Request",
                    "type": "n8n-nodes-base.httpRequest",
                    "disabled": true,
                    "parameters": { "url": "https://example.com" }
                }
            ],
            "connections": {}
        }))
        .unwrap(),
    )
    .unwrap();

    let output = base_command(root)
        .arg("lint")
        .arg("--rule")
        .arg("no-disabled-nodes")
        .output()
        .expect("run lint with rule filter");

    assert!(output.status.success());
    let envelope = parse_json(&output.stdout);
    assert_eq!(envelope["ok"], true);

    // Only no-disabled-nodes diagnostics should appear
    let results = envelope["data"]["results"].as_array().unwrap();
    for result in results {
        for diag in result["diagnostics"].as_array().unwrap() {
            assert_eq!(diag["rule"], "no-disabled-nodes");
        }
    }
}

#[test]
fn lint_no_config_uses_defaults() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    write_repo(root, "http://unused:5678");

    let wf_path = root.join("workflows").join("defaults--wf-5.workflow.json");
    std::fs::write(
        &wf_path,
        serde_json::to_string_pretty(&serde_json::json!({
            "id": "wf-5",
            "name": "Defaults Test",
            "active": false,
            "nodes": [
                {
                    "name": "Disabled",
                    "type": "n8n-nodes-base.set",
                    "disabled": true,
                    "parameters": {}
                }
            ],
            "connections": {}
        }))
        .unwrap(),
    )
    .unwrap();

    // No [lint] section in n8n.toml, defaults should apply
    let output = base_command(root)
        .arg("lint")
        .output()
        .expect("run lint with defaults");

    assert!(output.status.success());
    let envelope = parse_json(&output.stdout);
    assert_eq!(envelope["ok"], true);
    // no-disabled-nodes defaults to warn, so should produce a warning
    assert_eq!(envelope["data"]["warning_count"], 1);
    assert_eq!(envelope["data"]["error_count"], 0);
}

// ---------------------------------------------------------------------------
// Schema / auto-JSON / quiet tests
// ---------------------------------------------------------------------------

#[test]
fn schema_command_outputs_valid_json() {
    let output = Command::cargo_bin("n8nc")
        .expect("n8nc binary")
        .arg("schema")
        .output()
        .expect("run schema");

    assert!(output.status.success());
    let schema: Value = serde_json::from_slice(&output.stdout).expect("valid JSON from schema");
    assert_eq!(schema["name"], "n8nc");
    assert_eq!(schema["clispec"], "0.3");
    let commands = schema["commands"].as_array().expect("commands is an array");
    assert!(
        commands.len() > 20,
        "expected >20 leaf commands, got {}",
        commands.len()
    );
}

#[test]
fn push_all_with_verify_is_rejected() {
    let dir = tempdir().unwrap();
    let output = Command::cargo_bin("n8nc")
        .expect("n8nc binary")
        .current_dir(dir.path())
        .args(["--output", "json", "push", "--all", "--verify"])
        .output()
        .expect("run push --all --verify");

    assert!(
        !output.status.success(),
        "push --all --verify should be rejected"
    );
    let combined = format!(
        "{}{}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
    assert!(
        combined.contains("not supported with --all"),
        "expected a verify/--all guard error, got: {combined}"
    );
}

#[tokio::test]
async fn secret_extract_creates_credential_and_rewrites_node() {
    let server = MockServer::start().await;
    let repo = tempdir().expect("tempdir");
    write_repo(repo.path(), &server.uri());

    Mock::given(method("GET"))
        .and(path("/api/v1/workflows/wf-secret"))
        .and(header("x-n8n-api-key", "test-token"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "data": {
                "id": "wf-secret",
                "name": "Secret WF",
                "active": false,
                "tags": [],
                "nodes": [{
                    "id": "fetch",
                    "name": "Fetch",
                    "type": "n8n-nodes-base.httpRequest",
                    "typeVersion": 4.2,
                    "position": [0, 0],
                    "parameters": {
                        "url": "https://api.example.com",
                        "sendHeaders": true,
                        "headerParameters": {
                            "parameters": [
                                { "name": "Authorization", "value": "Bearer secret-token-123" }
                            ]
                        }
                    }
                }],
                "connections": {},
                "settings": {}
            }
        })))
        .mount(&server)
        .await;

    // Assert the exact payload sent to n8n so the production contract (the
    // credential shape n8n validates) is locked, including the default
    // credential name "<node> <header>".
    Mock::given(method("POST"))
        .and(path("/api/v1/credentials"))
        .and(header("x-n8n-api-key", "test-token"))
        .and(body_json(json!({
            "name": "Fetch Authorization",
            "type": "httpHeaderAuth",
            "data": { "name": "Authorization", "value": "Bearer secret-token-123" }
        })))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "data": { "id": "cred-xyz", "name": "Fetch Authorization", "type": "httpHeaderAuth" }
        })))
        .expect(1)
        .mount(&server)
        .await;

    let pull = base_command(repo.path())
        .arg("pull")
        .arg("wf-secret")
        .output()
        .expect("run pull");
    assert!(
        pull.status.success(),
        "pull failed: {}",
        String::from_utf8_lossy(&pull.stderr)
    );
    let workflow_path = parse_json(&pull.stdout)["data"]["workflow_path"]
        .as_str()
        .expect("workflow path")
        .to_string();

    let output = base_command(repo.path())
        .arg("secret")
        .arg("extract")
        .arg("wf-secret")
        .arg("Fetch")
        .output()
        .expect("run secret extract");
    assert!(
        output.status.success(),
        "secret extract failed: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    let envelope = parse_json(&output.stdout);
    assert_eq!(envelope["ok"], true);
    assert_eq!(envelope["data"]["credential"]["id"], "cred-xyz");
    assert_eq!(envelope["data"]["credential"]["type"], "httpHeaderAuth");

    // The local workflow now authenticates via the credential and the inline
    // Bearer token is gone.
    let workflow = read_json_file(Path::new(&workflow_path));
    let node = &workflow["nodes"][0];
    assert_eq!(
        node["parameters"]["authentication"],
        "genericCredentialType"
    );
    assert_eq!(node["parameters"]["genericAuthType"], "httpHeaderAuth");
    assert_eq!(node["credentials"]["httpHeaderAuth"]["id"], "cred-xyz");
    assert!(
        node["parameters"].get("headerParameters").is_none(),
        "the inline Authorization header should be removed"
    );
}

fn mount_secret_workflow_get(server_uri: &str) -> Value {
    json!({
        "data": {
            "id": "wf-secret",
            "name": "Secret WF",
            "active": false,
            "tags": [],
            "nodes": [{
                "id": "fetch",
                "name": "Fetch",
                "type": "n8n-nodes-base.httpRequest",
                "typeVersion": 4.2,
                "position": [0, 0],
                "parameters": {
                    "url": server_uri,
                    "sendHeaders": true,
                    "headerParameters": {
                        "parameters": [
                            { "name": "Authorization", "value": "Bearer secret-token-123" }
                        ]
                    }
                }
            }],
            "connections": {},
            "settings": {}
        }
    })
}

#[tokio::test]
async fn secret_extract_fails_without_credential_id_and_keeps_inline_header() {
    let server = MockServer::start().await;
    let repo = tempdir().expect("tempdir");
    write_repo(repo.path(), &server.uri());

    Mock::given(method("GET"))
        .and(path("/api/v1/workflows/wf-secret"))
        .and(header("x-n8n-api-key", "test-token"))
        .respond_with(
            ResponseTemplate::new(200)
                .set_body_json(mount_secret_workflow_get("https://api.example.com")),
        )
        .mount(&server)
        .await;

    // The server response omits the credential id.
    Mock::given(method("POST"))
        .and(path("/api/v1/credentials"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({ "data": {} })))
        .mount(&server)
        .await;

    let pull = base_command(repo.path())
        .arg("pull")
        .arg("wf-secret")
        .output()
        .expect("run pull");
    assert!(pull.status.success());
    let workflow_path = parse_json(&pull.stdout)["data"]["workflow_path"]
        .as_str()
        .expect("workflow path")
        .to_string();

    let output = base_command(repo.path())
        .arg("secret")
        .arg("extract")
        .arg("wf-secret")
        .arg("Fetch")
        .output()
        .expect("run secret extract");
    assert!(
        !output.status.success(),
        "secret extract should fail when the credential id is missing"
    );

    // The local workflow must be untouched: the inline header stays and no
    // credential is attached when creation did not yield an id.
    let workflow = read_json_file(Path::new(&workflow_path));
    let node = &workflow["nodes"][0];
    assert_eq!(
        node["parameters"]["headerParameters"]["parameters"][0]["name"],
        "Authorization"
    );
    assert!(
        node.get("credentials").is_none(),
        "no credential should be attached on failure"
    );
}

#[tokio::test]
async fn secret_extract_uses_custom_credential_name() {
    let server = MockServer::start().await;
    let repo = tempdir().expect("tempdir");
    write_repo(repo.path(), &server.uri());

    Mock::given(method("GET"))
        .and(path("/api/v1/workflows/wf-secret"))
        .and(header("x-n8n-api-key", "test-token"))
        .respond_with(
            ResponseTemplate::new(200)
                .set_body_json(mount_secret_workflow_get("https://api.example.com")),
        )
        .mount(&server)
        .await;

    // The custom --name must flow into the credential payload.
    Mock::given(method("POST"))
        .and(path("/api/v1/credentials"))
        .and(body_json(json!({
            "name": "eBoekhouden token",
            "type": "httpHeaderAuth",
            "data": { "name": "Authorization", "value": "Bearer secret-token-123" }
        })))
        .respond_with(
            ResponseTemplate::new(200).set_body_json(json!({ "data": { "id": "cred-abc" } })),
        )
        .expect(1)
        .mount(&server)
        .await;

    let pull = base_command(repo.path())
        .arg("pull")
        .arg("wf-secret")
        .output()
        .expect("run pull");
    assert!(pull.status.success());
    let workflow_path = parse_json(&pull.stdout)["data"]["workflow_path"]
        .as_str()
        .expect("workflow path")
        .to_string();

    let output = base_command(repo.path())
        .arg("secret")
        .arg("extract")
        .arg("wf-secret")
        .arg("Fetch")
        .arg("--name")
        .arg("eBoekhouden token")
        .output()
        .expect("run secret extract");
    assert!(
        output.status.success(),
        "secret extract failed: {}",
        String::from_utf8_lossy(&output.stderr)
    );

    let workflow = read_json_file(Path::new(&workflow_path));
    let credential = &workflow["nodes"][0]["credentials"]["httpHeaderAuth"];
    assert_eq!(credential["id"], "cred-abc");
    assert_eq!(credential["name"], "eBoekhouden token");
}

#[tokio::test]
async fn auto_json_when_piped() {
    // assert_cmd captures stdout, so it's not a TTY — auto-JSON should activate.
    // Use `ls` (a real command with data output) rather than `schema` (always JSON).
    let server = MockServer::start().await;
    let dir = tempdir().unwrap();
    write_repo(dir.path(), &server.uri());

    Mock::given(method("GET"))
        .and(path("/api/v1/workflows"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({ "data": [] })))
        .mount(&server)
        .await;

    // Intentionally omit --json to verify auto-JSON activates when not a TTY.
    let output = Command::cargo_bin("n8nc")
        .expect("n8nc binary")
        .arg("--repo-root")
        .arg(dir.path())
        .env("N8NC_TOKEN_MOCK", "test-token")
        .arg("ls")
        .output()
        .expect("run ls without --json flag");

    assert!(output.status.success());
    let envelope: Value = serde_json::from_slice(&output.stdout)
        .expect("auto-JSON should produce valid JSON when stdout is not a TTY");
    assert_eq!(envelope["ok"], true);
}

#[tokio::test]
async fn quiet_suppresses_stderr() {
    let server = MockServer::start().await;
    let dir = tempdir().unwrap();
    write_repo(dir.path(), &server.uri());

    Mock::given(method("GET"))
        .and(path("/api/v1/workflows"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({ "data": [] })))
        .mount(&server)
        .await;

    let output = base_command(dir.path())
        .arg("--quiet")
        .arg("ls")
        .output()
        .expect("run ls with --quiet");

    assert!(output.status.success());
    assert!(
        output.stderr.is_empty(),
        "stderr should be empty with --quiet, got: {}",
        String::from_utf8_lossy(&output.stderr)
    );
}

// ---------------------------------------------------------------------------
// Pagination: page size is not the result count
//
// n8n caps `limit` (the page size) at 250 on both /executions and /workflows,
// returning 400 above it. These mocks enforce that cap, so any regression that
// sends an illegal page size fails here instead of at a user's terminal.
// ---------------------------------------------------------------------------

const API_PAGE_CAP: usize = 250;

#[derive(Debug)]
struct PaginatedList {
    total: usize,
    executions: bool,
}

impl Respond for PaginatedList {
    fn respond(&self, request: &Request) -> ResponseTemplate {
        let mut limit = 100usize;
        let mut offset = 0usize;
        for (key, value) in request.url.query_pairs() {
            match key.as_ref() {
                "limit" => limit = value.parse().unwrap_or(0),
                "cursor" => offset = value.parse().unwrap_or(0),
                _ => {}
            }
        }

        if limit > API_PAGE_CAP {
            return ResponseTemplate::new(400).set_body_json(json!({
                "message": "request/query/limit must be <= 250"
            }));
        }

        let end = (offset + limit).min(self.total);
        let items: Vec<Value> = (offset..end)
            .map(|index| {
                if self.executions {
                    json!({
                        "id": index.to_string(),
                        "workflowId": "wf-1",
                        "status": if index % 5 == 0 { "error" } else { "success" },
                        "mode": "trigger",
                        "startedAt": "2100-07-09T12:00:00.000Z",
                        "stoppedAt": "2100-07-09T12:00:01.000Z"
                    })
                } else {
                    json!({
                        "id": format!("wf-{index}"),
                        "name": format!("Workflow {index}"),
                        "active": true
                    })
                }
            })
            .collect();

        let mut body = json!({ "data": items });
        if end < self.total {
            body["nextCursor"] = json!(end.to_string());
        }
        ResponseTemplate::new(200).set_body_json(body)
    }
}

async fn mount_execution_pages(server: &MockServer, total: usize) {
    Mock::given(method("GET"))
        .and(path("/api/v1/executions"))
        .respond_with(PaginatedList {
            total,
            executions: true,
        })
        .mount(server)
        .await;
    Mock::given(method("GET"))
        .and(path("/api/v1/workflows/wf-1"))
        .respond_with(
            ResponseTemplate::new(200).set_body_json(workflow_fixture("wf-1", "Alpha", true)),
        )
        .mount(server)
        .await;
}

#[tokio::test]
async fn runs_ls_paginates_past_the_api_page_cap() {
    let server = MockServer::start().await;
    let repo = tempdir().expect("tempdir");
    write_repo(repo.path(), &server.uri());
    mount_execution_pages(&server, 600).await;

    let output = base_command(repo.path())
        .args(["runs", "ls", "--instance", "mock", "--limit", "600"])
        .output()
        .expect("run runs ls");

    assert!(
        output.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    let envelope = parse_json(&output.stdout);
    assert_eq!(envelope["ok"], true);
    assert_eq!(
        envelope["data"]["items"].as_array().expect("items").len(),
        600,
        "must follow nextCursor past one 250-row page"
    );
    assert_eq!(envelope["data"]["truncated"], false);
}

#[tokio::test]
async fn runs_ls_reports_truncation_when_more_results_exist() {
    let server = MockServer::start().await;
    let repo = tempdir().expect("tempdir");
    write_repo(repo.path(), &server.uri());
    mount_execution_pages(&server, 600).await;

    let output = base_command(repo.path())
        .args(["runs", "ls", "--instance", "mock", "--limit", "100"])
        .output()
        .expect("run runs ls");

    assert!(output.status.success());
    let envelope = parse_json(&output.stdout);
    assert_eq!(
        envelope["data"]["items"].as_array().expect("items").len(),
        100
    );
    assert_eq!(
        envelope["data"]["truncated"], true,
        "stopping at --limit while more rows exist must be reported, never silent"
    );
}

#[tokio::test]
async fn runs_stats_aggregates_every_execution_in_window() {
    let server = MockServer::start().await;
    let repo = tempdir().expect("tempdir");
    write_repo(repo.path(), &server.uri());
    mount_execution_pages(&server, 600).await;

    let output = base_command(repo.path())
        .args(["runs", "stats", "--instance", "mock", "--last", "7d"])
        .output()
        .expect("run runs stats");

    assert!(
        output.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    let envelope = parse_json(&output.stdout);
    assert_eq!(envelope["ok"], true);
    assert_eq!(envelope["data"]["total"], 600);
    // ids 0,5,10,... are errors -> 120 of 600
    assert_eq!(envelope["data"]["failed"], 120);
    assert_eq!(envelope["data"]["succeeded"], 480);
}

#[tokio::test]
async fn ls_paginates_past_the_api_page_cap() {
    let server = MockServer::start().await;
    let repo = tempdir().expect("tempdir");
    write_repo(repo.path(), &server.uri());
    Mock::given(method("GET"))
        .and(path("/api/v1/workflows"))
        .respond_with(PaginatedList {
            total: 300,
            executions: false,
        })
        .mount(&server)
        .await;

    let output = base_command(repo.path())
        .args(["ls", "--instance", "mock", "--limit", "300"])
        .output()
        .expect("run ls");

    assert!(
        output.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    let envelope = parse_json(&output.stdout);
    assert_eq!(
        envelope["data"]["items"].as_array().expect("items").len(),
        300
    );
    assert_eq!(envelope["data"]["truncated"], false);
}

// ---------------------------------------------------------------------------
// runs get: lean projections. `--details` on a 27-node run returns megabytes;
// agents almost always want the per-node summary or one node's output.
// ---------------------------------------------------------------------------

fn detailed_execution_body() -> Value {
    json!({
        "id": "77",
        "workflowId": "wf-1",
        "status": "success",
        // The whole workflow definition rides along with includeData=true.
        "workflowData": {"id": "wf-1", "name": "Alpha", "nodes": [], "connections": {}},
        "data": {
            "resultData": {
                "lastNodeExecuted": "Node B",
                "runData": {
                    "Node A": [{
                        "executionStatus": "success",
                        "executionTime": 42,
                        "data": {"main": [[{"json": {"a": 1}}, {"json": {"a": 2}}]]}
                    }],
                    "Node B": [{
                        "executionStatus": "success",
                        "executionTime": 7,
                        "data": {"main": [[{"json": {"b": true}}]]}
                    }]
                }
            }
        }
    })
}

async fn mount_detailed_execution(server: &MockServer) {
    Mock::given(method("GET"))
        .and(path("/api/v1/executions/77"))
        .and(query_param("includeData", "true"))
        .respond_with(ResponseTemplate::new(200).set_body_json(detailed_execution_body()))
        .mount(server)
        .await;
}

#[tokio::test]
async fn runs_get_summary_returns_node_rows_without_run_data() {
    let server = MockServer::start().await;
    let repo = tempdir().expect("tempdir");
    write_repo(repo.path(), &server.uri());
    mount_detailed_execution(&server).await;

    let output = base_command(repo.path())
        .args(["runs", "get", "--instance", "mock", "77", "--summary"])
        .output()
        .expect("run runs get --summary");

    assert!(
        output.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    let envelope = parse_json(&output.stdout);
    assert_eq!(envelope["data"]["node_executions"][0]["name"], "Node A");
    assert_eq!(envelope["data"]["node_executions"][0]["output_items"], 2);
    assert!(
        envelope["data"]["run_data"].is_null(),
        "--summary must not carry run_data"
    );
    assert!(
        envelope["data"]["execution"]["data"].is_null(),
        "--summary must strip the heavy execution.data payload"
    );
    assert!(
        envelope["data"]["execution"]["workflowData"].is_null(),
        "--summary must strip the whole workflow definition too"
    );
    // The envelope that remains is small enough to read.
    assert!(output.stdout.len() < 2_000, "summary should stay tiny");
}

#[tokio::test]
async fn runs_get_node_returns_only_that_nodes_output() {
    let server = MockServer::start().await;
    let repo = tempdir().expect("tempdir");
    write_repo(repo.path(), &server.uri());
    mount_detailed_execution(&server).await;

    let output = base_command(repo.path())
        .args([
            "runs",
            "get",
            "--instance",
            "mock",
            "77",
            "--node",
            "Node B",
        ])
        .output()
        .expect("run runs get --node");

    assert!(
        output.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    let envelope = parse_json(&output.stdout);
    assert_eq!(envelope["data"]["node"]["name"], "Node B");
    assert_eq!(envelope["data"]["node"]["output_items"], 1);
    assert_eq!(envelope["data"]["node"]["items"][0]["json"]["b"], true);
    assert!(envelope["data"]["run_data"].is_null());
}

#[tokio::test]
async fn runs_get_unknown_node_is_not_found() {
    let server = MockServer::start().await;
    let repo = tempdir().expect("tempdir");
    write_repo(repo.path(), &server.uri());
    mount_detailed_execution(&server).await;

    let output = base_command(repo.path())
        .args(["runs", "get", "--instance", "mock", "77", "--node", "Nope"])
        .output()
        .expect("run runs get --node");

    assert_eq!(output.status.code(), Some(11));
    let envelope = parse_json(&output.stderr);
    assert_eq!(envelope["error"]["kind"], "not_found");
    assert!(
        envelope["error"]["message"]
            .as_str()
            .unwrap_or_default()
            .contains("Nope")
    );
}

// ---------------------------------------------------------------------------
// runs ls --explain: turn "166 errors" into a cause, without 4 MB per run.
// ---------------------------------------------------------------------------

#[tokio::test]
async fn runs_ls_explain_reports_the_failing_node_and_message() {
    let server = MockServer::start().await;
    let repo = tempdir().expect("tempdir");
    write_repo(repo.path(), &server.uri());

    Mock::given(method("GET"))
        .and(path("/api/v1/executions"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "data": [{
                "id": "9",
                "workflowId": "wf-1",
                "status": "error",
                "mode": "trigger",
                "startedAt": "2026-07-09T12:00:00.000Z",
                "stoppedAt": "2026-07-09T12:00:01.000Z"
            }]
        })))
        .mount(&server)
        .await;
    Mock::given(method("GET"))
        .and(path("/api/v1/workflows/wf-1"))
        .respond_with(
            ResponseTemplate::new(200).set_body_json(workflow_fixture("wf-1", "Alpha", true)),
        )
        .mount(&server)
        .await;
    Mock::given(method("GET"))
        .and(path("/api/v1/executions/9"))
        .and(query_param("includeData", "true"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "id": "9",
            "status": "error",
            "data": {
                "resultData": {
                    "lastNodeExecuted": "Restart Container",
                    "error": {"message": "connect ECONNREFUSED 10.0.0.5:2375"}
                }
            }
        })))
        .mount(&server)
        .await;

    let output = base_command(repo.path())
        .args([
            "runs",
            "ls",
            "--instance",
            "mock",
            "--status",
            "error",
            "--explain",
        ])
        .output()
        .expect("run runs ls --explain");

    assert!(
        output.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    let envelope = parse_json(&output.stdout);
    let row = &envelope["data"]["items"][0];
    assert_eq!(row["last_node"], "Restart Container");
    assert_eq!(row["error"], "connect ECONNREFUSED 10.0.0.5:2375");
}

#[tokio::test]
async fn runs_ls_without_explain_makes_no_detail_requests() {
    let server = MockServer::start().await;
    let repo = tempdir().expect("tempdir");
    write_repo(repo.path(), &server.uri());
    mount_execution_pages(&server, 3).await;

    let output = base_command(repo.path())
        .args(["runs", "ls", "--instance", "mock"])
        .output()
        .expect("run runs ls");

    assert!(output.status.success());
    let envelope = parse_json(&output.stdout);
    assert!(envelope["data"]["items"][0]["error"].is_null());
    // No /executions/<id> mock is mounted; a detail fetch would 404 and fail.
}

// ---------------------------------------------------------------------------
// node set --value-file: multiline bodies (a `code` node's jsCode) are hostile
// to argv quoting, since they carry backticks, ${} and newlines.
// ---------------------------------------------------------------------------

#[tokio::test]
async fn node_set_reads_multiline_value_from_file() {
    let server = MockServer::start().await;
    let repo = tempdir().expect("tempdir");
    write_repo(repo.path(), &server.uri());
    fs::write(
        repo.path().join("workflows").join("code.workflow.json"),
        serde_json::to_string_pretty(&workflow_fixture("wf-1", "Code", false)).expect("serialize"),
    )
    .expect("write workflow");

    let add = base_command(repo.path())
        .args([
            "node",
            "add",
            "workflows/code.workflow.json",
            "--name",
            "Last 9",
            "--type",
            "n8n-nodes-base.code",
            "--type-version",
            "2",
        ])
        .output()
        .expect("run node add");
    assert!(
        add.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&add.stderr)
    );

    let body = "const rows = $input.all();\nconst d = `${rows.length}`;\nreturn rows.slice(-9);\n";
    let value_path = repo.path().join("body.js");
    fs::write(&value_path, body).expect("write value file");

    let set = base_command(repo.path())
        .args([
            "node",
            "set",
            "workflows/code.workflow.json",
            "Last 9",
            "jsCode",
            "--value-file",
        ])
        .arg(&value_path)
        .output()
        .expect("run node set --value-file");

    assert!(
        set.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&set.stderr)
    );
    let workflow = read_json_file(&repo.path().join("workflows").join("code.workflow.json"));
    let node = workflow["nodes"]
        .as_array()
        .and_then(|n| n.first())
        .expect("node");
    assert_eq!(node["parameters"]["jsCode"], body);
}

#[tokio::test]
async fn node_set_rejects_value_and_value_file_together() {
    let server = MockServer::start().await;
    let repo = tempdir().expect("tempdir");
    write_repo(repo.path(), &server.uri());
    fs::write(
        repo.path().join("workflows").join("code.workflow.json"),
        serde_json::to_string_pretty(&workflow_fixture("wf-1", "Code", false)).expect("serialize"),
    )
    .expect("write workflow");

    let set = base_command(repo.path())
        .args([
            "node",
            "set",
            "workflows/code.workflow.json",
            "Some Node",
            "jsCode",
            "inline",
            "--value-file",
            "body.js",
        ])
        .output()
        .expect("run node set");

    assert!(
        !set.status.success(),
        "value and --value-file must conflict"
    );
}

// ---------------------------------------------------------------------------
// --offset must actually reach the next page. The CLI prints "Use --offset and
// --limit to paginate", and page 2 used to come back empty with ok:true because
// only `limit` rows were ever fetched before `offset` sliced them away.
// ---------------------------------------------------------------------------

#[tokio::test]
async fn runs_ls_offset_reaches_the_second_page() {
    let server = MockServer::start().await;
    let repo = tempdir().expect("tempdir");
    write_repo(repo.path(), &server.uri());
    mount_execution_pages(&server, 30).await;

    let output = base_command(repo.path())
        .args([
            "runs",
            "ls",
            "--instance",
            "mock",
            "--limit",
            "10",
            "--offset",
            "10",
        ])
        .output()
        .expect("run runs ls");

    assert!(
        output.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    let envelope = parse_json(&output.stdout);
    let items = envelope["data"]["items"].as_array().expect("items");
    assert_eq!(items.len(), 10, "second page must not be empty");
    assert_eq!(items[0]["id"], "10", "second page starts after the first");
    assert_eq!(envelope["data"]["truncated"], true, "30 exist, 20 seen");
}

#[tokio::test]
async fn runs_ls_offset_past_the_end_is_empty_but_honest() {
    let server = MockServer::start().await;
    let repo = tempdir().expect("tempdir");
    write_repo(repo.path(), &server.uri());
    mount_execution_pages(&server, 5).await;

    let output = base_command(repo.path())
        .args([
            "runs",
            "ls",
            "--instance",
            "mock",
            "--limit",
            "10",
            "--offset",
            "10",
        ])
        .output()
        .expect("run runs ls");

    assert!(output.status.success());
    let envelope = parse_json(&output.stdout);
    assert_eq!(
        envelope["data"]["items"].as_array().expect("items").len(),
        0
    );
    assert_eq!(envelope["data"]["truncated"], false, "nothing was withheld");
}

#[tokio::test]
async fn ls_offset_reaches_the_second_page() {
    let server = MockServer::start().await;
    let repo = tempdir().expect("tempdir");
    write_repo(repo.path(), &server.uri());
    Mock::given(method("GET"))
        .and(path("/api/v1/workflows"))
        .respond_with(PaginatedList {
            total: 12,
            executions: false,
        })
        .mount(&server)
        .await;

    let output = base_command(repo.path())
        .args(["ls", "--instance", "mock", "--limit", "5", "--offset", "5"])
        .output()
        .expect("run ls");

    assert!(
        output.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    let envelope = parse_json(&output.stdout);
    let items = envelope["data"]["items"].as_array().expect("items");
    assert_eq!(items.len(), 5, "second page must not be empty");
    assert_eq!(items[0]["id"], "wf-5");
    assert_eq!(envelope["data"]["truncated"], true);
}

// ---------------------------------------------------------------------------
// Truncation must be precise, not merely conservative. A `nextCursor` proves the
// source has more rows, not that more rows *match* the caller's filters.
// ---------------------------------------------------------------------------

#[tokio::test]
async fn runs_ls_window_exhausted_is_not_truncated() {
    let server = MockServer::start().await;
    let repo = tempdir().expect("tempdir");
    write_repo(repo.path(), &server.uri());

    // Two rows inside the window, one older, and a cursor pointing at more old
    // rows. The two returned rows are the complete matching set.
    Mock::given(method("GET"))
        .and(path("/api/v1/executions"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "data": [
                {"id": "1", "workflowId": "wf-1", "status": "success", "startedAt": "2100-01-01T12:00:00.000Z"},
                {"id": "2", "workflowId": "wf-1", "status": "success", "startedAt": "2100-01-01T11:59:00.000Z"},
                {"id": "3", "workflowId": "wf-1", "status": "success", "startedAt": "1999-01-01T00:00:00.000Z"}
            ],
            "nextCursor": "more-old-rows"
        })))
        .mount(&server)
        .await;
    Mock::given(method("GET"))
        .and(path("/api/v1/workflows/wf-1"))
        .respond_with(
            ResponseTemplate::new(200).set_body_json(workflow_fixture("wf-1", "Alpha", true)),
        )
        .mount(&server)
        .await;

    let output = base_command(repo.path())
        .args([
            "runs",
            "ls",
            "--instance",
            "mock",
            "--since",
            "2000-01-01T00:00:00Z",
            "--limit",
            "2",
        ])
        .output()
        .expect("run runs ls");

    assert!(
        output.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    let envelope = parse_json(&output.stdout);
    assert_eq!(
        envelope["data"]["items"].as_array().expect("items").len(),
        2
    );
    assert_eq!(
        envelope["data"]["truncated"], false,
        "the page already crossed the cutoff, so no further row can match"
    );
}

#[tokio::test]
async fn ls_name_filter_requests_full_pages() {
    let server = MockServer::start().await;
    let repo = tempdir().expect("tempdir");
    write_repo(repo.path(), &server.uri());

    // A client-side name filter must not shrink the page to --limit, or the walk
    // degrades into one request per candidate row.
    Mock::given(method("GET"))
        .and(path("/api/v1/workflows"))
        .and(query_param("limit", "250"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "data": [
                {"id": "wf-a", "name": "Alpha", "active": true},
                {"id": "wf-b", "name": "Unique", "active": true}
            ]
        })))
        .mount(&server)
        .await;

    let output = base_command(repo.path())
        .args([
            "ls",
            "--instance",
            "mock",
            "--name",
            "Unique",
            "--limit",
            "1",
        ])
        .output()
        .expect("run ls");

    assert!(
        output.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    let envelope = parse_json(&output.stdout);
    assert_eq!(
        envelope["data"]["items"].as_array().expect("items").len(),
        1
    );
    assert_eq!(envelope["data"]["items"][0]["name"], "Unique");
    assert_eq!(
        envelope["data"]["truncated"], false,
        "the page was exhausted and held no further match"
    );
}

#[tokio::test]
async fn ls_text_mode_warns_when_more_workflows_exist() {
    let server = MockServer::start().await;
    let repo = tempdir().expect("tempdir");
    write_repo(repo.path(), &server.uri());
    Mock::given(method("GET"))
        .and(path("/api/v1/workflows"))
        .respond_with(PaginatedList {
            total: 30,
            executions: false,
        })
        .mount(&server)
        .await;

    let output = Command::cargo_bin("n8nc")
        .expect("n8nc binary")
        .env("N8NC_TOKEN_MOCK", "test-token")
        .args(["--repo-root"])
        .arg(repo.path())
        .args([
            "--output",
            "text",
            "ls",
            "--instance",
            "mock",
            "--limit",
            "5",
        ])
        .output()
        .expect("run ls");

    assert!(output.status.success());
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(
        stderr.contains("More workflows exist"),
        "text mode must not truncate silently; stderr was: {stderr}"
    );
}

// ---------------------------------------------------------------------------
// Remote node introspection. `node ls` reads local files; `get <id>` returned
// the entire workflow (34 KB for a real one), so inspecting one node's
// parameters meant piping the whole thing through jq. These mirror the
// projections already shipped for `runs get`.
// ---------------------------------------------------------------------------

fn workflow_with_nodes() -> Value {
    json!({
        "id": "wf-1",
        "name": "Alpha",
        "active": true,
        "nodes": [
            {
                "name": "Scripture Found?",
                "type": "n8n-nodes-base.if",
                "typeVersion": 2,
                "position": [400, 0],
                "parameters": {"conditions": {"boolean": [{"value1": "={{ $json.ok }}"}]}}
            },
            {
                "name": "Use OCR Result",
                "type": "n8n-nodes-base.code",
                "typeVersion": 2,
                "position": [600, 0],
                "parameters": {"jsCode": "return items;"}
            }
        ],
        "connections": {
            "Scripture Found?": {"main": [
                [{"node": "Use OCR Result", "type": "main", "index": 0}],
                []
            ]}
        }
    })
}

async fn mount_remote_workflow(server: &MockServer) {
    Mock::given(method("GET"))
        .and(path("/api/v1/workflows/wf-1"))
        .respond_with(ResponseTemplate::new(200).set_body_json(workflow_with_nodes()))
        .mount(server)
        .await;
}

#[tokio::test]
async fn get_node_returns_one_nodes_parameters() {
    let server = MockServer::start().await;
    let repo = tempdir().expect("tempdir");
    write_repo(repo.path(), &server.uri());
    mount_remote_workflow(&server).await;

    let output = base_command(repo.path())
        .args([
            "get",
            "--instance",
            "mock",
            "wf-1",
            "--node",
            "Scripture Found?",
        ])
        .output()
        .expect("run get --node");

    assert!(
        output.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    let envelope = parse_json(&output.stdout);
    let node = &envelope["data"]["node"];
    assert_eq!(node["name"], "Scripture Found?");
    assert_eq!(node["typeVersion"], 2);
    assert!(node["parameters"]["conditions"]["boolean"].is_array());
    assert!(
        envelope["data"]["workflow"].is_null(),
        "--node must not carry the whole workflow"
    );
    assert!(output.stdout.len() < 1_000, "one node should be small");
}

#[tokio::test]
async fn get_unknown_node_is_not_found() {
    let server = MockServer::start().await;
    let repo = tempdir().expect("tempdir");
    write_repo(repo.path(), &server.uri());
    mount_remote_workflow(&server).await;

    let output = base_command(repo.path())
        .args(["get", "--instance", "mock", "wf-1", "--node", "Nope"])
        .output()
        .expect("run get --node");

    assert_eq!(output.status.code(), Some(11));
    let envelope = parse_json(&output.stderr);
    assert_eq!(envelope["error"]["kind"], "not_found");
    assert!(
        envelope["error"]["message"]
            .as_str()
            .unwrap_or_default()
            .contains("Nope")
    );
}

#[tokio::test]
async fn get_nodes_lists_names_types_and_versions() {
    let server = MockServer::start().await;
    let repo = tempdir().expect("tempdir");
    write_repo(repo.path(), &server.uri());
    mount_remote_workflow(&server).await;

    let output = base_command(repo.path())
        .args(["get", "--instance", "mock", "wf-1", "--nodes"])
        .output()
        .expect("run get --nodes");

    assert!(
        output.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    let envelope = parse_json(&output.stdout);
    let nodes = envelope["data"]["nodes"].as_array().expect("nodes");
    assert_eq!(nodes.len(), 2);
    assert_eq!(nodes[0]["name"], "Scripture Found?");
    assert_eq!(nodes[0]["node_type"], "n8n-nodes-base.if");
    assert_eq!(nodes[0]["type_version"], 2.0);
    assert!(envelope["data"]["workflow"].is_null());
}

#[tokio::test]
async fn get_connections_shows_the_wiring_per_branch() {
    let server = MockServer::start().await;
    let repo = tempdir().expect("tempdir");
    write_repo(repo.path(), &server.uri());
    mount_remote_workflow(&server).await;

    let output = base_command(repo.path())
        .args(["get", "--instance", "mock", "wf-1", "--connections"])
        .output()
        .expect("run get --connections");

    assert!(
        output.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    let envelope = parse_json(&output.stdout);
    let conns = &envelope["data"]["connections"];
    assert_eq!(
        conns["Scripture Found?"]["main"][0][0]["node"],
        "Use OCR Result"
    );
    assert!(envelope["data"]["workflow"].is_null());
}

#[tokio::test]
async fn get_without_projection_still_returns_the_whole_workflow() {
    let server = MockServer::start().await;
    let repo = tempdir().expect("tempdir");
    write_repo(repo.path(), &server.uri());
    mount_remote_workflow(&server).await;

    let output = base_command(repo.path())
        .args(["get", "--instance", "mock", "wf-1"])
        .output()
        .expect("run get");

    assert!(output.status.success());
    let envelope = parse_json(&output.stdout);
    assert_eq!(envelope["data"]["workflow"]["name"], "Alpha");
    assert!(envelope["data"]["node"].is_null());
}

#[tokio::test]
async fn get_projections_are_mutually_exclusive() {
    let server = MockServer::start().await;
    let repo = tempdir().expect("tempdir");
    write_repo(repo.path(), &server.uri());

    let output = base_command(repo.path())
        .args([
            "get",
            "--instance",
            "mock",
            "wf-1",
            "--nodes",
            "--connections",
        ])
        .output()
        .expect("run get");

    assert!(
        !output.status.success(),
        "--nodes and --connections must conflict"
    );
}

// ---------------------------------------------------------------------------
// node set-remote: a one-shot remote edit.
//
// Changing one code node on an untracked workflow otherwise means hand-rolling
// `PUT /api/v1/workflows/:id`, remembering to send only the mutable fields and
// to re-check that `active` survived. That bypass is where a production
// workflow silently gets deactivated.
// ---------------------------------------------------------------------------

fn remote_workflow(js: &str, active: bool) -> Value {
    json!({
        "id": "wf-1",
        "name": "Alpha",
        "active": active,
        "createdAt": "2026-01-01T00:00:00.000Z",
        "nodes": [{
            "id": "n1",
            "name": "Last 9",
            "type": "n8n-nodes-base.code",
            "typeVersion": 2,
            "position": [0, 0],
            "parameters": {"jsCode": js}
        }],
        "connections": {},
        "settings": {"executionOrder": "v1"}
    })
}

#[tokio::test]
async fn node_set_remote_updates_the_node_and_preserves_active() {
    let server = MockServer::start().await;
    let repo = tempdir().expect("tempdir");
    write_repo(repo.path(), &server.uri());

    Mock::given(method("GET"))
        .and(path("/api/v1/workflows/wf-1"))
        .respond_with(ResponseTemplate::new(200).set_body_json(remote_workflow("old();", true)))
        .mount(&server)
        .await;
    Mock::given(method("PUT"))
        .and(path("/api/v1/workflows/wf-1"))
        .respond_with(ResponseTemplate::new(200).set_body_json(remote_workflow("new();", true)))
        .expect(1)
        .mount(&server)
        .await;

    let output = base_command(repo.path())
        .args([
            "node",
            "set-remote",
            "--instance",
            "mock",
            "wf-1",
            "Last 9",
            "jsCode",
            "new();",
        ])
        .output()
        .expect("run node set-remote");

    assert!(
        output.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    let envelope = parse_json(&output.stdout);
    assert_eq!(envelope["data"]["changed"], true);
    assert_eq!(envelope["data"]["workflow_id"], "wf-1");
    assert_eq!(envelope["data"]["node"], "Last 9");
    assert_eq!(envelope["data"]["active"], true);
}

#[tokio::test]
async fn node_set_remote_sends_only_mutable_fields() {
    let server = MockServer::start().await;
    let repo = tempdir().expect("tempdir");
    write_repo(repo.path(), &server.uri());

    Mock::given(method("GET"))
        .and(path("/api/v1/workflows/wf-1"))
        .respond_with(ResponseTemplate::new(200).set_body_json(remote_workflow("old();", false)))
        .mount(&server)
        .await;
    // `id`, `active` and `createdAt` are read-only on the update endpoint.
    Mock::given(method("PUT"))
        .and(path("/api/v1/workflows/wf-1"))
        .and(MissingBodyKey("id"))
        .and(MissingBodyKey("active"))
        .and(MissingBodyKey("createdAt"))
        .respond_with(ResponseTemplate::new(200).set_body_json(remote_workflow("new();", false)))
        .expect(1)
        .mount(&server)
        .await;

    let output = base_command(repo.path())
        .args([
            "node",
            "set-remote",
            "--instance",
            "mock",
            "wf-1",
            "Last 9",
            "jsCode",
            "new();",
        ])
        .output()
        .expect("run node set-remote");

    assert!(
        output.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&output.stderr)
    );
}

#[tokio::test]
async fn node_set_remote_is_a_no_op_when_the_value_already_matches() {
    let server = MockServer::start().await;
    let repo = tempdir().expect("tempdir");
    write_repo(repo.path(), &server.uri());

    Mock::given(method("GET"))
        .and(path("/api/v1/workflows/wf-1"))
        .respond_with(ResponseTemplate::new(200).set_body_json(remote_workflow("same();", true)))
        .mount(&server)
        .await;
    Mock::given(method("PUT"))
        .and(path("/api/v1/workflows/wf-1"))
        .respond_with(ResponseTemplate::new(500))
        .expect(0)
        .mount(&server)
        .await;

    let output = base_command(repo.path())
        .args([
            "node",
            "set-remote",
            "--instance",
            "mock",
            "wf-1",
            "Last 9",
            "jsCode",
            "same();",
        ])
        .output()
        .expect("run node set-remote");

    assert!(
        output.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    let envelope = parse_json(&output.stdout);
    assert_eq!(envelope["data"]["changed"], false);
}

#[tokio::test]
async fn node_set_remote_dry_run_writes_nothing() {
    let server = MockServer::start().await;
    let repo = tempdir().expect("tempdir");
    write_repo(repo.path(), &server.uri());

    Mock::given(method("GET"))
        .and(path("/api/v1/workflows/wf-1"))
        .respond_with(ResponseTemplate::new(200).set_body_json(remote_workflow("old();", true)))
        .mount(&server)
        .await;
    Mock::given(method("PUT"))
        .and(path("/api/v1/workflows/wf-1"))
        .respond_with(ResponseTemplate::new(500))
        .expect(0)
        .mount(&server)
        .await;

    let output = base_command(repo.path())
        .args([
            "node",
            "set-remote",
            "--instance",
            "mock",
            "wf-1",
            "Last 9",
            "jsCode",
            "new();",
            "--dry-run",
        ])
        .output()
        .expect("run node set-remote --dry-run");

    assert!(
        output.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    let envelope = parse_json(&output.stdout);
    assert_eq!(envelope["data"]["dry_run"], true);
    assert_eq!(envelope["data"]["changed"], true);
}

#[tokio::test]
async fn node_set_remote_unknown_node_is_not_found() {
    let server = MockServer::start().await;
    let repo = tempdir().expect("tempdir");
    write_repo(repo.path(), &server.uri());
    Mock::given(method("GET"))
        .and(path("/api/v1/workflows/wf-1"))
        .respond_with(ResponseTemplate::new(200).set_body_json(remote_workflow("old();", true)))
        .mount(&server)
        .await;

    let output = base_command(repo.path())
        .args([
            "node",
            "set-remote",
            "--instance",
            "mock",
            "wf-1",
            "Nope",
            "jsCode",
            "x",
        ])
        .output()
        .expect("run node set-remote");

    assert_eq!(output.status.code(), Some(11));
}

#[tokio::test]
async fn node_set_remote_reads_a_multiline_value_from_a_file() {
    let server = MockServer::start().await;
    let repo = tempdir().expect("tempdir");
    write_repo(repo.path(), &server.uri());
    let body = "const rows = $input.all();\nreturn rows.slice(-9);\n";
    let value_path = repo.path().join("body.js");
    fs::write(&value_path, body).expect("write value file");

    Mock::given(method("GET"))
        .and(path("/api/v1/workflows/wf-1"))
        .respond_with(ResponseTemplate::new(200).set_body_json(remote_workflow("old();", false)))
        .mount(&server)
        .await;
    Mock::given(method("PUT"))
        .and(path("/api/v1/workflows/wf-1"))
        .respond_with(ResponseTemplate::new(200).set_body_json(remote_workflow(body, false)))
        .expect(1)
        .mount(&server)
        .await;

    let output = base_command(repo.path())
        .args([
            "node",
            "set-remote",
            "--instance",
            "mock",
            "wf-1",
            "Last 9",
            "jsCode",
            "--value-file",
        ])
        .arg(&value_path)
        .output()
        .expect("run node set-remote --value-file");

    assert!(
        output.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    let envelope = parse_json(&output.stdout);
    assert_eq!(envelope["data"]["changed"], true);
}

/// Asserts the request body has no such top-level key.
#[derive(Debug)]
struct MissingBodyKey(&'static str);

impl Match for MissingBodyKey {
    fn matches(&self, request: &Request) -> bool {
        let Ok(body) = serde_json::from_slice::<Value>(&request.body) else {
            return false;
        };
        body.get(self.0).is_none()
    }
}

/// Returns a different workflow on the second GET, simulating a concurrent edit
/// landing between the read and the write.
#[derive(Debug)]
struct DriftingWorkflow {
    calls: Arc<AtomicUsize>,
}

impl Respond for DriftingWorkflow {
    fn respond(&self, _: &Request) -> ResponseTemplate {
        let nth = self.calls.fetch_add(1, Ordering::SeqCst);
        let js = if nth == 0 {
            "old();"
        } else {
            "someone_else();"
        };
        ResponseTemplate::new(200).set_body_json(remote_workflow(js, true))
    }
}

#[tokio::test]
async fn node_set_remote_refuses_when_the_remote_changed_under_it() {
    let server = MockServer::start().await;
    let repo = tempdir().expect("tempdir");
    write_repo(repo.path(), &server.uri());

    Mock::given(method("GET"))
        .and(path("/api/v1/workflows/wf-1"))
        .respond_with(DriftingWorkflow {
            calls: Arc::new(AtomicUsize::new(0)),
        })
        .mount(&server)
        .await;
    Mock::given(method("PUT"))
        .and(path("/api/v1/workflows/wf-1"))
        .respond_with(ResponseTemplate::new(500))
        .expect(0)
        .mount(&server)
        .await;

    let output = base_command(repo.path())
        .args([
            "node",
            "set-remote",
            "--instance",
            "mock",
            "wf-1",
            "Last 9",
            "jsCode",
            "new();",
        ])
        .output()
        .expect("run node set-remote");

    assert_eq!(
        output.status.code(),
        Some(12),
        "remote drift must be a conflict"
    );
    let envelope = parse_json(&output.stderr);
    assert_eq!(envelope["error"]["kind"], "conflict");
}

/// GET always reports active; the PUT response clears it, as n8n's update
/// endpoint can. The command must notice and restore it.
#[derive(Debug)]
struct ClearsActiveOnPut;

impl Respond for ClearsActiveOnPut {
    fn respond(&self, _: &Request) -> ResponseTemplate {
        ResponseTemplate::new(200).set_body_json(remote_workflow("new();", false))
    }
}

#[tokio::test]
async fn node_set_remote_reactivates_when_the_update_clears_active() {
    let server = MockServer::start().await;
    let repo = tempdir().expect("tempdir");
    write_repo(repo.path(), &server.uri());

    Mock::given(method("GET"))
        .and(path("/api/v1/workflows/wf-1"))
        .respond_with(ResponseTemplate::new(200).set_body_json(remote_workflow("old();", true)))
        .mount(&server)
        .await;
    Mock::given(method("PUT"))
        .and(path("/api/v1/workflows/wf-1"))
        .respond_with(ClearsActiveOnPut)
        .expect(1)
        .mount(&server)
        .await;
    Mock::given(method("POST"))
        .and(path("/api/v1/workflows/wf-1/activate"))
        .respond_with(ResponseTemplate::new(200).set_body_json(remote_workflow("new();", true)))
        .expect(1)
        .mount(&server)
        .await;

    let output = base_command(repo.path())
        .args([
            "node",
            "set-remote",
            "--instance",
            "mock",
            "wf-1",
            "Last 9",
            "jsCode",
            "new();",
        ])
        .output()
        .expect("run node set-remote");

    assert!(
        output.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    let envelope = parse_json(&output.stdout);
    assert_eq!(envelope["data"]["active"], true);
    assert_eq!(envelope["data"]["reactivated"], true);
}

// ---------------------------------------------------------------------------
// runs stats: triage and cadence.
//
// "Which workflow is failing" required hand-paginating the raw API, and the
// 2026-07-05 outage was found by hand-computing gaps between a 5-minute
// heartbeat workflow's executions. `runs stats` already fetches every execution
// in the window; it should answer both.
// ---------------------------------------------------------------------------

fn execution_at(id: &str, wf: &str, status: &str, started: &str) -> Value {
    json!({
        "id": id,
        "workflowId": wf,
        "status": status,
        "mode": "trigger",
        "startedAt": started,
        "stoppedAt": started
    })
}

#[tokio::test]
async fn runs_stats_reports_the_largest_cadence_gap() {
    let server = MockServer::start().await;
    let repo = tempdir().expect("tempdir");
    write_repo(repo.path(), &server.uri());

    // A 5-minute heartbeat with one 100-minute hole, newest first.
    Mock::given(method("GET"))
        .and(path("/api/v1/executions"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "data": [
                execution_at("4", "wf-1", "success", "2100-07-05T11:15:00.000Z"),
                execution_at("3", "wf-1", "success", "2100-07-05T09:35:00.000Z"),
                execution_at("2", "wf-1", "success", "2100-07-05T09:30:00.000Z"),
                execution_at("1", "wf-1", "success", "2100-07-05T09:25:00.000Z")
            ]
        })))
        .mount(&server)
        .await;
    Mock::given(method("GET"))
        .and(path("/api/v1/workflows/wf-1"))
        .respond_with(ResponseTemplate::new(200).set_body_json(workflow_fixture(
            "wf-1",
            "Heartbeat",
            true,
        )))
        .mount(&server)
        .await;

    let output = base_command(repo.path())
        .args([
            "runs",
            "stats",
            "--instance",
            "mock",
            "--since",
            "2000-01-01T00:00:00Z",
        ])
        .output()
        .expect("run runs stats");

    assert!(
        output.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    let envelope = parse_json(&output.stdout);
    let data = &envelope["data"];
    assert_eq!(data["total"], 4);
    assert_eq!(data["first"], "2100-07-05T09:25:00.000Z");
    assert_eq!(data["last"], "2100-07-05T11:15:00.000Z");
    assert_eq!(data["max_gap_ms"], 100 * 60 * 1000);
    assert_eq!(data["max_gap_from"], "2100-07-05T09:35:00.000Z");
    assert_eq!(data["max_gap_to"], "2100-07-05T11:15:00.000Z");
}

#[tokio::test]
async fn runs_stats_by_workflow_groups_and_ranks_by_failures() {
    let server = MockServer::start().await;
    let repo = tempdir().expect("tempdir");
    write_repo(repo.path(), &server.uri());

    Mock::given(method("GET"))
        .and(path("/api/v1/executions"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "data": [
                execution_at("1", "wf-quiet", "success", "2100-07-05T10:00:00.000Z"),
                execution_at("2", "wf-quiet", "success", "2100-07-05T10:01:00.000Z"),
                execution_at("3", "wf-quiet", "success", "2100-07-05T10:02:00.000Z"),
                execution_at("4", "wf-noisy", "error", "2100-07-05T10:03:00.000Z"),
                execution_at("5", "wf-noisy", "error", "2100-07-05T10:04:00.000Z")
            ]
        })))
        .mount(&server)
        .await;
    Mock::given(method("GET"))
        .and(path("/api/v1/workflows/wf-quiet"))
        .respond_with(
            ResponseTemplate::new(200).set_body_json(workflow_fixture("wf-quiet", "Quiet", true)),
        )
        .mount(&server)
        .await;
    Mock::given(method("GET"))
        .and(path("/api/v1/workflows/wf-noisy"))
        .respond_with(ResponseTemplate::new(200).set_body_json(workflow_fixture(
            "wf-noisy",
            "Restart Alert",
            true,
        )))
        .mount(&server)
        .await;

    let output = base_command(repo.path())
        .args([
            "runs",
            "stats",
            "--instance",
            "mock",
            "--since",
            "2000-01-01T00:00:00Z",
            "--by",
            "workflow",
        ])
        .output()
        .expect("run runs stats --by workflow");

    assert!(
        output.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    let groups = parse_json(&output.stdout)["data"]["groups"]
        .as_array()
        .expect("groups")
        .clone();
    assert_eq!(groups.len(), 2);
    // The failing workflow comes first: that is the triage question.
    assert_eq!(groups[0]["workflow_id"], "wf-noisy");
    assert_eq!(groups[0]["workflow_name"], "Restart Alert");
    assert_eq!(groups[0]["failed"], 2);
    assert_eq!(groups[0]["total"], 2);
    assert_eq!(groups[1]["workflow_id"], "wf-quiet");
    assert_eq!(groups[1]["failed"], 0);
    assert_eq!(groups[1]["total"], 3);
}

#[tokio::test]
async fn runs_stats_status_filter_reaches_the_api() {
    let server = MockServer::start().await;
    let repo = tempdir().expect("tempdir");
    write_repo(repo.path(), &server.uri());

    Mock::given(method("GET"))
        .and(path("/api/v1/executions"))
        .and(query_param("status", "error"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "data": [execution_at("1", "wf-1", "error", "2100-07-05T10:00:00.000Z")]
        })))
        .mount(&server)
        .await;
    Mock::given(method("GET"))
        .and(path("/api/v1/workflows/wf-1"))
        .respond_with(
            ResponseTemplate::new(200).set_body_json(workflow_fixture("wf-1", "Alpha", true)),
        )
        .mount(&server)
        .await;

    let output = base_command(repo.path())
        .args([
            "runs",
            "stats",
            "--instance",
            "mock",
            "--since",
            "2000-01-01T00:00:00Z",
            "--status",
            "error",
        ])
        .output()
        .expect("run runs stats --status error");

    assert!(
        output.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    let data = parse_json(&output.stdout)["data"].clone();
    assert_eq!(data["total"], 1);
    assert_eq!(data["failed"], 1);
}

#[tokio::test]
async fn runs_stats_with_no_executions_reports_no_gap() {
    let server = MockServer::start().await;
    let repo = tempdir().expect("tempdir");
    write_repo(repo.path(), &server.uri());
    Mock::given(method("GET"))
        .and(path("/api/v1/executions"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({"data": []})))
        .mount(&server)
        .await;

    let output = base_command(repo.path())
        .args(["runs", "stats", "--instance", "mock", "--last", "1h"])
        .output()
        .expect("run runs stats");

    assert!(output.status.success());
    let data = parse_json(&output.stdout)["data"].clone();
    assert_eq!(data["total"], 0);
    assert!(
        data["max_gap_ms"].is_null(),
        "no executions means no gap, not a gap of zero"
    );
    assert!(data["first"].is_null());
}

// ---------------------------------------------------------------------------
// workflow execute against a stock n8n, via the internal REST session.
//
// The public API has no run endpoint (405), so a manual-trigger workflow was
// unreachable from the CLI without configuring an external adapter. The editor
// calls POST /rest/workflows/:id/run, and n8nc already speaks that protocol for
// archive/unarchive.
// ---------------------------------------------------------------------------

fn manual_trigger_workflow() -> Value {
    json!({
        "id": "wf-1",
        "name": "Alpha",
        "active": false,
        "nodes": [
            {"id": "t1", "name": "Manual Trigger", "type": "n8n-nodes-base.manualTrigger",
             "typeVersion": 1, "position": [0, 0], "parameters": {}},
            {"id": "n1", "name": "Code", "type": "n8n-nodes-base.code",
             "typeVersion": 2, "position": [200, 0], "parameters": {"jsCode": "return items;"}}
        ],
        "connections": {}
    })
}

/// The run payload must name the trigger to start from and echo the workflow id.
#[derive(Debug)]
struct RunPayloadMatcher;

impl Match for RunPayloadMatcher {
    fn matches(&self, request: &Request) -> bool {
        let Ok(body) = serde_json::from_slice::<Value>(&request.body) else {
            return false;
        };
        body["workflowData"]["id"] == json!("wf-1")
            && body["triggerToStartFrom"]["name"] == json!("Manual Trigger")
    }
}

async fn mount_manual_trigger_workflow(server: &MockServer) {
    Mock::given(method("GET"))
        .and(path("/api/v1/workflows/wf-1"))
        .respond_with(ResponseTemplate::new(200).set_body_json(manual_trigger_workflow()))
        .mount(server)
        .await;
}

#[tokio::test]
async fn workflow_execute_runs_through_the_internal_rest_session() {
    let server = MockServer::start().await;
    let repo = tempdir().expect("tempdir");
    write_repo(repo.path(), &server.uri());
    mount_manual_trigger_workflow(&server).await;

    Mock::given(method("POST"))
        .and(path("/rest/workflows/wf-1/run"))
        .and(header("cookie", "n8n-auth=session-cookie"))
        .and(header("browser-id", "browser-123"))
        .and(RunPayloadMatcher)
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "data": {"executionId": "4321"}
        })))
        .expect(1)
        .mount(&server)
        .await;

    let output = base_command(repo.path())
        .env("N8NC_SESSION_COOKIE_MOCK", "n8n-auth=session-cookie")
        .env("N8NC_BROWSER_ID_MOCK", "browser-123")
        .args([
            "workflow",
            "execute",
            "--instance",
            "mock",
            "wf-1",
            "--no-wait",
        ])
        .output()
        .expect("run workflow execute");

    assert!(
        output.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    let envelope = parse_json(&output.stdout);
    assert_eq!(envelope["data"]["execution_id"], "4321");
    assert_eq!(envelope["data"]["backend"], "rest-session");
    assert_eq!(envelope["data"]["trigger_node"], "Manual Trigger");
}

#[tokio::test]
async fn workflow_execute_waits_for_the_result_by_default() {
    let server = MockServer::start().await;
    let repo = tempdir().expect("tempdir");
    write_repo(repo.path(), &server.uri());
    mount_manual_trigger_workflow(&server).await;

    Mock::given(method("POST"))
        .and(path("/rest/workflows/wf-1/run"))
        .respond_with(
            ResponseTemplate::new(200).set_body_json(json!({"data": {"executionId": "4321"}})),
        )
        .mount(&server)
        .await;
    // n8n returns before the run finishes, so the result comes from polling.
    Mock::given(method("GET"))
        .and(path("/api/v1/executions/4321"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "id": "4321", "status": "success", "finished": true,
            "startedAt": "2026-07-10T12:00:00.000Z", "stoppedAt": "2026-07-10T12:00:02.000Z"
        })))
        .mount(&server)
        .await;

    let output = base_command(repo.path())
        .env("N8NC_SESSION_COOKIE_MOCK", "n8n-auth=session-cookie")
        .env("N8NC_BROWSER_ID_MOCK", "browser-123")
        .args(["workflow", "execute", "--instance", "mock", "wf-1"])
        .output()
        .expect("run workflow execute");

    assert!(
        output.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    let envelope = parse_json(&output.stdout);
    assert_eq!(envelope["data"]["execution_id"], "4321");
    assert_eq!(envelope["data"]["status"], "success");
    assert_eq!(envelope["data"]["finished"], true);
}

#[tokio::test]
async fn workflow_execute_reports_a_failed_run_as_an_error() {
    let server = MockServer::start().await;
    let repo = tempdir().expect("tempdir");
    write_repo(repo.path(), &server.uri());
    mount_manual_trigger_workflow(&server).await;
    Mock::given(method("POST"))
        .and(path("/rest/workflows/wf-1/run"))
        .respond_with(
            ResponseTemplate::new(200).set_body_json(json!({"data": {"executionId": "9"}})),
        )
        .mount(&server)
        .await;
    Mock::given(method("GET"))
        .and(path("/api/v1/executions/9"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "id": "9", "status": "error", "finished": true
        })))
        .mount(&server)
        .await;

    let output = base_command(repo.path())
        .env("N8NC_SESSION_COOKIE_MOCK", "n8n-auth=session-cookie")
        .env("N8NC_BROWSER_ID_MOCK", "browser-123")
        .args(["workflow", "execute", "--instance", "mock", "wf-1"])
        .output()
        .expect("run workflow execute");

    assert!(
        !output.status.success(),
        "a failed execution must not exit 0"
    );
    let envelope = parse_json(&output.stderr);
    assert_eq!(envelope["error"]["kind"], "api");
    assert!(
        envelope["error"]["message"]
            .as_str()
            .unwrap_or_default()
            .contains("error")
    );
}

#[tokio::test]
async fn workflow_execute_without_session_auth_explains_how_to_configure_it() {
    let server = MockServer::start().await;
    let repo = tempdir().expect("tempdir");
    write_repo(repo.path(), &server.uri());
    mount_manual_trigger_workflow(&server).await;

    let output = base_command(repo.path())
        .args(["workflow", "execute", "--instance", "mock", "wf-1"])
        .output()
        .expect("run workflow execute");

    // Neither route configured: a config error naming both remedies.
    assert_eq!(output.status.code(), Some(3));
    let envelope = parse_json(&output.stderr);
    let hint = envelope["error"]["hint"].as_str().unwrap_or_default();
    assert!(
        hint.contains("auth session add"),
        "should offer the session route: {hint}"
    );
    assert!(
        hint.contains("[instances.mock.execute]"),
        "should offer the backend route: {hint}"
    );
}

#[tokio::test]
async fn workflow_execute_without_a_manual_trigger_is_a_clear_error() {
    let server = MockServer::start().await;
    let repo = tempdir().expect("tempdir");
    write_repo(repo.path(), &server.uri());
    Mock::given(method("GET"))
        .and(path("/api/v1/workflows/wf-1"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "id": "wf-1", "name": "Hooked", "active": true,
            "nodes": [{"id": "w", "name": "Hook", "type": "n8n-nodes-base.webhook",
                       "typeVersion": 2, "position": [0, 0], "parameters": {}}],
            "connections": {}
        })))
        .mount(&server)
        .await;

    let output = base_command(repo.path())
        .env("N8NC_SESSION_COOKIE_MOCK", "n8n-auth=session-cookie")
        .env("N8NC_BROWSER_ID_MOCK", "browser-123")
        .args(["workflow", "execute", "--instance", "mock", "wf-1"])
        .output()
        .expect("run workflow execute");

    assert!(!output.status.success());
    let envelope = parse_json(&output.stderr);
    let message = envelope["error"]["message"].as_str().unwrap_or_default();
    assert!(message.contains("manual trigger"), "{message}");
    assert!(
        envelope["error"]["hint"]
            .as_str()
            .unwrap_or_default()
            .contains("trigger"),
        "should point at `n8nc trigger` for webhook workflows"
    );
}

// ---------------------------------------------------------------------------
// runs get --details used to emit the run payload twice: once inside
// `execution.data.resultData.runData` and again as top-level `run_data`. On a
// real 27-node execution that is 1.42 MB of duplicate. `run_data` is now the
// canonical location, and `--raw` returns the untouched API response.
// ---------------------------------------------------------------------------

fn execution_with_result_data() -> Value {
    json!({
        "id": "88",
        "workflowId": "wf-1",
        "status": "error",
        "workflowData": {"id": "wf-1", "name": "Alpha", "nodes": [], "connections": {}},
        "data": {
            "resultData": {
                "lastNodeExecuted": "Query Container Restarts",
                "error": {"message": "connect ECONNREFUSED"},
                "runData": {"Node A": []}
            },
            "executionData": {"nodeExecutionStack": ["a lot of internal state"]}
        }
    })
}

async fn mount_execution_88(server: &MockServer) {
    Mock::given(method("GET"))
        .and(path("/api/v1/executions/88"))
        .and(query_param("includeData", "true"))
        .respond_with(ResponseTemplate::new(200).set_body_json(execution_with_result_data()))
        .mount(server)
        .await;
}

#[tokio::test]
async fn runs_get_details_no_longer_duplicates_the_run_payload() {
    let server = MockServer::start().await;
    let repo = tempdir().expect("tempdir");
    write_repo(repo.path(), &server.uri());
    mount_execution_88(&server).await;

    let output = base_command(repo.path())
        .args(["runs", "get", "--instance", "mock", "88", "--details"])
        .output()
        .expect("run runs get --details");

    assert!(
        output.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    let envelope = parse_json(&output.stdout);
    let data = &envelope["data"];

    // Canonical location kept.
    assert_eq!(data["run_data"]["Node A"], json!([]));
    assert!(data["node_executions"].is_array());
    // The duplicate is gone.
    assert!(
        data["execution"]["data"].is_null(),
        "execution.data duplicated run_data and is now stripped"
    );
    // Nothing that mattered was lost with it.
    assert_eq!(data["last_node_executed"], "Query Container Restarts");
    assert_eq!(data["error"], "connect ECONNREFUSED");
    // The workflow definition still rides along under --details.
    assert_eq!(data["execution"]["workflowData"]["name"], "Alpha");
}

#[tokio::test]
async fn runs_get_raw_returns_the_untouched_api_response() {
    let server = MockServer::start().await;
    let repo = tempdir().expect("tempdir");
    write_repo(repo.path(), &server.uri());
    mount_execution_88(&server).await;

    let output = base_command(repo.path())
        .args(["runs", "get", "--instance", "mock", "88", "--raw"])
        .output()
        .expect("run runs get --raw");

    assert!(
        output.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    let data = parse_json(&output.stdout)["data"].clone();
    // Everything, exactly as n8n returned it, including n8n's internal state.
    assert_eq!(
        data["execution"]["data"]["resultData"]["runData"]["Node A"],
        json!([])
    );
    assert!(data["execution"]["data"]["executionData"].is_object());
    assert!(
        data["run_data"].is_null(),
        "--raw does not add derived keys"
    );
}

#[tokio::test]
async fn runs_get_raw_conflicts_with_the_other_projections() {
    let server = MockServer::start().await;
    let repo = tempdir().expect("tempdir");
    write_repo(repo.path(), &server.uri());

    let output = base_command(repo.path())
        .args([
            "runs",
            "get",
            "--instance",
            "mock",
            "88",
            "--raw",
            "--summary",
        ])
        .output()
        .expect("run runs get");

    assert!(
        !output.status.success(),
        "--raw and --summary must conflict"
    );
}

/// Captures the PUT body so the test can assert on what was actually sent.
#[derive(Debug, Clone)]
struct CapturedBody(Arc<std::sync::Mutex<Option<Value>>>);

impl Match for CapturedBody {
    fn matches(&self, request: &Request) -> bool {
        if let Ok(body) = serde_json::from_slice::<Value>(&request.body) {
            *self.0.lock().expect("lock") = Some(body);
        }
        true
    }
}

#[tokio::test]
async fn node_set_remote_preserves_node_parameters_named_created_at() {
    let server = MockServer::start().await;
    let repo = tempdir().expect("tempdir");
    write_repo(repo.path(), &server.uri());

    // `createdAt` / `updatedAt` are stripped at any depth by canonicalization.
    // A node parameter that happens to use those names is user data, and a
    // one-field edit must not delete it.
    let workflow = json!({
        "id": "wf-1",
        "name": "Alpha",
        "active": false,
        "createdAt": "2026-01-01T00:00:00.000Z",
        "nodes": [{
            "id": "n1", "name": "Last 9", "type": "n8n-nodes-base.code",
            "typeVersion": 2, "position": [0, 0],
            "parameters": {
                "jsCode": "old();",
                "body": {"createdAt": "keep-me", "updatedAt": "keep-me-too"}
            }
        }],
        "connections": {},
        "settings": {"executionOrder": "v1"}
    });

    Mock::given(method("GET"))
        .and(path("/api/v1/workflows/wf-1"))
        .respond_with(ResponseTemplate::new(200).set_body_json(workflow.clone()))
        .mount(&server)
        .await;

    let captured = CapturedBody(Arc::new(std::sync::Mutex::new(None)));
    Mock::given(method("PUT"))
        .and(path("/api/v1/workflows/wf-1"))
        .and(captured.clone())
        .respond_with(ResponseTemplate::new(200).set_body_json(workflow))
        .expect(1)
        .mount(&server)
        .await;

    let output = base_command(repo.path())
        .args([
            "node",
            "set-remote",
            "--instance",
            "mock",
            "wf-1",
            "Last 9",
            "jsCode",
            "new();",
        ])
        .output()
        .expect("run node set-remote");

    assert!(
        output.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&output.stderr)
    );

    let body = captured
        .0
        .lock()
        .expect("lock")
        .clone()
        .expect("a PUT body");
    let params = &body["nodes"][0]["parameters"];
    assert_eq!(params["jsCode"], "new();", "the edit landed");
    assert_eq!(
        params["body"]["createdAt"], "keep-me",
        "a node parameter named createdAt must survive the edit"
    );
    assert_eq!(params["body"]["updatedAt"], "keep-me-too");
    // Top-level read-only fields are still not sent.
    assert!(body.get("createdAt").is_none());
    assert!(body.get("id").is_none());
}

#[tokio::test]
async fn get_node_shows_the_node_as_the_server_has_it() {
    let server = MockServer::start().await;
    let repo = tempdir().expect("tempdir");
    write_repo(repo.path(), &server.uri());

    // Canonicalization strips `createdAt`/`updatedAt` at every depth. That is
    // right for a tracked artifact and wrong for inspecting a live node: it
    // would report a parameter as absent while the server still has it.
    Mock::given(method("GET"))
        .and(path("/api/v1/workflows/wf-1"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "id": "wf-1", "name": "Alpha", "active": false,
            "nodes": [{
                "id": "n1", "name": "Code", "type": "n8n-nodes-base.code",
                "typeVersion": 2, "position": [0, 0],
                "parameters": {"body": {"createdAt": "keep-me", "updatedAt": "keep-me-too"}}
            }],
            "connections": {}
        })))
        .mount(&server)
        .await;

    let output = base_command(repo.path())
        .args(["get", "--instance", "mock", "wf-1", "--node", "Code"])
        .output()
        .expect("run get --node");

    assert!(
        output.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    let node = parse_json(&output.stdout)["data"]["node"].clone();
    assert_eq!(node["parameters"]["body"]["createdAt"], "keep-me");
    assert_eq!(node["parameters"]["body"]["updatedAt"], "keep-me-too");
}

/// n8n's ExecutionStatus includes `canceled`. A run that did not complete
/// successfully must not exit 0 just because it settled.
#[tokio::test]
async fn workflow_execute_treats_a_canceled_run_as_a_failure() {
    let server = MockServer::start().await;
    let repo = tempdir().expect("tempdir");
    write_repo(repo.path(), &server.uri());
    mount_manual_trigger_workflow(&server).await;
    Mock::given(method("POST"))
        .and(path("/rest/workflows/wf-1/run"))
        .respond_with(
            ResponseTemplate::new(200).set_body_json(json!({"data": {"executionId": "7"}})),
        )
        .mount(&server)
        .await;
    Mock::given(method("GET"))
        .and(path("/api/v1/executions/7"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "id": "7", "status": "canceled", "finished": true
        })))
        .mount(&server)
        .await;

    let output = base_command(repo.path())
        .env("N8NC_SESSION_COOKIE_MOCK", "n8n-auth=session-cookie")
        .env("N8NC_BROWSER_ID_MOCK", "browser-123")
        .args(["workflow", "execute", "--instance", "mock", "wf-1"])
        .output()
        .expect("run workflow execute");

    assert!(!output.status.success(), "a canceled run must not exit 0");
    let envelope = parse_json(&output.stderr);
    assert!(
        envelope["error"]["message"]
            .as_str()
            .unwrap_or_default()
            .contains("canceled"),
        "{}",
        envelope["error"]["message"]
    );
}

/// n8n instances predating the `status` field report completion through
/// `finished` alone. Those runs succeeded and must still exit 0.
#[tokio::test]
async fn workflow_execute_treats_a_finished_run_without_status_as_a_success() {
    let server = MockServer::start().await;
    let repo = tempdir().expect("tempdir");
    write_repo(repo.path(), &server.uri());
    mount_manual_trigger_workflow(&server).await;
    Mock::given(method("POST"))
        .and(path("/rest/workflows/wf-1/run"))
        .respond_with(
            ResponseTemplate::new(200).set_body_json(json!({"data": {"executionId": "8"}})),
        )
        .mount(&server)
        .await;
    Mock::given(method("GET"))
        .and(path("/api/v1/executions/8"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "id": "8", "finished": true
        })))
        .mount(&server)
        .await;

    let output = base_command(repo.path())
        .env("N8NC_SESSION_COOKIE_MOCK", "n8n-auth=session-cookie")
        .env("N8NC_BROWSER_ID_MOCK", "browser-123")
        .args(["workflow", "execute", "--instance", "mock", "wf-1"])
        .output()
        .expect("run workflow execute");

    assert!(
        output.status.success(),
        "a finished run without `status` must exit 0: {}",
        String::from_utf8_lossy(&output.stderr)
    );
}

#[tokio::test]
async fn api_requests_do_not_follow_cross_origin_redirects_with_the_api_key() {
    let server = MockServer::start().await;
    let elsewhere = MockServer::start().await;
    let repo = tempdir().expect("tempdir");
    write_repo(repo.path(), &server.uri());

    Mock::given(method("GET"))
        .and(path("/api/v1/workflows"))
        .respond_with(
            ResponseTemplate::new(302)
                .insert_header("Location", format!("{}/api/v1/workflows", elsewhere.uri())),
        )
        .mount(&server)
        .await;
    Mock::given(method("GET"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({"data": []})))
        .mount(&elsewhere)
        .await;

    let output = base_command(repo.path())
        .arg("ls")
        .arg("--instance")
        .arg("mock")
        .output()
        .expect("run ls");

    let leaked = elsewhere
        .received_requests()
        .await
        .expect("request recording")
        .iter()
        .filter(|request| request.headers.contains_key("x-n8n-api-key"))
        .count();
    assert_eq!(leaked, 0, "the API key was sent to another origin");
    assert!(!output.status.success(), "a refused redirect must fail");
    let envelope = parse_json(&output.stderr);
    assert_eq!(envelope["error"]["kind"], "network");
    let message = envelope["error"]["message"].as_str().unwrap_or_default();
    assert!(
        message.contains("another origin"),
        "error should explain the refused redirect: {message}"
    );
}

#[tokio::test]
async fn api_requests_follow_same_origin_redirects() {
    let server = MockServer::start().await;
    let repo = tempdir().expect("tempdir");
    write_repo(repo.path(), &server.uri());

    Mock::given(method("GET"))
        .and(path("/api/v1/workflows"))
        .and(MissingQueryParam("moved"))
        .respond_with(ResponseTemplate::new(302).insert_header(
            "Location",
            format!("{}/api/v1/workflows?moved=1", server.uri()),
        ))
        .mount(&server)
        .await;
    Mock::given(method("GET"))
        .and(path("/api/v1/workflows"))
        .and(query_param("moved", "1"))
        .and(header("x-n8n-api-key", "test-token"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "data": [{"id": "wf-1", "name": "Alpha"}]
        })))
        .mount(&server)
        .await;

    let output = base_command(repo.path())
        .arg("ls")
        .arg("--instance")
        .arg("mock")
        .output()
        .expect("run ls");

    assert!(
        output.status.success(),
        "same-origin redirect should be followed: {}",
        String::from_utf8_lossy(&output.stdout)
    );
    let envelope = parse_json(&output.stdout);
    assert_eq!(envelope["data"]["items"][0]["id"], "wf-1");
}

#[tokio::test]
async fn rest_session_requests_do_not_follow_cross_origin_redirects_with_the_session() {
    let server = MockServer::start().await;
    let elsewhere = MockServer::start().await;
    let repo = tempdir().expect("tempdir");
    write_repo(repo.path(), &server.uri());

    Mock::given(method("GET"))
        .and(path("/rest/credentials"))
        .respond_with(
            ResponseTemplate::new(302)
                .insert_header("Location", format!("{}/rest/credentials", elsewhere.uri())),
        )
        .mount(&server)
        .await;
    Mock::given(method("GET"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({"data": []})))
        .mount(&elsewhere)
        .await;

    let output = base_command(repo.path())
        .env(
            "N8NC_SESSION_COOKIE_MOCK",
            rest_session_cookie("browser-123"),
        )
        .env("N8NC_BROWSER_ID_MOCK", "browser-123")
        .arg("credential")
        .arg("ls")
        .arg("--instance")
        .arg("mock")
        .arg("--source")
        .arg("rest-session")
        .output()
        .expect("run credential ls");

    let received = elsewhere
        .received_requests()
        .await
        .expect("request recording");
    assert!(
        received.is_empty(),
        "the browser session was sent to another origin: {:?}",
        received
            .iter()
            .map(|request| request.headers.keys().cloned().collect::<Vec<_>>())
            .collect::<Vec<_>>()
    );
    assert!(!output.status.success(), "a refused redirect must fail");
}

#[tokio::test]
async fn trigger_stops_at_a_cross_origin_redirect_and_reports_it() {
    let server = MockServer::start().await;
    let elsewhere = MockServer::start().await;
    let repo = tempdir().expect("tempdir");
    write_repo(repo.path(), &server.uri());
    let landing = format!("{}/landing", elsewhere.uri());

    Mock::given(method("POST"))
        .and(path("/webhook/hook"))
        .and(header("x-api-key", "webhook-secret"))
        .respond_with(ResponseTemplate::new(303).insert_header("Location", landing.as_str()))
        .mount(&server)
        .await;
    Mock::given(method("GET"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({"reached": true})))
        .mount(&elsewhere)
        .await;

    let output = base_command(repo.path())
        .arg("trigger")
        .arg("--instance")
        .arg("mock")
        .arg("/webhook/hook")
        .arg("--header")
        .arg("X-API-Key: webhook-secret")
        .arg("--query")
        .arg("token=query-secret")
        .output()
        .expect("run trigger");

    let received = elsewhere
        .received_requests()
        .await
        .expect("request recording");
    assert!(
        received.is_empty(),
        "the trigger followed a redirect to another origin: {received:?}"
    );
    assert!(
        output.status.success(),
        "the webhook's redirect is its response: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    let envelope = parse_json(&output.stdout);
    assert_eq!(envelope["data"]["status"], 303);
    assert_eq!(envelope["data"]["headers"]["location"], landing);
}

#[tokio::test]
async fn trigger_follows_same_origin_redirects() {
    let server = MockServer::start().await;
    let repo = tempdir().expect("tempdir");
    write_repo(repo.path(), &server.uri());

    Mock::given(method("POST"))
        .and(path("/webhook/old"))
        .respond_with(
            ResponseTemplate::new(307)
                .insert_header("Location", format!("{}/webhook/new", server.uri())),
        )
        .mount(&server)
        .await;
    Mock::given(method("POST"))
        .and(path("/webhook/new"))
        .and(header("x-api-key", "webhook-secret"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({"moved": true})))
        .mount(&server)
        .await;

    let output = base_command(repo.path())
        .arg("trigger")
        .arg("--instance")
        .arg("mock")
        .arg("/webhook/old")
        .arg("--header")
        .arg("X-API-Key: webhook-secret")
        .output()
        .expect("run trigger");

    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    let envelope = parse_json(&output.stdout);
    assert_eq!(envelope["data"]["status"], 200);
    assert_eq!(envelope["data"]["body"]["moved"], true);
}

#[cfg(target_os = "linux")]
#[tokio::test]
async fn auth_list_reports_an_unreachable_keyring_as_unavailable() {
    let repo = tempdir().expect("tempdir");
    write_repo(repo.path(), "https://example.test");

    let output = base_command(repo.path())
        .env_remove("N8NC_TOKEN_MOCK")
        .arg("auth")
        .arg("list")
        .output()
        .expect("run auth list without a keyring");

    assert!(output.status.success());
    let envelope = parse_json(&output.stdout);
    let instance = &envelope["data"]["instances"][0];
    assert_eq!(instance["token_source"], "unavailable");
    assert_eq!(instance["session_cookie_source"], "unavailable");
    assert_eq!(instance["browser_id_source"], "unavailable");
    assert_eq!(instance["session_ready"], false);
}

#[cfg(target_os = "linux")]
#[tokio::test]
async fn auth_add_without_a_reachable_keyring_suggests_the_env_var() {
    let repo = tempdir().expect("tempdir");
    write_repo(repo.path(), "https://example.test");

    let output = base_command(repo.path())
        .arg("auth")
        .arg("add")
        .arg("mock")
        .arg("--token")
        .arg("secret-token")
        .output()
        .expect("run auth add without a keyring");

    assert!(
        !output.status.success(),
        "storing must fail, not be dropped"
    );
    let envelope = parse_json(&output.stderr);
    assert_eq!(envelope["error"]["kind"], "auth");
    let hint = envelope["error"]["hint"].as_str().unwrap_or_default();
    assert!(hint.contains("N8NC_TOKEN_MOCK"), "hint: {hint}");
}

/// Puts a fake `security` first on PATH that records its arguments and exits
/// with `exit_code` (36 is what `security` returns for a locked keychain,
/// errSecInteractionNotAllowed). Returns the PATH value and the log file.
#[cfg(target_os = "macos")]
fn fake_security(dir: &Path, exit_code: i32) -> (String, PathBuf) {
    let bin = dir.join("bin");
    fs::create_dir_all(&bin).expect("create fake bin dir");
    let log = dir.join("security.log");
    let script = bin.join("security");
    fs::write(
        &script,
        format!(
            "#!/bin/sh\necho \"$*\" >> '{}'\necho 'User interaction is not allowed.' >&2\nexit {exit_code}\n",
            log.display()
        ),
    )
    .expect("write fake security");
    fs::set_permissions(&script, fs::Permissions::from_mode(0o755)).expect("chmod fake security");
    let path = format!(
        "{}:{}",
        bin.display(),
        std::env::var("PATH").unwrap_or_default()
    );
    (path, log)
}

#[cfg(target_os = "macos")]
#[tokio::test]
async fn a_locked_macos_keychain_is_reported_as_unavailable_with_the_env_var() {
    let repo = tempdir().expect("tempdir");
    write_repo(repo.path(), "https://example.test");
    let (search_path, _log) = fake_security(repo.path(), 36);

    let output = common::keyless_command(repo.path())
        .env("PATH", &search_path)
        .arg("ls")
        .arg("--instance")
        .arg("mock")
        .output()
        .expect("run ls with a locked keychain");
    assert_eq!(output.status.code(), Some(4));
    let envelope = parse_json(&output.stderr);
    assert_eq!(envelope["error"]["kind"], "auth");
    let hint = envelope["error"]["hint"].as_str().unwrap_or_default();
    assert!(hint.contains("N8NC_TOKEN_MOCK"), "hint: {hint}");

    let output = common::keyless_command(repo.path())
        .env("PATH", &search_path)
        .arg("auth")
        .arg("list")
        .output()
        .expect("run auth list with a locked keychain");
    assert!(output.status.success());
    let instance = &parse_json(&output.stdout)["data"]["instances"][0];
    assert_eq!(instance["token_source"], "unavailable");
    assert_eq!(instance["session_cookie_source"], "unavailable");
    assert_eq!(instance["session_ready"], false);
}

#[cfg(target_os = "macos")]
#[tokio::test]
async fn a_locked_macos_keychain_leaves_session_auth_unconfigured() {
    let server = MockServer::start().await;
    let repo = tempdir().expect("tempdir");
    write_repo(repo.path(), &server.uri());
    let (search_path, _log) = fake_security(repo.path(), 36);

    Mock::given(method("GET"))
        .and(path("/api/v1/credentials"))
        .respond_with(ResponseTemplate::new(405).set_body_json(json!({
            "message": "GET method not allowed"
        })))
        .mount(&server)
        .await;
    Mock::given(method("GET"))
        .and(path("/api/v1/workflows"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({"data": []})))
        .mount(&server)
        .await;

    let output = base_command(repo.path())
        .env("PATH", &search_path)
        .arg("credential")
        .arg("ls")
        .arg("--instance")
        .arg("mock")
        .output()
        .expect("run credential ls with a locked keychain");

    assert!(
        output.status.success(),
        "the fallback must not abort on the keychain: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    let envelope = parse_json(&output.stdout);
    assert_eq!(envelope["data"]["resolved_source"], "workflow_references");
}

#[cfg(target_os = "macos")]
#[tokio::test]
async fn credential_ls_from_the_public_api_never_reads_the_session_from_the_keychain() {
    let server = MockServer::start().await;
    let repo = tempdir().expect("tempdir");
    write_repo(repo.path(), &server.uri());
    let (search_path, log) = fake_security(repo.path(), 36);

    Mock::given(method("GET"))
        .and(path("/api/v1/credentials"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({"data": []})))
        .mount(&server)
        .await;
    Mock::given(method("GET"))
        .and(path("/api/v1/workflows"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({"data": []})))
        .mount(&server)
        .await;

    let output = base_command(repo.path())
        .env("PATH", &search_path)
        .arg("credential")
        .arg("ls")
        .arg("--instance")
        .arg("mock")
        .arg("--source")
        .arg("public")
        .output()
        .expect("run credential ls");

    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    let calls = fs::read_to_string(&log).unwrap_or_default();
    assert!(
        calls.is_empty(),
        "the keychain was read for a public-API listing: {calls}"
    );
}
