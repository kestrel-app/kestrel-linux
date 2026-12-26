//! One HTTP path for every vendor.
//!
//! Reolink's client grew its own request handling because it was the only
//! thing here. Vendors differ mostly in *how a request is authenticated*, and
//! that difference is carried in headers or query parameters rather than in
//! the shape of the call:
//!
//!   * Reolink puts its token in the query string
//!   * ZoneMinder puts its token in a URL parameter
//!   * QNAP puts a session id in a URL parameter
//!   * UniFi needs a cookie *and* a CSRF header
//!   * Frigate has no authentication at all by default
//!
//! So the shared layer takes headers, and each vendor decides what to put in
//! them. Nothing here knows what a camera is.

use std::sync::{Arc, OnceLock};
use std::time::Duration;

use super::error::{Error, Result};

/// A response, kept deliberately small: status, body, and the headers a vendor
/// needs to read back (UniFi's session cookie, for one).
pub struct Response {
    pub status: u16,
    pub body: String,
    pub headers: Vec<(String, String)>,
}

impl Response {
    pub fn ok(&self) -> bool {
        (200..300).contains(&self.status)
    }

    /// Case-insensitive header lookup, because servers disagree on casing.
    pub fn header(&self, name: &str) -> Option<&str> {
        self.headers
            .iter()
            .find(|(key, _)| key.eq_ignore_ascii_case(name))
            .map(|(_, value)| value.as_str())
    }

    pub fn json(&self) -> Result<serde_json::Value> {
        serde_json::from_str(&self.body)
            .map_err(|err| Error::Protocol(format!("malformed response: {err}")))
    }
}

/// Build an agent with the timeouts a camera system needs.
///
/// Connect and read budgets are separate for the same reason the Reolink
/// client separates them: an unreachable host should fail fast, while a
/// reachable-but-busy one legitimately needs a long window.
///
/// `allow_self_signed` relaxes certificate checking, and is off unless the
/// device has been configured for it. See [`accept_any_certificate`], and
/// [`verified_tls`] for what is trusted otherwise.
pub fn agent(read_timeout: u64, allow_self_signed: bool) -> ureq::Agent {
    let builder = ureq::AgentBuilder::new()
        .timeout_connect(Duration::from_secs(8))
        .timeout_read(Duration::from_secs(read_timeout));

    if allow_self_signed {
        builder.tls_config(accept_any_certificate()).build()
    } else {
        builder.tls_config(verified_tls()).build()
    }
}

/// An agent for a caller that makes many small requests to one host, and wants
/// to keep the connections rather than pay for them again.
///
/// The default keeps a single idle connection per host, which is right for a
/// camera polled once a second and wrong for the tile pool: six threads
/// fetching hundreds of 256-pixel squares from one service would hand five of
/// every six connections back and open a fresh TCP and TLS session for the next
/// tile. Against a public map service that handshake costs more than the tile
/// does, and it is most of the time a map takes to appear.
pub fn pooled_agent(read_timeout: u64, idle_per_host: usize) -> ureq::Agent {
    ureq::AgentBuilder::new()
        .timeout_connect(Duration::from_secs(8))
        .timeout_read(Duration::from_secs(read_timeout))
        .max_idle_connections_per_host(idle_per_host)
        .tls_config(verified_tls())
        .build()
}

/// The TLS configuration for every connection that checks who it is talking to.
///
/// Trusts the Mozilla roots compiled into the binary *and* whatever the
/// operating system trusts, so a private CA or a TLS-inspecting proxy that the
/// machine already knows about works here too. The bundled roots are never
/// conditional on the system's: a machine with no CA store at all, or a broken
/// one, still gets verified HTTPS.
///
/// Built once. Agents are made often, and reading the store means parsing a few
/// hundred kilobytes of PEM each time - so a CA installed while Kestrel is
/// running is picked up by the next start, not before.
pub(crate) fn verified_tls() -> Arc<rustls::ClientConfig> {
    static CONFIG: OnceLock<Arc<rustls::ClientConfig>> = OnceLock::new();
    CONFIG
        .get_or_init(|| {
            // Certificates and errors come back side by side: one unreadable
            // file does not cost the ones that were read.
            let native = rustls_native_certs::load_native_certs();
            for err in &native.errors {
                log::warn!("reading the system's CA certificates: {err}");
            }
            verifying_config(root_store(native.certs))
        })
        .clone()
}

