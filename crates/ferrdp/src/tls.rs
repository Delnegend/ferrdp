// SPDX-License-Identifier: LGPL-2.1-only OR LGPL-3.0-only OR LicenseRef-KDE-Accepted-LGPL

use std::fs;
use std::os::unix::fs::PermissionsExt;
use std::path::Path;

use anyhow::{Context, Result, bail};
use ironrdp_server::TlsIdentityCtx;
use rcgen::{CertifiedKey, generate_simple_self_signed};
use tracing::info;

/// Loads the TLS certificate and private key for the RDP server, automatically
/// generating a self-signed certificate pair if missing and `autogenerate` is true.
pub fn load_or_generate_tls(
    cert_path: &Path,
    key_path: &Path,
    autogenerate: bool,
) -> Result<TlsIdentityCtx> {
    if !cert_path.exists() || !key_path.exists() {
        if !autogenerate {
            bail!(
                "TLS certificate ({}) or key ({}) does not exist and AutogenerateCertificates is disabled",
                cert_path.display(),
                key_path.display()
            );
        }
        generate_self_signed_pair(cert_path, key_path)?;
    }

    TlsIdentityCtx::init_from_paths(cert_path, key_path).with_context(|| {
        format!(
            "loading TLS identity from {} and {}",
            cert_path.display(),
            key_path.display()
        )
    })
}

/// Generates and writes a new self-signed TLS certificate and `0600` private key pair.
fn generate_self_signed_pair(cert_path: &Path, key_path: &Path) -> Result<()> {
    if let Some(parent) = cert_path.parent()
        && !parent.as_os_str().is_empty()
    {
        fs::create_dir_all(parent)
            .with_context(|| format!("creating certificate directory {}", parent.display()))?;
    }
    if let Some(parent) = key_path.parent()
        && !parent.as_os_str().is_empty()
    {
        fs::create_dir_all(parent)
            .with_context(|| format!("creating key directory {}", parent.display()))?;
    }

    let subject_alt_names = vec!["localhost".to_string(), "ferrdp".to_string()];
    let CertifiedKey { cert, signing_key } = generate_simple_self_signed(subject_alt_names)
        .context("generating self-signed TLS cert")?;

    fs::write(cert_path, cert.pem())
        .with_context(|| format!("writing certificate {}", cert_path.display()))?;
    fs::write(key_path, signing_key.serialize_pem())
        .with_context(|| format!("writing private key {}", key_path.display()))?;
    fs::set_permissions(key_path, fs::Permissions::from_mode(0o600))
        .with_context(|| format!("setting 0600 permissions on {}", key_path.display()))?;

    info!(
        cert = %cert_path.display(),
        key = %key_path.display(),
        "Generated self-signed TLS certificate for ferrdp"
    );
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn generates_and_loads_self_signed_identity() {
        let dir = tempfile::tempdir().unwrap();
        let cert = dir.path().join("server.crt");
        let key = dir.path().join("server.key");

        let identity = load_or_generate_tls(&cert, &key, true).unwrap();
        assert_ne!(identity.certs.len(), 0);
        assert_ne!(identity.pub_key.len(), 0);
        assert!(identity.make_acceptor().is_ok());

        // Subsequent load reuses the generated files.
        let reloaded = load_or_generate_tls(&cert, &key, false).unwrap();
        assert_eq!(identity.pub_key, reloaded.pub_key);
    }
}
