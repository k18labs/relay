use relay::config::Config;

const VALID: &str = r#"
[server]
listen = "127.0.0.1:0"
max_connections = 32
tls = false

[[routes]]
host = "example.org"
path = "/"
upstream = "http://127.0.0.1:3000"
"#;

#[test]
fn accepts_a_valid_configuration() {
    let config = Config::parse(VALID).expect("valid config");
    assert_eq!(config.routes.len(), 1);
    assert_eq!(config.server.workers, 2);
}

#[test]
fn accepts_an_explicit_worker_count_within_bounds() {
    let input = VALID.replace("max_connections = 32", "max_connections = 32\nworkers = 4");
    let config = Config::parse(&input).expect("valid worker count");
    assert_eq!(config.server.workers, 4);
}

#[test]
fn rejects_worker_counts_outside_supported_bounds() {
    for workers in [0, 65] {
        let input = VALID.replace(
            "max_connections = 32",
            &format!("max_connections = 32\nworkers = {workers}"),
        );
        assert!(Config::parse(&input).is_err(), "workers={workers}");
    }
}

#[test]
fn rejects_unknown_fields() {
    let input = format!("{VALID}\n[server]\nadmin = true\n");
    assert!(Config::parse(&input).is_err());
}

#[test]
fn rejects_equal_host_and_path_routes() {
    let input = format!(
        "{VALID}\n[[routes]]\nhost = \"example.org\"\npath = \"/\"\nupstream = \"http://127.0.0.1:3001\"\n"
    );
    assert!(Config::parse(&input).is_err());
}

#[test]
fn rejects_unsupported_upstream_schemes() {
    let input = VALID.replace("http://", "ftp://");
    assert!(Config::parse(&input).is_err());
}

#[test]
fn rejects_an_upstream_port_outside_the_tcp_range() {
    let input = VALID.replace("127.0.0.1:3000", "127.0.0.1:65536");
    assert!(Config::parse(&input).is_err());
}

#[test]
fn rejects_an_upstream_with_an_empty_explicit_port() {
    let input = VALID.replace("127.0.0.1:3000", "127.0.0.1:");
    assert!(Config::parse(&input).is_err());
}

#[test]
fn rejects_invalid_route_host_syntax() {
    let input = VALID.replace("example.org", "example..org");
    assert!(Config::parse(&input).is_err());
}

#[test]
fn rejects_more_than_one_trailing_dns_dot() {
    let input = VALID.replace("example.org", "example.org..");
    assert!(Config::parse(&input).is_err());
}

#[test]
fn rejects_a_zero_request_body_limit() {
    let input = format!("{VALID}\n[limits]\nmax_body_bytes = 0\n");
    assert!(Config::parse(&input).is_err());
}

#[test]
fn rejects_a_zero_request_body_timeout() {
    let input = format!("{VALID}\n[limits]\nrequest_body_timeout_ms = 0\n");
    assert!(Config::parse(&input).is_err());
}

#[test]
fn rejects_request_body_timeouts_over_one_hour() {
    for timeout in [3_600_001, u64::MAX] {
        let input = format!("{VALID}\n[limits]\nrequest_body_timeout_ms = {timeout}\n");
        assert!(Config::parse(&input).is_err(), "timeout={timeout}");
    }
}

#[test]
fn defaults_response_body_timeout_to_one_hour() {
    let config = Config::parse(VALID).expect("valid config");
    assert_eq!(config.limits.response_body_timeout_ms, 3_600_000);
}

#[test]
fn accepts_response_body_timeout_up_to_one_day() {
    let input = format!("{VALID}\n[limits]\nresponse_body_timeout_ms = 86400000\n");
    let config = Config::parse(&input).expect("bounded response body timeout");
    assert_eq!(config.limits.response_body_timeout_ms, 86_400_000);
}

#[test]
fn rejects_response_body_timeouts_outside_supported_bounds() {
    for timeout in [0, 86_400_001, u64::MAX] {
        let input = format!("{VALID}\n[limits]\nresponse_body_timeout_ms = {timeout}\n");
        assert!(
            Config::parse(&input).is_err(),
            "response_body_timeout_ms={timeout}"
        );
    }
}

#[test]
fn accepts_a_bounded_http2_stream_limit() {
    let input = format!("{VALID}\n[limits]\nmax_concurrent_streams_per_connection = 32\n");
    assert!(Config::parse(&input).is_ok());
}

#[test]
fn rejects_http2_stream_limits_outside_supported_bounds() {
    for limit in [0, 1025] {
        let input = format!("{VALID}\n[limits]\nmax_concurrent_streams_per_connection = {limit}\n");
        assert!(Config::parse(&input).is_err(), "limit={limit}");
    }
}

#[test]
fn accepts_verified_https_upstream_origins() {
    let input = VALID.replace("http://", "https://");
    assert!(Config::parse(&input).is_ok());
}

#[test]
fn requires_server_certificate_and_private_key_together() {
    let input = format!(
        "{}\n[tls]\ncertificate = \"server.pem\"\n",
        VALID.replace("tls = false", "tls = true")
    );
    assert!(Config::parse(&input).is_err());
}

#[test]
fn tls_is_enabled_by_default_and_requires_credentials() {
    let input = VALID.replace("tls = false\n", "");
    assert!(Config::parse(&input).is_err());
}

#[test]
fn selects_the_longest_path_prefix_on_a_segment_boundary() {
    let input = format!(
        "{VALID}\n[[routes]]\nhost = \"example.org\"\npath = \"/api\"\nupstream = \"http://127.0.0.1:3001\"\n"
    );
    let config = Config::parse(&input).expect("valid routes");
    assert_eq!(
        config.route("example.org", "/api/users").unwrap().path,
        "/api"
    );
    assert_eq!(config.route("example.org", "/apix").unwrap().path, "/");
    assert_eq!(
        config
            .route("example.org", "/api/.well-known/service")
            .unwrap()
            .path,
        "/api"
    );
}

#[test]
fn rejects_ambiguous_configured_route_paths() {
    for path in [
        "/api/../admin",
        "/api/%2e%2e/admin",
        "/api/%2fadmin",
        "/api//admin",
        r"/api\admin",
    ] {
        let input = VALID.replace("path = \"/\"", &format!("path = {path:?}"));
        assert!(Config::parse(&input).is_err(), "path={path}");
    }
}

#[test]
fn does_not_route_ambiguous_request_paths() {
    let config = Config::parse(VALID).expect("valid config");
    for path in [
        "/allowed/../sensitive",
        "/allowed/%2e%2e/sensitive",
        "/allowed/%2fsensitive",
        "/allowed/%5csensitive",
        "/allowed/%252e%252e/sensitive",
        "/allowed//sensitive",
        r"/allowed\..\sensitive",
        "/%61dmin",
    ] {
        assert!(config.route("example.org", path).is_none(), "path={path}");
    }
}
