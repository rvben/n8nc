use std::{collections::BTreeMap, time::Duration};

use chrono::{DateTime, Utc};
use reqwest::{Method, StatusCode, Url};
use serde::Serialize;
use serde_json::{Value, json};

use crate::{config::InstanceConfig, error::AppError};

#[derive(Debug, Clone)]
pub struct ApiClient {
    command: &'static str,
    /// Carries n8n credentials (API key, session cookie, browser id), so it
    /// follows redirects only within the same origin.
    client: reqwest::Client,
    /// Sends webhook requests, which carry only caller-supplied headers and
    /// keep reqwest's default redirect handling.
    webhook_client: reqwest::Client,
    base_url: Url,
    api_base: Url,
    token: String,
}

#[derive(Debug, Clone, Serialize)]
pub struct TriggerResponse {
    pub status: u16,
    pub headers: BTreeMap<String, String>,
    pub body: Value,
}

/// Largest page the n8n public API accepts. Asking for more is a 400, on both
/// `/workflows` and `/executions`. This is the page size, never the number of
/// results a caller may ask for: more than one page is fetched via `nextCursor`.
pub const MAX_PAGE_SIZE: u16 = 250;

#[derive(Debug, Clone)]
pub struct ListOptions {
    /// How many results the caller wants. `None` means every match.
    pub max_results: Option<usize>,
    pub active: Option<bool>,
    pub name_filter: Option<String>,
}

#[derive(Debug, Clone)]
pub struct ExecutionListOptions {
    /// How many results the caller wants. `None` means every match.
    pub max_results: Option<usize>,
    pub workflow_id: Option<String>,
    pub status: Option<String>,
    pub since: Option<DateTime<Utc>>,
}

/// A completed list fetch.
///
/// `truncated` is true when `max_results` stopped the walk while rows remained.
/// It errs toward true: a `nextCursor` proves the source has more rows, not that
/// any of them still match a client-side filter. Where exhaustion can be proven
/// it is, so a page that already crossed a `since` cutoff reports false. The
/// error is therefore a needless "there may be more", never a silent "this is
/// everything".
#[derive(Debug, Clone)]
pub struct ListPage {
    pub items: Vec<Value>,
    pub truncated: bool,
}

/// Page size for every request in a walk: never above the API cap, and never
/// larger than the caller could possibly need. Held constant across pages
/// rather than shrinking to what remains, because a shrinking page would
/// degrade into one round trip per row.
///
/// When a filter is applied client-side, matches are scattered through the
/// source, so the page must stay full: sizing it to `--limit 1` would fetch a
/// single row per request until a match turned up.
fn page_size(max_results: Option<usize>, client_side_filter: bool) -> u16 {
    match max_results {
        Some(_) if client_side_filter => MAX_PAGE_SIZE,
        Some(max) => u16::try_from(max)
            .unwrap_or(MAX_PAGE_SIZE)
            .clamp(1, MAX_PAGE_SIZE),
        None => MAX_PAGE_SIZE,
    }
}

/// Formats a request error with its causes: reqwest's own message ("error
/// following redirect", "error sending request") omits the reason.
fn with_causes(err: &reqwest::Error) -> String {
    let mut message = err.to_string();
    let mut source = std::error::Error::source(err);
    while let Some(cause) = source {
        let text = cause.to_string();
        if !message.contains(&text) {
            message.push_str(": ");
            message.push_str(&text);
        }
        source = cause.source();
    }
    message
}

/// Redirects a credentialed request may follow before giving up; reqwest's
/// default limit.
const MAX_REDIRECTS: usize = 10;

/// Explains why a credentialed request must not follow a redirect from
/// `previous` to `target`, or returns `None` when both share scheme, host and
/// port. On a cross-host hop reqwest strips `Authorization` and `Cookie` but
/// forwards custom headers such as `X-N8N-API-KEY` and `browser-id`, so
/// following one would hand the credentials to another server.
fn cross_origin_refusal(previous: &Url, target: &Url) -> Option<String> {
    let destination = target.origin().ascii_serialization();
    if previous.origin() == target.origin() {
        None
    } else if previous.scheme() == "https" && target.scheme() != "https" {
        Some(format!(
            "refusing to follow a redirect from HTTPS to {destination}: \
             n8n credentials are never sent without TLS"
        ))
    } else {
        Some(format!(
            "refusing to follow a redirect to another origin ({destination}) with n8n \
             credentials; if the instance has moved, confirm its new address before \
             changing the configured base_url"
        ))
    }
}

/// Follows a redirect only when it keeps the scheme, host and port of the
/// previous request.
fn same_origin_redirects() -> reqwest::redirect::Policy {
    reqwest::redirect::Policy::custom(|attempt| {
        let previous = attempt.previous();
        if previous.len() > MAX_REDIRECTS {
            return attempt.error("too many redirects");
        }
        match previous
            .last()
            .and_then(|last| cross_origin_refusal(last, attempt.url()))
        {
            Some(reason) => attempt.error(reason),
            None => attempt.follow(),
        }
    })
}

/// Follows same-origin redirects and stops at a cross-origin one, returning
/// the redirect response itself. A trigger carries caller-supplied headers
/// (often a webhook secret) and a query string that reqwest would forward,
/// the latter in `Referer`, so the request never leaves the webhook's origin.
fn webhook_redirects() -> reqwest::redirect::Policy {
    reqwest::redirect::Policy::custom(|attempt| {
        let previous = attempt.previous();
        if previous.len() > MAX_REDIRECTS {
            return attempt.error("too many redirects");
        }
        match previous.last() {
            Some(last) if last.origin() != attempt.url().origin() => attempt.stop(),
            _ => attempt.follow(),
        }
    })
}

/// Parses an instance's configured base URL. Requests and stored credentials
/// both identify the server by this parsed form, so the two cannot disagree
/// about which server a configuration names. The error leaves the URL out:
/// it can carry a password or an API key, and when it does not parse there
/// is no telling which part is which. Trailing slashes are trimmed from the
/// path only: a query or fragment that ends in `/` is left as written.
pub fn parse_base_url(command: &'static str, base_url: &str) -> Result<Url, AppError> {
    let mut url = Url::parse(base_url)
        .map_err(|err| AppError::config(command, format!("Invalid base URL: {err}.")))?;
    // `localhost:5678` parses as a URL with the scheme `localhost`; keying a
    // token to it would leave the token behind once the URL is corrected.
    if !matches!(url.scheme(), "http" | "https") || url.host().is_none() {
        return Err(AppError::config(
            command,
            "Invalid base URL: it must start with `http://` or `https://` and name a host.",
        )
        .with_suggestion(
            "Set base_url to the address of the n8n instance, such as `https://n8n.example.com`.",
        ));
    }
    let path = url.path().trim_end_matches('/').to_string();
    url.set_path(&path);
    Ok(url)
}

