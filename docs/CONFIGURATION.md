# Configuration

Relay reads TOML. Unknown fields are rejected. `relay check --config FILE` parses and validates configuration and TLS files without binding the listener.

```toml
[server]
listen = "127.0.0.1:8443"
max_connections = 512
# Tokio worker threads; defaults to 2 and must be between 1 and 64.
workers = 2
# TLS defaults to true. Set false only for local plaintext development.
tls = true

[tls]
certificate = "certs/relay.pem"
private_key = "certs/relay-key.pem"
# Optional additional trust roots for private HTTPS upstreams.
# upstream_ca_files = ["certs/internal-ca.pem"]

[limits]
max_header_bytes = 16384
max_header_count = 64
max_body_bytes = 10485760
max_concurrent_requests = 1024
# Per HTTP/2 or HTTP/3 connection; must be between 1 and 1024.
max_concurrent_streams_per_connection = 64
max_concurrent_tls_handshakes = 128
header_timeout_ms = 5000
handshake_timeout_ms = 5000
http2_max_connection_lifetime_ms = 3600000
connect_timeout_ms = 5000
response_timeout_ms = 30000
body_idle_timeout_ms = 30000
response_body_timeout_ms = 3600000
request_body_timeout_ms = 300000
upstream_idle_timeout_ms = 30000
shutdown_timeout_ms = 5000
max_idle_upstream_per_host = 8

[[routes]]
host = "example.org"
path = "/"
upstream = "https://127.0.0.1:3000"
```

TLS uses TLS 1.3. When enabled, both certificate and private-key paths are required. Upstream HTTPS uses built-in WebPKI roots plus optional PEM trust roots, and validates the certificate chain and hostname. Relative paths are resolved from the process working directory. `server.tls = false` disables inbound TLS and does not accept inbound TLS credentials.

With inbound TLS enabled, Relay negotiates HTTP/1.1 or HTTP/2 over the configured TCP listener and HTTP/3 over QUIC/UDP on the same numeric port. The UDP socket must be available at startup. `max_concurrent_streams_per_connection` bounds HTTP/2 and HTTP/3 streams and must be between 1 and 1024. Curl external-client smoke and diagnostic throughput runs completed after the early-response stream fix; broader interoperability and native-host performance remain under validation. See [benchmark notes](BENCHMARKS.md).

Route hosts are case-insensitive DNS names or IPv4 literals; a final DNS dot is ignored. Paths are absolute prefixes matched on segment boundaries (`/api` matches `/api/x`, not `/apix`). The longest matching path wins. Duplicate normalized host/path pairs are rejected. Upstreams must be HTTP or HTTPS origins with no credentials, path, or query.

Limits have validated bounds. Bodies stream through Relay and are capped at `max_body_bytes`; connection admission, concurrent requests, TLS handshakes, headers, and idle upstream pooling are bounded. `header_timeout_ms` bounds HTTP/1 header reads and the HTTP/2 preface, first request, and idle periods when no streams are active. Active HTTP/2 streams remain governed by the request, response, and body deadlines until `http2_max_connection_lifetime_ms` closes the connection; that lifetime defaults to one hour and cannot exceed 24 hours. `response_timeout_ms` bounds waiting for upstream response headers. `body_idle_timeout_ms` limits time between body frames in either direction. `request_body_timeout_ms` sets the maximum total time for an inbound request body, even when data keeps arriving. `response_body_timeout_ms` sets the maximum total lifetime of an upstream response body, starting when its headers arrive. Both total body limits are in milliseconds and must be nonzero. The request body timeout defaults to 300000 ms and cannot exceed 3600000 ms; the response body timeout defaults to 3600000 ms and cannot exceed 86400000 ms (24 hours). At expiry, Relay releases request capacity and terminates the downstream response when the protocol handler can act. For HTTP/2, Hyper exposes no per-stream reset handle; a flow-control-stalled response is reset when Hyper next polls its expired body after the client resumes reading, while the configured connection lifetime still bounds the global permit. For HTTP/3, if the upstream responds while an upload is still arriving, Relay bounds upload draining by the earlier request-body or response-body deadline; response-body expiry cancels the upload and returns 504, while request-body expiry returns 408. Clients may observe a truncated body or reset stream. This bounds how long a response can retain request capacity, including a body that keeps sending small chunks. Set longer body and HTTP/2 connection lifetimes, up to 24 hours, for long downloads or streams; a response or connection lasting longer than its configured limit is not supported. See `src/config.rs` for exact supported ranges and defaults.
