use reqwest::Url;

use crate::{api::trigger_url, cli::TriggerArgs, error::AppError};

use super::common::{
    Context, emit_json, load_loaded_repo, parse_pairs, print_response_body, read_request_body,
    remote_client,
};

// ---------------------------------------------------------------------------
// Commands
// ---------------------------------------------------------------------------

pub(crate) async fn cmd_trigger(context: &Context, args: TriggerArgs) -> Result<(), AppError> {
    let repo = load_loaded_repo(context)?;
    let (client, _, _) = remote_client(&repo, args.remote.instance.as_deref(), "trigger")?;
    let headers = parse_pairs("trigger", "header", &args.headers, ':')?;
    let query = parse_pairs("trigger", "query", &args.query, '=')?;
    let body = read_request_body("trigger", args.data, args.data_file, args.stdin)?;
    let response = client
        .trigger(&args.target, &args.method, &headers, &query, body)
        .await
        .map_err(|err| enrich_trigger_error(err, client.base_url(), &args.target))?;

    if context.json {
        emit_json("trigger", &response)
    } else {
        println!("HTTP {}", response.status);
        print_response_body(&response.body)?;
        Ok(())
    }
}

// ---------------------------------------------------------------------------
// Helpers
// ---------------------------------------------------------------------------

fn enrich_trigger_error(err: AppError, base: &Url, target: &str) -> AppError {
    if err.command != "trigger" || err.code != "trigger.http_404" {
        return err;
    }
    match trigger_url("trigger", base, target)
        .ok()
        .and_then(|url| webhook_404_hint(base, &url))
    {
        Some(hint) => err.with_hint(hint),
        None => err,
    }
}

/// The hint for a 404 from `url`, chosen by its path below the instance's
/// own path: an instance served under `/team/` has its webhooks at
/// `/team/webhook/...`. A URL on another origin, or outside that path, is
/// classified by its whole path.
fn webhook_404_hint(base: &Url, url: &Url) -> Option<&'static str> {
    let base_path = base.path().trim_end_matches('/');
    let path = url.path();
    let path = match path.strip_prefix(base_path) {
        Some(rest) if url.origin() == base.origin() && rest.starts_with('/') => rest,
        _ => path,
    };
    if path.starts_with("/webhook-test/") {
        Some(
            "Test webhook URLs only work while the workflow is listening in test mode in n8n. Use the editor test listener or call the production `/webhook/...` URL for active workflows.",
        )
    } else if path.starts_with("/webhook/") {
        Some(
            "Production webhook 404s usually mean the path is wrong, the workflow is inactive, or n8n has not registered the webhook yet. Check `n8nc workflow show <file>` for the expected URL and re-activate the workflow if needed.",
        )
    } else {
        None
    }
}

#[cfg(test)]
mod tests {
    use reqwest::Url;

    use super::webhook_404_hint;
    use crate::api::{parse_base_url, trigger_url};

    #[test]
    fn webhook_404_hints_follow_the_path_below_the_instance() {
        let test = Some("test mode");
        let production = Some("workflow show");
        for (base_url, target, expected) in [
            ("https://n8n.example.com", "webhook-test/a", test),
            ("https://n8n.example.com", "/webhook/a", production),
            ("https://n8n.example.com/team/", "webhook-test/a", test),
            ("https://n8n.example.com/team", "webhook/a", production),
            ("https://n8n.example.com/team", "/team/webhook-test/a", test),
            ("https://n8n.example.com/team?k=v", "webhook/a", production),
            (
                "https://n8n.example.com/team",
                "https://n8n.example.com/team/webhook/a",
                production,
            ),
            // Outside the instance path, or on another origin, the whole path counts.
            (
                "https://n8n.example.com/team",
                "https://n8n.example.com/webhook/a",
                production,
            ),
            (
                "https://n8n.example.com/team",
                "https://other.example.com/team/webhook/a",
                None,
            ),
            (
                "https://n8n.example.com/team",
                "https://n8n.example.com/teams/webhook/a",
                None,
            ),
            ("https://n8n.example.com/team", "api/v1/workflows", None),
        ] {
            let base = parse_base_url("test", base_url).unwrap();
            let url: Url = trigger_url("test", &base, target).unwrap();
            let hint = webhook_404_hint(&base, &url);
            match expected {
                Some(fragment) => assert!(
                    hint.is_some_and(|hint| hint.contains(fragment)),
                    "{base_url} {target}: {hint:?}"
                ),
                None => assert_eq!(hint, None, "{base_url} {target}"),
            }
        }
    }
}