/// Resolves a non-URL trigger target on the instance's origin. A target
/// starting with `/`, such as `/team/webhook/<path>`, names a path on that
/// origin as written; any other, such as `webhook/<path>`, resolves beneath
/// the base URL's path. `parse_base_url` trims the path's trailing slash,
/// and a plain `Url::join` would then replace its last segment: `/team`
/// joined with `webhook/x` gives `/webhook/x` instead of `/team/webhook/x`.
///
/// `Url::join` reads `//host/x` and `\\host/x` as another host and
/// `http:host/x` as another URL, which would send the request, with its
/// headers and body, somewhere the user did not name. Leading slashes and
/// backslashes collapse to one `/`, and a target that still leaves the
/// instance's origin is refused: another host takes a full URL. The base
/// URL stays out of the errors: it can carry a password or an API key.
fn resolve_under_base(command: &'static str, base: &Url, target: &str) -> Result<Url, AppError> {
    let resolved = if target.starts_with(['/', '\\']) {
        base.join(&format!("/{}", target.trim_start_matches(['/', '\\'])))
    } else {
        let mut directory = base.clone();
        if !directory.path().ends_with('/') {
            let path = format!("{}/", directory.path());
            directory.set_path(&path);
        }
        directory.join(target)
    }
    .map_err(|err| {
        AppError::usage(
            command,
            format!(
                "Failed to resolve trigger target `{target}` against the configured base URL: {err}"
            ),
        )
    })?;
    if resolved.origin() != base.origin() {
        return Err(AppError::usage(
            command,
            format!("Trigger target `{target}` does not name a path on the instance."),
        )
        .with_suggestion("To call another host, pass its full `https://` URL."));
    }
    Ok(resolved)
}

/// The URL `n8nc trigger` calls for `target`: a full `http(s)://` URL as
/// given, a `/`-rooted path on the instance's origin, and any other target
/// beneath the instance's base URL.
pub(crate) fn trigger_url(
    command: &'static str,
    base: &Url,
    target: &str,
) -> Result<Url, AppError> {
    // URL schemes are case-insensitive: `HTTPS://host/x` is a full URL too.
    let full_url = ["http://", "https://"].iter().any(|scheme| {
        target
            .get(..scheme.len())
            .is_some_and(|prefix| prefix.eq_ignore_ascii_case(scheme))
    });
    if full_url {
        Url::parse(target).map_err(|err| {
            AppError::usage(command, format!("Invalid trigger URL `{target}`: {err}"))
        })
    } else {
        resolve_under_base(command, base, target)
    }
}

impl ApiClient {
    pub fn new(
        command: &'static str,
        instance: &InstanceConfig,
        token: String,
    ) -> Result<Self, AppError> {
        let base_url = parse_base_url(command, &instance.base_url)?;
        let mut api_base = base_url.clone();
        let version = instance.api_version.trim_start_matches('v');
        api_base
            .path_segments_mut()
            .map_err(|_| {
                AppError::config(
                    command,
                    "The configured base URL cannot be used as an API root.",
                )
            })?
            .extend(["api", &format!("v{version}")]);

        let build_error =
            |err| AppError::network(command, format!("Failed to build HTTP client: {err}"));
        let client = reqwest::Client::builder()
            .timeout(Duration::from_secs(30))
            .redirect(same_origin_redirects())
            .build()
            .map_err(build_error)?;
        let webhook_client = reqwest::Client::builder()
            .timeout(Duration::from_secs(30))
            .redirect(webhook_redirects())
            .build()
            .map_err(build_error)?;

        Ok(Self {
            command,
            client,
            webhook_client,
            base_url,
            api_base,
            token,
        })
    }

    /// The server this client talks to, as `parse_base_url` returned it.
    pub fn base_url(&self) -> &Url {
        &self.base_url
    }

    pub async fn list_workflows(&self, options: &ListOptions) -> Result<ListPage, AppError> {
        if options.max_results == Some(0) {
            return Ok(ListPage {
                items: Vec::new(),
                truncated: false,
            });
        }

        let mut next_cursor: Option<String> = None;
        let mut results = Vec::new();
        let mut truncated = false;

        loop {
            let mut page_query = vec![(
                "limit".to_string(),
                page_size(options.max_results, options.name_filter.is_some()).to_string(),
            )];
            if let Some(active) = options.active {
                page_query.push(("active".to_string(), active.to_string()));
            }
            if let Some(cursor) = &next_cursor {
                page_query.push(("cursor".to_string(), cursor.clone()));
            }

            let page = self
                .request_json(Method::GET, "workflows", &page_query, None)
                .await?;

            let page_data = page
                .get("data")
                .and_then(Value::as_array)
                .cloned()
                .or_else(|| page.as_array().cloned())
                .ok_or_else(|| {
                    AppError::api(
                        self.command,
                        "api.invalid_response",
                        "Expected a paginated workflow list response.",
                    )
                })?;

            next_cursor = page
                .get("nextCursor")
                .and_then(Value::as_str)
                .map(ToOwned::to_owned);

            if let Some(more_in_page) = append_matching_workflows(&mut results, &page_data, options)
            {
                truncated = more_in_page || next_cursor.is_some();
                break;
            }

            if next_cursor.is_none() {
                break;
            }
        }

        Ok(ListPage {
            items: results,
            truncated,
        })
    }

    pub async fn list_executions(
        &self,
        options: &ExecutionListOptions,
    ) -> Result<ListPage, AppError> {
        if options.max_results == Some(0) {
            return Ok(ListPage {
                items: Vec::new(),
                truncated: false,
            });
        }

        let mut next_cursor: Option<String> = None;
        let mut results = Vec::new();
        let mut truncated = false;

        loop {
            // Executions come back newest-first and `since` trims the tail, so
            // matches cluster at the front and a `--limit`-sized page suffices.
            let mut page_query = vec![(
                "limit".to_string(),
                page_size(options.max_results, false).to_string(),
            )];
            if let Some(workflow_id) = &options.workflow_id {
                page_query.push(("workflowId".to_string(), workflow_id.clone()));
            }
            if let Some(status) = &options.status {
                page_query.push(("status".to_string(), status.clone()));
            }
            if let Some(cursor) = &next_cursor {
                page_query.push(("cursor".to_string(), cursor.clone()));
            }

            let page = self
                .request_json(Method::GET, "executions", &page_query, None)
                .await?;

            let page_data = page
                .get("data")
                .and_then(Value::as_array)
                .cloned()
                .or_else(|| page.as_array().cloned())
                .ok_or_else(|| {
                    AppError::api(
                        self.command,
                        "api.invalid_response",
                        "Expected a paginated execution list response.",
                    )
                })?;
            let page_crossed_since_cutoff = options
                .since
                .as_ref()
                .is_some_and(|since| page_crosses_since_cutoff(&page_data, since));

            next_cursor = page
                .get("nextCursor")
                .and_then(Value::as_str)
                .map(ToOwned::to_owned);

            if let Some(more_in_page) =
                append_matching_executions(&mut results, &page_data, options)
            {
                // A cursor proves the source has more rows, not that any of them
                // match. Once this page crossed the cutoff, every later row is
                // older still, so the returned set is already complete.
                truncated = more_in_page || (next_cursor.is_some() && !page_crossed_since_cutoff);
                break;
            }
            // Everything older than the cutoff is on later pages: nothing is lost.
            if page_crossed_since_cutoff {
                break;
            }

            if next_cursor.is_none() {
                break;
            }
        }

        Ok(ListPage {
            items: results,
            truncated,
        })
    }

