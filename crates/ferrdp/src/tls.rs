// SPDX-License-Identifier: LGPL-2.1-only OR LGPL-3.0-only OR LicenseRef-KDE-Accepted-LGPL

use std::fs;
use std::os::unix::fs::PermissionsExt;
use std::path::Path;
use std::time::{SystemTime, UNIX_EPOCH};

use anyhow::{Context, Result, bail};
use ironrdp_server::TlsIdentityCtx;
use rcgen::{CertificateParams, ExtendedKeyUsagePurpose, KeyPair, date_time_ymd};
use tracing::{info, warn};

/// Validity window for auto-generated self-signed TLS certificates (365 days, within modern
/// Windows and Apple 398-day leaf-certificate limits).
const SELF_SIGNED_VALIDITY_DAYS: u64 = 365;

/// Seconds per day.
const SECS_PER_DAY: u64 = 86_400;

/// Loads the TLS certificate and private key for the RDP server, automatically
/// generating (or regenerating when expired) a self-signed certificate pair if
/// `autogenerate` is true.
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

    let identity = load_tls_identity(cert_path, key_path)?;
    let expired = identity
        .certs
        .first()
        .is_some_and(|cert| is_der_cert_expired(cert.as_ref(), SystemTime::now()));
    if expired {
        if autogenerate {
            warn!(
                cert = %cert_path.display(),
                "TLS certificate has expired; regenerating self-signed certificate"
            );
            generate_self_signed_pair(cert_path, key_path)?;
            return load_tls_identity(cert_path, key_path);
        }
        warn!(
            cert = %cert_path.display(),
            "Configured TLS certificate has expired; modern RDP clients may reject connections"
        );
    }

    Ok(identity)
}

/// Loads a `TlsIdentityCtx` from `cert_path` and `key_path` with contextual error reporting.
fn load_tls_identity(cert_path: &Path, key_path: &Path) -> Result<TlsIdentityCtx> {
    TlsIdentityCtx::init_from_paths(cert_path, key_path).with_context(|| {
        format!(
            "loading TLS identity from {} and {}",
            cert_path.display(),
            key_path.display()
        )
    })
}

/// Returns `true` when the PEM certificate at `cert_path` can be read and is expired.
pub fn is_pem_cert_expired(cert_path: &Path) -> bool {
    let Ok(pem_text) = fs::read_to_string(cert_path) else {
        return false;
    };
    let Some(der) = decode_first_pem_cert(&pem_text) else {
        return false;
    };
    is_der_cert_expired(&der, SystemTime::now())
}

/// Generates and writes a new 365-day self-signed TLS certificate and `0600` private key pair.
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
    let mut params =
        CertificateParams::new(subject_alt_names).context("building self-signed TLS params")?;
    let now = SystemTime::now();
    let (start_y, start_m, start_d) =
        unix_secs_to_ymd(system_time_to_unix_secs(now).saturating_sub(SECS_PER_DAY));
    let (end_y, end_m, end_d) = unix_secs_to_ymd(
        system_time_to_unix_secs(now)
            .saturating_add(SELF_SIGNED_VALIDITY_DAYS.saturating_mul(SECS_PER_DAY)),
    );
    params.not_before = date_time_ymd(start_y, start_m, start_d);
    params.not_after = date_time_ymd(end_y, end_m, end_d);
    params.extended_key_usages = vec![ExtendedKeyUsagePurpose::ServerAuth];

    let signing_key = KeyPair::generate().context("generating TLS key pair")?;
    let cert = params
        .self_signed(&signing_key)
        .context("signing self-signed TLS cert")?;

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

/// Converts a `SystemTime` into whole Unix epoch seconds (clamped at 0 for pre-1970 times).
fn system_time_to_unix_secs(t: SystemTime) -> u64 {
    t.duration_since(UNIX_EPOCH).map_or(0, |d| d.as_secs())
}

/// Converts Unix epoch seconds into a UTC `(year, month, day)` triple (Howard Hinnant civil date).
fn unix_secs_to_ymd(secs: u64) -> (i32, u8, u8) {
    let days = i64::try_from(secs / SECS_PER_DAY).unwrap_or(0);
    let z = days.saturating_add(719_468);
    let era = z.div_euclid(146_097);
    let doe = z.rem_euclid(146_097);
    let yoe = doe
        .saturating_sub(doe / 1460)
        .saturating_add(doe / 36_524)
        .saturating_sub(doe / 146_096)
        / 365;
    let y = yoe.saturating_add(era.saturating_mul(400));
    let doy = doe.saturating_sub(
        yoe.saturating_mul(365)
            .saturating_add(yoe / 4)
            .saturating_sub(yoe / 100),
    );
    let mp = doy.saturating_mul(5).saturating_add(2) / 153;
    let d = doy
        .saturating_sub(mp.saturating_mul(153).saturating_add(2) / 5)
        .saturating_add(1);
    let m = if mp < 10 {
        mp.saturating_add(3)
    } else {
        mp.saturating_sub(9)
    };
    let year = y.saturating_add(i64::from(m <= 2));
    (
        i32::try_from(year).unwrap_or(2026),
        u8::try_from(m).unwrap_or(1),
        u8::try_from(d).unwrap_or(1),
    )
}

