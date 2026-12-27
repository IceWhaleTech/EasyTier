use std::fmt::Debug;

use async_trait::async_trait;
use easytier_core::listener::{
    ExternalListenerFactory, ExternalListenerRequest, transport::AcceptedTransport,
};
use easytier_core::socket::SocketListener;

#[cfg(feature = "faketcp")]
use crate::common::netns::NetNS;
use crate::socket::tcp::RuntimeTcpSocket;

pub(crate) struct RuntimeExternalListenerFactory;

impl ExternalListenerFactory<AcceptedTransport<RuntimeTcpSocket>>
    for RuntimeExternalListenerFactory
{
    #[allow(clippy::match_like_matches_macro)]
    fn supports_scheme(&self, scheme: &str) -> bool {
        match scheme {
            "quic" => cfg!(feature = "quic"),
            "faketcp" => cfg!(feature = "faketcp"),
            "unix" => cfg!(unix),
            _ => false,
        }
    }

    fn create(
        &self,
        request: ExternalListenerRequest,
    ) -> Box<dyn SocketListener<Accepted = AcceptedTransport<RuntimeTcpSocket>>> {
        match request.url.scheme() {
            #[cfg(feature = "quic")]
            "quic" => Box::new(RuntimeQuicSocketListener::new(
                request.url,
                request.socket_context,
            )),
            #[cfg(feature = "faketcp")]
            "faketcp" => Box::new(RuntimeFakeTcpSocketListener::new(
                request.url,
                NetNS::from_socket_context(&request.socket_context),
            )),
            #[cfg(unix)]
            "unix" => Box::new(RuntimeUnixStreamListener::new(request.url)),
            scheme => unreachable!("core requested unsupported external listener: {scheme}"),
        }
    }
}

#[cfg(feature = "quic")]
#[derive(Debug)]
struct RuntimeQuicSocketListener {
    inner: crate::tunnel::quic::QuicServerListener,
}

#[cfg(feature = "quic")]
impl RuntimeQuicSocketListener {
    fn new(url: url::Url, socket_context: easytier_core::socket::SocketContext) -> Self {
        Self {
            inner: crate::tunnel::quic::QuicServerListener::new(url, socket_context),
        }
    }
}

#[cfg(feature = "quic")]
#[async_trait]
impl SocketListener for RuntimeQuicSocketListener {
    type Accepted = AcceptedTransport<RuntimeTcpSocket>;

    async fn listen(&mut self) -> anyhow::Result<()> {
        self.inner.listen().await
    }

    async fn accept(&mut self) -> anyhow::Result<Self::Accepted> {
        let local_url = self.inner.local_url();
        let tunnel = self.inner.accept().await?;
        Ok(AcceptedTransport::Tunnel { tunnel, local_url })
    }

    fn local_url(&self) -> url::Url {
        self.inner.local_url()
    }
}

#[cfg(unix)]
struct RuntimeUnixStreamListener {
    url: url::Url,
    inner: Option<tokio::net::UnixListener>,
}

#[cfg(unix)]
impl RuntimeUnixStreamListener {
    fn new(url: url::Url) -> Self {
        Self { url, inner: None }
    }
}

#[cfg(unix)]
fn unix_stream_remote_url(remote_addr: tokio::net::unix::SocketAddr) -> url::Url {
    crate::socket::tcp::url_from_unix_socket_addr(remote_addr).unwrap_or_else(|| {
        format!("unix://anonymous/{}", uuid::Uuid::new_v4())
            .parse()
            .expect("synthetic Unix stream URL should be valid")
    })
}

#[cfg(unix)]
impl Debug for RuntimeUnixStreamListener {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("RuntimeUnixStreamListener")
            .field("url", &self.url)
            .field("listening", &self.inner.is_some())
            .finish()
    }
}

#[cfg(unix)]
#[async_trait]
impl SocketListener for RuntimeUnixStreamListener {
    type Accepted = AcceptedTransport<RuntimeTcpSocket>;

    async fn listen(&mut self) -> anyhow::Result<()> {
        if self.inner.is_none() {
            self.inner = Some(tokio::net::UnixListener::bind(self.url.path())?);
        }
        Ok(())
    }

    async fn accept(&mut self) -> anyhow::Result<Self::Accepted> {
        let (stream, remote_addr) = self
            .inner
            .as_ref()
            .ok_or_else(|| anyhow::anyhow!("Unix stream listener is not started"))?
            .accept()
            .await?;
        Ok(AcceptedTransport::ByteStream {
            socket: RuntimeTcpSocket::from_unix(stream),
            local_url: self.url.clone(),
            remote_url: Some(unix_stream_remote_url(remote_addr)),
        })
    }

    fn local_url(&self) -> url::Url {
        self.url.clone()
    }
}

#[cfg(unix)]
impl Drop for RuntimeUnixStreamListener {
    fn drop(&mut self) {
        let _ = std::fs::remove_file(self.url.path());
    }
}

#[cfg(feature = "faketcp")]
struct RuntimeFakeTcpSocketListener {
    net_ns: NetNS,
    inner: crate::socket::fake_tcp::FakeTcpSocketListener,
}

#[cfg(feature = "faketcp")]
impl RuntimeFakeTcpSocketListener {
    fn new(url: url::Url, net_ns: NetNS) -> Self {
        Self {
            net_ns,
            inner: crate::socket::fake_tcp::FakeTcpSocketListener::new(url),
        }
    }
}

#[cfg(feature = "faketcp")]
impl Debug for RuntimeFakeTcpSocketListener {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("RuntimeFakeTcpSocketListener")
            .field("url", &SocketListener::local_url(&self.inner))
            .finish()
    }
}

