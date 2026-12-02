use std::{env, io::Read};
#[cfg(target_os = "macos")]
use std::{
    io::Write,
    process::{Command, Output, Stdio},
};

#[cfg(not(target_os = "macos"))]
use keyring::{Entry, Error as KeyringError};
use reqwest::Url;
use serde::Serialize;
use sha2::{Digest, Sha256};

use crate::{
    api::parse_base_url,
    config::{InstanceConfig, LoadedRepo, resolve_instance_alias},
    error::AppError,
};

/// The service every stored secret is filed under. Earlier releases filed
/// macOS Keychain items under `n8nc` with accounts keyed by the alias alone;
/// a service of its own keeps such an item from ever being read as a
/// server-scoped entry, whatever text its alias holds.
const SERVICE_NAME: &str = "n8nc.server";

/// The service earlier releases filed macOS Keychain items under, consulted
/// only to explain why such an item is not used.
#[cfg(target_os = "macos")]
const LEGACY_SERVICE_NAME: &str = "n8nc";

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
fn platform_credential(
    scope: &CredentialScope,
    kind: SecretKind,
) -> keyring::Result<Box<keyring::Credential>> {
    let mut credential = keyring::secret_service::SsCredential::new_with_target(
        None,
        SERVICE_NAME,
        &scope.account(kind),
    )?;
    credential.label = scope.description(kind);
    Ok(Box::new(credential))
}

/// The Credential Manager finds a credential by its target name alone and
/// compares target names without regard to case, which the lowercase account
/// cannot be affected by. The user name, capped at 513 bytes, only describes
/// the entry.
#[cfg(target_os = "windows")]
fn platform_credential(
    scope: &CredentialScope,
    kind: SecretKind,
) -> keyring::Result<Box<keyring::Credential>> {
    const MAX_USER_NAME_BYTES: usize = 513;
    let description = scope.description(kind);
    let mut end = description.len().min(MAX_USER_NAME_BYTES);
    while !description.is_char_boundary(end) {
        end -= 1;
    }
    Ok(Box::new(keyring::windows::WinCredential::new_with_target(
        Some(&format!("{}.{SERVICE_NAME}", scope.account(kind))),
        SERVICE_NAME,
        &description[..end],
    )?))
}

/// The server a stored secret belongs to. An alias is only a name in one
/// repository's `n8n.toml`, and two repositories can give the same alias to
/// different servers, so stored secrets are keyed by the alias together with
/// the server's base URL. A secret saved for one server is never sent to
/// another.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CredentialScope {
    alias: String,
    /// The base URL without its fragment, which never reaches the server:
    /// what identifies the server. Userinfo stays, since a proxy can route
    /// on it.
    server: String,
    /// `server` without userinfo or query, either of which can carry
    /// credentials, for messages and entry labels.
    display_server: String,
}

impl CredentialScope {
    /// The scope for `alias` on the server `base_url`, which must come from
    /// `parse_base_url` (directly or through `ApiClient::base_url`).
    pub fn new(alias: &str, base_url: &Url) -> Self {
        let mut server = base_url.clone();
        server.set_fragment(None);
        // Clearing userinfo fails only for a URL that cannot carry any, so
        // there is nothing to clear then.
        let mut display_server = server.clone();
        let _ = display_server.set_username("");
        let _ = display_server.set_password(None);
        display_server.set_query(None);
        Self {
            alias: alias.to_string(),
            server: server.into(),
            display_server: display_server.into(),
        }
    }

    pub fn for_instance(
        alias: &str,
        instance: &InstanceConfig,
        command: &'static str,
    ) -> Result<Self, AppError> {
        Ok(Self::new(
            alias,
            &parse_base_url(command, &instance.base_url)?,
        ))
    }

    /// The scope for an alias configured in `repo`.
    pub fn for_alias(
        repo: &LoadedRepo,
        alias: &str,
        command: &'static str,
    ) -> Result<Self, AppError> {
        let instance = repo.config.instances.get(alias).ok_or_else(|| {
            AppError::config(command, format!("Unknown instance alias `{alias}`."))
        })?;
        Self::for_instance(alias, instance, command)
    }

    pub fn alias(&self) -> &str {
        &self.alias
    }

    /// The account that identifies one kind of secret for this scope in a
    /// store: the kind and a SHA-256 digest of the server and alias, in
    /// lowercase hex. A serialized URL never contains a line break, so the
    /// digest input names exactly one (server, alias) pair. The digest keeps
    /// whatever the base URL's query holds out of store metadata and process
    /// arguments, fixes the length whatever the URL, and stays distinct in
    /// stores that compare names without regard to case.
    fn account(&self, kind: SecretKind) -> String {
        let digest = Sha256::new()
            .chain_update(self.server.as_bytes())
            .chain_update(b"\n")
            .chain_update(self.alias.as_bytes())
            .finalize();
        format!("{}:{digest:x}", kind.account_prefix())
    }

    /// Describes an entry for people browsing the store. Lookups never use
    /// it.
    fn description(&self, kind: SecretKind) -> String {
        format!(
            "n8nc {} for {} on {}",
            kind.label(),
            self.alias,
            self.display_server
        )
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum SecretKind {
    Token,
    SessionCookie,
    BrowserId,
}

impl SecretKind {
    fn label(self) -> &'static str {
        match self {
            Self::Token => "token",
            Self::SessionCookie => "session cookie",
            Self::BrowserId => "browser ID",
        }
    }

    fn account_prefix(self) -> &'static str {
        match self {
            Self::Token => "token",
            Self::SessionCookie => "session-cookie",
            Self::BrowserId => "browser-id",
        }
    }

    fn env_var_name(self, alias: &str) -> String {
        match self {
            Self::Token => env_var_name(alias),
            Self::SessionCookie => session_cookie_env_var_name(alias),
            Self::BrowserId => browser_id_env_var_name(alias),
        }
    }

