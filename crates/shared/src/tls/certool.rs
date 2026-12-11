use anyhow::Result;
use axum_server::tls_rustls::RustlsConfig;
use rustls::version::{TLS12, TLS13};
use std::sync::Arc;

use crate::log;

use rustls::ServerConfig;
use rustls::pki_types::{CertificateDer, PrivateKeyDer, PrivatePkcs8KeyDer};

use pkcs8::EncryptedPrivateKeyInfoOwned;
use pkcs8::der::Decode;
use rustls_pki_types::pem::PemObject;

use super::{CertificateInfo, ciphers};

pub fn rustls_config_from_pem(cert_info: CertificateInfo) -> Result<RustlsConfig> {
    // Infor for error logging
    let err_cert_info = cert_info.clone();

    let cert_chain: Vec<CertificateDer<'static>> =
        CertificateDer::pem_slice_iter(cert_info.certificate.as_bytes())
            .collect::<Result<Vec<_>, _>>()?;

    let key_pem: Vec<u8> = cert_info.key.into();
    // Extract private key, (possibly decrypting it first if password is Some)
    let private_key: PrivateKeyDer<'static> = match cert_info.password {
        Some(ref pass) if !pass.is_empty() => {
            let pem_block = pem::parse(key_pem.as_slice())?;
            let epki = EncryptedPrivateKeyInfoOwned::from_der(pem_block.contents())
                .map_err(|e| anyhow::anyhow!("Failed to parse encrypted private key: {:?}", e))?;
            let doc = epki.decrypt(pass).map_err(|e| {
                // Diagnostics only: never render CertificateInfo here (it embeds the
                // private key and password); log non-secret identifiers instead.
                log::info!(
                    "Failed to decrypt private key: key_len={}, cert_len={}, password_present={}",
                    err_cert_info.key.len(),
                    err_cert_info.certificate.len(),
                    err_cert_info.password.is_some()
                );
                anyhow::anyhow!(
                    "Failed to decrypt private key with provided password: {:?}",
                    e
                )
            })?;
            // doc.as_bytes() is PKCS#8 DER; convert to PrivatePkcs8KeyDer
            PrivateKeyDer::Pkcs8(PrivatePkcs8KeyDer::from(doc.as_bytes().to_vec()))
        }
        _ => parse_unencrypted_key(key_pem.as_slice())?,
    };

    let provider = ciphers::provider(cert_info.ciphers.as_deref());

    let config: ServerConfig = ServerConfig::builder_with_provider(Arc::new(provider))
        .with_protocol_versions(&[&TLS13, &TLS12])?
        .with_no_client_auth()
        .with_single_cert(cert_chain, private_key)?;

    Ok(RustlsConfig::from_config(Arc::new(config)))
}

fn parse_unencrypted_key(key_pem: &[u8]) -> Result<PrivateKeyDer<'static>> {
    // This will parse PKCS#1, PKCS#8 and SEC1 keys.
    PrivateKeyDer::from_pem_slice(key_pem)
        .map_err(|e| anyhow::anyhow!("Failed to parse unencrypted private key: {}. If the key is encrypted, please provide a password.", e))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::testing::test_certs;
    use crate::tls::init_tls;

    #[test]
    fn load_unencrypted_key() {
        init_tls(None);

        let cert_info = test_certs::test_certinfo();

        let cfg = rustls_config_from_pem(cert_info);
        assert!(cfg.is_ok(), "should load unencrypted key");
    }

    #[test]
    fn load_encrypted_key_with_password() {
        init_tls(None);

        let cert_info = test_certs::test_certinfo_with_pass();

        let cfg = rustls_config_from_pem(cert_info);
        assert!(cfg.is_ok(), "should load encrypted key with password");
    }

    #[test]
    fn fail_with_wrong_password() {
        init_tls(None);

        let mut cert_info = test_certs::test_certinfo_with_pass();
        cert_info.password = Some("wrong_password".into());

        let cfg = rustls_config_from_pem(cert_info);
        assert!(cfg.is_err(), "should fail with wrong password");
    }

    #[test]
    fn debug_render_never_leaks_key_or_password() {
        let mut cert_info = test_certs::test_certinfo_with_pass();
        let rendered = format!("{:?}", cert_info);
        assert!(
            !rendered.contains("PRIVATE KEY"),
            "private key material leaked through Debug"
        );
        assert!(
            !rendered.contains("REDACTED: 0 bytes"),
            "key must render as redacted with nonzero length"
        );
        // Change the password to a known unique marker and assert it never renders.
        cert_info.password = Some("sup3r-s3cret-marker-xyz".into());
        let rendered = format!("{:?}", cert_info);
        assert!(
            !rendered.contains("sup3r-s3cret-marker-xyz"),
            "password leaked through Debug"
        );
        assert!(
            rendered.contains("[REDACTED]"),
            "password should render redacted"
        );
    }
}
