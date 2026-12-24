use std::path::{Path, PathBuf};

use serde::Serialize;
use serde_json::{Value, json};

use crate::{
    api::ApiClient,
    canonical::{canonicalize_workflow, hash_value},
    cli::PushArgs,
    config::{LoadedRepo, resolve_instance_alias},
    error::AppError,
    repo::{
        LocalWorkflowState, StoredWorkflow, load_meta, load_workflow_file, scan_local_status,
        sidecar_path_for, store_target, store_workflow, workflow_id, workflow_name,
    },
    validate::sensitive_data_diagnostics,
};

use super::common::{
    Context, emit_json, fetch_workflow_required, is_zero, load_loaded_repo, print_message,
    print_sensitive_warning_summary, rejects_a_setting, remote_client,
    resolve_tracked_workflow_file, setting_changes, stripped_settings_note,
    unsupported_push_fields, workflow_update_payload,
};

#[derive(Debug, Serialize)]
struct BatchPushResult {
    workflow_id: String,
    name: String,
    status: &'static str,
    #[serde(skip_serializing_if = "Option::is_none")]
    workflow_path: Option<PathBuf>,
    #[serde(skip_serializing_if = "Option::is_none")]
    meta_path: Option<PathBuf>,
    #[serde(skip_serializing_if = "is_zero")]
    warning_count: usize,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    stripped_settings: Vec<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    diagnostics: Option<Value>,
    #[serde(skip_serializing_if = "Option::is_none")]
    error: Option<String>,
}

#[derive(Debug)]
enum PushOneResult {
    Pushed(Box<StoredWorkflow>, Vec<String>),
    Unchanged,
}

