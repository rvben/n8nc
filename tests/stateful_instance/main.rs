//! Runs sequences of real commands against an n8n instance that keeps state,
//! and checks what the instance and the repo hold afterwards.

mod twin;

use std::fs;

use serde_json::{Value, json};
use twin::{Instance, Repo, json_file};

/// A workflow whose every setting differs from what the CLI would default to,
/// so that a write which resets one is visible.
fn workflow(id: &str, name: &str, active: bool) -> Value {
    json!({
        "id": id,
        "name": name,
        "active": active,
        "tags": [{"id": "tag-1", "name": "ops"}],
        "settings": {
            "executionOrder": "v0",
            "saveDataErrorExecution": "none",
            "saveDataSuccessExecution": "none",
            "saveManualExecutions": false,
            "saveExecutionProgress": false,
            "timezone": "Europe/Amsterdam",
            "binaryMode": "separate"
        },
        "nodes": [{
            "id": format!("{id}-node"),
            "name": "Start",
            "type": "n8n-nodes-base.set",
            "typeVersion": 3,
            "position": [0, 0],
            "disabled": true,
            "parameters": {"value": "before"}
        }],
        "connections": {},
        "staticData": {"cursor": 7}
    })
}

fn with_value(mut workflow: Value, value: &str) -> Value {
    workflow["nodes"][0]["parameters"]["value"] = value.into();
    workflow
}

/// `count` workflows that only fill up the instance.
fn fill(instance: &Instance, count: usize) {
    for n in 0..count {
        instance.seed(workflow(
            &format!("fill-{n}"),
            &format!("Filler {n}"),
            false,
        ));
    }
}

#[tokio::test]
async fn a_new_workflow_can_be_created_changed_switched_and_removed() {
    let instance = Instance::start().await;
    instance.seed(workflow("keep", "Untouched", true));
    let before = instance.workflows();
    let repo = Repo::new(&[("mock", &instance)]);

    repo.ok(&["workflow", "new", "Nightly Sync", "--id", "draft"]);
    let draft = "workflows/nightly-sync--draft.workflow.json";
    repo.ok(&[
        "node",
        "add",
        draft,
        "--name",
        "Start",
        "--type",
        "n8n-nodes-base.set",
        "--disabled",
    ]);
    let created = repo.ok(&["workflow", "create", draft]);
    assert_eq!(created["workflow_id"], "new-1");
    assert_eq!(instance.get("new-1")["name"], "Nightly Sync");
    assert_eq!(instance.get("new-1")["active"], false);
    assert_eq!(instance.get("new-1")["nodes"][0]["disabled"], true);
    let file = "workflows/nightly-sync--new-1.workflow.json";
    assert_eq!(
        repo.tracked(),
        [
            "nightly-sync--new-1.meta.json",
            "nightly-sync--new-1.workflow.json"
        ],
        "the draft is replaced by the tracked workflow"
    );

    repo.ok(&["node", "set", file, "Start", "note", "after"]);
    assert_eq!(repo.ok(&["push", file, "--verify"])["verified"], true);
    assert_eq!(
        instance.get("new-1")["nodes"][0]["parameters"]["note"],
        "after"
    );

    repo.ok(&["activate", "Nightly Sync"]);
    assert_eq!(instance.get("new-1")["active"], true);
    repo.ok(&["deactivate", "new-1"]);
    assert_eq!(instance.get("new-1")["active"], false);
    assert_eq!(json_file(&repo.path(file))["active"], false);
    assert_eq!(repo.ok(&["push", file])["changed"], false);

    repo.ok(&["workflow", "rm", "new-1", "--yes"]);
    assert_eq!(instance.workflows(), before);
    assert!(repo.tracked().is_empty(), "{:?}", repo.tracked());
}

#[tokio::test]
async fn push_changes_what_was_edited_and_nothing_else() {
    let instance = Instance::start().await;
    let one = workflow("wf-1", "One", false);
    let two = workflow("wf-2", "Two", true);
    instance.seed(one.clone());
    instance.seed(two.clone());
    let repo = Repo::new(&[("mock", &instance)]);
    repo.ok(&["pull", "--all"]);

    let file = "workflows/one--wf-1.workflow.json";
    repo.ok(&["node", "set", file, "Start", "value", "after"]);
    repo.ok(&["push", file]);
    assert_eq!(instance.get("wf-1"), with_value(one.clone(), "after"));

    // The same edit through the batch path, on an active workflow.
    let file = "workflows/two--wf-2.workflow.json";
    repo.ok(&["node", "set", file, "Start", "value", "after"]);
    assert_eq!(repo.ok(&["push", "--all"])["pushed"], 1);
    assert_eq!(instance.get("wf-2"), with_value(two, "after"));
    assert_eq!(instance.get("wf-1"), with_value(one, "after"));
}

