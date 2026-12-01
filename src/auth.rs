use std::{env, io::Read};

#[cfg(not(target_os = "macos"))]
use keyring::{Entry, Error as KeyringError};
use serde::Serialize;
#[cfg(target_os = "macos")]
use std::process::{Command, Output};

use crate::{
    config::{LoadedRepo, resolve_instance_alias},
    error::AppError,
};

const SERVICE_NAME: &str = "n8nc";

#[derive(Debug, Clone, Serialize)]
pub struct AuthStatus {
    pub alias: String,
    pub base_url: String,
    pub token_source: String,
    pub session_cookie_source: String,
    pub browser_id_source: String,
    pub session_ready: bool,
}

#[derive(Debug, Clone)]
pub struct ResolvedSecret {
    pub value: String,
    pub source: String,
}

pub fn env_var_name(alias: &str) -> String {
    let mut out = String::from("N8NC_TOKEN_");
    normalize_alias_suffix(alias, &mut out);
    out
}

pub fn session_cookie_env_var_name(alias: &str) -> String {
    let mut out = String::from("N8NC_SESSION_COOKIE_");
    normalize_alias_suffix(alias, &mut out);
    out
}

pub fn browser_id_env_var_name(alias: &str) -> String {
    let mut out = String::from("N8NC_BROWSER_ID_");
    normalize_alias_suffix(alias, &mut out);
    out
}

fn normalize_alias_suffix(alias: &str, out: &mut String) {
    for ch in alias.chars() {
        if ch.is_ascii_alphanumeric() {
            out.push(ch.to_ascii_uppercase());
        } else {
            out.push('_');
        }
    }
}

/// Marks a secret whose store could not be read, as distinct from `missing`.
const UNAVAILABLE: &str = "unavailable";

/// Whether a secret source names a value that was actually found.
pub fn is_present(source: &str) -> bool {
    source != "missing" && source != UNAVAILABLE
}

/// An auth error for a store that cannot be used at all, pointing at the
/// environment-variable alternative.
fn store_unavailable_error(command: &'static str, message: String, env_var_name: &str) -> AppError {
    AppError::auth(command, message).with_suggestion(format!(
        "The system keyring cannot be used: it is locked, or none is running (WSL and headless Linux usually run no Secret Service). Set {env_var_name} instead."
    ))
}

/// Maps a keyring failure, adding the environment-variable alternative when
/// the store itself cannot be used.
#[cfg(not(target_os = "macos"))]
fn keyring_error(
    command: &'static str,
    message: String,
    err: &KeyringError,
    env_var_name: &str,
) -> AppError {
    let message = format!("{message}: {err}");
    if store_unavailable(err) {
        store_unavailable_error(command, message, env_var_name)
    } else {
        AppError::auth(command, message)
    }
}

/// Whether the store as a whole cannot be used, as opposed to an error about
/// this entry. keyring reports a missing or unreachable Secret Service as
/// `PlatformFailure` and a locked one as `NoStorageAccess`, and cannot tell
/// the two apart in every case.
#[cfg(not(target_os = "macos"))]
fn store_unavailable(err: &KeyringError) -> bool {
    matches!(
        err,
        KeyringError::NoStorageAccess(_) | KeyringError::PlatformFailure(_)
    )
}

/// The platform credential behind an entry, named explicitly rather than
/// through keyring's default store: built without its platform features,
/// keyring falls back to an in-memory mock that forgets every secret when
/// the process exits, and naming the type turns that into a build failure.
#[cfg(any(target_os = "linux", target_os = "freebsd", target_os = "openbsd"))]
fn platform_credential(account: &str) -> keyring::Result<Box<keyring::Credential>> {
    Ok(Box::new(
        keyring::secret_service::SsCredential::new_with_target(None, SERVICE_NAME, account)?,
    ))
}

#[cfg(target_os = "windows")]
fn platform_credential(account: &str) -> keyring::Result<Box<keyring::Credential>> {
    Ok(Box::new(keyring::windows::WinCredential::new_with_target(
        None,
        SERVICE_NAME,
        account,
    )?))
}