pub(crate) async fn cmd_push(context: &Context, args: PushArgs) -> Result<(), AppError> {
    if args.all {
        if args.verify {
            return Err(AppError::usage(
                "push",
                "`--verify` verifies one workflow at a time and is not supported with --all.",
            ));
        }
        return cmd_push_all(context, args).await;
    }
    let file = args.file.ok_or_else(|| {
        AppError::usage(
            "push",
            "Provide a workflow file, id, or slug, or use --all.",
        )
    })?;

    let repo = load_loaded_repo(context)?;
    let workflow_path = resolve_tracked_workflow_file(&repo, "push", &file)?;
    let meta_path = sidecar_path_for(&workflow_path);
    let workflow = load_workflow_file(&workflow_path, "push")?;
    let canonical = canonicalize_workflow(&workflow)?;
    let local_id = workflow_id(&canonical)
        .ok_or_else(|| AppError::validation("push", "Workflow file is missing `id`."))?;
    let meta = load_meta(&meta_path, "push")?;
    if meta.workflow_id != local_id {
        return Err(AppError::validation(
            "push",
            format!(
                "Workflow ID `{local_id}` does not match metadata sidecar ID `{}`.",
                meta.workflow_id
            ),
        ));
    }

    let alias = resolve_instance_alias(
        &repo,
        args.remote.instance.as_deref().or(Some(&meta.instance)),
        "push",
    )?;
    if alias != meta.instance {
        return Err(AppError::config(
            "push",
            format!(
                "Workflow is tracked against `{}` but push was requested for `{alias}`.",
                meta.instance
            ),
        ));
    }

    let (client, _, _) = remote_client(&repo, Some(&alias), "push")?;
    let remote = client
        .get_workflow_by_id(&meta.workflow_id)
        .await?
        .ok_or_else(|| {
            AppError::not_found(
                "push",
                format!("Remote workflow `{}` was not found.", meta.workflow_id),
            )
        })?;
    let remote_workflow = remote.get("data").cloned().unwrap_or(remote);
    let remote_canonical = canonicalize_workflow(&remote_workflow)?;
    let remote_hash = hash_value(&remote_canonical)?;
    let local_hash = hash_value(&canonical)?;
    let unsupported_changes = unsupported_push_fields(&canonical, &remote_canonical);

    if remote_hash != meta.remote_hash {
        return Err(AppError::conflict(
            "push",
            format!(
                "Remote workflow changed since the last pull. local={}, recorded={}, remote={}",
                local_hash, meta.remote_hash, remote_hash
            ),
        )
        .with_suggestion(if local_hash == meta.remote_hash {
            format!("Run `n8nc pull {} --instance {alias}` again before pushing.", meta.workflow_id)
        } else {
            format!(
                "Copy your changes aside, run `n8nc pull {} --instance {alias} --force`, then apply them again.",
                meta.workflow_id
            )
        }));
    }

    if local_hash == meta.remote_hash {
        if context.json {
            return emit_json(
                "push",
                &json!({"workflow_id": meta.workflow_id, "changed": false}),
            );
        }
        print_message(
            context,
            &format!("No changes to push for {}.", meta.workflow_id),
        );
        return Ok(());
    }

    if !unsupported_changes.is_empty() {
        return Err(AppError::validation(
            "push",
            format!(
                "`push` only updates `name`, `nodes`, `connections`, and `settings`. Local changes also modified unsupported field(s): {}.",
                unsupported_changes.join(", ")
            ),
        )
        .with_suggestion(
            "Use `activate`/`deactivate` for workflow state changes, or copy your changes aside and `pull --force` after editing unsupported fields in n8n.",
        ));
    }

    let (payload, stripped_settings) = send_update(
        &client,
        &repo,
        &alias,
        &meta.workflow_id,
        &canonical,
        &remote_canonical,
    )
    .await?;
    let updated = fetch_workflow_required(
        &client,
        &meta.workflow_id,
        "push",
        "could not be re-fetched after push",
    )
    .await?;
    let stored = store_workflow(&repo, &alias, &updated)?;
    let warnings = sensitive_data_diagnostics(&stored.workflow_path)?;
    let warning_count = warnings.len();

    // `--verify`: compare what push actually sent against what the server
    // stored, reporting any canonical section the server changed (drift).
    let verify_drift = args
        .verify
        .then(|| canonicalize_workflow(&updated))
        .transpose()?
        .map(|stored_canonical| pushed_drift_sections(&payload, &stored_canonical));

    if context.json {
        let mut data = serde_json::Map::new();
        data.insert("workflow_id".to_string(), json!(meta.workflow_id));
        data.insert("changed".to_string(), json!(true));
        data.insert("workflow_path".to_string(), json!(stored.workflow_path));
        data.insert("meta_path".to_string(), json!(stored.meta_path));
        data.insert("warning_count".to_string(), json!(warning_count));
        if warning_count > 0 {
            data.insert("diagnostics".to_string(), json!(warnings));
        }
        if !stripped_settings.is_empty() {
            data.insert("stripped_settings".to_string(), json!(stripped_settings));
        }
        if let Some(drift) = &verify_drift {
            data.insert("verified".to_string(), json!(drift.is_empty()));
            if !drift.is_empty() {
                data.insert("verify_drift".to_string(), json!(drift));
            }
        }
        emit_json("push", &Value::Object(data))
    } else {
        print_message(context, &format!("Pushed {}.", meta.workflow_id));
        print_message(
            context,
            &format!("Updated local file: {}", stored.workflow_path.display()),
        );
        print_stripped_settings_note(context, &stripped_settings);
        if let Some(drift) = &verify_drift {
            if drift.is_empty() {
                print_message(context, "Verified: server matches the pushed workflow.");
            } else {
                print_message(
                    context,
                    &format!(
                        "Verify: server differs in section(s): {}.",
                        drift.join(", ")
                    ),
                );
            }
        }
        print_sensitive_warning_summary(&stored.workflow_path, warning_count);
        Ok(())
    }
}

/// Write a locally changed workflow to the instance. Returns the payload that was
/// sent and the settings that were left out of it. A refusal writes nothing.
async fn send_update(
    client: &ApiClient,
    repo: &LoadedRepo,
    alias: &str,
    workflow_id: &str,
    local: &Value,
    remote: &Value,
) -> Result<(Value, Vec<String>), AppError> {
    let refuse = |message: String| {
        AppError::validation("push", message).with_suggestion(
            "Change them in the n8n editor, or revert them locally before pushing.",
        )
    };
    let changes = setting_changes(local, remote);
    if !changes.unwritable.is_empty() {
        return Err(refuse(format!(
            "The n8n public API cannot change these editor-only setting(s): {}.",
            changes.unwritable.join(", ")
        )));
    }

    let (payload, stripped) = workflow_update_payload(local, &changes.version_dependent)?;
    let name = workflow_name(local).unwrap_or_else(|| "workflow".to_string());
    store_target(repo, alias, workflow_id, &name)?;
    match client.update_workflow(workflow_id, &payload).await {
        Err(err) if rejects_a_setting(&err) && !changes.version_dependent.is_empty() => {
            Err(refuse(format!(
                "Nothing was pushed: n8n does not know one of the settings, probably {}, which older versions cannot change through the public API ({}).",
                changes.version_dependent.join(", "),
                err.message
            )))
        }
        result => result.map(|_| (payload, stripped)),
    }
}

