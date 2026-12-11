use std::{path::PathBuf, sync::Arc, time::Duration};

use bytes::{Buf, Bytes};
use http::Request;
use relay::{
    config::{Config, TlsConfig},
    proxy, tls,
};
use tokio::{
    io::{AsyncReadExt, AsyncWriteExt},
    net::{TcpListener, UdpSocket},
    sync::{Semaphore, mpsc},
    task::JoinHandle,
};

fn fixture(name: &str) -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("tests")
        .join("fixtures")
        .join("tls")
        .join(name)
}

async fn start_http_upstream() -> (std::net::SocketAddr, tokio::task::JoinHandle<()>) {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    let task = tokio::spawn(async move {
        for index in 0..4 {
            let Ok(Ok((mut stream, _))) =
                tokio::time::timeout(Duration::from_secs(3), listener.accept()).await
            else {
                return;
            };
            if index < 3 {
                let request_read = if index == 2 {
                    read_request_headers(&mut stream).await
                } else {
                    read_complete_request(&mut stream).await
                };
                if request_read.is_err() {
                    return;
                }
                let response_body = if index == 0 {
                    vec![b'x'; 1024]
                } else {
                    b"ok".to_vec()
                };
                let response = format!(
                    "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                    response_body.len()
                );
                let _ = stream.write_all(response.as_bytes()).await;
                let _ = stream.write_all(&response_body).await;
            } else {
                let mut request = Vec::new();
                let _ =
                    tokio::time::timeout(Duration::from_secs(3), stream.read_to_end(&mut request))
                        .await;
            }
        }
    });
    (address, task)
}

async fn start_gated_upstream() -> (
    std::net::SocketAddr,
    mpsc::UnboundedReceiver<()>,
    Arc<Semaphore>,
    JoinHandle<()>,
) {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    let gates = Arc::new(Semaphore::new(0));
    let upstream_gates = gates.clone();
    let (started_tx, started_rx) = mpsc::unbounded_channel();
    let task = tokio::spawn(async move {
        loop {
            let Ok((mut stream, _)) = listener.accept().await else {
                return;
            };
            let gates = upstream_gates.clone();
            let started = started_tx.clone();
            tokio::spawn(async move {
                if read_request_headers(&mut stream).await.is_err() {
                    return;
                }
                if started.send(()).is_err() {
                    return;
                }
                let Ok(permit) = gates.acquire_owned().await else {
                    return;
                };
                permit.forget();
                let _ = stream
                    .write_all(
                        b"HTTP/1.1 200 OK\r\nContent-Length: 2\r\nConnection: close\r\n\r\nok",
                    )
                    .await;
            });
        }
    });
    (address, started_rx, gates, task)
}

async fn start_immediate_upstream() -> (
    std::net::SocketAddr,
    mpsc::UnboundedReceiver<()>,
    JoinHandle<()>,
) {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    let (started_tx, started_rx) = mpsc::unbounded_channel();
    let task = tokio::spawn(async move {
        loop {
            let Ok((mut stream, _)) = listener.accept().await else {
                return;
            };
            let started = started_tx.clone();
            tokio::spawn(async move {
                if read_request_headers(&mut stream).await.is_err() {
                    return;
                }
                if started.send(()).is_err() {
                    return;
                }
                let _ = stream
                    .write_all(
                        b"HTTP/1.1 200 OK\r\nContent-Length: 2\r\nConnection: close\r\n\r\nok",
                    )
                    .await;
            });
        }
    });
    (address, started_rx, task)
}

async fn connect_http3_client(
    endpoint: &quinn::Endpoint,
    relay_address: std::net::SocketAddr,
) -> (
    h3::client::SendRequest<h3_quinn::OpenStreams, Bytes>,
    JoinHandle<()>,
) {
    let connection = tokio::time::timeout(
        Duration::from_secs(3),
        endpoint.connect(relay_address, "localhost").unwrap(),
    )
    .await
    .expect("QUIC handshake timed out")
    .expect("QUIC connection failed");
    let mut builder = h3::client::builder();
    let (mut driver, sender) = builder
        .build::<_, _, Bytes>(h3_quinn::Connection::new(connection))
        .await
        .unwrap();
    let driver_task = tokio::spawn(async move {
        let _ = driver.wait_idle().await;
    });
    (sender, driver_task)
}

fn http3_client_endpoint(max_concurrent_uni_streams: Option<u32>) -> quinn::Endpoint {
    let mut client_tls = (*tls::build_upstream_client_config(&TlsConfig {
        certificate: None,
        private_key: None,
        upstream_ca_files: vec![fixture("test-ca.pem")],
    })
    .unwrap())
    .clone();
    client_tls.alpn_protocols = vec![b"h3".to_vec()];
    let crypto = quinn::crypto::rustls::QuicClientConfig::try_from(Arc::new(client_tls)).unwrap();
    let mut client_config = quinn::ClientConfig::new(Arc::new(crypto));
    if let Some(limit) = max_concurrent_uni_streams {
        let mut transport = quinn::TransportConfig::default();
        transport.max_concurrent_uni_streams(quinn::VarInt::from_u32(limit));
        client_config.transport_config(Arc::new(transport));
    }
    let mut endpoint = quinn::Endpoint::client("127.0.0.1:0".parse().unwrap()).unwrap();
    endpoint.set_default_client_config(client_config);
    endpoint
}

async fn read_complete_request(stream: &mut tokio::net::TcpStream) -> std::io::Result<Vec<u8>> {
    let mut request = Vec::new();
    let mut buffer = [0; 1024];
    loop {
        let count = stream.read(&mut buffer).await?;
        if count == 0 {
            return Ok(request);
        }
        request.extend_from_slice(&buffer[..count]);
        let Some(header_end) = request.windows(4).position(|window| window == b"\r\n\r\n") else {
            continue;
        };
        let headers = String::from_utf8_lossy(&request[..header_end]).to_ascii_lowercase();
        if headers.contains("transfer-encoding: chunked") {
            if request[header_end + 4..]
                .windows(5)
                .any(|window| window == b"0\r\n\r\n")
            {
                return Ok(request);
            }
        } else if let Some(length) = headers.lines().find_map(|line| {
            line.strip_prefix("content-length:")
                .and_then(|value| value.trim().parse::<usize>().ok())
        }) {
            if request.len() >= header_end + 4 + length {
                return Ok(request);
            }
        } else {
            return Ok(request);
        }
    }
}

