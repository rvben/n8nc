use std::{fs, path::Path};

use assert_cmd::Command;
use serde_json::{Value, json};

/// The binary in JSON mode for `repo_root`, with no token configured.
pub fn keyless_command(repo_root: &Path) -> Command {
    let mut command = Command::cargo_bin("n8nc").expect("n8nc binary");
    command.arg("--json").arg("--repo-root").arg(repo_root);
    // Point the Secret Service client at a session bus that does not exist,
    // as on WSL and headless Linux, so tests never touch a real keyring.
    #[cfg(target_os = "linux")]
    command.env(
        "DBUS_SESSION_BUS_ADDRESS",
        format!("unix:path={}", repo_root.join("no-session-bus").display()),
    );
    command
}

pub fn base_command(repo_root: &Path) -> Command {
    let mut command = keyless_command(repo_root);
    command.env("N8NC_TOKEN_MOCK", "test-token");
    command
}

pub fn write_repo(root: &Path, base_url: &str) {
    write_repo_with_alias(root, base_url, "mock");
}

pub fn write_repo_with_alias(root: &Path, base_url: &str, alias: &str) {
    fs::create_dir_all(root.join("workflows")).expect("workflow dir");
    fs::create_dir_all(root.join(".n8n").join("cache")).expect("cache dir");
    let config = format!(
        r#"schema_version = 1
default_instance = "{alias}"
workflow_dir = "workflows"

[instances.{alias}]
base_url = "{base_url}"
api_version = "v1"
"#
    );
    fs::write(root.join("n8n.toml"), config).expect("write n8n.toml");
}

pub fn workflow_fixture(id: &str, name: &str, active: bool) -> Value {
    json!({
        "id": id,
        "name": name,
        "active": active,
        "nodes": [],
        "connections": {}
    })
}

pub fn write_tracked_workflow(
    root: &Path,
    alias: &str,
    id: &str,
    name: &str,
) -> std::path::PathBuf {
    let workflow_path = root.join("workflows").join(format!(
        "{}--{}.workflow.json",
        name.to_lowercase().replace(' ', "-"),
        id
    ));
    fs::write(
        &workflow_path,
        serde_json::to_string_pretty(&json!({
            "id": id,
            "name": name,
            "active": false,
            "settings": {},
            "nodes": [],
            "connections": {}
        }))
        .expect("serialize workflow"),
    )
    .expect("write tracked workflow");

    let slug = name.to_lowercase().replace(' ', "-");
    let meta_path = root
        .join("workflows")
        .join(format!("{slug}--{id}.meta.json"));
    let local_relpath = format!("workflows/{slug}--{id}.workflow.json");
    fs::write(
        &meta_path,
        serde_json::to_string_pretty(&json!({
            "schema_version": 1,
            "canonical_version": 1,
            "hash_algorithm": "sha256",
            "instance": alias,
            "workflow_id": id,
            "local_relpath": local_relpath,
            "pulled_at": "2026-03-26T00:00:00Z",
            "remote_updated_at": null,
            "remote_hash": "sha256:test"
        }))
        .expect("serialize meta"),
    )
    .expect("write meta");

    // Write cache snapshot (required for diff tests and existing behavioral tests)
    fs::write(
        root.join(".n8n")
            .join("cache")
            .join(format!("{alias}--{id}.workflow.json")),
        serde_json::to_string_pretty(&workflow_fixture(id, name, false)).expect("serialize cache"),
    )
    .expect("write cache");

    workflow_path
}

pub fn parse_json(bytes: &[u8]) -> Value {
    serde_json::from_slice(bytes).expect("valid json output")
}

/// Records the file as it stands as the version last pulled, so that it counts
/// as free of local edits.
pub fn mark_as_pulled(root: &Path, workflow_path: &Path) {
    let output = keyless_command(root)
        .arg("status")
        .output()
        .expect("run status");
    let status = parse_json(&output.stdout);
    let name = workflow_path.file_name().expect("file name");
    let hash = status["data"]["workflows"]
        .as_array()
        .expect("status rows")
        .iter()
        .find(|row| {
            row["file"]
                .as_str()
                .is_some_and(|file| Path::new(file).file_name() == Some(name))
        })
        .expect("status row")["local_hash"]
        .clone();

    let meta_path = workflow_path
        .to_str()
        .expect("utf8 path")
        .replace(".workflow.json", ".meta.json");
    let mut meta: Value =
        serde_json::from_str(&fs::read_to_string(&meta_path).expect("read meta")).expect("meta");
    meta["canonical_version"] = json!(2);
    meta["remote_hash"] = hash;
    fs::write(meta_path, meta.to_string()).expect("write meta");
}