    pub async fn get_workflow_by_id(&self, workflow_id: &str) -> Result<Option<Value>, AppError> {
        self.request_json_optional(Method::GET, &format!("workflows/{workflow_id}"), &[], None)
            .await
    }

    /// Whether the instance still has this workflow. Only a 404 counts as gone:
    /// any other failure is an error, so a caller never takes "could not ask"
    /// for "deleted".
    pub async fn workflow_exists(&self, workflow_id: &str) -> Result<bool, AppError> {
        let (status, body) = self
            .send_api_request(Method::GET, &format!("workflows/{workflow_id}"), &[], None)
            .await?;
        if status == StatusCode::NOT_FOUND {
            return Ok(false);
        }
        if !status.is_success() {
            return Err(self.status_error(status, &body));
        }
        Ok(true)
    }

    pub async fn get_execution(
        &self,
        execution_id: &str,
        include_data: bool,
    ) -> Result<Option<Value>, AppError> {
        let mut query = Vec::new();
        if include_data {
            query.push(("includeData".to_string(), "true".to_string()));
        }
        self.request_json_optional(
            Method::GET,
            &format!("executions/{execution_id}"),
            &query,
            None,
        )
        .await
    }

    pub async fn resolve_workflow(&self, identifier: &str) -> Result<Value, AppError> {
        if let Some(workflow) = self.get_workflow_by_id(identifier).await? {
            return Ok(extract_data(workflow));
        }

        let candidates = self
            .list_workflows(&ListOptions {
                max_results: None,
                active: None,
                name_filter: Some(identifier.to_string()),
            })
            .await?;

        let exact: Vec<Value> = candidates
            .items
            .into_iter()
            .filter(|workflow| workflow.get("name").and_then(Value::as_str) == Some(identifier))
            .collect();

        match exact.len() {
            0 => Err(AppError::not_found(
                self.command,
                format!("No workflow matched `{identifier}`."),
            )),
            1 => {
                let workflow_id = exact[0].get("id").and_then(Value::as_str).ok_or_else(|| {
                    AppError::api(
                        self.command,
                        "api.invalid_response",
                        "Workflow list item was missing `id`.",
                    )
                })?;
                self.get_workflow_by_id(workflow_id)
                    .await?
                    .map(extract_data)
                    .ok_or_else(|| {
                        AppError::not_found(
                            self.command,
                            format!(
                                "Workflow `{identifier}` disappeared before it could be fetched."
                            ),
                        )
                    })
            }
            _ => Err(AppError::api(
                self.command,
                "workflow.ambiguous",
                format!("Multiple workflows matched `{identifier}`."),
            )
            .with_suggestion("Use a workflow ID instead of the display name.")),
        }
    }

    pub async fn update_workflow(
        &self,
        workflow_id: &str,
        payload: &Value,
    ) -> Result<Value, AppError> {
        let response = self
            .request_json(
                Method::PUT,
                &format!("workflows/{workflow_id}"),
                &[],
                Some(payload),
            )
            .await?;
        Ok(extract_data(response))
    }

    pub async fn create_workflow(&self, payload: &Value) -> Result<Value, AppError> {
        let response = self
            .request_json(Method::POST, "workflows", &[], Some(payload))
            .await?;
        Ok(extract_data(response))
    }

    /// Create a credential on the instance and return the created record
    /// (including its assigned `id`).
    pub async fn create_credential(
        &self,
        name: &str,
        credential_type: &str,
        data: &Value,
    ) -> Result<Value, AppError> {
        let payload = serde_json::json!({
            "name": name,
            "type": credential_type,
            "data": data,
        });
        let response = self
            .request_json(Method::POST, "credentials", &[], Some(&payload))
            .await?;
        Ok(extract_data(response))
    }

    pub async fn activate_workflow(&self, workflow_id: &str) -> Result<(), AppError> {
        self.request_json(
            Method::POST,
            &format!("workflows/{workflow_id}/activate"),
            &[],
            None,
        )
        .await
        .map(|_| ())
    }

    pub async fn deactivate_workflow(&self, workflow_id: &str) -> Result<(), AppError> {
        self.request_json(
            Method::POST,
            &format!("workflows/{workflow_id}/deactivate"),
            &[],
            None,
        )
        .await
        .map(|_| ())
    }

    pub async fn archive_workflow(
        &self,
        workflow_id: &str,
        session_cookie: &str,
        browser_id: &str,
    ) -> Result<(), AppError> {
        let path = format!("workflows/{workflow_id}/archive");
        self.request_rest_json_optional(Method::POST, &path, &[], None, session_cookie, browser_id)
            .await?;
        Ok(())
    }

    /// Runs a workflow through n8n's internal REST API, the same call the editor
    /// makes when you press Execute Workflow.
    ///
    /// The public API has no run endpoint (`POST /api/v1/workflows/:id/run` is a
    /// 405), so a manual-trigger workflow is otherwise unreachable from a CLI.
    /// This path is internal to n8n and carries no stability guarantee: the
    /// request shape changed between 1.x and 2.x. `workflowData` plus
    /// `triggerToStartFrom` is accepted by both.
    ///
    /// n8n returns as soon as the run is registered, not when it finishes, so
    /// the caller polls the public executions API for the result.
    pub async fn run_workflow_rest_session(
        &self,
        workflow_id: &str,
        workflow_data: &Value,
        trigger_node: &str,
        session_cookie: &str,
        browser_id: &str,
    ) -> Result<String, AppError> {
        let body = json!({
            "workflowData": workflow_data,
            "triggerToStartFrom": { "name": trigger_node },
        });
        let path = format!("workflows/{workflow_id}/run");
        let response = self
            .request_rest_json_optional(
                Method::POST,
                &path,
                &[],
                Some(&body),
                session_cookie,
                browser_id,
            )
            .await?
            .ok_or_else(|| {
                AppError::not_found(
                    self.command,
                    format!("Workflow `{workflow_id}` was not found on the instance."),
                )
            })?;

        let payload = response.get("data").unwrap_or(&response);

        if payload
            .get("waitingForWebhook")
            .and_then(Value::as_bool)
            .unwrap_or(false)
        {
            return Err(AppError::api(
                self.command,
                "api.waiting_for_webhook",
                "n8n is waiting for a webhook call rather than running the workflow.",
            )
            .with_suggestion("Use `n8nc trigger <webhook-url>` for webhook-triggered workflows."));
        }

        payload
            .get("executionId")
            .and_then(|id| {
                id.as_str()
                    .map(ToOwned::to_owned)
                    .or_else(|| id.as_i64().map(|n| n.to_string()))
            })
            .ok_or_else(|| {
                AppError::api(
                    self.command,
                    "api.invalid_response",
                    "n8n did not return an executionId for the manual run.",
                )
            })
    }