    /// The account name earlier releases used, keyed by the alias alone.
    /// Only the macOS Keychain ever held such entries: on Linux and Windows
    /// those releases kept secrets in an in-memory store.
    #[cfg(target_os = "macos")]
    fn legacy_account(self, alias: &str) -> String {
        match self {
            Self::Token => alias.to_string(),
            Self::SessionCookie => format!("session-cookie:{alias}"),
            Self::BrowserId => format!("browser-id:{alias}"),
        }
    }
}

#[cfg(not(target_os = "macos"))]
fn entry(scope: &CredentialScope, kind: SecretKind) -> Result<Entry, AppError> {
    platform_credential(scope, kind)
        .map(Entry::new_with_credential)
        .map_err(|err| {
            AppError::auth(
                "auth",
                format!(
                    "Failed to access keychain entry for `{}`: {err}",
                    scope.alias
                ),
            )
        })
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

/// Quotes an argument for a `security -i` command line, which reads
/// double-quoted words with backslash escapes.
#[cfg(target_os = "macos")]
fn security_quote(value: &str) -> String {
    let mut out = String::with_capacity(value.len() + 2);
    out.push('"');
    for ch in value.chars() {
        if ch == '"' || ch == '\\' {
            out.push('\\');
        }
        out.push(ch);
    }
    out.push('"');
    out
}

/// The longest command, newline included, that n8nc sends to `security -i`.
/// `security` reads each line into a 4,096-byte buffer and runs whatever does
/// not fit as a further command, so a longer line would store a truncated
/// secret over the existing one and echo the rest in an error. On macOS 27,
/// 4,095 bytes before the newline is the most it reads whole; the cap leaves
/// a margin for other releases.
#[cfg(target_os = "macos")]
const SECURITY_MAX_COMMAND_BYTES: usize = 4000;

/// The `security -i` command that stores `value`, or why it cannot be built.
/// The secret goes to `security` on stdin: as a command-line argument, other
/// processes of the same user could read it from the process list while the
/// command runs.
#[cfg(target_os = "macos")]
fn security_store_command(
    scope: &CredentialScope,
    kind: SecretKind,
    value: &str,
) -> Result<String, AppError> {
    // A line break in the label would end the command early. The server in
    // it is a serialized URL, which percent-encodes control characters.
    if scope.alias.chars().any(char::is_control) {
        return Err(AppError::usage(
            "auth",
            format!(
                "The alias `{}` contains a control character, so n8nc cannot store its secrets in the macOS Keychain. Rename the instance or set {}.",
                scope.alias.escape_debug(),
                kind.env_var_name(&scope.alias)
            ),
        ));
    }
    let command = format!(
        "add-generic-password -U -a {} -s {SERVICE_NAME} -l {} -w {}\n",
        security_quote(&scope.account(kind)),
        security_quote(&scope.description(kind)),
        security_quote(value)
    );
    if command.len() > SECURITY_MAX_COMMAND_BYTES {
        return Err(AppError::usage(
            "auth",
            format!(
                "The {} for `{}` is too long for the macOS Keychain: with the server URL and alias, storing it takes a {}-byte `security` command, and n8nc sends at most {SECURITY_MAX_COMMAND_BYTES}. Set {} instead.",
                kind.label(),
                scope.alias,
                command.len(),
                kind.env_var_name(&scope.alias)
            ),
        ));
    }
    Ok(command)
}

#[cfg(target_os = "macos")]
fn security_store_secret(
    scope: &CredentialScope,
    kind: SecretKind,
    value: &str,
) -> Result<(), AppError> {
    let failure = |detail: String| {
        store_unavailable_error(
            "auth",
            format!(
                "Failed to store {} for `{}`: {detail}",
                kind.label(),
                scope.alias
            ),
            &kind.env_var_name(&scope.alias),
        )
    };
    let command = security_store_command(scope, kind, value)?;
    let mut child = Command::new("security")
        .arg("-i")
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .map_err(|err| failure(err.to_string()))?;
    let written = child
        .stdin
        .take()
        .expect("stdin is piped")
        .write_all(command.as_bytes());
    // Wait even when the write failed, so no child is left behind; the
    // closed stdin ends `security -i`.
    let output = child
        .wait_with_output()
        .map_err(|err| failure(err.to_string()))?;
    written.map_err(|err| failure(err.to_string()))?;

    // `security` echoes the command it failed on, secret included, so its
    // output is never passed on.
    if output.status.success() {
        Ok(())
    } else {
        Err(failure(format!(
            "security exited with status {}.",
            output.status
        )))
    }
}

#[cfg(target_os = "macos")]
/// Reads a keychain item. Every error means the keychain could not be used
/// (a locked keychain, a denied access prompt, `security` not runnable); an
/// absent item is `Ok(None)`.
fn security_read_secret(
    scope: &CredentialScope,
    kind: SecretKind,
    command: &'static str,
) -> Result<Option<String>, AppError> {
    let failure = |detail: String| {
        store_unavailable_error(
            command,
            format!(
                "Failed to read {} for `{}`: {detail}",
                kind.label(),
                scope.alias
            ),
            &kind.env_var_name(&scope.alias),
        )
    };
    let output = Command::new("security")
        .args([
            "find-generic-password",
            "-a",
            &scope.account(kind),
            "-s",
            SERVICE_NAME,
            "-w",
        ])
        .output()
        .map_err(|err| failure(err.to_string()))?;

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
        _ => Err(failure(security_output_message(&output))),
    }
}