/// Converts a UTC `(year, month, day, hour, min, sec)` into Unix epoch seconds.
fn civil_to_unix_secs(year: i32, month: u8, day: u8, hour: u8, min: u8, sec: u8) -> Option<u64> {
    if !(1..=12).contains(&month) || !(1..=31).contains(&day) || hour > 23 || min > 59 || sec > 60 {
        return None;
    }
    let y = i64::from(year).saturating_sub(i64::from(month <= 2));
    let era = y.div_euclid(400);
    let yoe = y.rem_euclid(400);
    let m = i64::from(month);
    let shifted_m = if m > 2 {
        m.saturating_sub(3)
    } else {
        m.saturating_add(9)
    };
    let doy = (shifted_m.saturating_mul(153).saturating_add(2) / 5)
        .saturating_add(i64::from(day))
        .saturating_sub(1);
    let doe = yoe
        .saturating_mul(365)
        .saturating_add(yoe / 4)
        .saturating_sub(yoe / 100)
        .saturating_add(doy);
    let days = era
        .saturating_mul(146_097)
        .saturating_add(doe)
        .saturating_sub(719_468);
    let time_of_day = i64::from(hour)
        .saturating_mul(3600)
        .saturating_add(i64::from(min).saturating_mul(60))
        .saturating_add(i64::from(sec));
    let total = days.checked_mul(86_400)?.checked_add(time_of_day)?;
    u64::try_from(total).ok()
}

/// Reads one ASN.1 DER TLV `(tag, value_slice, rest_slice)` from `input`.
fn read_der_tlv(input: &[u8]) -> Option<(u8, &[u8], &[u8])> {
    let &tag = input.first()?;
    let &len_byte = input.get(1)?;
    let (len, hdr_len) = if (len_byte & 0x80) == 0 {
        (usize::from(len_byte), 2usize)
    } else {
        let count = usize::from(len_byte & 0x7f);
        if count == 0 || count > 4 {
            return None;
        }
        let len_bytes = input.get(2..2usize.saturating_add(count))?;
        let mut len = 0usize;
        for &b in len_bytes {
            len = len.checked_shl(8)?.checked_add(usize::from(b))?;
        }
        (len, 2usize.saturating_add(count))
    };
    let end = hdr_len.checked_add(len)?;
    let val = input.get(hdr_len..end)?;
    let rest = input.get(end..)?;
    Some((tag, val, rest))
}

/// Parses an ASN.1 `UTCTime` (`0x17`) or `GeneralizedTime` (`0x18`) value into Unix seconds.
fn parse_asn1_time_unix_secs(tag: u8, bytes: &[u8]) -> Option<u64> {
    let s = std::str::from_utf8(bytes).ok()?;
    let digits = s.strip_suffix('Z')?;
    match tag {
        0x17 if digits.len() == 12 => {
            let yy: i32 = digits.get(0..2)?.parse().ok()?;
            let year = if yy >= 50 {
                1900i32.saturating_add(yy)
            } else {
                2000i32.saturating_add(yy)
            };
            civil_to_unix_secs(
                year,
                digits.get(2..4)?.parse().ok()?,
                digits.get(4..6)?.parse().ok()?,
                digits.get(6..8)?.parse().ok()?,
                digits.get(8..10)?.parse().ok()?,
                digits.get(10..12)?.parse().ok()?,
            )
        }
        0x18 if digits.len() == 14 => civil_to_unix_secs(
            digits.get(0..4)?.parse().ok()?,
            digits.get(4..6)?.parse().ok()?,
            digits.get(6..8)?.parse().ok()?,
            digits.get(8..10)?.parse().ok()?,
            digits.get(10..12)?.parse().ok()?,
            digits.get(12..14)?.parse().ok()?,
        ),
        _ => None,
    }
}