    pub async fn unarchive_workflow(
        &self,
        workflow_id: &str,
        session_cookie: &str,
        browser_id: &str,
    ) -> Result<(), AppError> {
        let path = format!("workflows/{workflow_id}/unarchive");
        self.request_rest_json_optional(Method::POST, &path, &[], None, session_cookie, browser_id)
            .await?;
        Ok(())
    }

    pub async fn delete_workflow(&self, workflow_id: &str) -> Result<(), AppError> {
        self.request_json_optional(
            Method::DELETE,
            &format!("workflows/{workflow_id}"),
            &[],
            None,
        )
        .await
        .map(|_| ())
    }

    pub async fn get_credential_schema(&self, credential_type: &str) -> Result<Value, AppError> {
        self.request_json(
            Method::GET,
            &format!("credentials/schema/{credential_type}"),
            &[],
            None,
        )
        .await
    }

    pub async fn list_credentials_public(&self) -> Result<Vec<Value>, AppError> {
        let mut next_cursor: Option<String> = None;
        let mut results = Vec::new();

        loop {
            let mut query = vec![("limit".to_string(), "250".to_string())];
            if let Some(cursor) = &next_cursor {
                query.push(("cursor".to_string(), cursor.clone()));
            }

            let page = self
                .request_json_optional(Method::GET, "credentials", &query, None)
                .await?
                .ok_or_else(|| {
                    AppError::api(
                        self.command,
                        "api.http_404",
                        "The public credential inventory endpoint is not available.",
                    )
                })?;
            let page_data = page
                .get("data")
                .and_then(Value::as_array)
                .cloned()
                .or_else(|| page.as_array().cloned())
                .ok_or_else(|| {
                    AppError::api(
                        self.command,
                        "api.invalid_response",
                        "Expected a paginated credential list response.",
                    )
                })?;

            results.extend(page_data);
            next_cursor = page
                .get("nextCursor")
                .and_then(Value::as_str)
                .map(ToOwned::to_owned);
            if next_cursor.is_none() {
                break;
            }
        }

        Ok(results)
    }

    pub async fn probe_credentials_public(&self) -> Result<(), AppError> {
        self.request_json_optional(
            Method::GET,
            "credentials",
            &[("limit".to_string(), "1".to_string())],
            None,
        )
        .await?
        .ok_or_else(|| {
            AppError::api(
                self.command,
                "api.http_404",
                "The public credential inventory endpoint is not available.",
            )
        })
        .map(|_| ())
    }

    pub async fn list_credentials_rest_session(
        &self,
        session_cookie: &str,
        browser_id: &str,
    ) -> Result<Vec<Value>, AppError> {
        let response = self
            .request_rest_json_optional(
                Method::GET,
                "credentials",
                &[("includeData".to_string(), "false".to_string())],
                None,
                session_cookie,
                browser_id,
            )
            .await?
            .ok_or_else(|| {
                AppError::api(
                    self.command,
                    "api.http_404",
                    "The internal REST credential inventory endpoint is not available.",
                )
            })?;

        response
            .get("data")
            .and_then(Value::as_array)
            .cloned()
            .or_else(|| response.as_array().cloned())
            .ok_or_else(|| {
                AppError::api(
                    self.command,
                    "api.invalid_response",
                    "Expected an internal REST credential list response.",
                )
            })
    }

    pub async fn probe_credentials_rest_session(
        &self,
        session_cookie: &str,
        browser_id: &str,
    ) -> Result<(), AppError> {
        self.request_rest_json_optional(
            Method::GET,
            "credentials",
            &[("includeData".to_string(), "false".to_string())],
            None,
            session_cookie,
            browser_id,
        )
        .await?
        .ok_or_else(|| {
            AppError::api(
                self.command,
                "api.http_404",
                "The internal REST credential inventory endpoint is not available.",
            )
        })
        .map(|_| ())
    }

    pub async fn trigger(
        &self,
        target: &str,
        method: &str,
        headers: &[(String, String)],
        query: &[(String, String)],
        body: Option<Vec<u8>>,
    ) -> Result<TriggerResponse, AppError> {
        let method = Method::from_bytes(method.as_bytes()).map_err(|err| {
            AppError::usage(
                self.command,
                format!("Invalid HTTP method `{method}`: {err}"),
            )
        })?;

        let mut url = trigger_url(self.command, &self.base_url, target)?;

        for (key, value) in query {
            url.query_pairs_mut().append_pair(key, value);
        }

        let request_path = url.path().to_string();
        let has_content_type = headers
            .iter()
            .any(|(key, _)| key.eq_ignore_ascii_case("content-type"));
        let mut request = self.webhook_client.request(method, url);
        for (key, value) in headers {
            request = request.header(key, value);
        }
        if let Some(body) = body {
            if !has_content_type && body_looks_like_json(&body) {
                request = request.header("Content-Type", "application/json");
            }
            request = request.body(body);
        }

        let response = request.send().await.map_err(|err| {
            AppError::network(
                self.command,
                format!("Webhook request failed: {}", with_causes(&err)),
            )
        })?;

        let status = response.status();
        let headers = response
            .headers()
            .iter()
            .map(|(key, value)| {
                (
                    key.as_str().to_string(),
                    value.to_str().unwrap_or_default().to_string(),
                )
            })
            .collect::<BTreeMap<_, _>>();

        let bytes = response.bytes().await.map_err(|err| {
            AppError::network(
                self.command,
                format!("Failed to read webhook response: {}", with_causes(&err)),
            )
        })?;
        let body = parse_body(bytes.as_ref());

        // A redirect that stopped at another origin is the webhook's own
        // response (n8n's Respond to Webhook node can answer with one).
        if !status.is_success() && !status.is_redirection() {
            return Err(AppError::api(
                self.command,
                format!("trigger.http_{}", status.as_u16()),
                format_trigger_http_error(status, &request_path, &body),
            )
            .with_json_data(json!({
                "status": status.as_u16(),
                "headers": headers,
                "body": body,
            })));
        }

        Ok(TriggerResponse {
            status: status.as_u16(),
            headers,
            body,
        })
    }