#[cfg(not(target_os = "macos"))]
fn entry(alias: &str) -> Result<Entry, AppError> {
    platform_credential(alias)
        .map(Entry::new_with_credential)
        .map_err(|err| {
            AppError::auth(
                "auth",
                format!("Failed to access keychain entry for `{alias}`: {err}"),
            )
        })
}

fn session_cookie_entry_name(alias: &str) -> String {
    format!("session-cookie:{alias}")
}

fn browser_id_entry_name(alias: &str) -> String {
    format!("browser-id:{alias}")
}

#[cfg(target_os = "macos")]
fn security_output_message(output: &Output) -> String {
    let stderr = String::from_utf8_lossy(&output.stderr).trim().to_string();
    if !stderr.is_empty() {
        return stderr;
    }
    let stdout = String::from_utf8_lossy(&output.stdout).trim().to_string();
    if !stdout.is_empty() {
        return stdout;
    }
    format!("security exited with status {}.", output.status)
}

#[cfg(target_os = "macos")]
fn security_store_secret(
    account: &str,
    label: &str,
    alias: &str,
    env_var_name: &str,
    value: &str,
) -> Result<(), AppError> {
    let output = Command::new("security")
        .args([
            "add-generic-password",
            "-U",
            "-a",
            account,
            "-s",
            SERVICE_NAME,
            "-w",
            value,
        ])
        .output()
        .map_err(|err| {
            store_unavailable_error(
                "auth",
                format!("Failed to store {label} for `{alias}`: {err}"),
                env_var_name,
            )
        })?;

    if output.status.success() {
        Ok(())
    } else {
        Err(store_unavailable_error(
            "auth",
            format!(
                "Failed to store {label} for `{alias}`: {}",
                security_output_message(&output)
            ),
            env_var_name,
        ))
    }
}

#[cfg(target_os = "macos")]
/// Reads a keychain item. Every error means the keychain could not be used
/// (a locked keychain, a denied access prompt, `security` not runnable); an
/// absent item is `Ok(None)`.
fn security_read_secret(
    account: &str,
    alias: &str,
    command: &'static str,
    env_var_name: &str,
    label: &str,
) -> Result<Option<String>, AppError> {
    let output = Command::new("security")
        .args([
            "find-generic-password",
            "-a",
            account,
            "-s",
            SERVICE_NAME,
            "-w",
        ])
        .output()
        .map_err(|err| {
            store_unavailable_error(
                command,
                format!("Failed to read {label} for `{alias}`: {err}"),
                env_var_name,
            )
        })?;

    match output.status.code() {
        Some(0) => {
            let value = String::from_utf8_lossy(&output.stdout).trim().to_string();
            if value.is_empty() {
                Ok(None)
            } else {
                Ok(Some(value))
            }
        }
        Some(44) => Ok(None),
        _ => Err(store_unavailable_error(
            command,
            format!(
                "Failed to read {label} for `{alias}`: {}",
                security_output_message(&output)
            ),
            env_var_name,
        )),
    }
}

#[cfg(target_os = "macos")]
fn security_remove_secret(account: &str, label: &str, alias: &str) -> Result<(), AppError> {
    let output = Command::new("security")
        .args(["delete-generic-password", "-a", account, "-s", SERVICE_NAME])
        .output()
        .map_err(|err| {
            AppError::auth(
                "auth",
                format!("Failed to remove {label} for `{alias}`: {err}"),
            )
        })?;

    match output.status.code() {
        Some(0) | Some(44) => Ok(()),
        _ => Err(AppError::auth(
            "auth",
            format!(
                "Failed to remove {label} for `{alias}`: {}",
                security_output_message(&output)
            ),
        )),
    }
}

#[cfg(target_os = "macos")]
fn store_secret(
    account: &str,
    alias: &str,
    label: &str,
    env_var_name: &str,
    value: &str,
) -> Result<(), AppError> {
    security_store_secret(account, label, alias, env_var_name, value)
}