/// The bundled roots, plus every certificate in `native` that can be parsed.
///
/// Those that cannot are counted and left out. System stores do carry the odd
/// ancient or malformed entry, and one of those is no reason to refuse the rest.
fn root_store(native: Vec<rustls::pki_types::CertificateDer<'static>>) -> rustls::RootCertStore {
    let mut roots = rustls::RootCertStore {
        roots: webpki_roots::TLS_SERVER_ROOTS.to_vec(),
    };
    let (added, skipped) = roots.add_parsable_certificates(native);
    log::debug!("trusting {added} system CA certificates as well as the bundled ones");
    if skipped > 0 {
        log::warn!("skipped {skipped} system CA certificates that could not be parsed");
    }
    roots
}

/// A configuration that checks certificate, hostname and expiry against `roots`.
fn verifying_config(roots: rustls::RootCertStore) -> Arc<rustls::ClientConfig> {
    let config =
        rustls::ClientConfig::builder_with_provider(rustls::crypto::ring::default_provider().into())
            .with_safe_default_protocol_versions()
            .expect("ring supports the default protocol versions")
            .with_root_certificates(roots)
            .with_no_client_auth();
    Arc::new(config)
}

/// A TLS configuration that does not verify the server's certificate.
///
/// Cameras and NVRs ship self-signed certificates generated at the factory, so
/// the default check — validate against the public CA roots — can never pass.
/// Measured against an RLN36: it presents an X.509 **v1** certificate whose
/// subject is `CN=CERTIFICATE`, which rustls rejects outright with
/// `UnsupportedCertVersion` rather than merely distrusting. Adding it as a root
/// would not help; nothing about it is well-formed enough to verify, and it
/// carries no name matching the address it is reached at.
///
/// So verification is skipped entirely for devices the user has said to trust.
/// That is worth being clear-eyed about: it gives encryption without
/// authentication, so it does not defend against someone able to intercept
/// traffic on the local network. It is strictly better than the alternative it
/// replaces, which is plaintext HTTP carrying the password — but it is not the
/// same as verified TLS, which is why it is off by default and per device
/// rather than a global switch.
pub(crate) fn accept_any_certificate() -> std::sync::Arc<rustls::ClientConfig> {
    #[derive(Debug)]
    struct AcceptAny(rustls::crypto::CryptoProvider);

    impl rustls::client::danger::ServerCertVerifier for AcceptAny {
        fn verify_server_cert(
            &self,
            _end_entity: &rustls::pki_types::CertificateDer<'_>,
            _intermediates: &[rustls::pki_types::CertificateDer<'_>],
            _server_name: &rustls::pki_types::ServerName<'_>,
            _ocsp_response: &[u8],
            _now: rustls::pki_types::UnixTime,
        ) -> std::result::Result<rustls::client::danger::ServerCertVerified, rustls::Error>
        {
            Ok(rustls::client::danger::ServerCertVerified::assertion())
        }

        // The handshake signature cannot be checked either, and this is the
        // reason why: verifying it means extracting the public key, which means
        // parsing the certificate, which is precisely what fails. An RLN36's
        // certificate is X.509 v1 and rustls will not parse a certificate older
        // than v3 by any route. Delegating to `rustls::crypto::verify_tls12_
        // signature` here reproduces the original `UnsupportedCertVersion`
        // failure exactly — measured, not assumed.
        //
        // So a trusted device gets an encrypted connection with no
        // authentication at all: an interceptor could present any certificate
        // and any signature. That is the honest cost of reaching hardware that
        // ships a certificate no modern TLS stack will look at, and it is why
        // this is opt-in per device.
        fn verify_tls12_signature(
            &self,
            _message: &[u8],
            _cert: &rustls::pki_types::CertificateDer<'_>,
            _dss: &rustls::DigitallySignedStruct,
        ) -> std::result::Result<rustls::client::danger::HandshakeSignatureValid, rustls::Error>
        {
            Ok(rustls::client::danger::HandshakeSignatureValid::assertion())
        }

        fn verify_tls13_signature(
            &self,
            _message: &[u8],
            _cert: &rustls::pki_types::CertificateDer<'_>,
            _dss: &rustls::DigitallySignedStruct,
        ) -> std::result::Result<rustls::client::danger::HandshakeSignatureValid, rustls::Error>
        {
            Ok(rustls::client::danger::HandshakeSignatureValid::assertion())
        }

        fn supported_verify_schemes(&self) -> Vec<rustls::SignatureScheme> {
            self.0.signature_verification_algorithms.supported_schemes()
        }
    }

    let provider = rustls::crypto::ring::default_provider();
    let config = rustls::ClientConfig::builder_with_provider(provider.clone().into())
        .with_safe_default_protocol_versions()
        .expect("ring supports the default protocol versions")
        .dangerous()
        .with_custom_certificate_verifier(std::sync::Arc::new(AcceptAny(provider)))
        .with_no_client_auth();
    std::sync::Arc::new(config)
}

/// The scheme and authority a vendor's paths hang off.
pub fn base_url(host: &str, port: u16, https: bool) -> String {
    let scheme = if https { "https" } else { "http" };
    format!("{scheme}://{host}:{port}")
}

/// Perform a request.
///
/// `body` is sent as-is when present; the caller sets Content-Type through
/// `headers` because vendors disagree (JSON for UniFi, form encoding for
/// ZoneMinder).
pub fn request(
    agent: &ureq::Agent,
    method: &str,
    url: &str,
    body: Option<&str>,
    headers: &[(String, String)],
) -> Result<Response> {
    let mut req = agent.request(method, url);
    for (name, value) in headers {
        req = req.set(name, value);
    }

    let outcome = match body {
        Some(payload) => req.send_string(payload),
        None => req.call(),
    };

    // A 4xx or 5xx is a response, not a transport failure: vendors put useful
    // detail in the body, and some use status codes as protocol (UniFi answers
    // 499 when an account needs two-factor). Only a genuine transport error is
    // raised here.
    let response = match outcome {
        Ok(response) => response,
        Err(ureq::Error::Status(_, response)) => response,
        Err(err) => return Err(Error::connection(err.to_string())),
    };

    let status = response.status();
    let headers = response
        .headers_names()
        .into_iter()
        .filter_map(|name| {
            response
                .header(&name)
                .map(|value| (name.clone(), value.to_string()))
        })
        .collect();
    let body = response.into_string().unwrap_or_default();

    Ok(Response {
        status,
        body,
        headers,
    })
}

/// Perform a request whose reply is not text.
///
/// [`request`] reads the body through `into_string`, which is right for every
/// vendor's JSON and destroys a PNG: invalid UTF-8 comes back as replacement
/// characters, so the bytes that reach the caller are not the bytes the server
/// sent. The radar layers are images, so they come through here instead.
///
/// Capped rather than read unbounded — this points at hosts outside the local
/// network, and a map service having a bad day should not be able to hand the
/// process an arbitrarily large allocation. A radar sweep is tens of kilobytes;
/// a basemap at full window size is a few hundred.
pub fn request_bytes(
    agent: &ureq::Agent,
    url: &str,
    headers: &[(String, String)],
    limit: usize,
) -> Result<(u16, Vec<u8>)> {
    let mut req = agent.get(url);
    for (name, value) in headers {
        req = req.set(name, value);
    }

    let response = match req.call() {
        Ok(response) => response,
        Err(ureq::Error::Status(_, response)) => response,
        Err(err) => return Err(Error::connection(err.to_string())),
    };

    let status = response.status();
    let mut body = Vec::new();
    std::io::Read::read_to_end(
        &mut std::io::Read::take(response.into_reader(), limit as u64),
        &mut body,
    )
    .map_err(|err| Error::connection(err.to_string()))?;

    Ok((status, body))
}

/// Percent-encode a path or query component.
///
/// Camera identifiers are not always tidy: Frigate names them, QNAP and UniFi
/// use GUIDs, and a name can contain a space.
pub fn encode(value: &str) -> String {
    percent_encoding::utf8_percent_encode(value, percent_encoding::NON_ALPHANUMERIC).to_string()
}

/// Turn a failed response into something worth showing a person.
pub fn describe(response: &Response, what: &str) -> Error {
    match response.status {
        401 | 403 => Error::auth(format!("{what}: not authorised — check the username and password")),
        404 => Error::Protocol(format!(
            "{what}: not found — check the address, and that this is the service you think it is"
        )),
        status => Error::Protocol(format!("{what}: HTTP {status}")),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::api::test_ca::TestCa;

    #[test]
    fn header_lookup_ignores_case() {
        let response = Response {
            status: 200,
            body: String::new(),
            headers: vec![("Set-Cookie".into(), "TOKEN=abc".into())],
        };
        assert_eq!(response.header("set-cookie"), Some("TOKEN=abc"));
        assert_eq!(response.header("SET-COOKIE"), Some("TOKEN=abc"));
        assert_eq!(response.header("nothing"), None);
    }

    #[test]
    fn status_ranges() {
        let make = |status| Response {
            status,
            body: String::new(),
            headers: Vec::new(),
        };
        assert!(make(200).ok());
        assert!(make(204).ok());
        assert!(!make(401).ok());
        assert!(!make(500).ok());
    }

    /// The whole point of the setting, against a device that actually presents
    /// a self-signed certificate. Ignored by default; run with the address:
    ///   KESTREL_TEST_HTTPS=192.0.2.242 cargo test -- --ignored self_signed
    #[test]
    #[ignore]
    fn self_signed_certificates_need_permission() {
        let Ok(host) = std::env::var("KESTREL_TEST_HTTPS") else {
            eprintln!("KESTREL_TEST_HTTPS not set");
            return;
        };
        let url = format!("https://{host}/");

        // Off: the default check cannot pass, and must not.
        let strict = request(&agent(8, false), "GET", &url, None, &[]);
        match &strict {
            Ok(response) => println!("  strict:  ACCEPTED HTTP {}", response.status),
            Err(err) => println!("  strict:  REJECTED {err}"),
        }
        assert!(strict.is_err(), "an unverifiable certificate must be refused");

        // On: the device is reachable.
        let relaxed = request(&agent(8, true), "GET", &url, None, &[]);
        match &relaxed {
            Ok(response) => println!("  trusted: ACCEPTED HTTP {}", response.status),
            Err(err) => println!("  trusted: REJECTED {err}"),
        }
        assert!(
            relaxed.is_ok(),
            "with permission given, the device should answer"
        );
    }

    /// Every bundled root is in `store`, whatever else is.
    fn has_the_bundled_roots(store: &rustls::RootCertStore) -> bool {
        !webpki_roots::TLS_SERVER_ROOTS.is_empty()
            && webpki_roots::TLS_SERVER_ROOTS.iter().all(|root| store.roots.contains(root))
    }

    #[test]
    fn no_system_store_leaves_the_bundled_roots() {
        let store = root_store(Vec::new());
        assert_eq!(store.len(), webpki_roots::TLS_SERVER_ROOTS.len());
        assert!(has_the_bundled_roots(&store));
    }

    #[test]
    fn a_system_ca_joins_the_bundled_roots() {
        let store = root_store(vec![TestCa::new().certificate()]);
        assert_eq!(store.len(), webpki_roots::TLS_SERVER_ROOTS.len() + 1);
        assert!(has_the_bundled_roots(&store));
    }

    #[test]
    fn a_garbage_certificate_is_skipped_and_costs_nothing_else() {
        let garbage = |bytes: &[u8]| rustls::pki_types::CertificateDer::from(bytes.to_vec());
        let mut truncated = TestCa::new().certificate().to_vec();
        truncated.truncate(40);

        let store = root_store(vec![
            garbage(b"not a certificate"),
            garbage(b""),
            garbage(&truncated),
            TestCa::new().certificate(),
        ]);
        assert_eq!(store.len(), webpki_roots::TLS_SERVER_ROOTS.len() + 1);
        assert!(has_the_bundled_roots(&store));
    }

    #[test]
    fn the_verified_configuration_is_built_once() {
        assert!(Arc::ptr_eq(&verified_tls(), &verified_tls()));
    }

    /// Serve one TLS connection as `name`, and ask for `https://{asked}/` with
    /// `trusted` standing in for the system's store. Names resolve to the local
    /// listener, so nothing here touches DNS or the network.
    fn ask_local_server(
        ca: &TestCa,
        name: &str,
        asked: &str,
        trusted: Vec<rustls::pki_types::CertificateDer<'static>>,
    ) -> Result<Response> {
        use std::io::{Read, Write};

        let (certificate, key) = ca.issue(name);
        let config = rustls::ServerConfig::builder_with_provider(
            rustls::crypto::ring::default_provider().into(),
        )
        .with_safe_default_protocol_versions()
        .unwrap()
        .with_no_client_auth()
        .with_single_cert(vec![certificate], key)
        .unwrap();

        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let address = listener.local_addr().unwrap();
        let server = std::thread::spawn(move || {
            let (socket, _) = listener.accept().unwrap();
            socket.set_read_timeout(Some(Duration::from_secs(5))).unwrap();
            let session = rustls::ServerConnection::new(Arc::new(config)).unwrap();
            let mut stream = rustls::StreamOwned::new(session, socket);
            // A client that refuses the certificate hangs up here, which is
            // the outcome half of these tests want.
            if matches!(stream.read(&mut [0; 4096]), Ok(n) if n > 0) {
                let _ = stream.write_all(
                    b"HTTP/1.1 200 OK\r\nContent-Length: 2\r\nConnection: close\r\n\r\nok",
                );
                stream.conn.send_close_notify();
                let _ = stream.flush();
            }
        });

        let agent = ureq::AgentBuilder::new()
            .timeout_connect(Duration::from_secs(5))
            .timeout_read(Duration::from_secs(5))
            .resolver(move |_: &str| Ok(vec![address]))
            .tls_config(verifying_config(root_store(trusted)))
            .build();
        let outcome = request(&agent, "GET", &format!("https://{asked}/"), None, &[]);
        server.join().unwrap();
        outcome
    }

    #[test]
    fn a_server_signed_by_a_system_ca_is_accepted() {
        let ca = TestCa::new();
        let response =
            ask_local_server(&ca, "nvr.example", "nvr.example", vec![ca.certificate()]).unwrap();
        assert_eq!((response.status, response.body.as_str()), (200, "ok"));
    }

    #[test]
    fn a_server_signed_by_an_unknown_ca_is_refused() {
        let ca = TestCa::new();
        // Nothing trusted, and then the wrong thing trusted: another CA with
        // the same name and a different key.
        for (trusted, reason) in [
            (Vec::new(), "UnknownIssuer"),
            (vec![TestCa::new().certificate()], "BadSignature"),
        ] {
            let err = ask_local_server(&ca, "nvr.example", "nvr.example", trusted)
                .err()
                .expect("an unknown CA must be refused")
                .to_string();
            assert!(err.contains(reason), "refused for another reason: {err}");
        }
    }

    #[test]
    fn a_trusted_ca_does_not_excuse_the_wrong_hostname() {
        let ca = TestCa::new();
        let err = ask_local_server(&ca, "nvr.example", "other.example", vec![ca.certificate()])
            .err()
            .expect("a certificate for another name must be refused")
            .to_string();
        assert!(
            err.contains("not valid for name"),
            "refused for another reason: {err}"
        );
    }

    /// The real loading path, which the tests above stay away from because it
    /// depends on the machine. Point `SSL_CERT_FILE` at a CA to stand in for the
    /// system's store, and say whether the server should then be trusted:
    ///   SSL_CERT_FILE=ca.pem KESTREL_TEST_TLS=localhost:8443 \
    ///   KESTREL_TEST_TLS_EXPECT=accept cargo test -- --ignored system_store
    #[test]
    #[ignore]
    fn system_store_decides_who_is_trusted() {
        let Ok(address) = std::env::var("KESTREL_TEST_TLS") else {
            eprintln!("KESTREL_TEST_TLS not set");
            return;
        };
        let accept = match std::env::var("KESTREL_TEST_TLS_EXPECT").as_deref() {
            Ok("accept") => true,
            Ok("refuse") => false,
            other => panic!("KESTREL_TEST_TLS_EXPECT must be accept or refuse, not {other:?}"),
        };
        let _ = env_logger::builder().is_test(false).try_init();

        let url = format!("https://{address}/");
        let (host, port) = address.rsplit_once(':').expect("host:port");
        let mut reolink = crate::api::client::ReolinkClient::with_options(
            host, "nobody", "", port.parse().unwrap(), true, 554, 8, 8, false,
        );
        let outcomes = [
            ("agent", request(&agent(8, false), "GET", &url, None, &[]).err()),
            ("pooled_agent", request(&pooled_agent(8, 2), "GET", &url, None, &[]).err()),
            // Not a Reolink, so this fails either way; what matters is whether
            // it is the certificate that it fails on.
            ("ReolinkClient", reolink.connect().err()),
        ];
        for (path, err) in outcomes {
            let err = err.map(|err| err.to_string()).unwrap_or_default();
            println!("  {path}: {}", if err.is_empty() { "ok" } else { &err });
            if accept {
                assert!(
                    !err.contains("certificate") && (path == "ReolinkClient" || err.is_empty()),
                    "{path} should have been accepted: {err}"
                );
            } else {
                assert!(err.contains("UnknownIssuer"), "{path} should have been refused: {err}");
            }
        }
    }

    #[test]
    fn identifiers_survive_encoding() {
        // Frigate names cameras; a name with a space must not break the URL.
        assert_eq!(encode("front door"), "front%20door");
        assert_eq!(encode("a1b2-c3"), "a1b2%2Dc3");
    }
}
