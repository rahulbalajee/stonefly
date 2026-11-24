//! The client's own settings, proved end to end against an HTTP/2 origin behind TLS: a
//! redirect from https to http is refused with the hop recorded, and a request the server
//! refused is not sent again behind the fetcher's back.
//!
//! The origin's certificate comes from a throwaway authority made for each test. The fetcher
//! trusts it through `trust_only_test_root`, which exists only under the crate's test feature.

use std::net::{IpAddr, Ipv4Addr, SocketAddr};
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};

use axum::Router;
use axum::http::{Response, StatusCode, header};
use axum::routing::get;
use bytes::Bytes;
use h2::server::SendResponse;
use rcgen::{
    BasicConstraints, CertificateParams, DnType, ExtendedKeyUsagePurpose, IsCa, Issuer, KeyPair,
    KeyUsagePurpose, SanType,
};
use stonefly_domain::probe::FailureKind;
use stonefly_infra_http::{Fetcher, HostResolver};
use tokio::net::TcpListener;
use tokio_rustls::TlsAcceptor;
use tokio_rustls::rustls::ServerConfig;
use tokio_rustls::rustls::crypto::aws_lc_rs;
use tokio_rustls::rustls::pki_types::{CertificateDer, PrivateKeyDer, PrivatePkcs8KeyDer};
use url::Url;

use crate::support::{failure, kind, loopback_policy, no_dns, playlist, serve, short_limits};

type Respond = Arc<dyn Fn(SendResponse<Bytes>) + Send + Sync>;

/// An HTTP/2 origin on 127.0.0.1 behind TLS. `respond` answers every stream it accepts.
struct TlsOrigin {
    address: SocketAddr,
    root: Vec<u8>,
    streams: Arc<AtomicUsize>,
}

impl TlsOrigin {
    async fn start(respond: impl Fn(SendResponse<Bytes>) + Send + Sync + 'static) -> Self {
        let ca_key = KeyPair::generate().unwrap();
        let mut ca = CertificateParams::new(Vec::<String>::new()).unwrap();
        ca.is_ca = IsCa::Ca(BasicConstraints::Unconstrained);
        ca.key_usages = vec![KeyUsagePurpose::KeyCertSign];
        ca.distinguished_name
            .push(DnType::CommonName, "stonefly test root");
        let root = ca.self_signed(&ca_key).unwrap().der().to_vec();
        let issuer = Issuer::new(ca, ca_key);
        let leaf_key = KeyPair::generate().unwrap();
        let mut leaf = CertificateParams::new(Vec::<String>::new()).unwrap();
        leaf.subject_alt_names = vec![SanType::IpAddress(IpAddr::V4(Ipv4Addr::LOCALHOST))];
        leaf.extended_key_usages = vec![ExtendedKeyUsagePurpose::ServerAuth];
        let chain = vec![CertificateDer::from(
            leaf.signed_by(&leaf_key, &issuer).unwrap().der().to_vec(),
        )];
        let key = PrivateKeyDer::Pkcs8(PrivatePkcs8KeyDer::from(leaf_key.serialize_der()));
        let mut config =
            ServerConfig::builder_with_provider(Arc::new(aws_lc_rs::default_provider()))
                .with_safe_default_protocol_versions()
                .unwrap()
                .with_no_client_auth()
                .with_single_cert(chain, key)
                .unwrap();
        config.alpn_protocols = vec![b"h2".to_vec()];
        let acceptor = TlsAcceptor::from(Arc::new(config));
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        let streams = Arc::new(AtomicUsize::new(0));
        let respond: Respond = Arc::new(respond);
        let counted = Arc::clone(&streams);
        tokio::spawn(async move {
            while let Ok((tcp, _)) = listener.accept().await {
                let acceptor = acceptor.clone();
                let respond = Arc::clone(&respond);
                let counted = Arc::clone(&counted);
                tokio::spawn(async move {
                    let Ok(tls) = acceptor.accept(tcp).await else {
                        return;
                    };
                    let Ok(mut connection) = h2::server::handshake(tls).await else {
                        return;
                    };
                    while let Some(Ok((_request, send))) = connection.accept().await {
                        counted.fetch_add(1, Ordering::SeqCst);
                        respond(send);
                    }
                });
            }
        });
        Self {
            address,
            root,
            streams,
        }
    }

