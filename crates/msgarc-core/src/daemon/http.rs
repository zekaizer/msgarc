//! The MCP HTTP server: `mcp::http_router` on the `mcp.http.bind` listener, within the limits of
//! `docs/design/security.md#limits`.

use std::future::Future;
use std::sync::Arc;
use std::time::Duration;

use axum::extract::ConnectInfo;
use hyper_util::rt::{TokioIo, TokioTimer};
use hyper_util::service::TowerToHyperService;
use tokio::net::TcpListener;
use tower::ServiceExt;

use super::log::Log;
use crate::mcp::Backend;

/// How long a peer has to send the head of a request, from its connection or from the end of the
/// previous answer.
pub(super) const HEADER_READ_TIMEOUT: Duration = Duration::from_secs(30);
/// The connections served at once.
pub(super) const MAX_CONNECTIONS: usize = 64;

/// Serves `router` until `stop`, then lets the requests in progress finish. A connection over
/// `max_connections` is closed unanswered and reported to `backend` as refused.
pub(super) async fn serve(
    listener: TcpListener,
    router: axum::Router,
    backend: Arc<dyn Backend>,
    log: Arc<Log>,
    header_read_timeout: Duration,
    max_connections: usize,
    stop: impl Future<Output = ()> + Send + 'static,
) {
    let (closing, closed) = tokio::sync::watch::channel(false);
    let mut connections = tokio::task::JoinSet::new();
    let mut stop = std::pin::pin!(stop);
    loop {
        let accepted = tokio::select! {
            accepted = listener.accept() => accepted,
            () = &mut stop => break,
        };
        let (stream, peer) = match accepted {
            Ok(accepted) => accepted,
            Err(error) => {
                super::accept_failed(&error, "an HTTP connection", &log).await;
                continue;
            }
        };
        while connections.try_join_next().is_some() {}
        if connections.len() >= max_connections {
            backend.refused(&format!("over {max_connections} connections"), peer);
            continue;
        }
        let service = router.clone().map_request(
            move |request: axum::http::Request<hyper::body::Incoming>| {
                let mut request = request.map(axum::body::Body::new);
                request.extensions_mut().insert(ConnectInfo(peer));
                request
            },
        );
        let mut closed = closed.clone();
        connections.spawn(async move {
            // The header read timeout takes effect only with a timer.
            let mut builder = hyper::server::conn::http1::Builder::new();
            builder
                .timer(TokioTimer::new())
                .header_read_timeout(header_read_timeout);
            let connection =
                builder.serve_connection(TokioIo::new(stream), TowerToHyperService::new(service));
            let mut connection = std::pin::pin!(connection);
            tokio::select! {
                _ = connection.as_mut() => return,
                _ = closed.wait_for(|closed| *closed) => {}
            }
            connection.as_mut().graceful_shutdown();
            let _ = connection.await;
        });
    }
    drop(listener);
    let _ = closing.send(true);
    while connections.join_next().await.is_some() {}
}

#[cfg(test)]
mod tests {
    use std::net::SocketAddr;
    use std::sync::Mutex;

    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    use tokio::net::TcpStream;

    use super::*;
    use crate::config::Config;
    use crate::mcp::{BoxFuture, Caller};
    use crate::query::Tool;

    const REQUEST: &[u8] = b"GET / HTTP/1.1\r\nHost: localhost\r\n\r\n";
    const LAST_REQUEST: &[u8] = b"GET / HTTP/1.1\r\nHost: localhost\r\nConnection: close\r\n\r\n";

    /// Far above the time a step of these tests takes.
    const MARGIN: Duration = Duration::from_secs(10);

    #[derive(Default)]
    struct Refusals(Mutex<Vec<String>>);

    impl Backend for Refusals {
        fn call(
            &self,
            _caller: Caller,
            _tool: Tool,
            _args: serde_json::Value,
        ) -> BoxFuture<'_, std::result::Result<serde_json::Value, String>> {
            Box::pin(async { Err("no tools here".to_string()) })
        }