#[cfg(not(target_os = "macos"))]
fn store_secret(
    account: &str,
    alias: &str,
    label: &str,
    env_var_name: &str,
    value: &str,
) -> Result<(), AppError> {
    entry(account)?.set_password(value).map_err(|err| {
        keyring_error(
            "auth",
            format!("Failed to store {label} for `{alias}`"),
            &err,
            env_var_name,
        )
    })
}

#[cfg(target_os = "macos")]
fn remove_secret(account: &str, alias: &str, label: &str) -> Result<(), AppError> {
    security_remove_secret(account, label, alias)
}

#[cfg(not(target_os = "macos"))]
fn remove_secret(account: &str, alias: &str, label: &str) -> Result<(), AppError> {
    let item = entry(account)?;
    match item.delete_credential() {
        Ok(()) => Ok(()),
        Err(KeyringError::NoEntry) => Ok(()),
        Err(err) => Err(AppError::auth(
            "auth",
            format!("Failed to remove {label} for `{alias}`: {err}"),
        )),
    }
}

/// The outcome of reading one secret from the environment or the store.
enum SecretRead {
    Found(ResolvedSecret),
    Missing,
    /// The store cannot be used (a locked keychain, or no Secret Service on
    /// WSL), so whether a secret exists is unknown. Carries the error to
    /// report.
    StoreUnavailable(AppError),
}

fn read_secret(
    account: &str,
    alias: &str,
    command: &'static str,
    env_var_name: &str,
    label: &str,
) -> Result<SecretRead, AppError> {
    if let Ok(value) = env::var(env_var_name) {
        let value = value.trim().to_string();
        if !value.is_empty() {
            return Ok(SecretRead::Found(ResolvedSecret {
                value,
                source: "env".to_string(),
            }));
        }
    }
    read_stored_secret(account, alias, command, env_var_name, label)
}

#[cfg(target_os = "macos")]
fn read_stored_secret(
    account: &str,
    alias: &str,
    command: &'static str,
    env_var_name: &str,
    label: &str,
) -> Result<SecretRead, AppError> {
    Ok(
        match security_read_secret(account, alias, command, env_var_name, label) {
            Ok(Some(value)) => SecretRead::Found(ResolvedSecret {
                value,
                source: "keychain".to_string(),
            }),
            Ok(None) => SecretRead::Missing,
            Err(error) => SecretRead::StoreUnavailable(error),
        },
    )
}

#[cfg(not(target_os = "macos"))]
fn read_stored_secret(
    account: &str,
    alias: &str,
    command: &'static str,
    env_var_name: &str,
    label: &str,
) -> Result<SecretRead, AppError> {
    match entry(account)?.get_password() {
        Ok(value) => {
            let value = value.trim().to_string();
            if value.is_empty() {
                Ok(SecretRead::Missing)
            } else {
                Ok(SecretRead::Found(ResolvedSecret {
                    value,
                    source: "keychain".to_string(),
                }))
            }
        }
        Err(KeyringError::NoEntry) => Ok(SecretRead::Missing),
        Err(err) => {
            let error = keyring_error(
                command,
                format!("Failed to read {label} for `{alias}`"),
                &err,
                env_var_name,
            );
            if store_unavailable(&err) {
                Ok(SecretRead::StoreUnavailable(error))
            } else {
                Err(error)
            }
        }
    }
}

/// Resolves a secret the caller needs: an unavailable store is an error.
fn resolve_optional_secret(
    account: &str,
    alias: &str,
    command: &'static str,
    env_var_name: &str,
    label: &str,
) -> Result<Option<ResolvedSecret>, AppError> {
    match read_secret(account, alias, command, env_var_name, label)? {
        SecretRead::Found(secret) => Ok(Some(secret)),
        SecretRead::Missing => Ok(None),
        SecretRead::StoreUnavailable(error) => Err(error),
    }
}