/// Report settings keys omitted from a push because the n8n public API rejects
/// them. The server keeps its stored values, so this is informational only.
fn print_stripped_settings_note(context: &Context, stripped_settings: &[String]) {
    if let Some(note) = stripped_settings_note(stripped_settings, true) {
        print_message(context, &note);
    }
}

async fn cmd_push_all(context: &Context, args: PushArgs) -> Result<(), AppError> {
    let repo = load_loaded_repo(context)?;
    let statuses = scan_local_status(&repo, &[])?;

    let mut results: Vec<BatchPushResult> = Vec::new();
    let mut pushed_count: usize = 0;
    let mut unchanged_count: usize = 0;
    let mut skipped_count: usize = 0;
    let mut failed_count: usize = 0;
    let mut total_warning_count: usize = 0;

    for entry in &statuses {
        let wf_id = entry.workflow_id.clone().unwrap_or_default();
        let wf_name = entry
            .name
            .clone()
            .unwrap_or_else(|| "<unnamed>".to_string());

        match entry.state {
            LocalWorkflowState::Modified => {}
            LocalWorkflowState::Clean => {
                print_message(
                    context,
                    &format!("Unchanged {} ({})", wf_id, entry.file.display()),
                );
                results.push(BatchPushResult {
                    workflow_id: wf_id,
                    name: wf_name,
                    status: "unchanged",
                    workflow_path: Some(entry.file.clone()),
                    meta_path: entry.sidecar.clone(),
                    warning_count: 0,
                    stripped_settings: Vec::new(),
                    diagnostics: None,
                    error: None,
                });
                unchanged_count += 1;
                continue;
            }
            _ => {
                let reason = match entry.state {
                    LocalWorkflowState::Untracked => "untracked",
                    LocalWorkflowState::Invalid => "invalid",
                    LocalWorkflowState::OrphanedMeta => "orphaned metadata",
                    _ => "unknown",
                };
                print_message(
                    context,
                    &format!("Skipped {} ({}) — {}", wf_id, entry.file.display(), reason),
                );
                results.push(BatchPushResult {
                    workflow_id: wf_id,
                    name: wf_name,
                    status: "skipped",
                    workflow_path: Some(entry.file.clone()),
                    meta_path: None,
                    warning_count: 0,
                    stripped_settings: Vec::new(),
                    diagnostics: None,
                    error: Some(format!("Workflow is {reason}")),
                });
                skipped_count += 1;
                continue;
            }
        }

        let meta_path = match &entry.sidecar {
            Some(path) => path.clone(),
            None => {
                print_message(context, &format!("Skipped {wf_id} — missing sidecar"));
                results.push(BatchPushResult {
                    workflow_id: wf_id,
                    name: wf_name,
                    status: "skipped",
                    workflow_path: Some(entry.file.clone()),
                    meta_path: None,
                    warning_count: 0,
                    stripped_settings: Vec::new(),
                    diagnostics: None,
                    error: Some("Missing sidecar metadata".to_string()),
                });
                skipped_count += 1;
                continue;
            }
        };

        match push_one_workflow(
            &repo,
            &entry.file,
            &meta_path,
            args.remote.instance.as_deref(),
        )
        .await
        {
            Ok(PushOneResult::Pushed(stored, stripped_settings)) => {
                let warnings =
                    sensitive_data_diagnostics(&stored.workflow_path).unwrap_or_default();
                let wc = warnings.len();
                total_warning_count += wc;

                print_message(
                    context,
                    &format!("Pushed {} -> {}", wf_id, stored.workflow_path.display()),
                );
                print_stripped_settings_note(context, &stripped_settings);
                print_sensitive_warning_summary(&stored.workflow_path, wc);

                results.push(BatchPushResult {
                    workflow_id: wf_id,
                    name: wf_name,
                    status: "pushed",
                    workflow_path: Some(stored.workflow_path),
                    meta_path: Some(stored.meta_path),
                    warning_count: wc,
                    stripped_settings,
                    diagnostics: if wc > 0 { Some(json!(warnings)) } else { None },
                    error: None,
                });
                pushed_count += 1;
            }
            Ok(PushOneResult::Unchanged) => {
                print_message(
                    context,
                    &format!("Unchanged {} ({})", wf_id, entry.file.display()),
                );
                results.push(BatchPushResult {
                    workflow_id: wf_id,
                    name: wf_name,
                    status: "unchanged",
                    workflow_path: Some(entry.file.clone()),
                    meta_path: entry.sidecar.clone(),
                    warning_count: 0,
                    stripped_settings: Vec::new(),
                    diagnostics: None,
                    error: None,
                });
                unchanged_count += 1;
            }
            Err(err) => {
                print_message(context, &format!("Failed {}: {}", wf_id, err.message));
                results.push(BatchPushResult {
                    workflow_id: wf_id,
                    name: wf_name,
                    status: "failed",
                    workflow_path: Some(entry.file.clone()),
                    meta_path: entry.sidecar.clone(),
                    warning_count: 0,
                    stripped_settings: Vec::new(),
                    diagnostics: None,
                    error: Some(err.message),
                });
                failed_count += 1;
            }
        }
    }

    print_message(context, "---");
    print_message(
        context,
        &format!(
            "Pushed: {pushed_count}, Unchanged: {unchanged_count}, Skipped: {skipped_count}, Failed: {failed_count}"
        ),
    );

    let data = json!({
        "total": results.len(),
        "pushed": pushed_count,
        "unchanged": unchanged_count,
        "skipped": skipped_count,
        "failed": failed_count,
        "warning_count": total_warning_count,
        "results": results,
    });

    if failed_count > 0 {
        return Err(AppError::api(
            "push",
            "push.partial_failure",
            format!(
                "{failed_count} of {} workflow(s) failed to push.",
                results.len()
            ),
        )
        .with_json_data(data));
    }

    if context.json {
        emit_json("push", &data)
    } else {
        Ok(())
    }
}

