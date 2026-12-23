//! The certificate authorities that TLS and DTLS connections trust.

use std::sync::OnceLock;

use rustls::RootCertStore;
use rustls::pki_types::TrustAnchor;

/// Where the trusted authorities come from.
#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) enum RootStoreMode {
  /// The authorities of this machine, plus the compiled-in list where the
  /// machine's own are not enough: on a machine that has none, such as a
  /// minimal container, and on Windows.
  System,
  /// The compiled-in copy of Mozilla's list.
  Bundled,
  /// The authorities of this machine only.
  Native,
}

impl RootStoreMode {
  /// The mode that `set_root_store()` calls `name`.
  pub(crate) fn from_name(name: &str) -> Result<Self, String> {
    match name {
      "system" => Ok(RootStoreMode::System),
      "bundled" => Ok(RootStoreMode::Bundled),
      "native" => Ok(RootStoreMode::Native),
      other => Err(format!(
        "unknown root store mode '{other}', expected 'system', 'bundled' or 'native'"
      )),
    }
  }

  /// The authorities of this mode.
  pub(crate) fn load(self) -> Result<RootCertStore, String> {
    let mut roots = Vec::new();

    if self != RootStoreMode::Bundled {
      roots.extend_from_slice(machine_roots());
    }

    if roots.is_empty() && self == RootStoreMode::Native {
      return Err("no usable certificates found in the OS-native trust store".to_string());
    }

    if roots.is_empty() || (self == RootStoreMode::System && has_partial_store()) {
      roots.extend_from_slice(webpki_roots::TLS_SERVER_ROOTS);
    }

    Ok(RootCertStore { roots })
  }
}

/// Whether the machine trusts authorities that are not in its store.
/// Windows downloads most of them the first time that one of its own
/// programs meets a certificate from them.
fn has_partial_store() -> bool {
  let is_chosen = |name| std::env::var_os(name).is_some_and(|value| !value.is_empty());

  cfg!(windows) && !is_chosen("SSL_CERT_FILE") && !is_chosen("SSL_CERT_DIR")
}

/// The authorities that this machine trusts. They are read once, since
/// macOS takes many times longer to list them than a handshake does.
fn machine_roots() -> &'static [TrustAnchor<'static>] {
  static ROOTS: OnceLock<Vec<TrustAnchor<'static>>> = OnceLock::new();

  ROOTS.get_or_init(|| {
    let mut store = RootCertStore::empty();

    store.add_parsable_certificates(rustls_native_certs::load_native_certs().certs);
    store.roots
  })
}
