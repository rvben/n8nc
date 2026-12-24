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

/// Replace one setting in a local file; `None` removes it.
fn set_setting(repo: &Repo, file: &str, key: &str, value: Option<&str>) {
    let path = repo.path(file);
    let mut workflow = json_file(&path);
    let settings = workflow["settings"].as_object_mut().expect("settings");
    match value {
        Some(value) => settings.insert(key.into(), value.into()),
        None => settings.remove(key),
    };
    fs::write(&path, workflow.to_string()).expect("write workflow");
}

#[tokio::test]
async fn a_changed_time_saved_mode_is_pushed_where_n8n_knows_it() {
    let file = "workflows/one--wf-1.workflow.json";
    let mut stored = workflow("wf-1", "One", false);
    stored["settings"]["timeSavedMode"] = "fixed".into();
    stored["settings"]["credentialResolverId"] = "resolver-1".into();
    let mut changed = stored.clone();
    changed["settings"]["timeSavedMode"] = "dynamic".into();

    for push in [&["push", file][..], &["push", "--all"]] {
        let instance = Instance::start().await.newer();
        instance.seed(stored.clone());
        let repo = Repo::new(&[("mock", &instance)]);
        repo.ok(&["pull", "--all"]);
        set_setting(&repo, file, "timeSavedMode", Some("dynamic"));
        repo.ok(push);
        assert_eq!(instance.get("wf-1"), changed, "{push:?}");
        assert_eq!(
            json_file(&repo.path(file))["settings"]["timeSavedMode"],
            "dynamic"
        );

        // The server keeps a setting that is left out, so it cannot be removed.
        set_setting(&repo, file, "timeSavedMode", None);
        repo.fails(push);
        assert_eq!(instance.get("wf-1"), changed, "{push:?}");
    }

    let instance = Instance::start().await;
    instance.seed(stored.clone());
    let repo = Repo::new(&[("mock", &instance)]);
    repo.ok(&["pull", "--all"]);
    set_setting(&repo, file, "timeSavedMode", Some("dynamic"));
    let before = repo.snapshot();
    let error = repo.fails(&["push", file]);
    assert_eq!(error["kind"], "validation", "{error}");
    let message = error["message"].as_str().expect("message");
    assert!(message.starts_with("Nothing was pushed"), "{message}");
    assert!(message.contains("timeSavedMode"), "{message}");
    assert_eq!(instance.get("wf-1"), stored);
    assert_eq!(repo.snapshot(), before);
}

#[tokio::test]
async fn a_setting_n8n_ignores_or_rejects_does_not_stop_other_changes() {
    let file = "workflows/one--wf-1.workflow.json";
    let mut stored = workflow("wf-1", "One", false);
    stored["settings"]["timeSavedMode"] = "fixed".into();
    stored["settings"]["credentialResolverId"] = "resolver-1".into();
    for newer in [false, true] {
        let mut instance = Instance::start().await;
        if newer {
            instance = instance.newer();
        }
        instance.seed(stored.clone());
        let repo = Repo::new(&[("mock", &instance)]);
        repo.ok(&["pull", "--all"]);

        repo.ok(&["node", "set", file, "Start", "value", "after"]);
        repo.ok(&["push", file]);
        repo.ok(&["node", "set-remote", "wf-1", "Start", "value", "later"]);
        assert_eq!(instance.get("wf-1"), with_value(stored.clone(), "later"));

        repo.ok(&["pull", "--all"]);
        for key in ["binaryMode", "credentialResolverId"] {
            set_setting(&repo, file, key, Some("changed"));
            let error = repo.fails(&["push", file]);
            assert_eq!(error["kind"], "validation", "{key}: {error}");
            repo.ok(&["pull", "wf-1", "--force"]);
        }
        assert_eq!(instance.get("wf-1"), with_value(stored.clone(), "later"));
    }
}