async fn push_one_workflow(
    repo: &LoadedRepo,
    workflow_path: &Path,
    meta_path: &Path,
    instance_override: Option<&str>,
) -> Result<PushOneResult, AppError> {
    let workflow = load_workflow_file(workflow_path, "push")?;
    let canonical = canonicalize_workflow(&workflow)?;
    let local_id = workflow_id(&canonical)
        .ok_or_else(|| AppError::validation("push", "Workflow file is missing `id`."))?;
    let meta = load_meta(meta_path, "push")?;

    if meta.workflow_id != local_id {
        return Err(AppError::validation(
            "push",
            format!(
                "Workflow ID `{local_id}` does not match metadata sidecar ID `{}`.",
                meta.workflow_id
            ),
        ));
    }

    let alias = resolve_instance_alias(repo, instance_override.or(Some(&meta.instance)), "push")?;
    if alias != meta.instance {
        return Err(AppError::config(
            "push",
            format!(
                "Workflow is tracked against `{}` but push was requested for `{alias}`.",
                meta.instance
            ),
        ));
    }

    let (client, _, _) = remote_client(repo, Some(&alias), "push")?;
    let remote = client
        .get_workflow_by_id(&meta.workflow_id)
        .await?
        .ok_or_else(|| {
            AppError::not_found(
                "push",
                format!("Remote workflow `{}` was not found.", meta.workflow_id),
            )
        })?;
    let remote_workflow = remote.get("data").cloned().unwrap_or(remote);
    let remote_canonical = canonicalize_workflow(&remote_workflow)?;
    let remote_hash = hash_value(&remote_canonical)?;
    let local_hash = hash_value(&canonical)?;
    let unsupported_changes = unsupported_push_fields(&canonical, &remote_canonical);

    if remote_hash != meta.remote_hash {
        return Err(AppError::conflict(
            "push",
            format!(
                "Remote workflow changed since the last pull. local={}, recorded={}, remote={}",
                local_hash, meta.remote_hash, remote_hash
            ),
        )
        .with_suggestion(if local_hash == meta.remote_hash {
            format!("Run `n8nc pull {} --instance {alias}` again before pushing.", meta.workflow_id)
        } else {
            format!(
                "Copy your changes aside, run `n8nc pull {} --instance {alias} --force`, then apply them again.",
                meta.workflow_id
            )
        }));
    }

    if local_hash == meta.remote_hash {
        return Ok(PushOneResult::Unchanged);
    }

    if !unsupported_changes.is_empty() {
        return Err(AppError::validation(
            "push",
            format!(
                "`push` only updates `name`, `nodes`, `connections`, and `settings`. Local changes also modified unsupported field(s): {}.",
                unsupported_changes.join(", ")
            ),
        )
        .with_suggestion(
            "Use `activate`/`deactivate` for workflow state changes, or copy your changes aside and `pull --force` after editing unsupported fields in n8n.",
        ));
    }

    let (_, stripped_settings) = send_update(
        &client,
        repo,
        &alias,
        &meta.workflow_id,
        &canonical,
        &remote_canonical,
    )
    .await?;
    let updated = fetch_workflow_required(
        &client,
        &meta.workflow_id,
        "push",
        "could not be re-fetched after push",
    )
    .await?;
    let stored = store_workflow(repo, &alias, &updated)?;
    Ok(PushOneResult::Pushed(Box::new(stored), stripped_settings))
}