#[tokio::test]
async fn neither_push_overwrites_an_edit_made_on_the_instance() {
    let instance = Instance::start().await;
    instance.seed(workflow("wf-1", "One", false));
    let repo = Repo::new(&[("mock", &instance)]);
    repo.ok(&["pull", "wf-1"]);
    let file = "workflows/one--wf-1.workflow.json";
    repo.ok(&["node", "set", file, "Start", "value", "mine"]);

    instance.edit("wf-1", |item| {
        item["nodes"][0]["parameters"]["value"] = "theirs".into();
    });
    let theirs = instance.workflows();

    assert_eq!(repo.fails(&["push", file])["kind"], "conflict");
    assert_eq!(instance.workflows(), theirs);
    let error = repo.fails(&["push", "--all"]);
    assert_eq!(error["message"], "1 of 1 workflow(s) failed to push.");
    assert_eq!(instance.workflows(), theirs);
}

#[tokio::test]
async fn set_remote_changes_one_value_and_keeps_the_activation_state() {
    let instance = Instance::start().await;
    let off = workflow("wf-off", "Off", false);
    let on = workflow("wf-on", "On", true);
    instance.seed(off.clone());
    instance.seed(on.clone());
    let repo = Repo::new(&[("mock", &instance)]);

    // `binaryMode` cannot be written through the public API, so it is left out
    // here: `set-remote` sends the settings it read.
    for id in ["wf-off", "wf-on"] {
        instance.edit(id, |item| {
            item["settings"]
                .as_object_mut()
                .unwrap()
                .remove("binaryMode");
        });
    }
    let without_binary_mode = |mut item: Value| {
        item["settings"]
            .as_object_mut()
            .unwrap()
            .remove("binaryMode");
        item
    };

    repo.ok(&["node", "set-remote", "wf-off", "Start", "value", "after"]);
    repo.ok(&["node", "set-remote", "On", "Start", "value", "after"]);
    assert_eq!(
        instance.workflows(),
        [
            with_value(without_binary_mode(off), "after"),
            with_value(without_binary_mode(on), "after")
        ]
    );
}

/// The public API serves at most 250 workflows a page.
#[tokio::test]
async fn a_name_is_looked_up_on_every_page() {
    let instance = Instance::start().await;
    instance.seed(workflow("early", "Twice", false));
    fill(&instance, 250);
    instance.seed(workflow("late", "Twice", false));
    instance.seed(workflow("last", "Only Once", false));
    let repo = Repo::new(&[("mock", &instance)]);

    repo.ok(&["activate", "Only Once"]);
    assert_eq!(instance.get("last")["active"], true);

    let before = instance.workflows();
    let error = repo.fails(&["workflow", "rm", "Twice", "--yes"]);
    assert_eq!(error["message"], "Multiple workflows matched `Twice`.");
    assert_eq!(instance.workflows(), before, "nothing was deleted");

    assert_eq!(repo.ok(&["pull", "--all"])["pulled"], 253);
}

#[tokio::test]
async fn pull_follows_a_rename_and_prunes_only_the_pulled_instance() {
    let mock = Instance::start().await;
    let other = Instance::start().await;
    mock.seed(workflow("stays", "Stays", false));
    mock.seed(workflow("goes", "Goes", false));
    other.seed(workflow("elsewhere", "Elsewhere", false));
    let repo = Repo::new(&[("mock", &mock), ("other", &other)]);
    repo.ok(&["pull", "--all"]);
    repo.ok(&["pull", "--all", "--instance", "other"]);

    mock.edit("stays", |item| item["name"] = "Renamed".into());
    repo.ok(&["workflow", "rm", "goes", "--yes", "--keep-local"]);
    let report = repo.ok(&["pull", "--all", "--prune"]);
    assert_eq!(report["pruned"], 1);
    assert_eq!(
        repo.tracked(),
        [
            "elsewhere--elsewhere.meta.json",
            "elsewhere--elsewhere.workflow.json",
            "renamed--stays.meta.json",
            "renamed--stays.workflow.json",
        ]
    );
}