    async fn request_json(
        &self,
        method: Method,
        path: &str,
        query: &[(String, String)],
        body: Option<&Value>,
    ) -> Result<Value, AppError> {
        self.request_json_optional(method, path, query, body)
            .await?
            .ok_or_else(|| {
                AppError::api(
                    self.command,
                    "api.empty_response",
                    "The API returned an empty response body.",
                )
            })
    }

    async fn send_api_request(
        &self,
        method: Method,
        path: &str,
        query: &[(String, String)],
        body: Option<&Value>,
    ) -> Result<(StatusCode, String), AppError> {
        let mut url = self.api_base.clone();
        url.path_segments_mut()
            .map_err(|_| {
                AppError::config(
                    self.command,
                    "The configured API base URL cannot be extended.",
                )
            })?
            .extend(path.trim_start_matches('/').split('/'));

        let mut request = self
            .client
            .request(method, url)
            .header("Accept", "application/json")
            .header("X-N8N-API-KEY", &self.token)
            .query(query);
        if let Some(body) = body {
            request = request.json(body);
        }

        let response = request.send().await.map_err(|err| {
            AppError::network(
                self.command,
                format!("Request to n8n failed: {}", with_causes(&err)),
            )
        })?;
        let status = response.status();
        let body = response.text().await.map_err(|err| {
            AppError::network(
                self.command,
                format!("Failed to read n8n response: {}", with_causes(&err)),
            )
        })?;
        Ok((status, body))
    }

    fn status_error(&self, status: StatusCode, body: &str) -> AppError {
        let message = parse_error_message(body)
            .unwrap_or_else(|| format!("n8n returned HTTP {}.", status.as_u16()));
        AppError::api(
            self.command,
            format!("api.http_{}", status.as_u16()),
            message,
        )
    }

    async fn request_json_optional(
        &self,
        method: Method,
        path: &str,
        query: &[(String, String)],
        body: Option<&Value>,
    ) -> Result<Option<Value>, AppError> {
        let (status, body) = self.send_api_request(method, path, query, body).await?;

        if status == StatusCode::NOT_FOUND {
            return Ok(None);
        }

        if !status.is_success() {
            return Err(self.status_error(status, &body));
        }

        if body.trim().is_empty() {
            return Ok(None);
        }

        let parsed: Value = serde_json::from_str(&body).map_err(|err| {
            AppError::api(
                self.command,
                "api.invalid_json",
                format!("n8n returned invalid JSON: {err}"),
            )
        })?;
        Ok(Some(parsed))
    }

    async fn request_rest_json_optional(
        &self,
        method: Method,
        path: &str,
        query: &[(String, String)],
        body: Option<&Value>,
        session_cookie: &str,
        browser_id: &str,
    ) -> Result<Option<Value>, AppError> {
        let mut url = self.base_url.clone();
        url.path_segments_mut()
            .map_err(|_| {
                AppError::config(
                    self.command,
                    "The configured base URL cannot be used as an internal REST root.",
                )
            })?
            .extend(["rest"])
            .extend(path.trim_start_matches('/').split('/'));

        let mut request = self
            .client
            .request(method, url)
            .header("Accept", "application/json")
            .header("Cookie", session_cookie)
            .header("browser-id", browser_id)
            .query(query);
        if let Some(body) = body {
            request = request.json(body);
        }

        let response = request.send().await.map_err(|err| {
            AppError::network(
                self.command,
                format!(
                    "Request to n8n internal REST API failed: {}",
                    with_causes(&err)
                ),
            )
        })?;
        let status = response.status();
        let body = response.text().await.map_err(|err| {
            AppError::network(
                self.command,
                format!(
                    "Failed to read n8n internal REST response: {}",
                    with_causes(&err)
                ),
            )
        })?;

        if status == StatusCode::NOT_FOUND {
            return Ok(None);
        }
        if status == StatusCode::UNAUTHORIZED || status == StatusCode::FORBIDDEN {
            return Err(AppError::auth(
                self.command,
                "Session credentials expired or invalid. Re-run `n8nc auth session add` to update.",
            ));
        }

        if !status.is_success() {
            let message = parse_error_message(&body).unwrap_or_else(|| {
                format!("n8n internal REST API returned HTTP {}.", status.as_u16())
            });
            return Err(AppError::api(
                self.command,
                format!("api.http_{}", status.as_u16()),
                message,
            ));
        }

        if body.trim().is_empty() {
            return Ok(None);
        }

        let parsed: Value = serde_json::from_str(&body).map_err(|err| {
            AppError::api(
                self.command,
                "api.invalid_json",
                format!("n8n internal REST API returned invalid JSON: {err}"),
            )
        })?;
        Ok(Some(parsed))
    }
}

fn extract_data(value: Value) -> Value {
    value.get("data").cloned().unwrap_or(value)
}

fn parse_error_message(body: &str) -> Option<String> {
    let json: Value = serde_json::from_str(body).ok()?;
    json.get("message")
        .and_then(Value::as_str)
        .map(ToOwned::to_owned)
        .or_else(|| {
            json.get("error")
                .and_then(Value::as_str)
                .map(ToOwned::to_owned)
        })
}

fn parse_body(bytes: &[u8]) -> Value {
    serde_json::from_slice(bytes)
        .unwrap_or_else(|_| Value::String(String::from_utf8_lossy(bytes).to_string()))
}

fn body_looks_like_json(bytes: &[u8]) -> bool {
    serde_json::from_slice::<Value>(bytes).is_ok()
}

fn format_trigger_http_error(status: StatusCode, path: &str, body: &Value) -> String {
    let mut message = format!("Webhook returned HTTP {} for `{path}`.", status.as_u16());
    let body_summary = summarize_trigger_body(body);
    if !body_summary.is_empty() {
        message.push_str(" Response body: ");
        message.push_str(&body_summary);
    }
    message
}

fn summarize_trigger_body(body: &Value) -> String {
    match body {
        Value::Null => String::new(),
        Value::String(text) => text.trim().chars().take(200).collect(),
        Value::Object(object) => object
            .get("message")
            .and_then(Value::as_str)
            .map(|text| text.trim().chars().take(200).collect())
            .unwrap_or_else(|| body.to_string().chars().take(200).collect()),
        _ => body.to_string().chars().take(200).collect(),
    }
}

/// Mirrors [`append_matching_executions`]: `None` when the page was consumed,
/// `Some(more_in_page)` when `max_results` cut the walk short.
fn append_matching_workflows(
    results: &mut Vec<Value>,
    page_data: &[Value],
    options: &ListOptions,
) -> Option<bool> {
    let Some(limit) = options.max_results else {
        for workflow in page_data {
            if !workflow_matches_name_filter(workflow, options.name_filter.as_deref()) {
                continue;
            }
            results.push(workflow.clone());
        }
        return None;
    };

    for (index, workflow) in page_data.iter().enumerate() {
        if !workflow_matches_name_filter(workflow, options.name_filter.as_deref()) {
            continue;
        }
        results.push(workflow.clone());
        if results.len() >= limit {
            let more_in_page = page_data[index + 1..]
                .iter()
                .any(|rest| workflow_matches_name_filter(rest, options.name_filter.as_deref()));
            return Some(more_in_page);
        }
    }
    None
}

