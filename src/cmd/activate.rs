use std::path::PathBuf;

use serde_json::{Value, json};

use crate::{
    auth::{CredentialScope, resolve_browser_id, resolve_session_cookie},
    cli::IdArgs,
    config::{LoadedRepo, resolve_instance_alias},
    error::AppError,
    repo::{
        find_existing_workflow_path, find_unsaved_file, store_workflow, workflow_active,
        workflow_id, workflow_name,
    },
};

use super::{
    auth::session_auth_setup_hint,
    common::{
        Context, emit_json, load_loaded_repo, print_message, remote_client,
        wait_for_workflow_active_state,
    },
    workflow::{print_workflow_webhooks, summarize_workflow_webhooks},
};

// ---------------------------------------------------------------------------
// Commands
// ---------------------------------------------------------------------------

/// What a state change did with the workflow's tracked file.
#[derive(Default)]
struct LocalRefresh {
    /// `None` when the repo tracks no file for the workflow.
    refreshed: Option<bool>,
    path: Option<PathBuf>,
    note: Option<String>,
}

impl LocalRefresh {
    fn add_to(&self, data: &mut Value) {
        data["local_refreshed"] = json!(self.refreshed);
        if let Some(note) = &self.note {
            data["local_path"] = json!(self.path);
            data["local_note"] = json!(note);
        }
    }

    fn skipped(path: PathBuf, note: String) -> Self {
        Self {
            refreshed: Some(false),
            path: Some(path),
            note: Some(note),
        }
    }
}

/// Bring the tracked file up to date after a state change, unless that would
/// lose local changes. The state change has already happened, so a file that
/// cannot be written is reported rather than failing the command.
fn refresh_tracked_file(
    repo: &LoadedRepo,
    instance: &str,
    workflow_id: &str,
    current: &Value,
) -> Result<LocalRefresh, AppError> {
    let Some(path) = find_existing_workflow_path(repo, instance, workflow_id) else {
        return Ok(LocalRefresh::default());
    };
    match find_unsaved_file(repo, instance, current) {
        Ok(None) => {
            let stored = store_workflow(repo, instance, current)?;
            Ok(LocalRefresh {
                refreshed: Some(true),
                path: Some(stored.workflow_path),
                note: None,
            })
        }
        Ok(Some(unsaved)) => {
            let next = if unsaved.remote_moved {
                format!(
                    "`push` will refuse until you copy your changes aside, run `n8nc pull {workflow_id} --instance {instance} --force` and apply them again."
                )
            } else {
                "`push` still works.".to_string()
            };
            let note = format!(
                "The local file was not refreshed: {}. {next}",
                unsaved.describe(repo)
            );
            Ok(LocalRefresh::skipped(unsaved.path, note))
        }
        Err(err) if err.kind == "conflict" => {
            let note = format!("The local file was not refreshed: {}", err.message);
            Ok(LocalRefresh::skipped(path, note))
        }
        Err(err) => Err(err),
    }
}

pub(crate) async fn cmd_activation(
    context: &Context,
    args: IdArgs,
    active: bool,
) -> Result<(), AppError> {
    let command = if active { "activate" } else { "deactivate" };
    let repo = load_loaded_repo(context)?;
    let alias = resolve_instance_alias(&repo, args.remote.instance.as_deref(), command)?;
    let (client, _, base_url) = remote_client(&repo, Some(&alias), command)?;
    let workflow = client.resolve_workflow(&args.identifier).await?;
    let wf_id = workflow_id(&workflow).ok_or_else(|| {
        AppError::api(
            command,
            "api.invalid_response",
            "Workflow payload was missing `id`.",
        )
    })?;

    if active {
        client.activate_workflow(&wf_id).await?;
    } else {
        client.deactivate_workflow(&wf_id).await?;
    }
    let current = wait_for_workflow_active_state(&client, &wf_id, command, active).await?;
    let local = refresh_tracked_file(&repo, &alias, &wf_id, &current)?;
    let active_state = workflow_active(&current).unwrap_or(active);
    let webhooks = summarize_workflow_webhooks(&current, Some(base_url.as_str()));

    if context.json {
        let mut data = json!({"workflow_id": wf_id, "active": active_state, "webhooks": webhooks});
        local.add_to(&mut data);
        emit_json(command, &data)
    } else {
        print_message(
            context,
            &format!(
                "{} {wf_id}.",
                if active_state {
                    "Activated"
                } else {
                    "Deactivated"
                }
            ),
        );
        if active_state {
            print_workflow_webhooks(&webhooks);
        }
        if let Some(note) = &local.note {
            print_message(context, note);
        }
        Ok(())
    }
}