async fn read_request_headers(stream: &mut tokio::net::TcpStream) -> std::io::Result<Vec<u8>> {
    let mut request = Vec::new();
    let mut buffer = [0; 1024];
    while !request.windows(4).any(|window| window == b"\r\n\r\n") {
        let count = stream.read(&mut buffer).await?;
        if count == 0 {
            return Err(std::io::Error::from(std::io::ErrorKind::UnexpectedEof));
        }
        request.extend_from_slice(&buffer[..count]);
    }
    Ok(request)
}

#[tokio::test]
async fn serves_http3_and_forwards_to_the_configured_upstream() {
    let (upstream, upstream_task) = start_http_upstream().await;
    let certificate = fixture("localhost-cert.pem")
        .to_string_lossy()
        .replace('\\', "/");
    let private_key = fixture("localhost-key.pem")
        .to_string_lossy()
        .replace('\\', "/");
    let ca_file = fixture("test-ca.pem");
    let config_text = format!(
        "[server]\nlisten = \"127.0.0.1:0\"\nmax_connections = 8\n\n[limits]\nmax_body_bytes = 1024\n\n[tls]\ncertificate = \"{certificate}\"\nprivate_key = \"{private_key}\"\n\n[[routes]]\nhost = \"example.org\"\npath = \"/\"\nupstream = \"http://{upstream}\"\n"
    );
    let config = Arc::new(Config::parse(&config_text).unwrap());
    let server_tls = tls::load_server_config(&config.tls).unwrap();
    let client_tls = tls::build_upstream_client_config(&config.tls).unwrap();
    let listener = TcpListener::bind(config.server.listen).await.unwrap();
    let relay_address = listener.local_addr().unwrap();
    let (shutdown_tx, shutdown_rx) = tokio::sync::oneshot::channel();
    let server_task = tokio::spawn(proxy::serve_with_tls(
        listener,
        config,
        Some(server_tls),
        client_tls,
        async move {
            let _ = shutdown_rx.await;
        },
    ));

    let mut client_tls = (*tls::build_upstream_client_config(&TlsConfig {
        certificate: None,
        private_key: None,
        upstream_ca_files: vec![ca_file],
    })
    .unwrap())
    .clone();
    client_tls.alpn_protocols = vec![b"h3".to_vec()];
    let crypto = quinn::crypto::rustls::QuicClientConfig::try_from(Arc::new(client_tls)).unwrap();
    let mut endpoint = quinn::Endpoint::client("127.0.0.1:0".parse().unwrap()).unwrap();
    endpoint.set_default_client_config(quinn::ClientConfig::new(Arc::new(crypto)));
    let connection = tokio::time::timeout(
        Duration::from_secs(3),
        endpoint.connect(relay_address, "localhost").unwrap(),
    )
    .await
    .expect("QUIC handshake timed out")
    .expect("QUIC connection failed");
    let mut builder = h3::client::builder();
    let (mut driver, mut sender) = builder
        .build::<_, _, bytes::Bytes>(h3_quinn::Connection::new(connection))
        .await
        .unwrap();
    tokio::spawn(async move {
        let _ = driver.wait_idle().await;
    });
    let request = Request::get("https://example.org/hello").body(()).unwrap();
    let mut stream = sender.send_request(request).await.unwrap();
    stream.finish().await.unwrap();
    let response = stream.recv_response().await.unwrap();
    assert_eq!(response.status(), http::StatusCode::OK);
    let mut body = Vec::new();
    while let Some(mut chunk) = stream.recv_data().await.unwrap() {
        while chunk.has_remaining() {
            let part = chunk.chunk();
            body.extend_from_slice(part);
            let count = part.len();
            chunk.advance(count);
        }
    }
    assert_eq!(body, vec![b'x'; 1024]);

    let request = Request::post("https://example.org/upload")
        .body(())
        .unwrap();
    let mut stream = sender.send_request(request).await.unwrap();
    stream.send_data(Bytes::from_static(b"abc")).await.unwrap();
    stream.finish().await.unwrap();
    let response = stream.recv_response().await.unwrap();
    assert_eq!(response.status(), http::StatusCode::OK);
    while let Some(_chunk) = stream.recv_data().await.unwrap() {}

    let request = Request::post("https://example.org/early-response")
        .body(())
        .unwrap();
    let mut stream = sender.send_request(request).await.unwrap();
    stream
        .send_data(Bytes::from_static(b"first chunk"))
        .await
        .unwrap();
    let (mut send_stream, mut receive_stream) = stream.split();
    let upload_task = tokio::spawn(async move {
        tokio::time::sleep(Duration::from_millis(20)).await;
        send_stream
            .send_data(Bytes::from_static(b"second chunk"))
            .await?;
        send_stream.finish().await
    });
    let response = tokio::time::timeout(Duration::from_secs(3), receive_stream.recv_response())
        .await
        .expect("early upstream response timed out")
        .unwrap();
    assert_eq!(response.status(), http::StatusCode::OK);
    let mut body = Vec::new();
    while let Some(mut chunk) = receive_stream.recv_data().await.unwrap() {
        while chunk.has_remaining() {
            let part = chunk.chunk();
            body.extend_from_slice(part);
            let count = part.len();
            chunk.advance(count);
        }
    }
    assert_eq!(body, b"ok");
    upload_task.await.unwrap().unwrap();

    let request = Request::post("https://example.org/upload")
        .body(())
        .unwrap();
    let mut stream = sender.send_request(request).await.unwrap();
    stream
        .send_data(Bytes::from(vec![b'a'; 1025]))
        .await
        .unwrap();
    stream.finish().await.unwrap();
    let response = tokio::time::timeout(Duration::from_secs(3), stream.recv_response())
        .await
        .expect("oversized request timed out")
        .unwrap();
    assert_eq!(response.status(), http::StatusCode::PAYLOAD_TOO_LARGE);
    endpoint.close(0u32.into(), b"test complete");
    let _ = shutdown_tx.send(());
    upstream_task.await.unwrap();
    tokio::time::timeout(Duration::from_secs(3), server_task)
        .await
        .expect("server shutdown timed out")
        .unwrap()
        .unwrap();
}