fn workflow_matches_name_filter(workflow: &Value, filter: Option<&str>) -> bool {
    let Some(filter) = filter else {
        return true;
    };
    workflow
        .get("name")
        .and_then(Value::as_str)
        .unwrap_or_default()
        .to_ascii_lowercase()
        .contains(&filter.to_ascii_lowercase())
}

#[cfg(test)]
fn append_capped_values(results: &mut Vec<Value>, page_data: &[Value], limit: usize) -> bool {
    for value in page_data {
        results.push(value.clone());
        if results.len() >= limit {
            return true;
        }
    }
    false
}

/// Appends every matching row. Returns `None` when the page was consumed, or
/// `Some(more_in_page)` when `max_results` was reached, where `more_in_page`
/// reports whether further matches were left behind on that same page.
fn append_matching_executions(
    results: &mut Vec<Value>,
    page_data: &[Value],
    options: &ExecutionListOptions,
) -> Option<bool> {
    let Some(limit) = options.max_results else {
        for execution in page_data {
            if !execution_matches_time_filter(execution, options.since.as_ref()) {
                continue;
            }
            results.push(execution.clone());
        }
        return None;
    };

    for (index, execution) in page_data.iter().enumerate() {
        if !execution_matches_time_filter(execution, options.since.as_ref()) {
            continue;
        }
        results.push(execution.clone());
        if results.len() >= limit {
            let more_in_page = page_data[index + 1..]
                .iter()
                .any(|rest| execution_matches_time_filter(rest, options.since.as_ref()));
            return Some(more_in_page);
        }
    }
    None
}

fn execution_matches_time_filter(execution: &Value, since: Option<&DateTime<Utc>>) -> bool {
    let Some(since) = since else {
        return true;
    };
    let Some(timestamp) = execution_filter_timestamp(execution) else {
        return false;
    };
    timestamp >= *since
}

fn execution_filter_timestamp(execution: &Value) -> Option<DateTime<Utc>> {
    for key in ["startedAt", "waitTill", "stoppedAt"] {
        let Some(raw) = execution.get(key).and_then(Value::as_str) else {
            continue;
        };
        if let Ok(timestamp) = DateTime::parse_from_rfc3339(raw) {
            return Some(timestamp.with_timezone(&Utc));
        }
    }
    None
}

fn page_crosses_since_cutoff(page_data: &[Value], since: &DateTime<Utc>) -> bool {
    page_data
        .iter()
        .rev()
        .find_map(execution_filter_timestamp)
        .is_some_and(|oldest| oldest < *since)
}

#[cfg(test)]
mod tests {
    use chrono::{DateTime, Utc};
    use serde_json::json;
    use wiremock::{
        Match, Mock, MockServer, Request, ResponseTemplate,
        matchers::{header, method, path, query_param},
    };

    use crate::config::InstanceConfig;

    fn refusal(previous: &str, target: &str) -> Option<String> {
        super::cross_origin_refusal(
            &reqwest::Url::parse(previous).expect("previous url"),
            &reqwest::Url::parse(target).expect("target url"),
        )
    }

    #[test]
    fn credentialed_redirects_stay_within_the_origin() {
        assert_eq!(
            refusal(
                "https://n8n.example/api/v1/a",
                "https://n8n.example/api/v1/b?x=1"
            ),
            None
        );
        for target in [
            "https://n8n.example:8443/api/v1/a",
            "https://other.example/api/v1/a",
            "http://n8n.example/api/v1/a",
        ] {
            assert!(
                refusal("https://n8n.example/api/v1/a", target).is_some(),
                "{target} must be refused"
            );
        }
        assert!(refusal("http://n8n.example/a", "https://n8n.example/a").is_some());
    }

    // A base URL can carry a password or an API key; an error about it must
    // not print them.
    #[test]
    fn an_unparsable_base_url_is_reported_without_its_contents() {
        let err = super::parse_base_url(
            "test",
            "https://user:PASSWORD@n8n.example.com:99999/?k=APIKEY",
        )
        .unwrap_err();
        assert_eq!(err.code, "config");
        assert!(err.message.contains("Invalid base URL"), "{}", err.message);
        assert!(!err.message.contains("PASSWORD"), "{}", err.message);
        assert!(!err.message.contains("APIKEY"), "{}", err.message);
    }

    #[test]
    fn a_base_url_must_be_http_with_a_host() {
        for base_url in [
            "localhost:5678",
            "n8n.example.com:443",
            "file:///srv/n8n",
            "mailto:ops@example.com",
        ] {
            let err = super::parse_base_url("test", base_url).unwrap_err();
            assert_eq!(err.code, "config", "{base_url}");
            assert!(!err.message.contains(base_url), "{}", err.message);
        }
        for base_url in ["http://localhost:5678", "https://n8n.example.com/team"] {
            assert!(
                super::parse_base_url("test", base_url).is_ok(),
                "{base_url}"
            );
        }
    }

    #[test]
    fn only_the_path_of_a_base_url_loses_its_trailing_slashes() {
        let url =
            super::parse_base_url("test", "https://n8n.example.com/team//?tenant=team/").unwrap();
        assert_eq!(url.path(), "/team");
        assert_eq!(url.query(), Some("tenant=team/"));
        let root = super::parse_base_url("test", "https://n8n.example.com/").unwrap();
        assert_eq!(root.as_str(), "https://n8n.example.com/");
    }

    #[test]
    fn trigger_targets_resolve_like_links_against_the_instance() {
        for (base_url, expected) in [
            (
                "https://n8n.example.com",
                "https://n8n.example.com/webhook/review",
            ),
            (
                "https://n8n.example.com/",
                "https://n8n.example.com/webhook/review",
            ),
            (
                "https://n8n.example.com/team",
                "https://n8n.example.com/team/webhook/review",
            ),
            (
                "https://n8n.example.com/team/",
                "https://n8n.example.com/team/webhook/review",
            ),
            (
                "https://n8n.example.com/team/?tenant=one",
                "https://n8n.example.com/team/webhook/review",
            ),
        ] {
            let base = super::parse_base_url("test", base_url).unwrap();
            assert_eq!(
                super::trigger_url("test", &base, "webhook/review")
                    .unwrap()
                    .as_str(),
                expected,
                "{base_url}"
            );
            // Extra leading slashes or backslashes never reach another host.
            for target in [
                "//other.example.com/webhook/review",
                "\\\\other.example.com/webhook/review",
                "/\\other.example.com/webhook/review",
            ] {
                assert_eq!(
                    super::trigger_url("test", &base, target).unwrap().as_str(),
                    "https://n8n.example.com/other.example.com/webhook/review",
                    "{base_url} + {target}"
                );
            }
            for target in [
                "HTTPS://other.example.com/webhook/review",
                "Http://other.example.com/webhook/review",
            ] {
                assert_eq!(
                    super::trigger_url("test", &base, target)
                        .unwrap()
                        .host_str(),
                    Some("other.example.com"),
                    "{base_url} + {target}"
                );
            }
            for target in ["http:other.example.com/webhook/review", "ftp:review"] {
                let err = super::trigger_url("test", &base, target).unwrap_err();
                assert!(
                    err.message.contains("does not name a path on the instance"),
                    "{base_url} + {target}: {}",
                    err.message
                );
            }
            // A `/`-rooted target is a path on the origin, prefix included:
            // the instance prefix is never added a second time.
            for (target, expected) in [
                (
                    "/team/webhook/review",
                    "https://n8n.example.com/team/webhook/review",
                ),
                ("/webhook/review", "https://n8n.example.com/webhook/review"),
            ] {
                assert_eq!(
                    super::trigger_url("test", &base, target).unwrap().as_str(),
                    expected,
                    "{base_url} + {target}"
                );
            }
        }
    }

