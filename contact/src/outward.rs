//! How this program speaks to other servers.

use std::sync::{Arc, OnceLock};

use rustls::{ClientConfig, RootCertStore};

/// Keys are agreed on by X25519MLKEM768 first: what is recorded today cannot be
/// read later with a quantum computer, if the other side can do it too.
fn tls() -> Arc<ClientConfig> {
    static TLS: OnceLock<Arc<ClientConfig>> = OnceLock::new();
    TLS.get_or_init(|| {
        let roots = RootCertStore { roots: webpki_roots::TLS_SERVER_ROOTS.to_vec() };
        let provider = Arc::new(rustls::crypto::aws_lc_rs::default_provider());
        let config = ClientConfig::builder_with_provider(provider).with_safe_default_protocol_versions().expect("the provider has TLS 1.2 and 1.3");
        Arc::new(config.with_root_certificates(roots).with_no_client_auth())
    })
    .clone()
}

pub fn agent() -> ureq::AgentBuilder {
    ureq::AgentBuilder::new().tls_config(tls())
}

#[cfg(test)]
mod tests {
    #[test]
    fn post_quantum_keys_come_first() {
        assert_eq!(super::tls().crypto_provider().kx_groups[0].name(), rustls::NamedGroup::X25519MLKEM768);
    }
}