#[tokio::test]
async fn http3_initialization_timeout_releases_connection_capacity() {
    let (upstream, upstream_task) = start_http_upstream().await;
    let certificate = fixture("localhost-cert.pem")
        .to_string_lossy()
        .replace('\\', "/");
    let private_key = fixture("localhost-key.pem")
        .to_string_lossy()
        .replace('\\', "/");
    let config_text = format!(
        "[server]\nlisten = \"127.0.0.1:0\"\nmax_connections = 1\n\n[limits]\nhandshake_timeout_ms = 100\n\n[tls]\ncertificate = \"{certificate}\"\nprivate_key = \"{private_key}\"\n\n[[routes]]\nhost = \"example.org\"\npath = \"/\"\nupstream = \"http://{upstream}\"\n"
    );
    let config = Arc::new(Config::parse(&config_text).unwrap());
    let server_tls = tls::load_server_config(&config.tls).unwrap();
    let client_tls = tls::build_upstream_client_config(&config.tls).unwrap();
    let listener = TcpListener::bind(config.server.listen).await.unwrap();
    let relay_address = listener.local_addr().unwrap();
    let (shutdown_tx, shutdown_rx) = tokio::sync::oneshot::channel();
    let server_task = tokio::spawn(proxy::serve_with_tls(
        listener,
        config,
        Some(server_tls),
        client_tls,
        async move {
            let _ = shutdown_rx.await;
        },
    ));

    let stalled_endpoint = http3_client_endpoint(Some(0));
    let stalled_connection = tokio::time::timeout(
        Duration::from_secs(3),
        stalled_endpoint
            .connect(relay_address, "localhost")
            .unwrap(),
    )
    .await
    .expect("QUIC handshake timed out")
    .expect("QUIC connection failed");
    tokio::time::timeout(Duration::from_secs(1), stalled_connection.closed())
        .await
        .expect("HTTP/3 initialization exceeded the configured deadline");

    let endpoint = http3_client_endpoint(None);
    let (mut sender, driver_task) = connect_http3_client(&endpoint, relay_address).await;
    let request = Request::get("https://example.org/after-initialization-timeout")
        .body(())
        .unwrap();
    let mut stream = sender.send_request(request).await.unwrap();
    stream.finish().await.unwrap();
    let response = stream.recv_response().await.unwrap();
    assert_eq!(response.status(), http::StatusCode::OK);
    let mut body = Vec::new();
    while let Some(mut chunk) = stream.recv_data().await.unwrap() {
        while chunk.has_remaining() {
            let part = chunk.chunk();
            body.extend_from_slice(part);
            let count = part.len();
            chunk.advance(count);
        }
    }
    assert_eq!(body, vec![b'x'; 1024]);

    stalled_endpoint.close(0u32.into(), b"test complete");
    endpoint.close(0u32.into(), b"test complete");
    tokio::time::timeout(Duration::from_secs(3), driver_task)
        .await
        .expect("HTTP/3 client driver shutdown timed out")
        .unwrap();
    upstream_task.abort();
    let _ = shutdown_tx.send(());
    tokio::time::timeout(Duration::from_secs(3), server_task)
        .await
        .expect("Relay shutdown timed out")
        .unwrap()
        .unwrap();
}

#[tokio::test]
async fn shutdown_interrupts_pending_http3_initialization() {
    let certificate = fixture("localhost-cert.pem")
        .to_string_lossy()
        .replace('\\', "/");
    let private_key = fixture("localhost-key.pem")
        .to_string_lossy()
        .replace('\\', "/");
    let config_text = format!(
        "[server]\nlisten = \"127.0.0.1:0\"\nmax_connections = 1\n\n[limits]\nhandshake_timeout_ms = 10000\nshutdown_timeout_ms = 3000\n\n[tls]\ncertificate = \"{certificate}\"\nprivate_key = \"{private_key}\"\n\n[[routes]]\nhost = \"example.org\"\npath = \"/\"\nupstream = \"http://127.0.0.1:3000\"\n"
    );
    let config = Arc::new(Config::parse(&config_text).unwrap());
    let server_tls = tls::load_server_config(&config.tls).unwrap();
    let client_tls = tls::build_upstream_client_config(&config.tls).unwrap();
    let listener = TcpListener::bind(config.server.listen).await.unwrap();
    let relay_address = listener.local_addr().unwrap();
    let (shutdown_tx, shutdown_rx) = tokio::sync::oneshot::channel();
    let server_task = tokio::spawn(proxy::serve_with_tls(
        listener,
        config,
        Some(server_tls),
        client_tls,
        async move {
            let _ = shutdown_rx.await;
        },
    ));

    let endpoint = http3_client_endpoint(Some(0));
    let _stalled_connection = tokio::time::timeout(
        Duration::from_secs(3),
        endpoint.connect(relay_address, "localhost").unwrap(),
    )
    .await
    .expect("QUIC handshake timed out")
    .expect("QUIC connection failed");
    shutdown_tx.send(()).unwrap();
    tokio::time::timeout(Duration::from_secs(1), server_task)
        .await
        .expect("shutdown waited for the HTTP/3 initialization deadline")
        .unwrap()
        .unwrap();
    endpoint.close(0u32.into(), b"test complete");
}

