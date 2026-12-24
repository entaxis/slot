//! The listener's side of TLS.
//!
//! TLS 1.3 alone and no session resumption. A caller shows a certificate
//! that one of the authorities of `client_ca` signed and that carries the
//! DNS name `client_name` as its text; a name with a wildcard stands for no
//! name, and a certificate that has one is refused. A caller without such
//! a certificate sees the handshake fail and reads no line.
//!
//! The file of the service's key is refused unread when others than its
//! owner and its group may read or write it, and when it is no regular
//! file. The file of the authorities is refused when others may write it.

use std::fs::{Metadata, OpenOptions};
use std::io::Read;
use std::os::unix::fs::{OpenOptionsExt, PermissionsExt};
use std::path::Path;
use std::sync::Arc;

use rustls::client::danger::HandshakeSignatureValid;
use rustls::pki_types::pem::PemObject;
use rustls::pki_types::{CertificateDer, PrivateKeyDer, ServerName, UnixTime};
use rustls::server::danger::{ClientCertVerified, ClientCertVerifier};
use rustls::server::{NoServerSessionStorage, WebPkiClientVerifier};
use rustls::{
    CertificateError, DigitallySignedStruct, DistinguishedName, RootCertStore, ServerConfig,
};

use super::Settings;

/// Checks a caller's certificate against the authorities, then for the
/// name it must carry.
#[derive(Debug)]
struct Named {
    signed: Arc<dyn ClientCertVerifier>,
    /// The text of `client_name`.
    name: String,
}

/// Whether `certificate` carries the DNS name `name` as its text, and no
/// name with a wildcard: a wildcard stands for no name here.
fn carries(certificate: &CertificateDer<'_>, name: &str) -> bool {
    let Ok(certificate) = webpki::EndEntityCert::try_from(certificate) else {
        return false;
    };
    let mut named = false;
    for carried in certificate.valid_dns_names() {
        if carried.contains('*') {
            return false;
        }
        named |= carried.eq_ignore_ascii_case(name);
    }
    named
}

impl ClientCertVerifier for Named {
    fn root_hint_subjects(&self) -> &[DistinguishedName] {
        self.signed.root_hint_subjects()
    }

    fn verify_client_cert(
        &self,
        end_entity: &CertificateDer<'_>,
        intermediates: &[CertificateDer<'_>],
        now: UnixTime,
    ) -> Result<ClientCertVerified, rustls::Error> {
        let verified = self
            .signed
            .verify_client_cert(end_entity, intermediates, now)?;
        if !carries(end_entity, &self.name) {
            let name = CertificateError::NotValidForName;
            return Err(rustls::Error::InvalidCertificate(name));
        }
        Ok(verified)
    }

    fn verify_tls12_signature(
        &self,
        message: &[u8],
        cert: &CertificateDer<'_>,
        dss: &DigitallySignedStruct,
    ) -> Result<HandshakeSignatureValid, rustls::Error> {
        self.signed.verify_tls12_signature(message, cert, dss)
    }

    fn verify_tls13_signature(
        &self,
        message: &[u8],
        cert: &CertificateDer<'_>,
        dss: &DigitallySignedStruct,
    ) -> Result<HandshakeSignatureValid, rustls::Error> {
        self.signed.verify_tls13_signature(message, cert, dss)
    }

    fn supported_verify_schemes(&self) -> Vec<rustls::SignatureScheme> {
        self.signed.supported_verify_schemes()
    }
}

/// The certificates of the PEM file `path` that the key `key` of the
/// settings names: at least one.
fn certificates(key: &str, path: &Path) -> Result<Vec<CertificateDer<'static>>, String> {
    let at = format!("{key} {}", path.display());
    let read = CertificateDer::pem_file_iter(path).map_err(|e| format!("{at}: {e}"))?;
    let certificates = read
        .collect::<Result<Vec<_>, _>>()
        .map_err(|e| format!("{at}: {e}"))?;
    if certificates.is_empty() {
        return Err(format!("{at}: no certificate in it"));
    }
    Ok(certificates)
}

/// Whether the file of a key with the metadata `meta` may be read: a
/// regular file that others than its owner and its group can neither read
/// nor write.
fn key_allowed(meta: &Metadata) -> Result<(), String> {
    if !meta.is_file() {
        return Err("it is no regular file".into());
    }
    let mode = meta.permissions().mode() & 0o7777;
    if mode & 0o006 != 0 {
        return Err(format!("others may read or write it (mode {mode:04o})"));
    }
    Ok(())
}

/// The octets of the key file `path`, read when the file may be
/// ([`key_allowed`]). The file is looked at before it is opened and again
/// as the open file, which is the one read.
pub fn read_key(path: &Path) -> Result<Vec<u8>, String> {
    let at = format!("key {}", path.display());
    let refused = |why: String| format!("{at}: {why}; the file is not read");
    let failed = |e: std::io::Error| format!("{at}: {e}");
    let meta = std::fs::metadata(path).map_err(failed)?;
    key_allowed(&meta).map_err(refused)?;
    let mut file = OpenOptions::new()
        .read(true)
        .custom_flags(nix::libc::O_NONBLOCK)
        .open(path)
        .map_err(failed)?;
    let meta = file.metadata().map_err(failed)?;
    key_allowed(&meta).map_err(refused)?;
    let mut octets = Vec::new();
    file.read_to_end(&mut octets).map_err(failed)?;
    Ok(octets)
}