/// Resolves an optional browser-session secret. Commands fall back to the
/// public API without one, and the commands that require session auth explain
/// how to supply it through the environment, so an unavailable store counts as
/// not configured instead of failing commands that never needed it.
fn resolve_session_secret(
    account: &str,
    alias: &str,
    command: &'static str,
    env_var_name: &str,
    label: &str,
) -> Result<Option<ResolvedSecret>, AppError> {
    match read_secret(account, alias, command, env_var_name, label)? {
        SecretRead::Found(secret) => Ok(Some(secret)),
        SecretRead::Missing => Ok(None),
        SecretRead::StoreUnavailable(_) => Ok(None),
    }
}

/// Names where a secret was found, for status listings, which report an
/// unreadable store per secret instead of failing outright or reporting the
/// secret as missing.
fn secret_source(account: &str, alias: &str, env_var_name: &str, label: &str) -> String {
    match read_secret(account, alias, "auth", env_var_name, label) {
        Ok(SecretRead::Found(secret)) => secret.source,
        Ok(SecretRead::Missing) => "missing".to_string(),
        Ok(SecretRead::StoreUnavailable(_)) => UNAVAILABLE.to_string(),
        Err(_) => UNAVAILABLE.to_string(),
    }
}

pub fn store_token(alias: &str, token: &str) -> Result<(), AppError> {
    store_secret(alias, alias, "token", &env_var_name(alias), token)
}

pub fn remove_token(alias: &str) -> Result<(), AppError> {
    remove_secret(alias, alias, "token")
}

pub fn resolve_token(alias: &str, command: &'static str) -> Result<(String, String), AppError> {
    resolve_optional_secret(alias, alias, command, &env_var_name(alias), "token")?
        .map(|secret| (secret.value, secret.source))
        .ok_or_else(|| {
            AppError::auth(command, format!("No token configured for `{alias}`.")).with_suggestion(
                format!(
                    "Run `n8nc auth add {alias} --token <api_key>` or set {}.",
                    env_var_name(alias)
                ),
            )
        })
}

pub fn store_session_cookie(alias: &str, session_cookie: &str) -> Result<(), AppError> {
    store_secret(
        &session_cookie_entry_name(alias),
        alias,
        "session cookie",
        &session_cookie_env_var_name(alias),
        session_cookie,
    )
}

pub fn remove_session_cookie(alias: &str) -> Result<(), AppError> {
    remove_secret(&session_cookie_entry_name(alias), alias, "session cookie")
}

pub fn resolve_session_cookie(
    alias: &str,
    command: &'static str,
) -> Result<Option<ResolvedSecret>, AppError> {
    resolve_session_secret(
        &session_cookie_entry_name(alias),
        alias,
        command,
        &session_cookie_env_var_name(alias),
        "session cookie",
    )
}

pub fn store_browser_id(alias: &str, browser_id: &str) -> Result<(), AppError> {
    store_secret(
        &browser_id_entry_name(alias),
        alias,
        "browser ID",
        &browser_id_env_var_name(alias),
        browser_id,
    )
}

pub fn remove_browser_id(alias: &str) -> Result<(), AppError> {
    remove_secret(&browser_id_entry_name(alias), alias, "browser ID")
}

pub fn resolve_browser_id(
    alias: &str,
    command: &'static str,
) -> Result<Option<ResolvedSecret>, AppError> {
    resolve_session_secret(
        &browser_id_entry_name(alias),
        alias,
        command,
        &browser_id_env_var_name(alias),
        "browser ID",
    )
}

fn read_value_from_stdin(label: &str) -> Result<String, AppError> {
    let mut buffer = String::new();
    std::io::stdin()
        .read_to_string(&mut buffer)
        .map_err(|err| {
            AppError::auth("auth", format!("Failed to read {label} from stdin: {err}"))
        })?;
    let value = buffer.trim().to_string();
    if value.is_empty() {
        return Err(AppError::usage(
            "auth",
            format!("The {label} read from stdin was empty."),
        ));
    }
    Ok(value)
}

pub fn read_token_from_stdin() -> Result<String, AppError> {
    read_value_from_stdin("token")
}

pub fn read_session_cookie_from_stdin() -> Result<String, AppError> {
    read_value_from_stdin("session cookie")
}