#[tokio::test]
async fn canceled_http3_upload_releases_request_capacity_on_the_connection() {
    let (upstream, mut started_rx, upstream_task) = start_immediate_upstream().await;
    let certificate = fixture("localhost-cert.pem")
        .to_string_lossy()
        .replace('\\', "/");
    let private_key = fixture("localhost-key.pem")
        .to_string_lossy()
        .replace('\\', "/");
    let config_text = format!(
        "[server]\nlisten = \"127.0.0.1:0\"\nmax_connections = 8\n\n[limits]\nmax_concurrent_requests = 1\nmax_concurrent_streams_per_connection = 1\n\n[tls]\ncertificate = \"{certificate}\"\nprivate_key = \"{private_key}\"\n\n[[routes]]\nhost = \"example.org\"\npath = \"/\"\nupstream = \"http://{upstream}\"\n"
    );
    let config = Arc::new(Config::parse(&config_text).unwrap());
    let server_tls = tls::load_server_config(&config.tls).unwrap();
    let client_tls = tls::build_upstream_client_config(&config.tls).unwrap();
    let listener = TcpListener::bind(config.server.listen).await.unwrap();
    let relay_address = listener.local_addr().unwrap();
    let (shutdown_tx, shutdown_rx) = tokio::sync::oneshot::channel();
    let server_task = tokio::spawn(proxy::serve_with_tls(
        listener,
        config,
        Some(server_tls),
        client_tls,
        async move {
            let _ = shutdown_rx.await;
        },
    ));

    let mut client_tls = (*tls::build_upstream_client_config(&TlsConfig {
        certificate: None,
        private_key: None,
        upstream_ca_files: vec![fixture("test-ca.pem")],
    })
    .unwrap())
    .clone();
    client_tls.alpn_protocols = vec![b"h3".to_vec()];
    let crypto = quinn::crypto::rustls::QuicClientConfig::try_from(Arc::new(client_tls)).unwrap();
    let mut endpoint = quinn::Endpoint::client("127.0.0.1:0".parse().unwrap()).unwrap();
    endpoint.set_default_client_config(quinn::ClientConfig::new(Arc::new(crypto)));
    let connection = tokio::time::timeout(
        Duration::from_secs(3),
        endpoint.connect(relay_address, "localhost").unwrap(),
    )
    .await
    .expect("QUIC handshake timed out")
    .expect("QUIC connection failed");
    let mut builder = h3::client::builder();
    let (mut driver, mut sender) = builder
        .build::<_, _, Bytes>(h3_quinn::Connection::new(connection))
        .await
        .unwrap();
    let driver_task = tokio::spawn(async move { driver.wait_idle().await });

    let request = Request::post("https://example.org/cancel")
        .body(())
        .unwrap();
    let mut canceled = sender.send_request(request).await.unwrap();
    canceled
        .send_data(Bytes::from_static(b"partial upload"))
        .await
        .unwrap();
    tokio::time::timeout(Duration::from_secs(3), started_rx.recv())
        .await
        .expect("canceled request did not reach upstream")
        .expect("upstream task stopped");
    canceled.stop_stream(h3::error::Code::H3_REQUEST_CANCELLED);
    drop(canceled);

    let request = Request::get("https://example.org/after-cancel")
        .body(())
        .unwrap();
    let mut next = tokio::time::timeout(Duration::from_secs(3), sender.send_request(request))
        .await
        .expect("second request was blocked by the per-connection stream limit")
        .expect("second request could not open a stream");
    next.finish().await.unwrap();
    let response = tokio::time::timeout(Duration::from_secs(3), next.recv_response())
        .await
        .expect("second request did not receive a response")
        .unwrap();
    assert_eq!(response.status(), http::StatusCode::OK);
    let mut body = Vec::new();
    while let Some(mut chunk) = next.recv_data().await.unwrap() {
        while chunk.has_remaining() {
            let part = chunk.chunk();
            body.extend_from_slice(part);
            let count = part.len();
            chunk.advance(count);
        }
    }
    assert_eq!(body, b"ok");

    endpoint.close(0u32.into(), b"test complete");
    let _driver_result = tokio::time::timeout(Duration::from_secs(3), driver_task)
        .await
        .expect("HTTP/3 client driver shutdown timed out")
        .unwrap();
    upstream_task.abort();
    let _ = shutdown_tx.send(());
    tokio::time::timeout(Duration::from_secs(3), server_task)
        .await
        .expect("Relay shutdown timed out")
        .unwrap()
        .unwrap();
}

#[tokio::test]
async fn http3_backpressure_total_body_deadline_releases_request_capacity() {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let upstream = listener.local_addr().unwrap();
    let (started_tx, mut started_rx) = mpsc::unbounded_channel();
    let upstream_task = tokio::spawn(async move {
        loop {
            let Ok((mut stream, _)) = listener.accept().await else {
                return;
            };
            let started = started_tx.clone();
            tokio::spawn(async move {
                let Ok(request) = read_request_headers(&mut stream).await else {
                    return;
                };
                let _ = started.send(());
                if request.starts_with(b"GET /after-timeout ") {
                    let _ = stream
                        .write_all(
                            b"HTTP/1.1 200 OK\r\nContent-Length: 2\r\nConnection: close\r\n\r\nok",
                        )
                        .await;
                    return;
                }
                let _ = stream
                    .write_all(
                        b"HTTP/1.1 200 OK\r\nContent-Length: 67108864\r\nConnection: close\r\n\r\n",
                    )
                    .await;
                let chunk = [b'x'; 16 * 1024];
                loop {
                    if stream.write_all(&chunk).await.is_err() {
                        return;
                    }
                }
            });
        }
    });
    let certificate = fixture("localhost-cert.pem")
        .to_string_lossy()
        .replace('\\', "/");
    let private_key = fixture("localhost-key.pem")
        .to_string_lossy()
        .replace('\\', "/");
    let config_text = format!(
        "[server]\nlisten = \"127.0.0.1:0\"\nmax_connections = 8\n\n[limits]\nmax_body_bytes = 134217728\nmax_concurrent_requests = 1\nmax_concurrent_streams_per_connection = 4\nresponse_body_timeout_ms = 250\ndownstream_write_timeout_ms = 3000\n\n[tls]\ncertificate = \"{certificate}\"\nprivate_key = \"{private_key}\"\n\n[[routes]]\nhost = \"example.org\"\npath = \"/\"\nupstream = \"http://{upstream}\"\n"
    );
    let config = Arc::new(Config::parse(&config_text).unwrap());
    let server_tls = tls::load_server_config(&config.tls).unwrap();
    let client_tls = tls::build_upstream_client_config(&config.tls).unwrap();
    let listener = TcpListener::bind(config.server.listen).await.unwrap();
    let relay_address = listener.local_addr().unwrap();
    let (shutdown_tx, shutdown_rx) = tokio::sync::oneshot::channel();
    let server_task = tokio::spawn(proxy::serve_with_tls(
        listener,
        config,
        Some(server_tls),
        client_tls,
        async move {
            let _ = shutdown_rx.await;
        },
    ));

    let mut client_tls = (*tls::build_upstream_client_config(&TlsConfig {
        certificate: None,
        private_key: None,
        upstream_ca_files: vec![fixture("test-ca.pem")],
    })
    .unwrap())
    .clone();
    client_tls.alpn_protocols = vec![b"h3".to_vec()];
    let crypto = quinn::crypto::rustls::QuicClientConfig::try_from(Arc::new(client_tls)).unwrap();
    let mut endpoint = quinn::Endpoint::client("127.0.0.1:0".parse().unwrap()).unwrap();
    endpoint.set_default_client_config(quinn::ClientConfig::new(Arc::new(crypto)));
    let connection = tokio::time::timeout(
        Duration::from_secs(3),
        endpoint.connect(relay_address, "localhost").unwrap(),
    )
    .await
    .expect("QUIC handshake timed out")
    .expect("QUIC connection failed");
    let mut builder = h3::client::builder();
    let (mut driver, mut sender) = builder
        .build::<_, _, Bytes>(h3_quinn::Connection::new(connection))
        .await
        .unwrap();
    let driver_task = tokio::spawn(async move { driver.wait_idle().await });

    let request = Request::get("https://example.org/large").body(()).unwrap();
    let mut stalled = sender.send_request(request).await.unwrap();
    stalled.finish().await.unwrap();
    tokio::time::timeout(Duration::from_secs(3), started_rx.recv())
        .await
        .expect("large response did not reach upstream")
        .expect("upstream task stopped");
    let _response = tokio::time::timeout(Duration::from_secs(3), stalled.recv_response())
        .await
        .expect("large response headers timed out")
        .unwrap();
    tokio::time::sleep(Duration::from_millis(400)).await;

    let request = Request::get("https://example.org/after-timeout")
        .body(())
        .unwrap();
    let mut next = tokio::time::timeout(Duration::from_secs(1), sender.send_request(request))
        .await
        .expect("request slot stayed occupied under HTTP/3 downstream backpressure")
        .expect("follow-up request could not open a stream");
    next.finish().await.unwrap();
    let response = tokio::time::timeout(Duration::from_secs(2), next.recv_response())
        .await
        .expect("follow-up response timed out")
        .unwrap();
    assert_eq!(response.status(), http::StatusCode::OK);

    endpoint.close(0u32.into(), b"test complete");
    upstream_task.abort();
    let _ = shutdown_tx.send(());
    tokio::time::timeout(Duration::from_secs(3), server_task)
        .await
        .expect("server shutdown timed out")
        .unwrap()
        .unwrap();
    let _ = tokio::time::timeout(Duration::from_secs(3), driver_task).await;
}

