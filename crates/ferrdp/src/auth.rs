// SPDX-License-Identifier: LGPL-2.1-only OR LGPL-3.0-only OR LicenseRef-KDE-Accepted-LGPL

use std::collections::HashMap;
use std::env;
use std::sync::Arc;

use anyhow::Result;
use ironrdp_server::{
    CredentialDecision, CredentialValidationError, CredentialValidator, Credentials,
};
use pam_client2::conv_mock::Conversation;
use pam_client2::{Context as PamContext, Flag as PamFlag};
use tracing::{debug, info, warn};

use crate::config::ResolvedConfig;

/// Stored RDP login credentials resolved from CLI flags or Secret Service.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct UserAccount {
    /// Login username with any `DOMAIN\` prefix stripped.
    pub username: String,
    /// Cleartext password used for Hybrid/NLA or TLS credential matching.
    pub password: String,
}

/// Resolves user accounts from CLI flags (`-u`/`-p`) and/or Secret Service (`ferrdp` or KDE `KRDP` entries).
pub async fn load_user_accounts(config: &ResolvedConfig) -> Result<Vec<UserAccount>> {
    if let Some((username, password)) = &config.cli_credentials {
        return Ok(vec![UserAccount {
            username: strip_domain(username).to_string(),
            password: password.clone(),
        }]);
    }

    let mut accounts = Vec::new();
    if config.configured_users.is_empty() {
        return Ok(accounts);
    }

    match oo7::Keyring::new().await {
        Ok(keyring) => {
            for user in &config.configured_users {
                match lookup_secret_password(&keyring, user).await {
                    Ok(Some(password)) => {
                        accounts.push(UserAccount {
                            username: strip_domain(user).to_string(),
                            password,
                        });
                    }
                    Ok(None) => {
                        warn!(username = %user, "No password found in Secret Service for configured user");
                    }
                    Err(err) => {
                        warn!(username = %user, error = %err, "Failed reading password from Secret Service");
                    }
                }
            }
        }
        Err(err) => {
            warn!(error = %err, "Could not open Secret Service keyring for stored passwords");
        }
    }

    Ok(accounts)
}

/// Queries the XDG Secret Service keyring for a `ferrdp` or KDE `KRDP` password entry.
async fn lookup_secret_password(keyring: &oo7::Keyring, username: &str) -> Result<Option<String>> {
    let queries: &[&[(&str, &str)]] = &[
        // Native ferrdp entries first, then KDE KRdp KWallet/Secret Service entries for compat.
        &[("user", username), ("server", "ferrdp")],
        &[("user", username), ("service", "ferrdp")],
        &[("username", username), ("service", "ferrdp")],
        &[("account", username), ("service", "ferrdp")],
        &[("user", username), ("server", "KRDP")],
        &[("user", username), ("service", "KRDP")],
        &[("username", username), ("service", "KRDP")],
        &[("account", username), ("service", "KRDP")],
    ];

    for query in queries {
        let attrs: HashMap<&str, &str> = query.iter().copied().collect();
        if let Ok(items) = keyring.search_items(&attrs).await
            && let Some(item) = items.first()
            && let Ok(secret) = item.secret().await
            && let Ok(text) = std::str::from_utf8(secret.as_bytes())
        {
            debug!(username = %username, "Loaded password from Secret Service");
            return Ok(Some(text.to_string()));
        }
    }

    Ok(None)
}

/// Strips optional `DOMAIN\` prefix from Windows RDP usernames, matching C++ `KRdp`.
pub fn strip_domain(username: &str) -> &str {
    username.rsplit('\\').next().unwrap_or(username)
}

/// Returns whether PAM login is permitted for `username` given the current daemon login name,
/// matching C++ `KRdp`'s `RdpConnection::onPostConnect` rule (`username == loginName || loginName == "plasmalogin"`).
pub fn is_pam_user_allowed(username: &str, current_login_name: Option<&str>) -> bool {
    let Some(current) = current_login_name else {
        return false;
    };
    !username.is_empty() && (username == current || current == "plasmalogin")
}

/// Returns the current session username from `USER` or `LOGNAME`.
fn detect_current_login_name() -> Option<String> {
    env::var("USER")
        .or_else(|_| env::var("LOGNAME"))
        .ok()
        .filter(|s| !s.is_empty())
}

