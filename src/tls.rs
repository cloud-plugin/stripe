//! Optional TLS on a second private socket, with bounded parallel handshakes.
use std::{io, net::SocketAddr, path::PathBuf, sync::Arc, time::Duration};

use anyhow::{Context, ensure};
use serde::Deserialize;
use tokio::{
    net::{TcpListener, TcpStream},
    task::JoinSet,
    time::timeout,
};
use tokio_rustls::{
    TlsAcceptor,
    rustls::{
        ServerConfig,
        pki_types::{CertificateDer, PrivateKeyDer, pem::PemObject},
    },
    server::TlsStream,
};

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Config {
    listen: SocketAddr,
    certificate_file: PathBuf,
    private_key_file: PathBuf,
}

type Connection = (TlsStream<TcpStream>, SocketAddr);

pub struct Listener {
    tcp: TcpListener,
    acceptor: TlsAcceptor,
    handshakes: JoinSet<Option<Connection>>,
}

impl Listener {
    pub async fn bind(config: Config) -> anyhow::Result<Self> {
        ensure!(
            config.listen.ip().is_loopback(),
            "Stripe TLS requires loopback"
        );
        let chain = CertificateDer::pem_file_iter(config.certificate_file)
            .context("cannot read TLS certificate chain")?
            .collect::<Result<Vec<_>, _>>()
            .context("invalid TLS certificate chain")?;
        let pem = super::read_private_file(&config.private_key_file, 64 * 1024)?;
        let key = PrivateKeyDer::from_pem_slice(&pem)
            .map_err(|_| anyhow::anyhow!("invalid TLS private key"))?;
        #[allow(
            deprecated,
            reason = "This loopback listener uses the adapter's ring-only rustls build. It has no post-quantum support."
        )]
        let provider = tokio_rustls::rustls::crypto::ring::default_provider();
        let mut server = ServerConfig::builder_with_provider(Arc::new(provider))
            .with_safe_default_protocol_versions()?
            .with_no_client_auth()
            .with_single_cert(chain, key)
            .context("invalid TLS certificate or mismatched private key")?;
        server.alpn_protocols = vec![b"h2".to_vec(), b"http/1.1".to_vec()];
        Ok(Self {
            tcp: TcpListener::bind(config.listen).await?,
            acceptor: TlsAcceptor::from(Arc::new(server)),
            handshakes: JoinSet::new(),
        })
    }
}

impl axum::serve::Listener for Listener {
    type Io = TlsStream<TcpStream>;
    type Addr = SocketAddr;

    fn local_addr(&self) -> io::Result<SocketAddr> {
        self.tcp.local_addr()
    }

    async fn accept(&mut self) -> Connection {
        loop {
            tokio::select! {
                result = self.handshakes.join_next(), if !self.handshakes.is_empty() => {
                    if let Some(Ok(Some(connection))) = result {
                        return connection;
                    }
                }
                (stream, peer) = axum::serve::Listener::accept(&mut self.tcp), if self.handshakes.len() < 32 => {
                    let acceptor = self.acceptor.clone();
                    self.handshakes.spawn(async move {
                        let socket = timeout(Duration::from_secs(5),acceptor.accept(stream)).await.ok()?.ok()?;
                        Some((socket,peer))
                    });
                }
            }
        }
    }
}
