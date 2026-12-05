//! Token storage for the Cloudflare plugin.
//!
//! Resolution order: `CLOUDFLARE_API_TOKEN` in the environment, then
//! `$XDG_CONFIG_HOME/railgate/cloudflare-auth.json` (default
//! `~/.config/railgate/cloudflare-auth.json`). The file is created with mode
//! `0600`; it holds the API token in plain text because Cloudflare tokens are
//! long-lived credentials and the host has no keyring abstraction in v1.

use railgate_plugin::types::RpcError;
use serde::{Deserialize, Serialize};
use std::fs;
use std::io::Write;
use std::path::{Path, PathBuf};

pub const TOKEN_ENV: &str = "CLOUDFLARE_API_TOKEN";
const AUTH_FILE_NAME: &str = "cloudflare-auth.json";
const INTERNAL_ERROR: i64 = -32603;

#[derive(Debug, Serialize, Deserialize)]
struct AuthFile {
    api_token: String,
}

/// Where the stored credentials live, if a config directory can be found.
pub fn auth_file_path() -> Option<PathBuf> {
    let base = std::env::var_os("XDG_CONFIG_HOME")
        .filter(|value| !value.is_empty())
        .map(PathBuf::from)
        .or_else(|| {
            std::env::var_os("HOME")
                .filter(|value| !value.is_empty())
                .map(|home| PathBuf::from(home).join(".config"))
        })?;
    Some(base.join("railgate").join(AUTH_FILE_NAME))
}

fn no_auth_error(detail: Option<String>) -> RpcError {
    let mut message = String::from(
        "not authenticated with Cloudflare: run `railgate auth login cloudflare` \
         to store an API token (needs Zone:Read + DNS:Edit), or set CLOUDFLARE_API_TOKEN",
    );
    if let Some(detail) = detail {
        message.push_str(&format!(" ({detail})"));
    }
    RpcError::not_authenticated(message)
}

fn read_stored_token() -> Result<Option<String>, RpcError> {
    let Some(path) = auth_file_path() else {
        return Ok(None);
    };
    match fs::read(&path) {
        Ok(bytes) => {
            let file: AuthFile = serde_json::from_slice(&bytes).map_err(|err| {
                no_auth_error(Some(format!(
                    "stored credentials at {} are invalid: {err}",
                    path.display()
                )))
            })?;
            let token = file.api_token.trim().to_owned();
            if token.is_empty() {
                return Err(no_auth_error(Some(format!(
                    "stored credentials at {} are empty",
                    path.display()
                ))));
            }
            Ok(Some(token))
        }
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(err) => Err(no_auth_error(Some(format!(
            "could not read {}: {err}",
            path.display()
        )))),
    }
}

/// Resolve the API token from the environment or the credentials file.
pub fn resolve_token() -> Result<String, RpcError> {
    if let Some(token) = std::env::var(TOKEN_ENV)
        .ok()
        .map(|value| value.trim().to_owned())
        .filter(|value| !value.is_empty())
    {
        return Ok(token);
    }
    read_stored_token()?.ok_or_else(|| no_auth_error(None))
}

#[cfg(unix)]
fn restrict(path: &Path) -> std::io::Result<()> {
    use std::os::unix::fs::PermissionsExt;
    fs::set_permissions(path, fs::Permissions::from_mode(0o600))
}

#[cfg(not(unix))]
fn restrict(_path: &Path) -> std::io::Result<()> {
    Ok(())
}

#[cfg(unix)]
fn secure_dir(path: &Path) -> std::io::Result<()> {
    use std::os::unix::fs::PermissionsExt;
    fs::set_permissions(path, fs::Permissions::from_mode(0o700))
}

#[cfg(not(unix))]
fn secure_dir(_path: &Path) -> std::io::Result<()> {
    Ok(())
}

/// Persist `token` to the credentials file with mode `0600`.
pub fn save_token(token: &str) -> Result<PathBuf, RpcError> {
    let path = auth_file_path().ok_or_else(|| {
        RpcError::new(
            INTERNAL_ERROR,
            "cannot determine a config directory: set XDG_CONFIG_HOME or HOME",
        )
    })?;
    let dir = path.parent().expect("auth file path has a parent");
    fs::create_dir_all(dir).map_err(|err| {
        RpcError::new(
            INTERNAL_ERROR,
            format!("could not create {}: {err}", dir.display()),
        )
    })?;
    // The directory may pre-exist with looser permissions; tighten it too.
    let _ = secure_dir(dir);

    let tmp = dir.join(format!(".{AUTH_FILE_NAME}.tmp-{}", std::process::id()));
    let contents = serde_json::to_vec_pretty(&AuthFile {
        api_token: token.to_owned(),
    })
    .map_err(|err| {
        RpcError::new(
            INTERNAL_ERROR,
            format!("could not encode credentials: {err}"),
        )
    })?;

    let write = || -> std::io::Result<()> {
        let mut options = fs::OpenOptions::new();
        options.write(true).create(true).truncate(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            options.mode(0o600);
        }
        let mut file = options.open(&tmp)?;
        file.write_all(&contents)?;
        file.write_all(b"\n")?;
        file.sync_all()?;
        drop(file);
        restrict(&tmp)?;
        fs::rename(&tmp, &path)?;
        // rename keeps the tmp file's mode, but be explicit in case the
        // destination pre-existed on a platform where rename preserves it.
        restrict(&path)?;
        Ok(())
    };

    write().map_err(|err| {
        let _ = fs::remove_file(&tmp);
        RpcError::new(
            INTERNAL_ERROR,
            format!(
                "could not save Cloudflare credentials to {}: {err}",
                path.display()
            ),
        )
    })?;
    Ok(path)
}

/// Remove the stored credentials file. Missing is fine.
pub fn delete_token() -> Result<bool, RpcError> {
    let Some(path) = auth_file_path() else {
        return Ok(false);
    };
    match fs::remove_file(&path) {
        Ok(()) => Ok(true),
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => Ok(false),
        Err(err) => Err(RpcError::new(
            INTERNAL_ERROR,
            format!("could not delete {}: {err}", path.display()),
        )),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn missing_auth_message_is_helpful() {
        let error = no_auth_error(None);
        assert_eq!(error.code, railgate_plugin::types::NOT_AUTHENTICATED);
        assert!(error.message.contains("railgate auth login cloudflare"));
        assert!(error.message.contains("Zone:Read"));
    }
}