/// Authenticates a Linux system user through PAM (`login` service) on a blocking worker thread.
async fn authenticate_pam(username: String, password: String) -> bool {
    tokio::task::spawn_blocking(move || {
        let conv = Conversation::with_credentials(&username, &password);
        let mut ctx = match PamContext::new("login", None, conv) {
            Ok(ctx) => ctx,
            Err(err) => {
                warn!(username = %username, error = %err, "PAM context initialization failed");
                return false;
            }
        };

        if let Err(err) = ctx.authenticate(PamFlag::NONE) {
            debug!(username = %username, error = %err, "PAM authentication rejected");
            return false;
        }
        if let Err(err) = ctx.acct_mgmt(PamFlag::NONE) {
            warn!(username = %username, error = %err, "PAM account validation rejected");
            return false;
        }

        info!(username = %username, "PAM authentication succeeded");
        true
    })
    .await
    .unwrap_or(false)
}

/// Validates TLS-mode client credentials using PAM (when `SystemUserEnabled=true`)
/// and/or the configured user account list (from CLI or Secret Service).
pub struct MultiUserValidator {
    /// Configured accounts loaded from CLI flags or Secret Service.
    accounts: Vec<UserAccount>,
    /// Whether Linux system PAM authentication is enabled.
    pam_enabled: bool,
    /// Login name of the user running the `ferrdp` process.
    current_login_name: Option<String>,
}

impl MultiUserValidator {
    /// Creates a shared [`MultiUserValidator`] from resolved accounts and PAM policy.
    pub fn new(accounts: Vec<UserAccount>, pam_enabled: bool) -> Arc<Self> {
        Arc::new(Self {
            accounts,
            pam_enabled,
            current_login_name: detect_current_login_name(),
        })
    }

    /// Returns the primary stored/CLI account formatted for Hybrid/NLA (`CredSSP`).
    pub fn primary_hybrid_credentials(&self) -> Option<Credentials> {
        self.accounts.first().map(|acc| Credentials {
            username: acc.username.clone(),
            password: acc.password.clone(),
            domain: None,
        })
    }
}

#[async_trait::async_trait]
impl CredentialValidator for MultiUserValidator {
    async fn validate(
        &self,
        credentials: &Credentials,
    ) -> std::result::Result<CredentialDecision, CredentialValidationError> {
        let user = strip_domain(&credentials.username);

        if self.pam_enabled
            && is_pam_user_allowed(user, self.current_login_name.as_deref())
            && authenticate_pam(user.to_string(), credentials.password.clone()).await
        {
            return Ok(CredentialDecision::Accept);
        }

        let matched = self.accounts.iter().any(|acc| {
            !acc.password.is_empty()
                && acc.username == user
                && constant_time_eq(acc.password.as_bytes(), credentials.password.as_bytes())
        });

        if matched {
            Ok(CredentialDecision::Accept)
        } else {
            Ok(CredentialDecision::Reject)
        }
    }
}

/// Compares two byte slices in constant time when their lengths match.
fn constant_time_eq(a: &[u8], b: &[u8]) -> bool {
    if a.len() != b.len() {
        return false;
    }
    let mut diff = 0u8;
    for (&x, &y) in a.iter().zip(b.iter()) {
        diff |= x ^ y;
    }
    diff == 0
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn strips_windows_domain_prefix() {
        assert_eq!(strip_domain(r"WORKGROUP\lava"), "lava");
        assert_eq!(strip_domain("lava"), "lava");
    }

    #[test]
    fn pam_user_allowlist_matches_krdp_policy() {
        assert!(is_pam_user_allowed("lava", Some("lava")));
        assert!(!is_pam_user_allowed("root", Some("lava")));
        assert!(is_pam_user_allowed("alice", Some("plasmalogin")));
        assert!(!is_pam_user_allowed("", Some("plasmalogin")));
        assert!(!is_pam_user_allowed("lava", None));
    }

    #[tokio::test]
    async fn validates_matching_and_rejects_wrong_credentials() {
        let validator = MultiUserValidator::new(
            vec![UserAccount {
                username: "lava".to_string(),
                password: "secret".to_string(),
            }],
            false,
        );

        let ok = validator
            .validate(&Credentials {
                username: r"PC\lava".to_string(),
                password: "secret".to_string(),
                domain: None,
            })
            .await
            .unwrap();
        assert_eq!(ok, CredentialDecision::Accept);

        let bad = validator
            .validate(&Credentials {
                username: "lava".to_string(),
                password: "wrong".to_string(),
                domain: None,
            })
            .await
            .unwrap();
        assert_eq!(bad, CredentialDecision::Reject);
    }
}