/// The name of a caller in the rows of the orders: the SHA-256 of the
/// certificate it showed, 64 of `0-9a-f`. Every caller carries the DNS
/// name of the settings; by this one the service tells them apart.
pub fn caller(certificate: &CertificateDer<'_>) -> String {
    super::output::sha256(certificate.as_ref())
}

/// The cryptography of the service: rustls with *ring*.
pub fn provider() -> Arc<rustls::crypto::CryptoProvider> {
    #[allow(deprecated)]
    let provider = rustls::crypto::ring::default_provider();
    Arc::new(provider)
}

/// The TLS settings of the listener that `s` names: the service's
/// certificate and key, TLS 1.3 alone, no session resumption, and a
/// certificate asked of every caller.
pub fn server_config(s: &Settings) -> Result<Arc<ServerConfig>, String> {
    let provider = provider();
    // Who may write the file of the authorities names the callers.
    let at = format!("client_ca {}", s.client_ca.display());
    let meta = std::fs::metadata(&s.client_ca).map_err(|e| format!("{at}: {e}"))?;
    super::settings::owners_alone(&meta).map_err(|why| format!("{at}: {why}"))?;
    let mut roots = RootCertStore::empty();
    for authority in certificates("client_ca", &s.client_ca)? {
        roots
            .add(authority)
            .map_err(|e| format!("client_ca {}: {e}", s.client_ca.display()))?;
    }
    let signed = WebPkiClientVerifier::builder_with_provider(Arc::new(roots), provider.clone())
        .build()
        .map_err(|e| format!("client_ca {}: {e}", s.client_ca.display()))?;
    let name = ServerName::try_from(s.client_name.clone())
        .map_err(|e| format!("client_name `{}`: {e}", s.client_name))?;
    if !matches!(name, ServerName::DnsName(_)) {
        return Err(format!("client_name `{}` is no DNS name", s.client_name));
    }
    let named = Named {
        signed,
        name: s.client_name.clone(),
    };
    let chain = certificates("certificate", &s.certificate)?;
    let key = PrivateKeyDer::from_pem_slice(&read_key(&s.key)?)
        .map_err(|e| format!("key {}: {e}", s.key.display()))?;
    let mut config = ServerConfig::builder_with_provider(provider)
        .with_protocol_versions(&[&rustls::version::TLS13])
        .map_err(|e| format!("TLS 1.3: {e}"))?
        .with_client_cert_verifier(Arc::new(named))
        .with_single_cert(chain, key)
        .map_err(|e| format!("certificate {}: {e}", s.certificate.display()))?;
    config.session_storage = Arc::new(NoServerSessionStorage {});
    config.send_tls13_tickets = 0;
    Ok(Arc::new(config))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn key_with_mode(mode: u32) -> (tempfile::TempDir, std::path::PathBuf) {
        let d = tempfile::tempdir().unwrap();
        let path = d.path().join("service.key");
        std::fs::write(&path, "the octets of a key\n").unwrap();
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(mode)).unwrap();
        (d, path)
    }

    #[test]
    fn a_key_file_only_its_owner_and_its_group_can_read_is_read() {
        for mode in [0o600, 0o400, 0o640, 0o660] {
            let (_d, path) = key_with_mode(mode);
            let octets = read_key(&path).unwrap();
            assert_eq!(octets, b"the octets of a key\n", "{mode:o}");
        }
    }

    #[test]
    fn a_key_file_others_may_read_or_write_is_refused_unread() {
        for mode in [0o644, 0o604, 0o602, 0o666] {
            let (_d, path) = key_with_mode(mode);
            let why = read_key(&path).unwrap_err();
            assert!(why.contains("others may read or write it"), "{why}");
            assert!(why.contains("the file is not read"), "{why}");
            assert!(why.contains(&format!("{mode:04o}")), "{why}");
        }
    }

    #[test]
    fn a_key_that_is_no_regular_file_is_refused_unread() {
        let d = tempfile::tempdir().unwrap();
        // A pipe nobody writes to: reading it would not end.
        let pipe = d.path().join("pipe.key");
        let mode = nix::sys::stat::Mode::from_bits_truncate(0o600);
        nix::unistd::mkfifo(&pipe, mode).unwrap();
        let why = read_key(&pipe).unwrap_err();
        assert!(why.contains("it is no regular file"), "{why}");
        assert!(why.contains("the file is not read"), "{why}");
        // A directory, and a link to one.
        let dir = d.path().join("dir.key");
        std::fs::create_dir(&dir).unwrap();
        assert!(read_key(&dir).unwrap_err().contains("no regular file"));
        let link = d.path().join("link.key");
        std::os::unix::fs::symlink(&dir, &link).unwrap();
        assert!(read_key(&link).unwrap_err().contains("no regular file"));
        // No file at all is another matter.
        let absent = read_key(&d.path().join("absent.key")).unwrap_err();
        assert!(!absent.contains("the file is not read"), "{absent}");
    }
}