/// Canonical sections where the server's stored workflow differs from what push
/// sent. Compares against the update payload (the fields push actually sends),
/// not the full local workflow: settings are checked only over the keys that
/// were sent, because the API retains editor-only settings that push strips
/// (e.g. `binaryMode`), and those retained keys are not drift.
fn pushed_drift_sections(payload: &Value, stored: &Value) -> Vec<String> {
    let mut drift = Vec::new();
    for key in ["name", "nodes", "connections"] {
        if let Some(sent) = payload.get(key)
            && stored.get(key) != Some(sent)
        {
            drift.push(key.to_string());
        }
    }
    if let Some(sent_settings) = payload.get("settings").and_then(Value::as_object) {
        let stored_settings = stored.get("settings").and_then(Value::as_object);
        let differs = sent_settings.iter().any(|(key, value)| {
            stored_settings.and_then(|settings| settings.get(key)) != Some(value)
        });
        if differs {
            drift.push("settings".to_string());
        }
    }
    drift
}

#[cfg(test)]
mod tests {
    use super::pushed_drift_sections;
    use serde_json::json;

    #[test]
    fn no_drift_when_server_echoes_the_payload() {
        let payload = json!({
            "name": "WF", "nodes": [{"id": "a"}], "connections": {},
            "settings": {"executionOrder": "v1"}
        });
        let stored = json!({
            "id": "wf", "name": "WF", "active": false, "tags": [],
            "settings": {"executionOrder": "v1"}, "nodes": [{"id": "a"}], "connections": {}
        });
        assert!(pushed_drift_sections(&payload, &stored).is_empty());
    }

    #[test]
    fn server_retained_settings_are_not_drift() {
        // push strips `binaryMode` from the payload; the server keeps its stored
        // value. That retained key must not be reported as drift.
        let payload = json!({
            "name": "WF", "nodes": [], "connections": {},
            "settings": {"executionOrder": "v1"}
        });
        let stored = json!({
            "name": "WF", "nodes": [], "connections": {},
            "settings": {"executionOrder": "v1", "binaryMode": "separate"}
        });
        assert!(
            pushed_drift_sections(&payload, &stored).is_empty(),
            "server-retained settings are not drift"
        );
    }

    #[test]
    fn changed_nodes_report_drift() {
        let payload = json!({"name": "WF", "nodes": [{"id": "a"}], "connections": {}});
        let stored = json!({"name": "WF", "nodes": [{"id": "b"}], "connections": {}});
        assert_eq!(
            pushed_drift_sections(&payload, &stored),
            vec!["nodes".to_string()]
        );
    }

    #[test]
    fn changed_sent_setting_reports_drift() {
        let payload = json!({"settings": {"executionOrder": "v1"}});
        let stored = json!({"settings": {"executionOrder": "v0"}});
        assert_eq!(
            pushed_drift_sections(&payload, &stored),
            vec!["settings".to_string()]
        );
    }
}