#[tokio::test]
async fn create_keeps_time_saved_mode_where_n8n_knows_it() {
    for (newer, stripped) in [
        (false, json!(["binaryMode", "timeSavedMode"])),
        (true, json!(["binaryMode"])),
    ] {
        let mut instance = Instance::start().await;
        if newer {
            instance = instance.newer();
        }
        let repo = Repo::new(&[("mock", &instance)]);
        let mut draft = workflow("draft", "Draft", false);
        draft["settings"]["timeSavedMode"] = "fixed".into();
        for key in ["tags", "staticData"] {
            draft.as_object_mut().expect("draft").remove(key);
        }
        fs::write(repo.path("draft.workflow.json"), draft.to_string()).expect("write draft");

        let created = repo.ok(&["workflow", "create", "draft.workflow.json"]);

        assert_eq!(created["stripped_settings"], stripped);
        assert_eq!(instance.workflows().len(), 1);
        let mode = &instance.workflows()[0]["settings"]["timeSavedMode"];
        assert_eq!(*mode, if newer { json!("fixed") } else { Value::Null });
    }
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

    repo.ok(&["node", "set-remote", "wf-off", "Start", "value", "after"]);
    repo.ok(&["node", "set-remote", "On", "Start", "value", "after"]);
    assert_eq!(
        instance.workflows(),
        [with_value(off, "after"), with_value(on, "after")]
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

fn pair(name: &str) -> [String; 2] {
    [
        format!("{name}--wf-1.meta.json"),
        format!("{name}--wf-1.workflow.json"),
    ]
}

fn assert_names_both(message: &Value, path: &str) {
    let message = message.as_str().expect("message");
    for part in [path, "`mock`", "`other`"] {
        assert!(message.contains(part), "{part} missing from: {message}");
    }
}

#[tokio::test]
async fn pull_does_not_overwrite_the_file_of_another_instance() {
    for other_value in ["before", "other"] {
        let mock = Instance::start().await;
        let other = Instance::start().await;
        mock.seed(workflow("wf-1", "One", false));
        other.seed(with_value(workflow("wf-1", "One", false), other_value));
        let repo = Repo::new(&[("mock", &mock), ("other", &other)]);
        repo.ok(&["pull", "wf-1"]);
        let before = repo.snapshot();

        let error = repo.fails(&["pull", "wf-1", "--instance", "other"]);
        assert_eq!(error["kind"], "conflict", "{error}");
        assert_names_both(&error["message"], "workflows/one--wf-1.workflow.json");
        assert_eq!(repo.snapshot(), before, "{other_value}");

        let error = repo.fails(&["pull", "--all", "--instance", "other"]);
        assert_eq!(
            error["message"], "1 of 1 workflow(s) failed to pull.",
            "{other_value}"
        );
        assert_eq!(repo.snapshot(), before, "{other_value}");
    }
}

#[tokio::test]
async fn two_instances_keep_their_own_file_when_the_names_differ() {
    for all in [false, true] {
        let mock = Instance::start().await;
        let other = Instance::start().await;
        mock.seed(workflow("wf-1", "One", false));
        other.seed(workflow("wf-1", "Two", false));
        let repo = Repo::new(&[("mock", &mock), ("other", &other)]);
        let target = if all { "--all" } else { "wf-1" };
        repo.ok(&["pull", target]);
        repo.ok(&["pull", target, "--instance", "other"]);
        assert_eq!(repo.tracked(), [pair("one"), pair("two")].concat());

        // A rename still moves the pulled instance's own file, and only that.
        other.edit("wf-1", |item| item["name"] = "Three".into());
        repo.ok(&["pull", target, "--instance", "other"]);
        assert_eq!(repo.tracked(), [pair("one"), pair("three")].concat());

        // A rename onto the other instance's file name is refused.
        other.edit("wf-1", |item| item["name"] = "One".into());
        let before = repo.snapshot();
        repo.fails(&["pull", target, "--instance", "other"]);
        assert_eq!(repo.snapshot(), before);
    }
}

#[tokio::test]
async fn activate_and_rm_act_on_the_file_of_the_chosen_instance() {
    let mock = Instance::start().await;
    let other = Instance::start().await;
    mock.seed(workflow("wf-1", "One", false));
    other.seed(workflow("wf-1", "Two", false));
    let repo = Repo::new(&[("mock", &mock), ("other", &other)]);
    repo.ok(&["pull", "wf-1"]);
    let mock_only = repo.snapshot();
    repo.ok(&["pull", "wf-1", "--instance", "other"]);

    repo.ok(&["activate", "wf-1", "--instance", "other"]);
    let file = repo.path("workflows/two--wf-1.workflow.json");
    assert_eq!(json_file(&file)["active"], true);

    repo.ok(&["workflow", "rm", "wf-1", "--instance", "other", "--yes"]);
    assert_eq!(repo.snapshot(), mock_only);
}

#[tokio::test]
async fn rm_leaves_another_instances_file_when_the_chosen_one_has_none() {
    let mock = Instance::start().await;
    let other = Instance::start().await;
    mock.seed(workflow("wf-1", "One", false));
    other.seed(workflow("wf-1", "One", false));
    let repo = Repo::new(&[("mock", &mock), ("other", &other)]);
    repo.ok(&["pull", "wf-1"]);
    let before = repo.snapshot();

    repo.ok(&["workflow", "rm", "wf-1", "--instance", "other", "--yes"]);
    assert!(other.workflows().is_empty());
    assert_eq!(repo.snapshot(), before);
}

#[tokio::test]
async fn push_refuses_a_name_that_is_another_instances_file_before_writing() {
    for all in [false, true] {
        let mock = Instance::start().await;
        let other = Instance::start().await;
        mock.seed(workflow("wf-1", "One", false));
        other.seed(workflow("wf-1", "Two", false));
        let repo = Repo::new(&[("mock", &mock), ("other", &other)]);
        repo.ok(&["pull", "wf-1"]);
        repo.ok(&["pull", "wf-1", "--instance", "other"]);
        let file = "workflows/two--wf-1.workflow.json";
        let mut edited = json_file(&repo.path(file));
        edited["name"] = "One".into();
        fs::write(repo.path(file), edited.to_string()).expect("rename locally");
        let (remote, local) = (other.workflows(), repo.snapshot());

        if all {
            let error = repo.fails(&["push", "--all"]);
            assert_eq!(error["kind"], "api", "{error}");
        } else {
            let error = repo.fails(&["push", file]);
            assert_eq!(error["kind"], "conflict", "{error}");
            assert_names_both(&error["message"], "workflows/one--wf-1.workflow.json");
        }
        assert_eq!(other.workflows(), remote, "all: {all}");
        assert_eq!(repo.snapshot(), local, "all: {all}");
    }
}

/// Both instances number new workflows alike, so the second create lands on the
/// first one's file name. The ID is only known once the workflow exists.
#[tokio::test]
async fn create_does_not_overwrite_the_file_of_another_instance() {
    let mock = Instance::start().await;
    let other = Instance::start().await;
    let repo = Repo::new(&[("mock", &mock), ("other", &other)]);
    let draft = "workflows/nightly--draft.workflow.json";
    repo.ok(&["workflow", "new", "Nightly", "--id", "draft"]);
    repo.ok(&["workflow", "create", draft]);
    repo.ok(&["workflow", "new", "Nightly", "--id", "draft"]);
    let before = repo.snapshot();

    let error = repo.fails(&["workflow", "create", draft, "--instance", "other"]);
    assert_eq!(error["kind"], "conflict", "{error}");
    assert_names_both(&error["message"], "workflows/nightly--new-1.workflow.json");
    let message = error["message"].as_str().expect("message");
    assert!(message.contains("was created"), "{message}");
    assert_eq!(other.workflows().len(), 1);
    assert_eq!(repo.snapshot(), before);
}

const ONE: &str = "workflows/one--wf-1.workflow.json";

/// Pulls `wf-1` and changes a node value in the file without pushing it.
fn pull_and_edit(repo: &Repo) {
    repo.ok(&["pull", "wf-1"]);
    repo.ok(&["node", "set", ONE, "Start", "value", "mine"]);
}

fn value(repo: &Repo, file: &str) -> Value {
    json_file(&repo.path(file))["nodes"][0]["parameters"]["value"].clone()
}

async fn one() -> Instance {
    let instance = Instance::start().await;
    instance.seed(workflow("wf-1", "One", false));
    instance
}

#[tokio::test]
async fn pull_refuses_to_overwrite_unpushed_edits() {
    for target in ["wf-1", "One"] {
        for remote_changed in [false, true] {
            let case = format!("{target}, remote changed: {remote_changed}");
            let instance = one().await;
            let repo = Repo::new(&[("mock", &instance)]);
            pull_and_edit(&repo);
            if remote_changed {
                instance.edit("wf-1", |item| {
                    *item = with_value(item.clone(), "theirs");
                });
            }
            let before = repo.snapshot();

            let error = repo.fails(&["pull", target]);
            assert_eq!(error["kind"], "conflict", "{case}: {error}");
            let message = error["message"].as_str().expect("message");
            assert!(message.contains(ONE), "{case}: {message}");
            let hint = error["hint"].as_str().expect("hint");
            assert!(hint.contains("pull wf-1 --instance mock --force"), "{hint}");
            assert_eq!(repo.snapshot(), before, "{case}");

            if remote_changed {
                assert!(hint.contains("`push` would refuse"), "{hint}");
                assert_eq!(repo.fails(&["push", ONE])["kind"], "conflict");
                repo.ok(&["pull", target, "--force"]);
                assert_eq!(value(&repo, ONE), "theirs", "{case}");
            } else {
                assert!(hint.contains("n8nc push"), "{hint}");
                repo.ok(&["push", ONE]);
                assert_eq!(
                    instance.get("wf-1")["nodes"][0]["parameters"]["value"],
                    "mine"
                );
                repo.ok(&["pull", target]);
            }
        }
    }
}

#[tokio::test]
async fn pull_takes_a_file_that_already_matches_or_only_differs_in_layout() {
    let instance = one().await;
    let repo = Repo::new(&[("mock", &instance)]);
    repo.ok(&["pull", "wf-1"]);

    // Reformatted by an editor.
    let compact = json_file(&repo.path(ONE)).to_string();
    fs::write(repo.path(ONE), compact).expect("reformat");
    instance.edit("wf-1", |item| *item = with_value(item.clone(), "theirs"));
    repo.ok(&["pull", "wf-1"]);
    assert_eq!(value(&repo, ONE), "theirs");

    // The same change made on both sides.
    repo.ok(&["node", "set", ONE, "Start", "value", "both"]);
    instance.edit("wf-1", |item| *item = with_value(item.clone(), "both"));
    repo.ok(&["pull", "wf-1"]);
    assert_eq!(repo.ok(&["status"])["summary"]["clean"], 1);
}

#[tokio::test]
async fn pull_all_keeps_edited_files_and_pulls_the_rest() {
    for prune in [false, true] {
        for remote_changed in [false, true] {
            let case = format!("prune: {prune}, remote changed: {remote_changed}");
            let instance = one().await;
            instance.seed(workflow("wf-2", "Two", false));
            let repo = Repo::new(&[("mock", &instance)]);
            pull_and_edit(&repo);
            if remote_changed {
                instance.edit("wf-1", |item| *item = with_value(item.clone(), "theirs"));
            }
            let mut args = vec!["pull", "--all"];
            if prune {
                args.push("--prune");
            }

            let report = repo.ok(&args);
            assert_eq!(report["kept"], 1, "{case}: {report}");
            assert_eq!(report["pulled"], 1, "{case}: {report}");
            assert_eq!(report["failed"], 0, "{case}: {report}");
            let kept = report["results"]
                .as_array()
                .expect("results")
                .iter()
                .find(|row| row["workflow_id"] == "wf-1")
                .expect("row for wf-1");
            assert_eq!(kept["status"], "kept", "{case}: {report}");
            assert!(kept["reason"].as_str().is_some(), "{case}: {report}");
            assert!(kept["hint"].as_str().is_some(), "{case}: {report}");
            assert_eq!(value(&repo, ONE), "mine", "{case}");
            let text = repo.text(&args);
            assert!(text.contains("Kept wf-1"), "{case}: {text}");

            args.push("--force");
            let report = repo.ok(&args);
            assert_eq!(report["kept"], 0, "{case}: {report}");
            assert_eq!(report["pulled"], 1, "{case}: {report}");
            assert_eq!(
                value(&repo, ONE),
                if remote_changed { "theirs" } else { "before" },
                "{case}"
            );
        }
    }
}

#[tokio::test]
async fn a_remote_rename_does_not_delete_the_edited_file() {
    let instance = one().await;
    let repo = Repo::new(&[("mock", &instance)]);
    pull_and_edit(&repo);
    instance.edit("wf-1", |item| item["name"] = "Renamed".into());
    let before = repo.snapshot();

    let error = repo.fails(&["pull", "wf-1"]);
    assert_eq!(error["kind"], "conflict", "{error}");
    assert_eq!(repo.ok(&["pull", "--all"])["kept"], 1);
    assert_eq!(repo.snapshot(), before);

    repo.ok(&["pull", "wf-1", "--force"]);
    assert_eq!(repo.tracked(), pair("renamed"));
}

#[tokio::test]
async fn pull_does_not_overwrite_a_file_it_cannot_check() {
    let meta = "workflows/one--wf-1.meta.json";
    for damage in ["no sidecar", "unreadable sidecar", "unreadable workflow"] {
        let instance = one().await;
        let repo = Repo::new(&[("mock", &instance)]);
        pull_and_edit(&repo);
        match damage {
            "no sidecar" => fs::remove_file(repo.path(meta)).expect("remove"),
            "unreadable sidecar" => fs::write(repo.path(meta), "<<<<<<<").expect("damage"),
            _ => fs::write(repo.path(ONE), "<<<<<<<").expect("damage"),
        }
        let before = repo.snapshot();

        let error = repo.fails(&["pull", "wf-1"]);
        assert_eq!(error["kind"], "conflict", "{damage}: {error}");
        let hint = error["hint"].as_str().expect("hint");
        assert!(hint.contains("--force"), "{damage}: {hint}");
        assert!(!hint.contains("n8nc push"), "{damage}: {hint}");
        assert_eq!(repo.ok(&["pull", "--all"])["kept"], 1, "{damage}");
        assert_eq!(repo.snapshot(), before, "{damage}");

        repo.ok(&["pull", "wf-1", "--force"]);
        assert_eq!(repo.ok(&["status"])["summary"]["clean"], 1, "{damage}");
    }
}

/// A file pulled by 0.5.5 or earlier lacks node parameters named `createdAt`,
/// while its sidecar matches it.
#[tokio::test]
async fn pull_restores_a_file_that_an_earlier_version_stripped() {
    let instance = one().await;
    let repo = Repo::new(&[("mock", &instance)]);
    repo.ok(&["pull", "wf-1"]);
    instance.edit("wf-1", |item| {
        item["nodes"][0]["parameters"]["createdAt"] = "kept".into();
    });
    assert_eq!(repo.ok(&["status"])["summary"]["clean"], 1);

    repo.ok(&["pull", "wf-1"]);
    assert_eq!(
        json_file(&repo.path(ONE))["nodes"][0]["parameters"]["createdAt"],
        "kept"
    );
}

#[tokio::test]
async fn a_state_change_leaves_an_edited_file_alone() {
    for (command, was_active) in [
        ("activate", false),
        ("deactivate", true),
        ("archive", true),
        ("unarchive", false),
    ] {
        let instance = Instance::start().await;
        let mut seeded = workflow("wf-1", "One", was_active);
        seeded["isArchived"] = (command == "unarchive").into();
        instance.seed(seeded);
        let repo = Repo::new(&[("mock", &instance)]);
        pull_and_edit(&repo);
        let before = repo.snapshot();

        let report = repo.ok(&[command, "wf-1"]);
        assert_eq!(report["local_refreshed"], false, "{command}: {report}");
        assert!(
            report["local_path"]
                .as_str()
                .is_some_and(|p| p.ends_with(ONE)),
            "{command}: {report}"
        );
        let note = report["local_note"].as_str().expect("note");
        assert!(note.contains("not refreshed"), "{command}: {note}");
        assert_eq!(repo.snapshot(), before, "{command}");

        // `active` is part of what `push` compares; `isArchived` is not.
        if command == "unarchive" {
            assert!(note.contains("`push` still works"), "{note}");
            repo.ok(&["push", ONE]);
        } else {
            assert!(note.contains("--force"), "{command}: {note}");
            let error = repo.fails(&["push", ONE]);
            assert_eq!(error["kind"], "conflict", "{command}: {error}");
            let hint = error["hint"].as_str().expect("hint");
            assert!(hint.contains("--force"), "{command}: {hint}");
            assert_eq!(repo.snapshot(), before, "{command}");
        }
    }
}

#[tokio::test]
async fn a_state_change_says_whether_the_file_was_refreshed() {
    let instance = one().await;
    instance.seed(workflow("wf-2", "Two", false));
    let repo = Repo::new(&[("mock", &instance)]);
    repo.ok(&["pull", "wf-1"]);

    let report = repo.ok(&["activate", "wf-1"]);
    assert_eq!(report["local_refreshed"], true, "{report}");
    assert_eq!(json_file(&repo.path(ONE))["active"], true);
    let report = repo.ok(&["activate", "wf-2"]);
    assert_eq!(report["local_refreshed"], Value::Null, "{report}");

    repo.ok(&["node", "set", ONE, "Start", "value", "mine"]);
    let text = repo.text(&["deactivate", "wf-1"]);
    assert!(text.contains("not refreshed"), "{text}");
}

#[tokio::test]
async fn rm_refuses_a_file_tracked_to_another_instance() {
    let mock = one().await;
    let other = one().await;
    let repo = Repo::new(&[("mock", &mock), ("other", &other)]);
    repo.ok(&["pull", "wf-1"]);
    let before = repo.snapshot();

    for extra in [&[][..], &["--local-only"][..]] {
        let mut args = vec!["workflow", "rm", ONE, "--instance", "other", "--yes"];
        args.extend_from_slice(extra);
        let error = repo.fails(&args);
        assert_eq!(error["kind"], "config", "{error}");
        assert_names_both(&error["message"], "mock");
    }
    assert_eq!(other.workflows().len(), 1);
    assert_eq!(mock.workflows().len(), 1);
    assert_eq!(repo.snapshot(), before);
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

    // The file was edited as well, so replacing it takes --force.
    assert_eq!(repo.fails(&["pull", "wf-1"])["kind"], "conflict");
    repo.ok(&["pull", "wf-1", "--force"]);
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