#[tokio::test]
async fn http3_reset_releases_global_request_capacity_across_connections() {
    let (upstream, mut started_rx, gates, upstream_task) = start_gated_upstream().await;
    let certificate = fixture("localhost-cert.pem")
        .to_string_lossy()
        .replace('\\', "/");
    let private_key = fixture("localhost-key.pem")
        .to_string_lossy()
        .replace('\\', "/");
    let config_text = format!(
        "[server]\nlisten = \"127.0.0.1:0\"\nmax_connections = 8\n\n[limits]\nmax_concurrent_requests = 1\nmax_concurrent_streams_per_connection = 4\n\n[tls]\ncertificate = \"{certificate}\"\nprivate_key = \"{private_key}\"\n\n[[routes]]\nhost = \"example.org\"\npath = \"/\"\nupstream = \"http://{upstream}\"\n"
    );
    let config = Arc::new(Config::parse(&config_text).unwrap());
    let server_tls = tls::load_server_config(&config.tls).unwrap();
    let client_tls = tls::build_upstream_client_config(&config.tls).unwrap();
    let listener = TcpListener::bind(config.server.listen).await.unwrap();
    let relay_address = listener.local_addr().unwrap();
    let (shutdown_tx, shutdown_rx) = tokio::sync::oneshot::channel();
    let server_task = tokio::spawn(proxy::serve_with_tls(
        listener,
        config,
        Some(server_tls),
        client_tls,
        async move {
            let _ = shutdown_rx.await;
        },
    ));

    let mut client_tls = (*tls::build_upstream_client_config(&TlsConfig {
        certificate: None,
        private_key: None,
        upstream_ca_files: vec![fixture("test-ca.pem")],
    })
    .unwrap())
    .clone();
    client_tls.alpn_protocols = vec![b"h3".to_vec()];
    let crypto = quinn::crypto::rustls::QuicClientConfig::try_from(Arc::new(client_tls)).unwrap();
    let mut endpoint = quinn::Endpoint::client("127.0.0.1:0".parse().unwrap()).unwrap();
    endpoint.set_default_client_config(quinn::ClientConfig::new(Arc::new(crypto)));
    let (mut first_sender, first_driver) = connect_http3_client(&endpoint, relay_address).await;
    let (mut second_sender, second_driver) = connect_http3_client(&endpoint, relay_address).await;

    let request = Request::post("https://example.org/reset").body(()).unwrap();
    let mut reset = first_sender.send_request(request).await.unwrap();
    reset
        .send_data(Bytes::from_static(b"partial upload"))
        .await
        .unwrap();
    tokio::time::timeout(Duration::from_secs(3), started_rx.recv())
        .await
        .expect("reset request did not reach upstream")
        .expect("upstream task stopped");

    let request = Request::get("https://example.org/while-at-cap")
        .body(())
        .unwrap();
    let mut rejected = second_sender.send_request(request).await.unwrap();
    rejected.finish().await.unwrap();
    let response = tokio::time::timeout(Duration::from_secs(3), rejected.recv_response())
        .await
        .expect("request at global capacity did not receive a response")
        .unwrap();
    assert_eq!(response.status(), http::StatusCode::SERVICE_UNAVAILABLE);
    while let Some(mut chunk) = rejected.recv_data().await.unwrap() {
        chunk.advance(chunk.remaining());
    }
    assert!(
        tokio::time::timeout(Duration::from_millis(100), started_rx.recv())
            .await
            .is_err(),
        "a request over the global limit reached upstream"
    );

    reset.stop_stream(h3::error::Code::H3_REQUEST_CANCELLED);
    drop(reset);
    gates.add_permits(1);

    let mut followup_sender = second_sender.clone();
    let followup_task = tokio::spawn(async move {
        loop {
            let request = Request::get("https://example.org/after-reset")
                .body(())
                .unwrap();
            let mut stream = followup_sender.send_request(request).await.unwrap();
            stream.finish().await.unwrap();
            let response = stream.recv_response().await.unwrap();
            if response.status() == http::StatusCode::SERVICE_UNAVAILABLE {
                while let Some(mut chunk) = stream.recv_data().await.unwrap() {
                    chunk.advance(chunk.remaining());
                }
                tokio::time::sleep(Duration::from_millis(10)).await;
                continue;
            }
            assert_eq!(response.status(), http::StatusCode::OK);
            while let Some(mut chunk) = stream.recv_data().await.unwrap() {
                chunk.advance(chunk.remaining());
            }
            break;
        }
    });

    tokio::time::timeout(Duration::from_secs(3), started_rx.recv())
        .await
        .expect("global request capacity was not released after the H3 reset")
        .expect("upstream task stopped");
    gates.add_permits(1);
    tokio::time::timeout(Duration::from_secs(3), followup_task)
        .await
        .expect("follow-up request did not finish")
        .unwrap();

    endpoint.close(0u32.into(), b"test complete");
    tokio::time::timeout(Duration::from_secs(3), first_driver)
        .await
        .expect("first HTTP/3 client driver shutdown timed out")
        .unwrap();
    tokio::time::timeout(Duration::from_secs(3), second_driver)
        .await
        .expect("second HTTP/3 client driver shutdown timed out")
        .unwrap();
    upstream_task.abort();
    let _ = shutdown_tx.send(());
    tokio::time::timeout(Duration::from_secs(3), server_task)
        .await
        .expect("Relay shutdown timed out")
        .unwrap()
        .unwrap();
}