#[cfg(target_os = "macos")]
fn security_remove_secret(scope: &CredentialScope, kind: SecretKind) -> Result<(), AppError> {
    let failure = |detail: String| {
        AppError::auth(
            "auth",
            format!(
                "Failed to remove {} for `{}`: {detail}",
                kind.label(),
                scope.alias
            ),
        )
    };
    let output = Command::new("security")
        .args([
            "delete-generic-password",
            "-a",
            &scope.account(kind),
            "-s",
            SERVICE_NAME,
        ])
        .output()
        .map_err(|err| failure(err.to_string()))?;

    match output.status.code() {
        Some(0) | Some(44) => Ok(()),
        _ => Err(failure(security_output_message(&output))),
    }
}

/// Rejects a secret that cannot be a single-line header or cookie value. A
/// line break would also end the `security -i` command that stores it on
/// macOS.
fn validate_secret(scope: &CredentialScope, kind: SecretKind, value: &str) -> Result<(), AppError> {
    if value.chars().any(char::is_control) {
        return Err(AppError::usage(
            "auth",
            format!(
                "The {} for `{}` contains a line break or another control character.",
                kind.label(),
                scope.alias
            ),
        ));
    }
    Ok(())
}

/// Checks everything that would make storing `value` fail before the store
/// is touched, so a value can be rejected without changing any entry.
fn check_storable(scope: &CredentialScope, kind: SecretKind, value: &str) -> Result<(), AppError> {
    validate_secret(scope, kind, value)?;
    #[cfg(target_os = "macos")]
    security_store_command(scope, kind, value)?;
    Ok(())
}

fn store_secret(scope: &CredentialScope, kind: SecretKind, value: &str) -> Result<(), AppError> {
    check_storable(scope, kind, value)?;
    store_validated_secret(scope, kind, value)
}

#[cfg(target_os = "macos")]
fn store_validated_secret(
    scope: &CredentialScope,
    kind: SecretKind,
    value: &str,
) -> Result<(), AppError> {
    security_store_secret(scope, kind, value)
}

#[cfg(not(target_os = "macos"))]
fn store_validated_secret(
    scope: &CredentialScope,
    kind: SecretKind,
    value: &str,
) -> Result<(), AppError> {
    entry(scope, kind)?.set_password(value).map_err(|err| {
        keyring_error(
            "auth",
            format!("Failed to store {} for `{}`", kind.label(), scope.alias),
            &err,
            &kind.env_var_name(&scope.alias),
        )
    })
}

#[cfg(target_os = "macos")]
fn remove_secret(scope: &CredentialScope, kind: SecretKind) -> Result<(), AppError> {
    security_remove_secret(scope, kind)
}

#[cfg(not(target_os = "macos"))]
fn remove_secret(scope: &CredentialScope, kind: SecretKind) -> Result<(), AppError> {
    match entry(scope, kind)?.delete_credential() {
        Ok(()) => Ok(()),
        Err(KeyringError::NoEntry) => Ok(()),
        Err(err) => Err(AppError::auth(
            "auth",
            format!(
                "Failed to remove {} for `{}`: {err}",
                kind.label(),
                scope.alias
            ),
        )),
    }
}

/// Explains a missing secret when the macOS Keychain still holds one saved
/// by an earlier release under the alias alone. That entry is never used:
/// nothing records which server it was saved for.
#[cfg(target_os = "macos")]
fn legacy_secret_note(scope: &CredentialScope, kind: SecretKind) -> Option<String> {
    legacy_item_exists(scope, kind).then(|| {
        format!(
            "A {} for `{}` saved by an earlier n8nc is not used: it does not record which server it belongs to, and the same alias can name different servers in different repositories. Store it again for {}.",
            kind.label(),
            scope.alias,
            scope.display_server
        )
    })
}

#[cfg(not(target_os = "macos"))]
fn legacy_secret_note(_scope: &CredentialScope, _kind: SecretKind) -> Option<String> {
    None
}

#[cfg(target_os = "macos")]
fn legacy_item_exists(scope: &CredentialScope, kind: SecretKind) -> bool {
    Command::new("security")
        .args([
            "find-generic-password",
            "-a",
            &kind.legacy_account(&scope.alias),
            "-s",
            LEGACY_SERVICE_NAME,
        ])
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status()
        .is_ok_and(|status| status.success())
}

/// Quotes a word for a POSIX shell when it needs quoting.
#[cfg(target_os = "macos")]
fn shell_word(word: &str) -> String {
    let plain = !word.is_empty()
        && word
            .chars()
            .all(|ch| ch.is_ascii_alphanumeric() || "._:@/-+=".contains(ch));
    if plain {
        word.to_string()
    } else {
        format!("'{}'", word.replace('\'', r"'\''"))
    }
}

/// How to delete each item of `kinds` that an earlier release saved for this
/// alias. Removing a secret leaves such items alone: nothing records which
/// server they belonged to, so they may serve another repository's instance
/// of the same name for anyone still running that release.
#[cfg(target_os = "macos")]
fn legacy_cleanup(scope: &CredentialScope, kinds: &[SecretKind]) -> Vec<String> {
    kinds
        .iter()
        .filter(|kind| legacy_item_exists(scope, **kind))
        .map(|kind| {
            format!(
                "A {} for `{}` saved by an earlier n8nc is still in the Keychain; n8nc no longer reads it. Delete it with: security delete-generic-password -s {LEGACY_SERVICE_NAME} -a {}",
                kind.label(),
                scope.alias,
                shell_word(&kind.legacy_account(&scope.alias))
            )
        })
        .collect()
}

#[cfg(not(target_os = "macos"))]
fn legacy_cleanup(_scope: &CredentialScope, _kinds: &[SecretKind]) -> Vec<String> {
    Vec::new()
}

/// Cleanup instructions for a token an earlier release saved for this alias.
pub fn legacy_token_cleanup(scope: &CredentialScope) -> Vec<String> {
    legacy_cleanup(scope, &[SecretKind::Token])
}