/// Extracts `notAfter` Unix epoch seconds from a DER-encoded X.509 certificate.
fn extract_der_cert_not_after(der: &[u8]) -> Option<u64> {
    let (0x30, cert_body, _) = read_der_tlv(der)? else {
        return None;
    };
    let (0x30, mut tbs, _) = read_der_tlv(cert_body)? else {
        return None;
    };
    // Optional explicit [0] version tag.
    if let Some((0xA0, _, rest)) = read_der_tlv(tbs) {
        tbs = rest;
    }
    // Skip serialNumber, signature AlgorithmIdentifier, issuer Name.
    for _ in 0..3 {
        let (_, _, rest) = read_der_tlv(tbs)?;
        tbs = rest;
    }
    // Validity ::= SEQUENCE { notBefore Time, notAfter Time }
    let (0x30, validity, _) = read_der_tlv(tbs)? else {
        return None;
    };
    let (_, _, after_not_before) = read_der_tlv(validity)?;
    let (not_after_tag, not_after_val, _) = read_der_tlv(after_not_before)?;
    parse_asn1_time_unix_secs(not_after_tag, not_after_val)
}

/// Returns `true` when `der` is an X.509 certificate whose `notAfter` is at or before `now`.
fn is_der_cert_expired(der: &[u8], now: SystemTime) -> bool {
    let Some(not_after) = extract_der_cert_not_after(der) else {
        return false;
    };
    let now_secs = system_time_to_unix_secs(now);
    not_after <= now_secs
}

/// Decodes the first `CERTIFICATE` PEM block from `pem_text` into raw DER bytes.
fn decode_first_pem_cert(pem_text: &str) -> Option<Vec<u8>> {
    let start = pem_text.find("-----BEGIN CERTIFICATE-----")?;
    let body = pem_text.get(start.saturating_add("-----BEGIN CERTIFICATE-----".len())..)?;
    let end = body.find("-----END CERTIFICATE-----")?;
    let b64: Vec<u8> = body
        .get(..end)?
        .bytes()
        .filter(|b| !b.is_ascii_whitespace())
        .collect();
    decode_base64(&b64)
}

/// Minimal standard RFC 4648 base64 decoder for PEM certificate blocks.
fn decode_base64(input: &[u8]) -> Option<Vec<u8>> {
    const fn val(b: u8) -> Option<u8> {
        match b {
            b'A'..=b'Z' => Some(b.saturating_sub(b'A')),
            b'a'..=b'z' => Some(b.saturating_sub(b'a').saturating_add(26)),
            b'0'..=b'9' => Some(b.saturating_sub(b'0').saturating_add(52)),
            b'+' => Some(62),
            b'/' => Some(63),
            _ => None,
        }
    }
    if !input.len().is_multiple_of(4) {
        return None;
    }
    let mut out = Vec::with_capacity((input.len() / 4).saturating_mul(3));
    for chunk in input.as_chunks::<4>().0 {
        let a = val(chunk[0])?;
        let b = val(chunk[1])?;
        out.push((a << 2) | (b >> 4));
        if chunk[2] != b'=' {
            let c = val(chunk[2])?;
            out.push((b << 4) | (c >> 2));
            if chunk[3] != b'=' {
                let d = val(chunk[3])?;
                out.push((c << 6) | d);
            }
        }
    }
    Some(out)
}

#[cfg(test)]
mod tests {
    use std::time::Duration;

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
        assert!(!is_der_cert_expired(
            identity.certs[0].as_ref(),
            SystemTime::now()
        ));
        assert!(!is_pem_cert_expired(&cert));

        // Subsequent load reuses the generated files.
        let reloaded = load_or_generate_tls(&cert, &key, false).unwrap();
        assert_eq!(identity.pub_key, reloaded.pub_key);
    }

    #[test]
    fn regenerates_expired_self_signed_certificate_when_autogenerate_enabled() {
        let dir = tempfile::tempdir().unwrap();
        let cert_path = dir.path().join("expired.crt");
        let key_path = dir.path().join("expired.key");

        let mut params = CertificateParams::new(vec!["localhost".to_string()]).unwrap();
        params.not_before = date_time_ymd(2020, 1, 1);
        params.not_after = date_time_ymd(2020, 1, 2);
        let old_key = KeyPair::generate().unwrap();
        let old_cert = params.self_signed(&old_key).unwrap();
        fs::write(&cert_path, old_cert.pem()).unwrap();
        fs::write(&key_path, old_key.serialize_pem()).unwrap();
        assert!(is_pem_cert_expired(&cert_path));

        let refreshed = load_or_generate_tls(&cert_path, &key_path, true).unwrap();
        assert!(!is_pem_cert_expired(&cert_path));
        assert!(!is_der_cert_expired(
            refreshed.certs[0].as_ref(),
            SystemTime::now()
        ));
        // Should still be valid 180 days from now, and expired 400 days from now (365-day window).
        let in_180_days = SystemTime::now() + Duration::from_secs(180 * SECS_PER_DAY);
        let in_400_days = SystemTime::now() + Duration::from_secs(400 * SECS_PER_DAY);
        assert!(!is_der_cert_expired(
            refreshed.certs[0].as_ref(),
            in_180_days
        ));
        assert!(is_der_cert_expired(
            refreshed.certs[0].as_ref(),
            in_400_days
        ));
    }
}