async fn run_stalled_http3_upload_timeout_case(
    expected_status: http::StatusCode,
    request_timeout_ms: u64,
    response_timeout_ms: u64,
) {
    let (upstream, mut started_rx, upstream_task) = start_immediate_upstream().await;
    let certificate = fixture("localhost-cert.pem")
        .to_string_lossy()
        .replace('\\', "/");
    let private_key = fixture("localhost-key.pem")
        .to_string_lossy()
        .replace('\\', "/");
    let config_text = format!(
        "[server]\nlisten = \"127.0.0.1:0\"\nmax_connections = 8\n\n[limits]\nbody_idle_timeout_ms = 1000\nrequest_body_timeout_ms = {request_timeout_ms}\nresponse_body_timeout_ms = {response_timeout_ms}\nmax_concurrent_requests = 1\nmax_concurrent_streams_per_connection = 2\n\n[tls]\ncertificate = \"{certificate}\"\nprivate_key = \"{private_key}\"\n\n[[routes]]\nhost = \"example.org\"\npath = \"/\"\nupstream = \"http://{upstream}\"\n"
    );
    let config = Arc::new(Config::parse(&config_text).unwrap());
    let server_tls = tls::load_server_config(&config.tls).unwrap();
    let client_tls = tls::build_upstream_client_config(&config.tls).unwrap();
    let listener = TcpListener::bind(config.server.listen).await.unwrap();
    let relay_address = listener.local_addr().unwrap();
    let (shutdown_tx, shutdown_rx) = tokio::sync::oneshot::channel();
    let server_task = tokio::spawn(proxy::serve_with_tls(
        listener,
        config,
        Some(server_tls),
        client_tls,
        async move {
            let _ = shutdown_rx.await;
        },
    ));

    let mut client_tls = (*tls::build_upstream_client_config(&TlsConfig {
        certificate: None,
        private_key: None,
        upstream_ca_files: vec![fixture("test-ca.pem")],
    })
    .unwrap())
    .clone();
    client_tls.alpn_protocols = vec![b"h3".to_vec()];
    let crypto = quinn::crypto::rustls::QuicClientConfig::try_from(Arc::new(client_tls)).unwrap();
    let mut endpoint = quinn::Endpoint::client("127.0.0.1:0".parse().unwrap()).unwrap();
    endpoint.set_default_client_config(quinn::ClientConfig::new(Arc::new(crypto)));
    let connection = tokio::time::timeout(
        Duration::from_secs(3),
        endpoint.connect(relay_address, "localhost").unwrap(),
    )
    .await
    .expect("QUIC handshake timed out")
    .expect("QUIC connection failed");
    let mut builder = h3::client::builder();
    let (mut driver, mut sender) = builder
        .build::<_, _, Bytes>(h3_quinn::Connection::new(connection))
        .await
        .unwrap();
    let driver_task = tokio::spawn(async move { driver.wait_idle().await });

    let request = Request::post("https://example.org/stalled-upload")
        .body(())
        .unwrap();
    let mut stalled = sender.send_request(request).await.unwrap();
    stalled
        .send_data(Bytes::from_static(b"partial upload"))
        .await
        .unwrap();
    tokio::time::timeout(Duration::from_secs(3), started_rx.recv())
        .await
        .expect("stalled request did not reach upstream")
        .expect("upstream task stopped");
    let mut saw_cancellation_code = false;
    let response = tokio::time::timeout(Duration::from_secs(3), async {
        loop {
            tokio::time::sleep(Duration::from_millis(30)).await;
            match stalled.send_data(Bytes::from_static(b"trickle")).await {
                Ok(()) => {}
                Err(h3::error::StreamError::RemoteTerminate { code, .. }) => {
                    assert_eq!(code, h3::error::Code::H3_REQUEST_CANCELLED);
                    saw_cancellation_code = true;
                    break;
                }
                Err(error) => panic!("unexpected upload cancellation error: {error:?}"),
            }
        }
        stalled.recv_response().await
    })
    .await
    .expect("early upstream response did not obey its absolute deadline")
    .unwrap();
    assert_eq!(response.status(), expected_status);
    while let Some(_chunk) = stalled.recv_data().await.unwrap() {}
    if !saw_cancellation_code {
        for _ in 0..8 {
            match tokio::time::timeout(
                Duration::from_secs(1),
                stalled.send_data(Bytes::from(vec![0; 64 * 1024])),
            )
            .await
            .expect("request body cancellation did not reach the client")
            {
                Ok(()) => {}
                Err(h3::error::StreamError::RemoteTerminate { code, .. }) => {
                    assert_eq!(code, h3::error::Code::H3_REQUEST_CANCELLED);
                    saw_cancellation_code = true;
                    break;
                }
                Err(error) => panic!("unexpected request body cancellation error: {error:?}"),
            }
        }
    }
    assert!(
        saw_cancellation_code,
        "server did not send STOP_SENDING with H3_REQUEST_CANCELLED"
    );
    drop(stalled);
    tokio::task::yield_now().await;

    let request = Request::get("https://example.org/after-timeout")
        .body(())
        .unwrap();
    let mut next = tokio::time::timeout(Duration::from_secs(3), sender.send_request(request))
        .await
        .expect("follow-up request was blocked by the per-connection stream limit")
        .expect("follow-up request could not open a stream");
    next.finish().await.unwrap();
    let response = tokio::time::timeout(Duration::from_secs(3), next.recv_response())
        .await
        .expect("follow-up request did not receive a response")
        .unwrap();
    assert_eq!(response.status(), http::StatusCode::OK);
    let mut body = Vec::new();
    while let Some(mut chunk) = next.recv_data().await.unwrap() {
        while chunk.has_remaining() {
            let part = chunk.chunk();
            body.extend_from_slice(part);
            let count = part.len();
            chunk.advance(count);
        }
    }
    assert_eq!(body, b"ok");

    endpoint.close(0u32.into(), b"test complete");
    let _driver_result = tokio::time::timeout(Duration::from_secs(3), driver_task)
        .await
        .expect("HTTP/3 client driver shutdown timed out")
        .unwrap();
    upstream_task.abort();
    let _ = shutdown_tx.send(());
    tokio::time::timeout(Duration::from_secs(3), server_task)
        .await
        .expect("Relay shutdown timed out")
        .unwrap()
        .unwrap();
}