/// Two instances can hold a workflow with the same ID, for instance when one
/// was restored from a copy of the other.
#[tokio::test]
async fn switching_a_workflow_on_one_instance_leaves_the_others_file_alone() {
    let mock = Instance::start().await;
    let other = Instance::start().await;
    mock.seed(workflow("wf-1", "One", false));
    other.seed(with_value(workflow("wf-1", "One", false), "other"));
    let repo = Repo::new(&[("mock", &mock), ("other", &other)]);
    repo.ok(&["pull", "wf-1"]);
    let meta = repo.path("workflows/one--wf-1.meta.json");
    let file = repo.path("workflows/one--wf-1.workflow.json");
    let tracked = (json_file(&meta), json_file(&file));

    repo.ok(&["activate", "wf-1", "--instance", "other"]);
    assert_eq!(other.get("wf-1")["active"], true);
    assert_eq!(mock.get("wf-1")["active"], false);
    assert_eq!((json_file(&meta), json_file(&file)), tracked);
}

fn files(ids: &[&str]) -> Vec<String> {
    let mut names: Vec<String> = ids
        .iter()
        .flat_map(|id| {
            [
                format!("{id}--{id}.meta.json"),
                format!("{id}--{id}.workflow.json"),
            ]
        })
        .collect();
    names.sort();
    names
}

#[tokio::test]
async fn prune_keeps_the_workflows_a_filter_left_out() {
    let instance = Instance::start().await;
    instance.seed(workflow("on", "on", true));
    instance.seed(workflow("off", "off", false));
    let repo = Repo::new(&[("mock", &instance)]);
    repo.ok(&["pull", "--all"]);

    for filter in ["--active", "--inactive"] {
        let report = repo.ok(&["pull", "--all", filter, "--prune"]);
        assert_eq!(report["pruned"], 0, "{filter}: {report}");
        assert_eq!(repo.tracked(), files(&["off", "on"]), "{filter}");
    }

    // A workflow that is gone is pruned whichever filter is in use.
    repo.ok(&["workflow", "rm", "off", "--yes", "--keep-local"]);
    let report = repo.ok(&["pull", "--all", "--active", "--prune"]);
    assert_eq!(report["pruned"], 1, "{report}");
    assert_eq!(repo.tracked(), files(&["on"]));
}

#[tokio::test]
async fn prune_keeps_a_workflow_an_incomplete_listing_left_out() {
    let instance = Instance::start().await;
    instance.seed(workflow("seen", "seen", false));
    instance.seed(workflow("missed", "missed", false));
    let repo = Repo::new(&[("mock", &instance)]);
    repo.ok(&["pull", "--all"]);

    instance.leave_out_of_listing("missed");
    let report = repo.ok(&["pull", "--all", "--prune"]);
    assert_eq!(report["pruned"], 0, "{report}");
    assert_eq!(repo.tracked(), files(&["missed", "seen"]));
}

#[tokio::test]
async fn prune_keeps_a_file_when_the_deletion_cannot_be_confirmed() {
    let instance = Instance::start().await;
    instance.seed(workflow("unsure", "unsure", false));
    let repo = Repo::new(&[("mock", &instance)]);
    repo.ok(&["pull", "--all"]);

    instance.leave_out_of_listing("unsure");
    instance.fail_reads_of("unsure");
    let error = repo.fails(&["pull", "--all", "--prune"]);
    assert_eq!(error["kind"], "api", "{error}");
    assert_eq!(
        error["message"],
        "Kept 1 local file(s): the instance could not be asked whether their workflows still exist."
    );
    assert_eq!(repo.tracked(), files(&["unsure"]));
}

#[tokio::test]
async fn prune_keeps_a_file_with_unpushed_edits() {
    let instance = Instance::start().await;
    instance.seed(workflow("edited", "edited", false));
    instance.seed(workflow("plain", "plain", false));
    let repo = Repo::new(&[("mock", &instance)]);
    repo.ok(&["pull", "--all"]);
    let file = "workflows/edited--edited.workflow.json";
    repo.ok(&["node", "set", file, "Start", "value", "mine"]);
    for id in ["edited", "plain"] {
        repo.ok(&["workflow", "rm", id, "--yes", "--keep-local"]);
    }

    let report = repo.ok(&["pull", "--all", "--prune"]);
    assert_eq!(report["pruned"], 1, "{report}");
    assert_eq!(report["prune_kept"], 1, "{report}");
    assert_eq!(report["prune_kept_results"][0]["workflow_id"], "edited");
    assert_eq!(repo.tracked(), files(&["edited"]));
    assert_eq!(
        json_file(&repo.path(file))["nodes"][0]["parameters"]["value"],
        "mine"
    );
}