#[cfg(feature = "faketcp")]
#[async_trait]
impl SocketListener for RuntimeFakeTcpSocketListener {
    type Accepted = AcceptedTransport<RuntimeTcpSocket>;

    async fn listen(&mut self) -> anyhow::Result<()> {
        let _guard = self.net_ns.guard();
        SocketListener::listen(&mut self.inner).await?;
        Ok(())
    }

    async fn accept(&mut self) -> anyhow::Result<Self::Accepted> {
        let local_url = SocketListener::local_url(&self.inner);
        let socket = self.inner.accept_socket().await?;
        Ok(AcceptedTransport::Tcp {
            socket: RuntimeTcpSocket::from_fake_tcp(socket),
            local_url,
            upgrade_permit: None,
        })
    }

    fn local_url(&self) -> url::Url {
        SocketListener::local_url(&self.inner)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn external_listener_capabilities_follow_native_build() {
        let factory = RuntimeExternalListenerFactory;

        assert_eq!(factory.supports_scheme("quic"), cfg!(feature = "quic"));
        assert_eq!(
            factory.supports_scheme("faketcp"),
            cfg!(feature = "faketcp")
        );
        assert_eq!(factory.supports_scheme("unix"), cfg!(unix));
        assert!(!factory.supports_scheme("tcp"));
    }

    #[cfg(feature = "quic")]
    #[tokio::test]
    async fn shared_quic_listener_serves_multiple_concurrent_clients() {
        use easytier_core::connectivity::transport::{UdpSessionMode, connect_udp};
        use easytier_core::packet::ZCPacket;
        use futures::{SinkExt, StreamExt};

        let mut listener = RuntimeQuicSocketListener::new(
            "quic://127.0.0.1:0".parse().unwrap(),
            easytier_core::socket::SocketContext::default(),
        );
        SocketListener::listen(&mut listener).await.unwrap();
        let server_url = SocketListener::local_url(&listener);
        let server_addr: std::net::SocketAddr = format!(
            "{}:{}",
            server_url.host_str().unwrap(),
            server_url.port().unwrap()
        )
        .parse()
        .unwrap();

        let accept_task = tokio::spawn(async move {
            let mut handlers = tokio::task::JoinSet::new();
            for _ in 0..3 {
                let AcceptedTransport::Tunnel { tunnel, .. } =
                    SocketListener::accept(&mut listener).await.unwrap()
                else {
                    panic!("shared QUIC listener must return AcceptedTransport::Tunnel");
                };
                handlers.spawn(async move {
                    let (mut rx, mut tx) = tunnel.split();
                    let pkt = rx.next().await.unwrap().unwrap();
                    tx.send(pkt).await.unwrap();
                    tx.flush().await.unwrap();
                    // Keep the QUIC connection alive until the client finishes reading and closes.
                    let _ = rx.next().await;
                });
            }
            while let Some(res) = handlers.join_next().await {
                res.unwrap();
            }
        });

        let runtime = crate::host_runtime::native_host_runtime();
        let mut clients = tokio::task::JoinSet::new();
        for i in 0..3u8 {
            let runtime = runtime.clone();
            let server_url = server_url.clone();
            clients.spawn(async move {
                let session = connect_udp(
                    runtime,
                    server_addr,
                    Vec::new(),
                    easytier_core::socket::udp::UdpBindOptions::direct_connect(),
                    UdpSessionMode::Classified(
                        easytier_core::socket::udp::UdpSessionProtocol::Quic,
                    ),
                )
                .await
                .unwrap();
                let tunnel = crate::tunnel::quic::upgrade_connected(session, server_url)
                    .await
                    .unwrap();
                let (mut rx, mut tx) = tunnel.split();
                let payload = format!("shared-quic-{i}");
                tx.send(ZCPacket::new_with_payload(payload.as_bytes()))
                    .await
                    .unwrap();
                let echoed = rx.next().await.unwrap().unwrap();
                assert_eq!(echoed.payload(), payload.as_bytes());
            });
        }

        tokio::time::timeout(std::time::Duration::from_secs(10), async {
            while let Some(res) = clients.join_next().await {
                res.unwrap();
            }
            accept_task.await.unwrap();
        })
        .await
        .unwrap();
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn unix_adapters_exchange_bytes_and_unlink_listener() {
        use easytier_core::connectivity::composite::ConnectorRuntime;
        use tokio::io::{AsyncReadExt, AsyncWriteExt};

        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("easytier.sock");
        let url: url::Url = format!("unix://{}", path.display()).parse().unwrap();
        let mut listener = RuntimeUnixStreamListener::new(url.clone());
        SocketListener::listen(&mut listener).await.unwrap();

        let runtime = crate::host_runtime::native_host_runtime();
        let (accepted, connected) = tokio::join!(
            SocketListener::accept(&mut listener),
            runtime.connect_byte_stream(&url),
        );
        let AcceptedTransport::ByteStream {
            socket: mut server,
            local_url,
            ..
        } = accepted.unwrap()
        else {
            panic!("Unix listener returned a non-byte-stream transport");
        };
        let (mut client, _, _, _) = connected.unwrap().into_parts();
        assert_eq!(local_url, url);

        client.write_all(b"ping").await.unwrap();
        let mut request = [0; 4];
        server.read_exact(&mut request).await.unwrap();
        assert_eq!(&request, b"ping");

        server.write_all(b"pong").await.unwrap();
        let mut response = [0; 4];
        client.read_exact(&mut response).await.unwrap();
        assert_eq!(&response, b"pong");

        drop(listener);
        assert!(!path.exists());
    }
}