/// Cleanup instructions for browser-session values an earlier release saved
/// for this alias.
pub fn legacy_session_cleanup(scope: &CredentialScope) -> Vec<String> {
    legacy_cleanup(scope, &[SecretKind::SessionCookie, SecretKind::BrowserId])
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
    scope: &CredentialScope,
    kind: SecretKind,
    command: &'static str,
) -> Result<SecretRead, AppError> {
    if let Ok(value) = env::var(kind.env_var_name(&scope.alias)) {
        let value = value.trim().to_string();
        if !value.is_empty() {
            return Ok(SecretRead::Found(ResolvedSecret {
                value,
                source: "env".to_string(),
            }));
        }
    }
    read_stored_secret(scope, kind, command)
}

#[cfg(target_os = "macos")]
fn read_stored_secret(
    scope: &CredentialScope,
    kind: SecretKind,
    command: &'static str,
) -> Result<SecretRead, AppError> {
    Ok(match security_read_secret(scope, kind, command) {
        Ok(Some(value)) => SecretRead::Found(ResolvedSecret {
            value,
            source: "keychain".to_string(),
        }),
        Ok(None) => SecretRead::Missing,
        Err(error) => SecretRead::StoreUnavailable(error),
    })
}

#[cfg(not(target_os = "macos"))]
fn read_stored_secret(
    scope: &CredentialScope,
    kind: SecretKind,
    command: &'static str,
) -> Result<SecretRead, AppError> {
    match entry(scope, kind)?.get_password() {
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
                format!("Failed to read {} for `{}`", kind.label(), scope.alias),
                &err,
                &kind.env_var_name(&scope.alias),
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
fn resolve_required_store_secret(
    scope: &CredentialScope,
    kind: SecretKind,
    command: &'static str,
) -> Result<Option<ResolvedSecret>, AppError> {
    match read_secret(scope, kind, command)? {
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
    scope: &CredentialScope,
    kind: SecretKind,
    command: &'static str,
) -> Result<Option<ResolvedSecret>, AppError> {
    match read_secret(scope, kind, command)? {
        SecretRead::Found(secret) => Ok(Some(secret)),
        SecretRead::Missing => Ok(None),
        SecretRead::StoreUnavailable(_) => Ok(None),
    }
}

/// Names where a secret was found, for status listings, which report an
/// unreadable store per secret instead of failing outright or reporting the
/// secret as missing.
fn secret_source(scope: &CredentialScope, kind: SecretKind) -> String {
    match read_secret(scope, kind, "auth") {
        Ok(SecretRead::Found(secret)) => secret.source,
        Ok(SecretRead::Missing) => "missing".to_string(),
        Ok(SecretRead::StoreUnavailable(_)) | Err(_) => UNAVAILABLE.to_string(),
    }
}

pub fn store_token(scope: &CredentialScope, token: &str) -> Result<(), AppError> {
    store_secret(scope, SecretKind::Token, token)
}

pub fn remove_token(scope: &CredentialScope) -> Result<(), AppError> {
    remove_secret(scope, SecretKind::Token)
}

pub fn resolve_token(
    scope: &CredentialScope,
    command: &'static str,
) -> Result<(String, String), AppError> {
    let alias = &scope.alias;
    resolve_required_store_secret(scope, SecretKind::Token, command)?
        .map(|secret| (secret.value, secret.source))
        .ok_or_else(|| {
            let remedy = format!(
                "Run `n8nc auth add {alias} --token <api_key>` or set {}.",
                env_var_name(alias)
            );
            let suggestion = match legacy_secret_note(scope, SecretKind::Token) {
                Some(note) => format!("{note} {remedy}"),
                None => remedy,
            };
            AppError::auth(command, format!("No token configured for `{alias}`."))
                .with_suggestion(suggestion)
        })
}

/// Stores a browser session. Both values are checked before either is
/// written, so a rejected value leaves the existing session as it was rather
/// than pairing a new cookie with an old browser ID.
pub fn store_session(
    scope: &CredentialScope,
    session_cookie: &str,
    browser_id: &str,
) -> Result<(), AppError> {
    check_storable(scope, SecretKind::SessionCookie, session_cookie)?;
    check_storable(scope, SecretKind::BrowserId, browser_id)?;
    store_validated_secret(scope, SecretKind::SessionCookie, session_cookie)?;
    store_validated_secret(scope, SecretKind::BrowserId, browser_id)
}

pub fn remove_session_cookie(scope: &CredentialScope) -> Result<(), AppError> {
    remove_secret(scope, SecretKind::SessionCookie)
}

pub fn resolve_session_cookie(
    scope: &CredentialScope,
    command: &'static str,
) -> Result<Option<ResolvedSecret>, AppError> {
    resolve_session_secret(scope, SecretKind::SessionCookie, command)
}

pub fn remove_browser_id(scope: &CredentialScope) -> Result<(), AppError> {
    remove_secret(scope, SecretKind::BrowserId)
}

pub fn resolve_browser_id(
    scope: &CredentialScope,
    command: &'static str,
) -> Result<Option<ResolvedSecret>, AppError> {
    resolve_session_secret(scope, SecretKind::BrowserId, command)
}

/// `remedy` for missing browser-session auth, preceded by the reason an
/// entry saved by an earlier release is not used, when there is one. Either
/// half can be the one left behind: the other may come from the environment.
pub fn with_legacy_session_note(scope: &CredentialScope, remedy: String) -> String {
    let note = legacy_secret_note(scope, SecretKind::SessionCookie)
        .or_else(|| legacy_secret_note(scope, SecretKind::BrowserId));
    match note {
        Some(note) => format!("{note} {remedy}"),
        None => remedy,
    }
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
            // An unparseable base URL names no server, so no stored secret
            // can belong to it.
            let sources = CredentialScope::for_instance(alias, instance, "auth").map(|scope| {
                [
                    secret_source(&scope, SecretKind::Token),
                    secret_source(&scope, SecretKind::SessionCookie),
                    secret_source(&scope, SecretKind::BrowserId),
                ]
            });
            let [token_source, session_cookie_source, browser_id_source] =
                sources.unwrap_or_else(|_| std::array::from_fn(|_| UNAVAILABLE.to_string()));
            AuthStatus {
                alias: alias.clone(),
                base_url: instance.base_url.clone(),
                token_source,
                session_ready: is_present(&session_cookie_source) && is_present(&browser_id_source),
                session_cookie_source,
                browser_id_source,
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

    use super::{
        CredentialScope, SecretKind, browser_id_env_var_name, env_var_name,
        session_cookie_env_var_name, validate_secret,
    };

    fn scope(alias: &str, base_url: &str) -> CredentialScope {
        CredentialScope::new(
            alias,
            &crate::api::parse_base_url("test", base_url).unwrap(),
        )
    }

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

    // Two repositories can each name a different server `prod`; a secret
    // stored for one must never be read for the other.
    #[test]
    fn the_same_alias_on_different_servers_uses_different_entries() {
        let kinds = [
            SecretKind::Token,
            SecretKind::SessionCookie,
            SecretKind::BrowserId,
        ];
        for kind in kinds {
            assert_ne!(
                scope("prod", "https://a.example.com").account(kind),
                scope("prod", "https://b.example.com").account(kind),
            );
            assert_ne!(
                scope("prod", "https://n8n.example.com/team-a").account(kind),
                scope("prod", "https://n8n.example.com/team-b").account(kind),
            );
            assert_ne!(
                scope("prod", "https://n8n.example.com").account(kind),
                scope("prod", "http://n8n.example.com").account(kind),
            );
            assert_ne!(
                scope("prod", "https://n8n.example.com").account(kind),
                scope("prod", "https://n8n.example.com:8443").account(kind),
            );
            assert_ne!(
                scope("prod", "https://n8n.example.com").account(kind),
                scope("staging", "https://n8n.example.com").account(kind),
            );
        }
        assert_ne!(
            scope("prod", "https://n8n.example.com").account(SecretKind::Token),
            scope("prod", "https://n8n.example.com").account(SecretKind::SessionCookie),
        );
    }

    // An alias may contain spaces and URL-like text; the account name must
    // still identify exactly one (server, alias) pair.
    #[test]
    fn account_names_cannot_collide_through_the_alias() {
        assert_ne!(
            scope("b.example.com/ prod", "https://a.example.com").account(SecretKind::Token),
            scope("prod", "https://a.example.com/b.example.com/").account(SecretKind::Token),
        );
    }

    #[test]
    fn equivalent_spellings_of_a_base_url_share_one_entry() {
        let canonical = scope("prod", "https://n8n.example.com").account(SecretKind::Token);
        for spelling in [
            "https://n8n.example.com/",
            "https://N8N.Example.com",
            "https://n8n.example.com:443",
        ] {
            assert_eq!(
                scope("prod", spelling).account(SecretKind::Token),
                canonical,
                "{spelling}"
            );
        }
        let team = scope("prod", "https://n8n.example.com/team").account(SecretKind::Token);
        for spelling in [
            "https://n8n.example.com/team/",
            "https://n8n.example.com/team//",
            "https://n8n.example.com/team/#editor",
        ] {
            assert_eq!(
                scope("prod", spelling).account(SecretKind::Token),
                team,
                "{spelling}"
            );
        }
    }

    // Only the path loses its trailing slashes: a query value ending in `/`
    // names a different server than one without it.
    #[test]
    fn a_trailing_slash_in_the_query_distinguishes_servers() {
        assert_ne!(
            scope("prod", "https://n8n.example.com/?tenant=team").account(SecretKind::Token),
            scope("prod", "https://n8n.example.com/?tenant=team/").account(SecretKind::Token),
        );
    }

    // The scope that resolves a secret before a client exists must equal the
    // one built from the client, or `auth add` and the commands that use the
    // token would look in different entries.
    #[test]
    fn scopes_from_the_config_and_from_the_client_agree() {
        let instance = crate::config::InstanceConfig {
            base_url: "https://N8N.example.com/base/".to_string(),
            api_version: "v1".to_string(),
            execute: None,
        };
        let client = crate::api::ApiClient::new("test", &instance, "token".to_string()).unwrap();
        assert_eq!(
            CredentialScope::for_instance("prod", &instance, "test").unwrap(),
            CredentialScope::new("prod", client.base_url()),
        );
    }

    #[test]
    fn secrets_with_line_breaks_are_rejected_before_storage() {
        let scope = scope("prod", "https://n8n.example.com");
        for value in ["abc\ndef", "abc\r", "a\0b", "tab\there"] {
            let err = validate_secret(&scope, SecretKind::Token, value).unwrap_err();
            assert_eq!(err.code, "usage", "{value:?}");
        }
        validate_secret(&scope, SecretKind::Token, "n8n-auth=eyJ.a-b_c \"q\" \\").unwrap();
    }

    // A fragment never reaches the server, so it does not change which
    // server is meant.
    #[test]
    fn fragments_do_not_name_the_server() {
        assert_eq!(
            scope("prod", "https://n8n.example.com/base#section").account(SecretKind::Token),
            scope("prod", "https://n8n.example.com/base").account(SecretKind::Token),
        );
    }

    // A proxy can route on Basic Auth identity, so userinfo tells servers
    // apart; it can also hold a password, so it never appears in the
    // account or the label.
    #[test]
    fn userinfo_distinguishes_servers_without_being_exposed() {
        let alice = scope("prod", "https://alice:hunter2@n8n.example.com/base");
        let bob = scope("prod", "https://bob:hunter2@n8n.example.com/base");
        let anonymous = scope("prod", "https://n8n.example.com/base");
        let account = alice.account(SecretKind::Token);
        assert_ne!(account, bob.account(SecretKind::Token));
        assert_ne!(account, anonymous.account(SecretKind::Token));
        let description = alice.description(SecretKind::Token);
        for exposed in [account.as_str(), description.as_str()] {
            assert!(!exposed.contains("hunter2"), "{exposed}");
            assert!(!exposed.contains("alice"), "{exposed}");
        }
        assert_eq!(description, anonymous.description(SecretKind::Token));
    }

    // A query in the base URL reaches the server, so it tells servers
    // apart, but it can carry a credential: it must not appear in the account,
    // which macOS passes on `security`'s command line, nor in the label.
    #[test]
    fn a_base_url_query_distinguishes_servers_without_being_exposed() {
        let with_key = scope("prod", "https://n8n.example.com/?apikey=QUERYSECRET");
        let account = with_key.account(SecretKind::Token);
        assert_ne!(
            account,
            scope("prod", "https://n8n.example.com/").account(SecretKind::Token)
        );
        assert!(!account.contains("QUERYSECRET"), "{account}");
        let description = with_key.description(SecretKind::Token);
        assert!(!description.contains("QUERYSECRET"), "{description}");
        assert!(
            description.contains("https://n8n.example.com/"),
            "{description}"
        );
    }

    // The Windows Credential Manager compares target names without regard to
    // case, while URL paths are case-sensitive: `/TeamA` and `/teama` can be
    // different instances behind one proxy.
    #[test]
    fn accounts_stay_distinct_when_case_is_ignored() {
        let upper = scope("prod", "https://n8n.example.com/TeamA").account(SecretKind::Token);
        let lower = scope("prod", "https://n8n.example.com/teama").account(SecretKind::Token);
        assert_eq!(upper, upper.to_lowercase());
        assert_ne!(upper.to_lowercase(), lower.to_lowercase());
        assert_ne!(
            scope("Prod", "https://n8n.example.com").account(SecretKind::Token),
            scope("prod", "https://n8n.example.com").account(SecretKind::Token),
        );
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn the_security_command_quotes_every_argument() {
        let scope = scope(r#"my "prod""#, "https://h");
        assert_eq!(
            super::security_store_command(&scope, SecretKind::Token, r#"a"b\c d"#).unwrap(),
            format!(
                "add-generic-password -U -a \"{}\" -s n8nc.server -l \"n8nc token for my \\\"prod\\\" on https://h/\" -w \"a\\\"b\\\\c d\"\n",
                scope.account(SecretKind::Token)
            )
        );
    }

    // `security -i` splits a longer line and runs the rest as a command, so
    // the cap must hold exactly: at the limit the command is built, one byte
    // over it is refused before `security` runs.
    #[cfg(target_os = "macos")]
    #[test]
    fn the_security_command_is_refused_past_its_length_limit() {
        use super::{SECURITY_MAX_COMMAND_BYTES, security_store_command};

        let scope = scope("prod", "https://n8n.example.com");
        let overhead = security_store_command(&scope, SecretKind::Token, "")
            .unwrap()
            .len();
        let fits = "a".repeat(SECURITY_MAX_COMMAND_BYTES - overhead);
        assert_eq!(
            security_store_command(&scope, SecretKind::Token, &fits)
                .unwrap()
                .len(),
            SECURITY_MAX_COMMAND_BYTES
        );
        let too_long = format!("{fits}b");
        let err = security_store_command(&scope, SecretKind::Token, &too_long).unwrap_err();
        assert_eq!(err.code, "usage");
        assert!(!err.message.contains(&too_long), "{}", err.message);
        // Escaping counts: a quote takes two bytes on the command line.
        let quoted = format!("{}\"", &fits[1..]);
        assert!(security_store_command(&scope, SecretKind::Token, &quoted).is_err());
    }

    // A line break in the alias would end the `security -i` command early
    // and store under a different account.
    #[cfg(target_os = "macos")]
    #[test]
    fn aliases_with_control_characters_are_refused_on_macos() {
        let scope = scope("pro\nd", "https://n8n.example.com");
        let err = super::security_store_command(&scope, SecretKind::Token, "token").unwrap_err();
        assert_eq!(err.code, "usage");
    }

    // keyring without a platform feature silently uses its in-memory mock
    // store, which forgets every secret when the process exits.
    #[cfg(target_os = "linux")]
    #[test]
    fn linux_stores_secrets_in_the_secret_service() {
        let item = super::entry(
            &scope("store-selection-test", "https://n8n.example.com"),
            SecretKind::Token,
        )
        .expect("keyring entry");
        assert!(
            item.get_credential()
                .downcast_ref::<keyring::secret_service::SsCredential>()
                .is_some(),
            "secrets must go to the Secret Service, not the in-memory mock"
        );
    }

    // The Credential Manager caps user names at 513 bytes; a long base URL
    // must still give a usable credential, identified by its full account.
    #[cfg(target_os = "windows")]
    #[test]
    fn windows_credentials_fit_long_base_urls() {
        let url = format!("https://n8n.example.com/{}", "p".repeat(600));
        let scope = scope("prod", &url);
        let credential = super::platform_credential(&scope, SecretKind::Token).expect("credential");
        let credential = credential
            .as_any()
            .downcast_ref::<keyring::windows::WinCredential>()
            .expect("Credential Manager credential");
        assert!(credential.username.len() <= 513, "{}", credential.username);
        assert!(
            credential
                .username
                .starts_with("n8nc token for prod on https://n8n.example.com/")
        );
        assert!(
            credential
                .target_name
                .starts_with(&scope.account(SecretKind::Token)),
            "{}",
            credential.target_name
        );
    }

    #[cfg(target_os = "windows")]
    #[test]
    fn windows_stores_secrets_in_the_credential_manager() {
        let item = super::entry(
            &scope("store-selection-test", "https://n8n.example.com"),
            SecretKind::Token,
        )
        .expect("keyring entry");
        assert!(
            item.get_credential()
                .downcast_ref::<keyring::windows::WinCredential>()
                .is_some(),
            "secrets must go to the Credential Manager, not the in-memory mock"
        );
    }

    #[cfg(target_os = "macos")]
    fn unique_alias(prefix: &str) -> String {
        let unique = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .expect("timestamp")
            .as_nanos();
        format!("{prefix}-{unique}")
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn macos_secret_storage_round_trips_across_fresh_lookups() {
        use super::{
            remove_browser_id, remove_session_cookie, remove_token, resolve_browser_id,
            resolve_session_cookie, resolve_token, store_session, store_token,
        };

        let here = scope(
            &unique_alias("session-storage-test"),
            "https://a.example.com",
        );
        let elsewhere = scope(here.alias(), "https://b.example.com");
        // Quotes, backslashes and spaces must survive the `security -i`
        // command line unchanged.
        let token = r#"tok "quoted" \back\slash with space"#;

        store_token(&here, token).expect("store token");
        store_session(&here, "n8n-auth=test-cookie", "browser-test").expect("store session");

        let resolved_token = resolve_token(&here, "auth").expect("resolve token");
        let session_cookie = resolve_session_cookie(&here, "auth")
            .expect("resolve session cookie")
            .expect("session cookie present");
        let browser_id = resolve_browser_id(&here, "auth")
            .expect("resolve browser id")
            .expect("browser id present");
        let other_server_token = resolve_token(&elsewhere, "auth");
        let other_server_cookie = resolve_session_cookie(&elsewhere, "auth");

        remove_token(&here).expect("remove token");
        remove_session_cookie(&here).expect("remove session cookie");
        remove_browser_id(&here).expect("remove browser id");

        assert_eq!(resolved_token, (token.to_string(), "keychain".to_string()));
        assert_eq!(session_cookie.value, "n8n-auth=test-cookie");
        assert_eq!(session_cookie.source, "keychain");
        assert_eq!(browser_id.value, "browser-test");
        assert_eq!(browser_id.source, "keychain");
        assert!(
            other_server_token.is_err(),
            "a token stored for one server must not resolve for another"
        );
        assert!(matches!(other_server_cookie, Ok(None)));
    }

    // An entry saved by an earlier release under the alias alone is never
    // used, and the error says why instead of only "no token configured".
    #[cfg(target_os = "macos")]
    #[test]
    fn macos_explains_an_entry_saved_without_a_server() {
        use std::process::Command;

        let alias = unique_alias("legacy-entry-test");
        let scope = scope(&alias, "https://n8n.example.com");
        let without_legacy = super::resolve_token(&scope, "auth").unwrap_err();

        let added = Command::new("security")
            .args([
                "add-generic-password",
                "-a",
                &alias,
                "-s",
                super::LEGACY_SERVICE_NAME,
                "-w",
                "legacy-test-value",
            ])
            .status()
            .expect("run security");
        assert!(added.success());
        let with_legacy = super::resolve_token(&scope, "auth").unwrap_err();
        let removed = Command::new("security")
            .args([
                "delete-generic-password",
                "-a",
                &alias,
                "-s",
                super::LEGACY_SERVICE_NAME,
            ])
            .output()
            .expect("run security");
        assert!(removed.status.success());

        let note = "saved by an earlier n8nc is not used";
        assert!(!without_legacy.suggestion.unwrap().contains(note));
        let suggestion = with_legacy.suggestion.unwrap();
        assert!(suggestion.contains(note), "{suggestion}");
        assert!(
            suggestion.contains("https://n8n.example.com/"),
            "{suggestion}"
        );
        assert!(
            suggestion.contains(&format!("n8nc auth add {alias}")),
            "{suggestion}"
        );
    }

    // Every command that reports missing browser-session auth goes through
    // this helper, so the note about an earlier release's entry reaches
    // `workflow execute` as well as the `auth session` commands.
    #[cfg(target_os = "macos")]
    #[test]
    fn macos_session_remedies_explain_an_entry_saved_without_a_server() {
        use std::process::Command;

        let alias = unique_alias("legacy-session-test");
        let scope = scope(&alias, "https://n8n.example.com");
        let remedy = || "Run the remedy.".to_string();
        assert_eq!(super::with_legacy_session_note(&scope, remedy()), remedy());

        for kind in [SecretKind::SessionCookie, SecretKind::BrowserId] {
            let account = kind.legacy_account(&alias);
            let added = Command::new("security")
                .args([
                    "add-generic-password",
                    "-a",
                    &account,
                    "-s",
                    super::LEGACY_SERVICE_NAME,
                    "-w",
                    "legacy-test-value",
                ])
                .status()
                .expect("run security");
            assert!(added.success());
            let with_legacy = super::with_legacy_session_note(&scope, remedy());
            let removed = Command::new("security")
                .args([
                    "delete-generic-password",
                    "-a",
                    &account,
                    "-s",
                    super::LEGACY_SERVICE_NAME,
                ])
                .output()
                .expect("run security");
            assert!(removed.status.success());

            assert!(
                with_legacy.contains(&format!(
                    "A {} for `{alias}` saved by an earlier n8nc is not used",
                    kind.label()
                )),
                "{kind:?}: {with_legacy}"
            );
            assert!(with_legacy.ends_with(&remedy()), "{with_legacy}");
        }
    }

    // An item from an earlier release whose alias happens to spell a scoped
    // account name must not be read as that scope's secret: nothing records
    // which server it was saved for.
    #[cfg(target_os = "macos")]
    #[test]
    fn macos_never_reads_an_earlier_item_as_a_scoped_secret() {
        use std::process::Command;

        let scope = scope(
            &unique_alias("legacy-collision-test"),
            "https://n8n.example.com",
        );
        let account = scope.account(SecretKind::Token);
        let security = |args: &[&str]| {
            Command::new("security")
                .args(args)
                .output()
                .expect("run security")
        };
        let added = security(&[
            "add-generic-password",
            "-a",
            &account,
            "-s",
            super::LEGACY_SERVICE_NAME,
            "-w",
            "legacy-test-value",
        ]);
        let resolved = super::resolve_token(&scope, "auth");
        let removed = security(&[
            "delete-generic-password",
            "-a",
            &account,
            "-s",
            super::LEGACY_SERVICE_NAME,
        ]);
        assert!(added.status.success());
        assert!(removed.status.success());
        assert!(resolved.is_err(), "resolved {resolved:?}");
    }

    // A secret too long for `security -i` is refused before anything is
    // written: the stored secret stays intact and no part of the new one
    // appears in the error. At the cap, a secret round-trips whole, which
    // shows the cap sits within what `security` reads.
    #[cfg(target_os = "macos")]
    #[test]
    fn macos_refuses_an_overlong_secret_without_touching_the_stored_one() {
        use super::{
            SECURITY_MAX_COMMAND_BYTES, remove_token, resolve_token, security_store_command,
            store_token,
        };

        let scope = scope(&unique_alias("long-secret-test"), "https://n8n.example.com");
        let overhead = security_store_command(&scope, SecretKind::Token, "")
            .unwrap()
            .len();
        let longest = "L".repeat(SECURITY_MAX_COMMAND_BYTES - overhead);
        let too_long = format!("{}{}", "X".repeat(longest.len()), "tail-marker");

        let stored_longest = store_token(&scope, &longest);
        let read_longest = resolve_token(&scope, "auth");
        store_token(&scope, "kept-token").expect("store token");
        let refused = store_token(&scope, &too_long);
        let after = resolve_token(&scope, "auth");
        remove_token(&scope).expect("remove token");

        stored_longest.expect("a secret at the cap is stored");
        assert_eq!(read_longest.expect("read").0, longest);
        let err = refused.unwrap_err();
        assert_eq!(err.code, "usage");
        assert!(!err.message.contains("tail-marker"), "{}", err.message);
        assert_eq!(after.expect("read").0, "kept-token");
    }

    // A browser ID that cannot be stored must not leave a new cookie paired
    // with the old browser ID.
    #[cfg(target_os = "macos")]
    #[test]
    fn macos_session_is_unchanged_when_one_value_is_rejected() {
        use super::{
            remove_browser_id, remove_session_cookie, resolve_browser_id, resolve_session_cookie,
            store_session,
        };

        let scope = scope(
            &unique_alias("session-atomic-test"),
            "https://n8n.example.com",
        );
        store_session(&scope, "n8n-auth=old", "browser-old").expect("store session");
        let refused = store_session(&scope, "n8n-auth=new", "browser\nnew");
        let cookie = resolve_session_cookie(&scope, "auth");
        let browser_id = resolve_browser_id(&scope, "auth");
        remove_session_cookie(&scope).expect("remove cookie");
        remove_browser_id(&scope).expect("remove browser id");

        assert_eq!(refused.unwrap_err().code, "usage");
        assert_eq!(cookie.unwrap().unwrap().value, "n8n-auth=old");
        assert_eq!(browser_id.unwrap().unwrap().value, "browser-old");
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn shell_words_survive_a_posix_shell() {
        use super::shell_word;

        assert_eq!(shell_word("session-cookie:prod"), "session-cookie:prod");
        assert_eq!(shell_word("my prod"), "'my prod'");
        assert_eq!(shell_word("it's"), r"'it'\''s'");
        assert_eq!(shell_word(""), "''");
        let output = std::process::Command::new("sh")
            .args(["-c", &format!("printf %s {}", shell_word("a 'b' $c `d`"))])
            .output()
            .expect("run sh");
        assert_eq!(String::from_utf8(output.stdout).unwrap(), "a 'b' $c `d`");
    }

    // Removing a secret leaves an item saved by an earlier release in place,
    // and says how to delete it.
    #[cfg(target_os = "macos")]
    #[test]
    fn macos_removal_reports_earlier_items_left_in_place() {
        use std::process::Command;

        let alias = unique_alias("legacy-cleanup test");
        let scope = scope(&alias, "https://n8n.example.com");
        let without = super::legacy_token_cleanup(&scope);
        let added = Command::new("security")
            .args([
                "add-generic-password",
                "-a",
                &alias,
                "-s",
                super::LEGACY_SERVICE_NAME,
                "-w",
                "legacy-test-value",
            ])
            .status()
            .expect("run security");
        let with = super::legacy_token_cleanup(&scope);
        // Run the advertised command, then check the item is gone.
        let instruction = with.first().cloned().unwrap_or_default();
        let command = instruction
            .split_once("Delete it with: ")
            .map(|(_, command)| command.to_string())
            .unwrap_or_default();
        let ran = Command::new("sh")
            .args(["-c", &command])
            .output()
            .expect("run sh");
        let after = super::legacy_token_cleanup(&scope);
        let _ = Command::new("security")
            .args([
                "delete-generic-password",
                "-a",
                &alias,
                "-s",
                super::LEGACY_SERVICE_NAME,
            ])
            .output();

        assert!(added.success());
        assert!(without.is_empty(), "{without:?}");
        assert_eq!(with.len(), 1, "{with:?}");
        assert!(ran.status.success(), "{command}: {ran:?}");
        assert!(after.is_empty(), "{after:?}");
    }
}