    fn url(&self, path: &str) -> Url {
        Url::parse(&format!("https://{}{path}", self.address)).unwrap()
    }

    /// A fetcher that trusts this origin's authority and nothing else.
    fn fetcher(&self) -> Fetcher {
        let resolver: Arc<dyn HostResolver> = no_dns();
        Fetcher::builder(loopback_policy())
            .resolver(resolver)
            .limits(short_limits())
            .trust_only_test_root(self.root.clone())
            .build()
            .unwrap()
    }

    /// Requests the origin received, one HTTP/2 stream each.
    fn streams(&self) -> usize {
        self.streams.load(Ordering::SeqCst)
    }
}

fn answer(status: StatusCode, location: Option<&str>) -> Response<()> {
    let mut response = Response::builder().status(status);
    if let Some(location) = location {
        response = response.header(header::LOCATION, location);
    }
    response.body(()).unwrap()
}

#[tokio::test]
async fn the_tls_origin_answers_only_a_fetcher_that_trusts_its_authority() {
    // The control for the tests below: their refusals are the fetcher's rules, not TLS.
    let origin = TlsOrigin::start(|mut send| {
        let _ = send.send_response(answer(StatusCode::OK, None), true);
    })
    .await;
    let request = playlist(origin.url("/live.m3u8"));
    let trusted = origin.fetcher().fetch(&request).await;
    assert_eq!(
        trusted.outcome.as_deref(),
        Ok(b"".as_slice()),
        "{trusted:?}"
    );
    assert_eq!(trusted.record.status(), Some(200));
    let resolver: Arc<dyn HostResolver> = no_dns();
    let untrusting = Fetcher::builder(loopback_policy())
        .resolver(resolver)
        .limits(short_limits())
        .build()
        .unwrap();
    let refused = untrusting.fetch(&request).await;
    assert_eq!(kind(&refused), FailureKind::Network, "{refused:?}");
    assert_eq!(origin.streams(), 1);
}

#[tokio::test]
async fn a_redirect_from_https_to_http_is_refused_and_recorded() {
    let plain = serve(Router::new().route("/live.m3u8", get(|| async { "#EXTM3U\n" }))).await;
    let target = format!("http://{plain}/live.m3u8");
    let location = target.clone();
    let origin = TlsOrigin::start(move |mut send| {
        let _ = send.send_response(answer(StatusCode::FOUND, Some(&location)), true);
    })
    .await;
    let fetch = origin
        .fetcher()
        .fetch(&playlist(origin.url("/live.m3u8")))
        .await;
    assert_eq!(kind(&fetch), FailureKind::Blocked, "{fetch:?}");
    assert_eq!(
        failure(&fetch).detail,
        format!("redirect to {target} refused: a redirect from https to http is not allowed")
    );
    let hops: Vec<(u16, &str)> = fetch
        .record
        .redirects
        .iter()
        .map(|hop| (hop.status, hop.to.as_str()))
        .collect();
    assert_eq!(hops, [(302, target.as_str())]);
    let response = fetch.record.response.as_ref().unwrap();
    assert_eq!(
        (response.status, response.server_ip),
        (302, Some(origin.address.ip()))
    );
}

#[tokio::test]
async fn a_request_the_server_refused_is_sent_once() {
    // reqwest retries an HTTP/2 stream refused with REFUSED_STREAM up to twice by default.
    let origin = TlsOrigin::start(|mut send| send.send_reset(h2::Reason::REFUSED_STREAM)).await;
    let fetch = origin
        .fetcher()
        .fetch(&playlist(origin.url("/live.m3u8")))
        .await;
    assert_eq!(kind(&fetch), FailureKind::Network, "{fetch:?}");
    assert_eq!(origin.streams(), 1);
}