    #[test]
    fn a_downgrade_to_http_is_never_suggested_as_the_new_base_url() {
        let message = refusal("https://n8n.example/a", "http://n8n.example/a")
            .expect("a downgrade is refused");
        assert!(message.contains("without TLS"), "{message}");
        assert!(!message.contains("base_url"), "{message}");
    }

    use super::{
        ApiClient, ExecutionListOptions, ListOptions, append_capped_values,
        append_matching_executions, append_matching_workflows, execution_filter_timestamp,
        page_crosses_since_cutoff,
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

    #[test]
    fn append_matching_workflows_honors_limit_and_filter() {
        let page = vec![
            json!({"id":"a","name":"Alpha"}),
            json!({"id":"b","name":"Beta"}),
            json!({"id":"c","name":"Alphabet"}),
        ];

        let mut limited = Vec::new();
        let reached_limit = append_matching_workflows(
            &mut limited,
            &page,
            &ListOptions {
                max_results: Some(2),
                active: None,
                name_filter: None,
            },
        );
        // Filled at "b", and "c" was still waiting on the same page.
        assert_eq!(reached_limit, Some(true));
        assert_eq!(limited.len(), 2);
        assert_eq!(limited[0]["id"], "a");
        assert_eq!(limited[1]["id"], "b");

        let mut filtered = Vec::new();
        let reached_limit = append_matching_workflows(
            &mut filtered,
            &page,
            &ListOptions {
                max_results: Some(5),
                active: None,
                name_filter: Some("alpha".to_string()),
            },
        );
        assert_eq!(reached_limit, None);
        assert_eq!(filtered.len(), 2);
        assert_eq!(filtered[0]["id"], "a");
        assert_eq!(filtered[1]["id"], "c");
    }

    #[test]
    fn append_matching_workflows_without_max_results_takes_everything() {
        let page = vec![json!({"id":"a"}), json!({"id":"b"}), json!({"id":"c"})];
        let mut all = Vec::new();

        let reached_limit = append_matching_workflows(
            &mut all,
            &page,
            &ListOptions {
                max_results: None,
                active: None,
                name_filter: None,
            },
        );

        assert_eq!(reached_limit, None);
        assert_eq!(all.len(), 3);
    }

    #[test]
    fn page_size_never_exceeds_the_api_cap() {
        // The API rejects any page above 250, whatever the caller asked for.
        assert_eq!(super::page_size(None, false), super::MAX_PAGE_SIZE);
        assert_eq!(super::page_size(Some(10_000), false), super::MAX_PAGE_SIZE);
        assert_eq!(super::page_size(Some(600), false), super::MAX_PAGE_SIZE);
        assert_eq!(super::page_size(Some(251), false), super::MAX_PAGE_SIZE);
        assert_eq!(super::page_size(Some(20), false), 20);
        // Never zero: a zero page size would be rejected too.
        assert_eq!(super::page_size(Some(1), false), 1);
    }

    #[test]
    fn page_size_stays_full_when_filtering_client_side() {
        // Matches are scattered, so a `--limit 1` page would fetch one row per
        // request until one matched.
        assert_eq!(super::page_size(Some(1), true), super::MAX_PAGE_SIZE);
        assert_eq!(super::page_size(Some(20), true), super::MAX_PAGE_SIZE);
        assert_eq!(super::page_size(None, true), super::MAX_PAGE_SIZE);
    }

    #[test]
    fn append_capped_values_stops_at_limit() {
        let page = vec![json!({"id":"a"}), json!({"id":"b"}), json!({"id":"c"})];
        let mut values = Vec::new();

        let reached_limit = append_capped_values(&mut values, &page, 2);

        assert!(reached_limit);
        assert_eq!(values.len(), 2);
        assert_eq!(values[0]["id"], "a");
        assert_eq!(values[1]["id"], "b");
    }

    #[test]
    fn append_matching_executions_honors_since_filter() {
        let page = vec![
            json!({"id":"a","startedAt":"2026-03-26T12:00:00Z"}),
            json!({"id":"b","waitTill":"2026-03-26T12:05:00Z"}),
            json!({"id":"c","startedAt":"2026-03-26T11:59:59Z"}),
            json!({"id":"d"}),
        ];
        let since = DateTime::parse_from_rfc3339("2026-03-26T12:00:00Z")
            .expect("timestamp")
            .with_timezone(&Utc);
        let mut executions = Vec::new();

        let reached_limit = append_matching_executions(
            &mut executions,
            &page,
            &ExecutionListOptions {
                max_results: Some(2),
                workflow_id: None,
                status: None,
                since: Some(since),
            },
        );

        // Filled at "b"; "c" is older than the cutoff and "d" has no timestamp,
        // so nothing matching was left behind on this page.
        assert_eq!(reached_limit, Some(false));
        assert_eq!(executions.len(), 2);
        assert_eq!(executions[0]["id"], "a");
        assert_eq!(executions[1]["id"], "b");
    }

    #[test]
    fn execution_filter_timestamp_prefers_started_then_wait_then_stopped() {
        let execution = json!({
            "waitTill": "2026-03-26T12:05:00Z",
            "startedAt": "2026-03-26T12:00:00Z",
            "stoppedAt": "2026-03-26T12:10:00Z"
        });
        let timestamp = execution_filter_timestamp(&execution).expect("timestamp");

        assert_eq!(timestamp.to_rfc3339(), "2026-03-26T12:00:00+00:00");
    }

    #[test]
    fn page_crosses_since_cutoff_when_oldest_timestamp_is_older() {
        let since = DateTime::parse_from_rfc3339("2026-03-26T12:00:00Z")
            .expect("timestamp")
            .with_timezone(&Utc);
        let page = vec![
            json!({"id":"1","startedAt":"2026-03-26T12:05:00Z"}),
            json!({"id":"2","startedAt":"2026-03-26T11:59:59Z"}),
        ];

        assert!(page_crosses_since_cutoff(&page, &since));
    }

    #[tokio::test]
    async fn list_executions_follows_cursor_and_respects_limit() {
        let server = MockServer::start().await;
        let client = test_client(&server);

        Mock::given(method("GET"))
            .and(path("/api/v1/executions"))
            .and(header("x-n8n-api-key", "test-token"))
            .and(query_param("limit", "3"))
            .and(query_param("status", "success"))
            .and(MissingQueryParam("cursor"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({
                "data": [
                    {"id": "1"},
                    {"id": "2"}
                ],
                "nextCursor": "next-1"
            })))
            .mount(&server)
            .await;

        Mock::given(method("GET"))
            .and(path("/api/v1/executions"))
            .and(header("x-n8n-api-key", "test-token"))
            .and(query_param("limit", "3"))
            .and(query_param("status", "success"))
            .and(query_param("cursor", "next-1"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({
                "data": [
                    {"id": "3"},
                    {"id": "4"}
                ]
            })))
            .mount(&server)
            .await;

        let executions = client
            .list_executions(&ExecutionListOptions {
                max_results: Some(3),
                workflow_id: None,
                status: Some("success".to_string()),
                since: None,
            })
            .await
            .expect("list executions")
            .items;

        assert_eq!(executions.len(), 3);
        assert_eq!(executions[0]["id"], "1");
        assert_eq!(executions[1]["id"], "2");
        assert_eq!(executions[2]["id"], "3");
    }

    #[tokio::test]
    async fn list_executions_pages_until_since_filter_fills_limit() {
        let server = MockServer::start().await;
        let client = test_client(&server);
        let since = DateTime::parse_from_rfc3339("2026-03-26T12:00:00Z")
            .expect("timestamp")
            .with_timezone(&Utc);

        Mock::given(method("GET"))
            .and(path("/api/v1/executions"))
            .and(header("x-n8n-api-key", "test-token"))
            .and(query_param("limit", "3"))
            .and(MissingQueryParam("cursor"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({
                "data": [
                    {"id": "1", "startedAt": "2026-03-26T12:02:00Z"},
                    {"id": "2", "startedAt": "2026-03-26T12:01:00Z"}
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
                    {"id": "3", "waitTill": "2026-03-26T12:00:30Z"},
                    {"id": "4", "startedAt": "2026-03-26T11:59:00Z"}
                ]
            })))
            .mount(&server)
            .await;

        let executions = client
            .list_executions(&ExecutionListOptions {
                max_results: Some(3),
                workflow_id: None,
                status: None,
                since: Some(since),
            })
            .await
            .expect("list executions")
            .items;

        assert_eq!(executions.len(), 3);
        assert_eq!(executions[0]["id"], "1");
        assert_eq!(executions[1]["id"], "2");
        assert_eq!(executions[2]["id"], "3");
    }

    #[tokio::test]
    async fn list_executions_stops_after_page_crosses_since_cutoff() {
        let server = MockServer::start().await;
        let client = test_client(&server);
        let since = DateTime::parse_from_rfc3339("2026-03-26T12:00:00Z")
            .expect("timestamp")
            .with_timezone(&Utc);

        Mock::given(method("GET"))
            .and(path("/api/v1/executions"))
            .and(header("x-n8n-api-key", "test-token"))
            .and(query_param("limit", "3"))
            .and(MissingQueryParam("cursor"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({
                "data": [
                    {"id": "1", "startedAt": "2026-03-26T12:01:00Z"},
                    {"id": "2", "startedAt": "2026-03-26T11:59:00Z"}
                ],
                "nextCursor": "next-1"
            })))
            .mount(&server)
            .await;

        let executions = client
            .list_executions(&ExecutionListOptions {
                max_results: Some(3),
                workflow_id: None,
                status: None,
                since: Some(since),
            })
            .await
            .expect("list executions")
            .items;

        assert_eq!(executions.len(), 1);
        assert_eq!(executions[0]["id"], "1");
    }

    #[tokio::test]
    async fn get_execution_includes_details_when_requested() {
        let server = MockServer::start().await;
        let client = test_client(&server);

        Mock::given(method("GET"))
            .and(path("/api/v1/executions/42"))
            .and(header("x-n8n-api-key", "test-token"))
            .and(query_param("includeData", "true"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({
                "id": "42",
                "status": "success",
                "data": {
                    "resultData": {
                        "runData": {}
                    }
                }
            })))
            .mount(&server)
            .await;

        let execution = client
            .get_execution("42", true)
            .await
            .expect("get execution")
            .expect("execution payload");

        assert_eq!(execution["id"], "42");
        assert!(execution.get("data").is_some());
    }

    #[tokio::test]
    async fn create_workflow_posts_payload_and_extracts_data() {
        let server = MockServer::start().await;
        let client = test_client(&server);

        Mock::given(method("POST"))
            .and(path("/api/v1/workflows"))
            .and(header("x-n8n-api-key", "test-token"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({
                "data": {
                    "id": "wf-created",
                    "name": "Created Workflow",
                    "nodes": [],
                    "connections": {},
                    "settings": {}
                }
            })))
            .mount(&server)
            .await;

        let workflow = client
            .create_workflow(&json!({
                "name": "Created Workflow",
                "nodes": [],
                "connections": {},
                "settings": {}
            }))
            .await
            .expect("create workflow");

        assert_eq!(workflow["id"], "wf-created");
        assert_eq!(workflow["name"], "Created Workflow");
    }

    #[tokio::test]
    async fn get_execution_returns_none_for_not_found() {
        let server = MockServer::start().await;
        let client = test_client(&server);

        Mock::given(method("GET"))
            .and(path("/api/v1/executions/missing"))
            .and(header("x-n8n-api-key", "test-token"))
            .respond_with(ResponseTemplate::new(404))
            .mount(&server)
            .await;

        let execution = client
            .get_execution("missing", false)
            .await
            .expect("get execution");

        assert!(execution.is_none());
    }

    #[tokio::test]
    async fn get_credential_schema_fetches_schema_payload() {
        let server = MockServer::start().await;
        let client = test_client(&server);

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

        let schema = client
            .get_credential_schema("httpBasicAuth")
            .await
            .expect("credential schema");

        assert_eq!(schema["type"], "object");
        assert_eq!(schema["properties"]["user"]["type"], "string");
    }

    fn test_client(server: &MockServer) -> ApiClient {
        ApiClient::new("test", &test_instance(server), "test-token".to_string())
            .expect("api client")
    }

    fn test_instance(server: &MockServer) -> InstanceConfig {
        InstanceConfig {
            base_url: server.uri(),
            api_version: "v1".to_string(),
            execute: None,
        }
    }
}