/// Node parameters and node names are the user's, including ones that look like
/// the timestamps n8n puts on records.
fn timestamped_names() -> Value {
    let mut item = workflow("wf-1", "One", false);
    item["nodes"][0]["parameters"] = json!({
        "value": "before",
        "createdAt": "2020-01-01",
        "filter": {"updatedAt": "={{ $now }}"},
        "fields": [{"createdAt": "first"}]
    });
    item["nodes"][0]["name"] = "updatedAt".into();
    item["connections"] = json!({"updatedAt": {"main": [[]]}});
    item
}

#[tokio::test]
async fn parameters_named_like_timestamps_survive_pull_push_diff_and_status() {
    let instance = Instance::start().await;
    instance.seed(timestamped_names());
    let repo = Repo::new(&[("mock", &instance)]);
    repo.ok(&["pull", "wf-1"]);
    let file = "workflows/one--wf-1.workflow.json";
    let pulled = json_file(&repo.path(file));
    let remote = instance.get("wf-1");
    assert_eq!(pulled["nodes"], remote["nodes"]);
    assert_eq!(pulled["connections"], remote["connections"]);

    repo.ok(&["node", "set", file, "updatedAt", "value", "after"]);
    repo.ok(&["push", file]);
    assert_eq!(
        instance.get("wf-1"),
        with_value(timestamped_names(), "after")
    );

    // A change to such a parameter alone is a change, locally and remotely.
    repo.ok(&["node", "set", file, "updatedAt", "createdAt", "mine"]);
    let status = repo.ok(&["status"]);
    assert_eq!(status["workflows"][0]["state"], "modified", "{status}");
    let diff = repo.ok(&["diff", file]);
    assert_eq!(diff["changed_sections"], json!(["nodes"]), "{diff}");
    repo.ok(&["push", file]);
    assert_eq!(
        instance.get("wf-1")["nodes"][0]["parameters"]["createdAt"],
        "mine"
    );

    instance.edit("wf-1", |item| {
        item["nodes"][0]["parameters"]["createdAt"] = "theirs".into();
    });
    let status = repo.ok(&["status", "--refresh"]);
    assert_eq!(status["workflows"][0]["sync_state"], "drifted", "{status}");
}

/// Files pulled while those names were still being dropped: the sidecar records
/// the hash of the file without them, so the instance reads as changed.
#[tokio::test]
async fn a_file_that_lost_parameters_is_not_pushed_over_the_instance() {
    let instance = Instance::start().await;
    let mut lossy = workflow("wf-1", "One", false);
    instance.seed(lossy.clone());
    let repo = Repo::new(&[("mock", &instance)]);
    repo.ok(&["pull", "wf-1"]);
    instance.edit("wf-1", |item| {
        item["nodes"][0]["parameters"]["createdAt"] = "kept".into();
    });
    let file = "workflows/one--wf-1.workflow.json";
    repo.ok(&["node", "set", file, "Start", "value", "mine"]);

    assert_eq!(repo.fails(&["push", file])["kind"], "conflict");
    lossy["nodes"][0]["parameters"]["createdAt"] = "kept".into();
    assert_eq!(instance.get("wf-1")["nodes"], lossy["nodes"]);

    repo.ok(&["pull", "wf-1"]);
    assert_eq!(
        json_file(&repo.path(file))["nodes"][0]["parameters"]["createdAt"],
        "kept"
    );
}

#[tokio::test]
async fn fmt_removes_nothing_from_other_json_files() {
    let instance = Instance::start().await;
    let repo = Repo::new(&[("mock", &instance)]);
    let data = json!({"updatedAt": "today", "rows": [{"createdAt": "yesterday"}]});
    fs::write(repo.path("data.json"), data.to_string()).expect("write data.json");

    repo.ok(&["fmt", repo.path("data.json").to_str().expect("utf8 path")]);
    assert_eq!(json_file(&repo.path("data.json")), data);
}