        fn refused(&self, reason: &str, _peer: SocketAddr) {
            self.0.lock().unwrap().push(reason.to_string());
        }
    }

    struct Fixture {
        _dir: tempfile::TempDir,
        address: SocketAddr,
        refusals: Arc<Refusals>,
    }

    /// A server whose router answers `GET /` with the peer address of its `ConnectInfo`.
    async fn start(header_read_timeout: Duration, max_connections: usize) -> Fixture {
        let dir = tempfile::tempdir().unwrap();
        let config = Config {
            file: None,
            data_dir: dir.path().join("data"),
            db: dir.path().join("data").join("archive.db"),
            sources: vec![],
            schedules: vec![],
            mcp: Default::default(),
            audit: Default::default(),
            embed: None,
            chunk: Default::default(),
        };
        let log = Arc::new(Log::open(&config).unwrap());
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        let router = axum::Router::new().route(
            "/",
            axum::routing::get(|ConnectInfo(peer): ConnectInfo<SocketAddr>| async move {
                format!("answered {peer}")
            }),
        );
        let refusals = Arc::new(Refusals::default());
        tokio::spawn(serve(
            listener,
            router,
            refusals.clone(),
            log,
            header_read_timeout,
            max_connections,
            std::future::pending(),
        ));
        Fixture {
            _dir: dir,
            address,
            refusals,
        }
    }

    /// What the server sends on `connection` until it closes it, after `request`.
    async fn until_closed(connection: &mut TcpStream, request: &[u8]) -> String {
        // A closed connection may refuse the request, or answer it with a reset.
        let _ = connection.write_all(request).await;
        let mut received = Vec::new();
        let read = tokio::time::timeout(MARGIN, connection.read_to_end(&mut received)).await;
        assert!(
            read.is_ok(),
            "the connection is still open after {MARGIN:?}; received {:?}",
            String::from_utf8_lossy(&received)
        );
        String::from_utf8_lossy(&received).into_owned()
    }

    #[tokio::test]
    async fn a_connection_that_sends_no_head_is_closed_after_the_header_timeout() {
        let fixture = start(Duration::from_millis(100), MAX_CONNECTIONS).await;

        let mut silent = TcpStream::connect(fixture.address).await.unwrap();
        let received = until_closed(&mut silent, b"").await;
        assert!(!received.contains("answered"), "{received}");

        // Between two requests of one connection as well.
        let mut idle = TcpStream::connect(fixture.address).await.unwrap();
        let received = until_closed(&mut idle, REQUEST).await;
        let peer = idle.local_addr().unwrap();
        assert!(
            received.contains(&format!("answered {peer}")),
            "the request is answered before the connection is closed: {received}"
        );
    }

    #[tokio::test]
    async fn a_connection_over_the_limit_is_closed_unanswered_until_one_closes() {
        let fixture = start(HEADER_READ_TIMEOUT, 2).await;

        // The server accepts connections in the order they were made.
        let held = [
            TcpStream::connect(fixture.address).await.unwrap(),
            TcpStream::connect(fixture.address).await.unwrap(),
        ];
        let mut over = TcpStream::connect(fixture.address).await.unwrap();
        let received = until_closed(&mut over, LAST_REQUEST).await;
        assert_eq!(received, "", "a connection over the limit is not served");
        assert_eq!(
            *fixture.refusals.0.lock().unwrap(),
            ["over 2 connections"],
            "the refusal is audited"
        );

        drop(held);
        // The server sees the held connections close in its own time.
        let deadline = tokio::time::Instant::now() + Duration::from_secs(60);
        loop {
            let mut next = TcpStream::connect(fixture.address).await.unwrap();
            let received = until_closed(&mut next, LAST_REQUEST).await;
            if received.contains("answered") {
                break;
            }
            assert!(
                tokio::time::Instant::now() < deadline,
                "no connection is served after the held ones closed"
            );
        }
    }
}