#[tokio::test]
async fn h3_early_upstream_response_obeys_response_body_timeout() {
    run_stalled_http3_upload_timeout_case(http::StatusCode::GATEWAY_TIMEOUT, 2000, 200).await;
}

#[tokio::test]
async fn h3_stalled_upload_obeys_earlier_request_body_timeout() {
    run_stalled_http3_upload_timeout_case(http::StatusCode::REQUEST_TIMEOUT, 200, 2000).await;
}

#[tokio::test]
async fn limits_concurrent_http3_streams_on_a_single_connection() {
    let (upstream, mut started_rx, gates, upstream_task) = start_gated_upstream().await;
    let certificate = fixture("localhost-cert.pem")
        .to_string_lossy()
        .replace('\\', "/");
    let private_key = fixture("localhost-key.pem")
        .to_string_lossy()
        .replace('\\', "/");
    let config_text = format!(
        "[server]\nlisten = \"127.0.0.1:0\"\nmax_connections = 8\n\n[limits]\nmax_concurrent_requests = 8\nmax_concurrent_streams_per_connection = 1\n\n[tls]\ncertificate = \"{certificate}\"\nprivate_key = \"{private_key}\"\n\n[[routes]]\nhost = \"example.org\"\npath = \"/\"\nupstream = \"http://{upstream}\"\n"
    );
    let config = Arc::new(Config::parse(&config_text).unwrap());
    let server_tls = tls::load_server_config(&config.tls).unwrap();
    let client_tls = tls::build_upstream_client_config(&config.tls).unwrap();
    let listener = TcpListener::bind(config.server.listen).await.unwrap();
    let relay_address = listener.local_addr().unwrap();
    let (shutdown_tx, shutdown_rx) = tokio::sync::oneshot::channel();
    let server_task = tokio::spawn(proxy::serve_with_tls(
        listener,
        config,
        Some(server_tls),
        client_tls,
        async move {
            let _ = shutdown_rx.await;
        },
    ));

    let mut client_tls = (*tls::build_upstream_client_config(&TlsConfig {
        certificate: None,
        private_key: None,
        upstream_ca_files: vec![fixture("test-ca.pem")],
    })
    .unwrap())
    .clone();
    client_tls.alpn_protocols = vec![b"h3".to_vec()];
    let crypto = quinn::crypto::rustls::QuicClientConfig::try_from(Arc::new(client_tls)).unwrap();
    let mut endpoint = quinn::Endpoint::client("127.0.0.1:0".parse().unwrap()).unwrap();
    endpoint.set_default_client_config(quinn::ClientConfig::new(Arc::new(crypto)));
    let connection = tokio::time::timeout(
        Duration::from_secs(3),
        endpoint.connect(relay_address, "localhost").unwrap(),
    )
    .await
    .expect("QUIC handshake timed out")
    .expect("QUIC connection failed");
    let mut builder = h3::client::builder();
    let (mut driver, sender) = builder
        .build::<_, _, Bytes>(h3_quinn::Connection::new(connection))
        .await
        .unwrap();
    let driver_task = tokio::spawn(async move { driver.wait_idle().await });

    let requests = (0..8)
        .map(|_| {
            let mut sender = sender.clone();
            tokio::spawn(async move {
                let request = Request::get("https://example.org/stream").body(()).unwrap();
                let mut stream = sender.send_request(request).await.unwrap();
                stream.finish().await.unwrap();
                let response = stream.recv_response().await.unwrap();
                assert_eq!(response.status(), http::StatusCode::OK);
                while let Some(mut chunk) = stream.recv_data().await.unwrap() {
                    while chunk.has_remaining() {
                        let count = chunk.chunk().len();
                        chunk.advance(count);
                    }
                }
            })
        })
        .collect::<Vec<_>>();

    tokio::time::timeout(Duration::from_secs(3), started_rx.recv())
        .await
        .expect("first upstream request timed out")
        .expect("upstream task stopped");
    assert!(
        tokio::time::timeout(Duration::from_millis(150), started_rx.recv())
            .await
            .is_err(),
        "a second HTTP/3 stream exceeded the configured per-connection limit"
    );

    gates.add_permits(1);
    tokio::time::timeout(Duration::from_secs(3), started_rx.recv())
        .await
        .expect("next upstream request did not start after capacity was released")
        .expect("upstream task stopped");
    gates.add_permits(7);
    for request in requests {
        tokio::time::timeout(Duration::from_secs(3), request)
            .await
            .expect("HTTP/3 request timed out")
            .unwrap();
    }

    endpoint.close(0u32.into(), b"test complete");
    let _driver_result = tokio::time::timeout(Duration::from_secs(3), driver_task)
        .await
        .expect("HTTP/3 client driver shutdown timed out")
        .unwrap();
    upstream_task.abort();
    let _ = shutdown_tx.send(());
    tokio::time::timeout(Duration::from_secs(3), server_task)
        .await
        .expect("Relay shutdown timed out")
        .unwrap()
        .unwrap();
}