pub(crate) async fn cmd_archive(
    context: &Context,
    args: IdArgs,
    archive: bool,
) -> Result<(), AppError> {
    let command = if archive { "archive" } else { "unarchive" };
    let repo = load_loaded_repo(context)?;
    let alias = resolve_instance_alias(&repo, args.remote.instance.as_deref(), command)?;
    let (client, _, _base_url) = remote_client(&repo, Some(&alias), command)?;

    let workflow = client.resolve_workflow(&args.identifier).await?;
    let wf_id = workflow_id(&workflow).ok_or_else(|| {
        AppError::api(
            command,
            "api.invalid_response",
            "Workflow payload was missing `id`.",
        )
    })?;
    let active_before = workflow_active(&workflow).unwrap_or(false);
    let workflow_name_str = workflow_name(&workflow).unwrap_or_else(|| "<unnamed>".to_string());

    let is_archived = workflow
        .get("isArchived")
        .and_then(serde_json::Value::as_bool);
    if archive && is_archived == Some(true) {
        if context.json {
            return emit_json(
                command,
                &json!({
                    "action": command,
                    "instance": alias,
                    "workflow_id": wf_id,
                    "workflow_name": workflow_name_str,
                    "active_before": active_before,
                    "active_after": active_before,
                    "already_archived": true,
                    "local_refreshed": null,
                    "note": "Uses n8n internal API (session auth)"
                }),
            );
        } else {
            print_message(
                context,
                &format!("Already archived: \"{workflow_name_str}\" ({wf_id})"),
            );
            return Ok(());
        }
    }
    if !archive && is_archived == Some(false) {
        if context.json {
            return emit_json(
                command,
                &json!({
                    "action": command,
                    "instance": alias,
                    "workflow_id": wf_id,
                    "workflow_name": workflow_name_str,
                    "active_before": active_before,
                    "active_after": active_before,
                    "already_unarchived": true,
                    "local_refreshed": null,
                    "note": "Uses n8n internal API (session auth)"
                }),
            );
        } else {
            print_message(
                context,
                &format!("Already unarchived: \"{workflow_name_str}\" ({wf_id})"),
            );
            return Ok(());
        }
    }

    let (session_cookie, browser_id) =
        require_session_auth(&CredentialScope::new(&alias, client.base_url()), command)?;

    if archive {
        client
            .archive_workflow(&wf_id, &session_cookie, &browser_id)
            .await?;
    } else {
        client
            .unarchive_workflow(&wf_id, &session_cookie, &browser_id)
            .await?;
    }

    let mut local = LocalRefresh::default();
    let (active_after, refetch_ok) = match client.get_workflow_by_id(&wf_id).await {
        Ok(Some(current)) => {
            let active = workflow_active(&current).unwrap_or(false);
            local = refresh_tracked_file(&repo, &alias, &wf_id, &current)?;
            (active, true)
        }
        Ok(None) if archive => (false, false),
        Ok(None) => {
            return Err(AppError::not_found(
                command,
                format!("Workflow {wf_id} not found after {command}."),
            ));
        }
        Err(_) if archive => (false, false),
        Err(err) => return Err(err),
    };
    if !refetch_ok && let Some(path) = find_existing_workflow_path(&repo, &alias, &wf_id) {
        local = LocalRefresh::skipped(
            path,
            "The local file was not refreshed: the workflow could not be read back.".to_string(),
        );
    }

    if context.json {
        let mut data = json!({
            "action": command,
            "instance": alias,
            "workflow_id": wf_id,
            "workflow_name": workflow_name_str,
            "active_before": active_before,
            "active_after": active_after,
            "note": "Uses n8n internal API (session auth)"
        });
        local.add_to(&mut data);
        emit_json(command, &data)
    } else {
        let action_word = if archive { "Archived" } else { "Unarchived" };
        print_message(
            context,
            &format!("{action_word} \"{workflow_name_str}\" ({wf_id}) on {alias}"),
        );
        if archive && active_before {
            print_message(context, "  Workflow was deactivated automatically");
        }
        print_message(
            context,
            "  Note: uses n8n internal API (session auth required)",
        );
        if let Some(note) = &local.note {
            print_message(context, &format!("  {note}"));
        }
        if !refetch_ok {
            print_message(
                context,
                "  Warning: could not re-fetch workflow after archive (public API may not expose archived workflows)",
            );
        }
        Ok(())
    }
}

// ---------------------------------------------------------------------------
// Helpers
// ---------------------------------------------------------------------------

pub(crate) fn require_session_auth(
    scope: &CredentialScope,
    command: &'static str,
) -> Result<(String, String), AppError> {
    let alias = scope.alias();
    let cookie = resolve_session_cookie(scope, command)?
        .ok_or_else(|| {
            AppError::auth(
                command,
                format!("Session auth required for {command}. Run `n8nc auth session add {alias}` to configure."),
            )
            .with_suggestion(session_auth_setup_hint(scope))
        })?;
    let browser_id = resolve_browser_id(scope, command)?
        .ok_or_else(|| {
            AppError::auth(
                command,
                format!("Browser ID required for {command}. Run `n8nc auth session add {alias}` to configure."),
            )
            .with_suggestion(session_auth_setup_hint(scope))
        })?;
    Ok((cookie.value, browser_id.value))
}