pub fn list_auth_statuses(repo: &LoadedRepo) -> Vec<AuthStatus> {
    repo.config
        .instances
        .iter()
        .map(|(alias, instance)| {
            let token_source = secret_source(alias, alias, &env_var_name(alias), "token");
            let session_cookie_source = secret_source(
                &session_cookie_entry_name(alias),
                alias,
                &session_cookie_env_var_name(alias),
                "session cookie",
            );
            let browser_id_source = secret_source(
                &browser_id_entry_name(alias),
                alias,
                &browser_id_env_var_name(alias),
                "browser ID",
            );
            AuthStatus {
                alias: alias.clone(),
                base_url: instance.base_url.clone(),
                token_source,
                session_cookie_source: session_cookie_source.clone(),
                browser_id_source: browser_id_source.clone(),
                session_ready: is_present(&session_cookie_source) && is_present(&browser_id_source),
            }
        })
        .collect()
}

pub fn ensure_alias_exists(
    repo: &LoadedRepo,
    alias: &str,
    command: &'static str,
) -> Result<String, AppError> {
    resolve_instance_alias(repo, Some(alias), command)
}

#[cfg(test)]
mod tests {
    #[cfg(target_os = "macos")]
    use std::time::{SystemTime, UNIX_EPOCH};

    use super::{browser_id_env_var_name, env_var_name, session_cookie_env_var_name};

    #[test]
    fn env_var_names_are_normalized() {
        assert_eq!(env_var_name("prod"), "N8NC_TOKEN_PROD");
        assert_eq!(env_var_name("eu-west-1"), "N8NC_TOKEN_EU_WEST_1");
        assert_eq!(
            session_cookie_env_var_name("prod"),
            "N8NC_SESSION_COOKIE_PROD"
        );
        assert_eq!(
            session_cookie_env_var_name("eu-west-1"),
            "N8NC_SESSION_COOKIE_EU_WEST_1"
        );
        assert_eq!(browser_id_env_var_name("prod"), "N8NC_BROWSER_ID_PROD");
        assert_eq!(
            browser_id_env_var_name("eu-west-1"),
            "N8NC_BROWSER_ID_EU_WEST_1"
        );
    }

    // keyring without a platform feature silently uses its in-memory mock
    // store, which forgets every secret when the process exits.
    #[cfg(target_os = "linux")]
    #[test]
    fn linux_stores_secrets_in_the_secret_service() {
        let item = super::entry("store-selection-test").expect("keyring entry");
        assert!(
            item.get_credential()
                .downcast_ref::<keyring::secret_service::SsCredential>()
                .is_some(),
            "secrets must go to the Secret Service, not the in-memory mock"
        );
    }

    #[cfg(target_os = "windows")]
    #[test]
    fn windows_stores_secrets_in_the_credential_manager() {
        let item = super::entry("store-selection-test").expect("keyring entry");
        assert!(
            item.get_credential()
                .downcast_ref::<keyring::windows::WinCredential>()
                .is_some(),
            "secrets must go to the Credential Manager, not the in-memory mock"
        );
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn macos_secret_storage_round_trips_across_fresh_lookups() {
        use super::{
            remove_browser_id, remove_session_cookie, resolve_browser_id, resolve_session_cookie,
            store_browser_id, store_session_cookie,
        };

        let unique = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .expect("timestamp")
            .as_nanos();
        let alias = format!("session-storage-test-{unique}");

        store_session_cookie(&alias, "n8n-auth=test-cookie").expect("store session cookie");
        store_browser_id(&alias, "browser-test").expect("store browser id");

        let session_cookie = resolve_session_cookie(&alias, "auth")
            .expect("resolve session cookie")
            .expect("session cookie present");
        let browser_id = resolve_browser_id(&alias, "auth")
            .expect("resolve browser id")
            .expect("browser id present");

        assert_eq!(session_cookie.value, "n8n-auth=test-cookie");
        assert_eq!(session_cookie.source, "keychain");
        assert_eq!(browser_id.value, "browser-test");
        assert_eq!(browser_id.source, "keychain");

        remove_session_cookie(&alias).expect("remove session cookie");
        remove_browser_id(&alias).expect("remove browser id");
    }
}