#[tokio::test]
async fn graceful_http3_shutdown_drains_bounded_active_requests() {
    let (upstream, mut started_rx, gates, upstream_task) = start_gated_upstream().await;
    let certificate = fixture("localhost-cert.pem")
        .to_string_lossy()
        .replace('\\', "/");
    let private_key = fixture("localhost-key.pem")
        .to_string_lossy()
        .replace('\\', "/");
    let config_text = format!(
        "[server]\nlisten = \"127.0.0.1:0\"\nmax_connections = 8\n\n[limits]\nmax_concurrent_requests = 2\nmax_concurrent_streams_per_connection = 4\nshutdown_timeout_ms = 1500\n\n[tls]\ncertificate = \"{certificate}\"\nprivate_key = \"{private_key}\"\n\n[[routes]]\nhost = \"example.org\"\npath = \"/\"\nupstream = \"http://{upstream}\"\n"
    );
    let config = Arc::new(Config::parse(&config_text).unwrap());
    let server_tls = tls::load_server_config(&config.tls).unwrap();
    let client_tls = tls::build_upstream_client_config(&config.tls).unwrap();
    let listener = TcpListener::bind(config.server.listen).await.unwrap();
    let relay_address = listener.local_addr().unwrap();
    let (shutdown_tx, shutdown_rx) = tokio::sync::oneshot::channel();
    let server_task = tokio::spawn(proxy::serve_with_tls(
        listener,
        config,
        Some(server_tls),
        client_tls,
        async move {
            let _ = shutdown_rx.await;
        },
    ));

    let mut client_tls = (*tls::build_upstream_client_config(&TlsConfig {
        certificate: None,
        private_key: None,
        upstream_ca_files: vec![fixture("test-ca.pem")],
    })
    .unwrap())
    .clone();
    client_tls.alpn_protocols = vec![b"h3".to_vec()];
    let crypto = quinn::crypto::rustls::QuicClientConfig::try_from(Arc::new(client_tls)).unwrap();
    let mut endpoint = quinn::Endpoint::client("127.0.0.1:0".parse().unwrap()).unwrap();
    endpoint.set_default_client_config(quinn::ClientConfig::new(Arc::new(crypto)));
    let (sender, driver_task) = connect_http3_client(&endpoint, relay_address).await;

    let mut requests = tokio::task::JoinSet::new();
    for _ in 0..4 {
        let mut sender = sender.clone();
        requests.spawn(async move {
            let request = Request::get("https://example.org/shutdown-load")
                .body(())
                .unwrap();
            let mut stream = sender.send_request(request).await.unwrap();
            stream.finish().await.unwrap();
            let response = stream.recv_response().await.unwrap();
            let status = response.status();
            while let Some(mut chunk) = stream.recv_data().await.unwrap() {
                chunk.advance(chunk.remaining());
            }
            status
        });
    }

    for _ in 0..2 {
        tokio::time::timeout(Duration::from_secs(3), started_rx.recv())
            .await
            .expect("bounded active request did not reach upstream")
            .expect("upstream task stopped");
    }
    assert!(
        tokio::time::timeout(Duration::from_millis(150), started_rx.recv())
            .await
            .is_err(),
        "more than two concurrent H3 requests reached upstream"
    );

    let mut rejected = Vec::new();
    for _ in 0..2 {
        let status = tokio::time::timeout(Duration::from_secs(3), requests.join_next())
            .await
            .expect("limited request did not receive a response")
            .expect("request task set ended early")
            .unwrap();
        rejected.push(status);
    }
    assert_eq!(
        rejected,
        vec![
            http::StatusCode::SERVICE_UNAVAILABLE,
            http::StatusCode::SERVICE_UNAVAILABLE
        ]
    );

    let shutdown_started = tokio::time::Instant::now();
    shutdown_tx.send(()).unwrap();
    gates.add_permits(2);
    for _ in 0..2 {
        let status = tokio::time::timeout(Duration::from_secs(3), requests.join_next())
            .await
            .expect("active request did not drain during shutdown")
            .expect("request task set ended early")
            .unwrap();
        assert_eq!(status, http::StatusCode::OK);
    }
    tokio::time::timeout(Duration::from_secs(3), server_task)
        .await
        .expect("Relay did not shut down under active HTTP/3 load")
        .unwrap()
        .unwrap();
    assert!(shutdown_started.elapsed() < Duration::from_secs(2));

    endpoint.close(0u32.into(), b"test complete");
    tokio::time::timeout(Duration::from_secs(3), driver_task)
        .await
        .expect("HTTP/3 client driver shutdown timed out")
        .unwrap();
    upstream_task.abort();
}

#[tokio::test]
async fn fails_to_start_when_the_http3_udp_port_is_unavailable() {
    let certificate = fixture("localhost-cert.pem")
        .to_string_lossy()
        .replace('\\', "/");
    let private_key = fixture("localhost-key.pem")
        .to_string_lossy()
        .replace('\\', "/");
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    let _occupied_udp = UdpSocket::bind(address).await.unwrap();
    let config_text = format!(
        "[server]\nlisten = \"{address}\"\nmax_connections = 8\n\n[tls]\ncertificate = \"{certificate}\"\nprivate_key = \"{private_key}\"\n\n[[routes]]\nhost = \"example.org\"\npath = \"/\"\nupstream = \"http://127.0.0.1:3000\"\n"
    );
    let config = Arc::new(Config::parse(&config_text).unwrap());
    let server_tls = tls::load_server_config(&config.tls).unwrap();
    let client_tls = tls::build_upstream_client_config(&config.tls).unwrap();
    let error = proxy::serve_with_tls(
        listener,
        config,
        Some(server_tls),
        client_tls,
        std::future::pending::<()>(),
    )
    .await
    .unwrap_err();
    assert_eq!(error.kind(), std::io::ErrorKind::AddrInUse);
}
