//! Farga persistence — SessionGraph load/save over HTTP.
//!
//! Uses Farga's generic KV store (`PUT`/`GET /kv/*path`), namespaced under
//! `graphs/<session_id>`. Previously targeted a `/nodes` endpoint that was
//! never actually implemented on Farga's server (confirmed live: every call
//! 404'd) — every save/load was silently a no-op, since both are
//! non-fatal-by-design. That meant no SessionGraph had ever actually
//! persisted across a call boundary; `load_graph` always fell back to a
//! fresh empty graph. `graphs/` as a namespace also means
//! `GET /kv/graphs` lists every known graph's session_id, which a future
//! garbage-collection pass needs to enumerate what to sweep.
//!
//! All calls remain non-fatal: errors are logged with `tracing::warn!` and
//! the caller continues with a fallback value (empty graph on load, silent
//! drop on save).

use crate::graph::SessionGraph;

/// Percent-encode a session_id (Matrix room IDs contain `!` and `:`) for use
/// as a URL path segment. Minimal — only encodes the characters that would
/// otherwise break path parsing or be misinterpreted.
fn encode_path_segment(s: &str) -> String {
    s.chars()
        .map(|c| match c {
            '!' | '#' | ':' | '/' | '?' | '&' | '=' | '+' | ' ' | '%' => {
                format!("%{:02X}", c as u32)
            }
            _ => c.to_string(),
        })
        .collect()
}

/// Render an error with its full `source()` chain, e.g.
/// `error sending request for url (...): client error (Connect): tcp connect error: Connection refused (os error 111)`.
/// A bare `reqwest::Error` Display hides the root cause (refused, DNS, reset, TLS, timeout).
pub(crate) fn error_chain(e: &(dyn std::error::Error + 'static)) -> String {
    let mut out = e.to_string();
    let mut src = e.source();
    while let Some(s) = src {
        out.push_str(": ");
        out.push_str(&s.to_string());
        src = s.source();
    }
    out
}

/// Default connect timeout for Farga calls. Farga is in-cluster, so a healthy connect is
/// milliseconds; 3 s tolerates a busy node without stalling a session.
pub const DEFAULT_CONNECT_TIMEOUT_SECS: u64 = 3;
/// Default total request timeout. The payload is one JSON graph; 10 s is generous for a
/// healthy Farga and short enough that a hung one cannot stall a session's end or resume.
pub const DEFAULT_TIMEOUT_SECS: u64 = 10;
pub const CONNECT_TIMEOUT_ENV: &str = "AMASSADA_FARGA_CONNECT_TIMEOUT_SECS";
pub const TIMEOUT_ENV: &str = "AMASSADA_FARGA_TIMEOUT_SECS";

/// Parse a positive whole number of seconds; anything else (unset is fine) falls back to
/// `default`, warning when a value was provided but unusable.
pub(crate) fn parse_secs(raw: Option<&str>, default: u64, var: &str) -> u64 {
    match raw.map(str::trim) {
        None | Some("") => default,
        Some(v) => match v.parse::<u64>() {
            Ok(n) if n > 0 => n,
            _ => {
                tracing::warn!("{}='{}' is not a positive integer; using default {}s", var, v, default);
                default
            }
        },
    }
}

/// HTTP client for Farga calls with explicit connect + total timeouts.
pub(crate) fn client_with(connect: std::time::Duration, total: std::time::Duration) -> reqwest::Client {
    reqwest::Client::builder()
        .connect_timeout(connect)
        .timeout(total)
        .build()
        .unwrap_or_else(|e| {
            tracing::warn!("farga: could not build HTTP client with timeouts ({}); using defaults", error_chain(&e));
            reqwest::Client::new()
        })
}

fn default_client() -> reqwest::Client {
    let connect = parse_secs(std::env::var(CONNECT_TIMEOUT_ENV).ok().as_deref(), DEFAULT_CONNECT_TIMEOUT_SECS, CONNECT_TIMEOUT_ENV);
    let total = parse_secs(std::env::var(TIMEOUT_ENV).ok().as_deref(), DEFAULT_TIMEOUT_SECS, TIMEOUT_ENV);
    client_with(std::time::Duration::from_secs(connect), std::time::Duration::from_secs(total))
}

/// PUT the SessionGraph into Farga's KV store at `graphs/<session_id>`.
///
/// On any error the problem is logged and the function returns normally so
/// the caller is not interrupted.
pub async fn save_graph(base_url: &str, session_id: &str, graph: &SessionGraph) {
    save_graph_with(&default_client(), base_url, session_id, graph).await
}

pub(crate) async fn save_graph_with(client: &reqwest::Client, base_url: &str, session_id: &str, graph: &SessionGraph) {
    let value = match serde_json::to_value(graph) {
        Ok(v) => v,
        Err(e) => {
            tracing::warn!("farga: failed to serialize SessionGraph (non-fatal): {}", e);
            return;
        }
    };

    let url = format!(
        "{}/kv/graphs/{}",
        base_url.trim_end_matches('/'),
        encode_path_segment(session_id)
    );
    let body = serde_json::json!({ "value": value });

    match client.put(&url).json(&body).send().await {
        Ok(resp) if resp.status().is_success() => {
            tracing::debug!("farga: saved SessionGraph for session {}", session_id);
        }
        Ok(resp) => {
            tracing::warn!(
                "farga: PUT {} returned {} (non-fatal)",
                url,
                resp.status()
            );
        }
        Err(e) => {
            tracing::warn!("farga: PUT {} failed: {} (non-fatal)", url, error_chain(&e));
        }
    }
}

/// GET a previously persisted `SessionGraph` for `session_id` from
/// `graphs/<session_id>` in Farga's KV store.
///
/// 404 → treated as "not found" (first run for this session), returns `None`.
/// Any other error → logged, returns `None`.
pub async fn load_graph(base_url: &str, session_id: &str) -> Option<SessionGraph> {
    load_graph_with(&default_client(), base_url, session_id).await
}

pub(crate) async fn load_graph_with(client: &reqwest::Client, base_url: &str, session_id: &str) -> Option<SessionGraph> {
    let url = format!(
        "{}/kv/graphs/{}",
        base_url.trim_end_matches('/'),
        encode_path_segment(session_id)
    );

    let resp = match client.get(&url).send().await {
        Ok(r) => r,
        Err(e) => {
            tracing::warn!("farga: GET {} failed: {} (non-fatal)", url, error_chain(&e));
            return None;
        }
    };

    if resp.status() == reqwest::StatusCode::NOT_FOUND {
        tracing::debug!("farga: no existing graph for session {} (first run)", session_id);
        return None;
    }

    if !resp.status().is_success() {
        tracing::warn!(
            "farga: GET {} returned {} (non-fatal)",
            url,
            resp.status()
        );
        return None;
    }

    let json: serde_json::Value = match resp.json().await {
        Ok(v) => v,
        Err(e) => {
            tracing::warn!("farga: failed to parse GET response: {} (non-fatal)", error_chain(&e));
            return None;
        }
    };

    let value = match json.get("value") {
        Some(v) => v,
        None => {
            tracing::warn!("farga: GET response has no 'value' field (non-fatal)");
            return None;
        }
    };

    match serde_json::from_value::<SessionGraph>(value.clone()) {
        Ok(g) => {
            tracing::debug!(
                "farga: loaded SessionGraph v{} for session {}",
                g.version,
                session_id
            );
            Some(g)
        }
        Err(e) => {
            tracing::warn!(
                "farga: failed to deserialize SessionGraph: {} (non-fatal)",
                e
            );
            None
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn encode_path_segment_escapes_matrix_room_id_chars() {
        let encoded = encode_path_segment("!abc123:occitane.guilhem");
        assert!(!encoded.contains('!'));
        assert!(!encoded.contains(':'));
        assert_eq!(encoded, "%21abc123%3Aoccitane.guilhem");
    }

    #[test]
    fn encode_path_segment_leaves_plain_ids_unchanged() {
        assert_eq!(encode_path_segment("session-uuid-1234"), "session-uuid-1234");
    }

    // ── error chain logging (#50) ────────────────────────────────────────────

    use std::io::Write;
    use std::sync::{Arc, Mutex};

    #[derive(Clone, Default)]
    struct LogBuf(Arc<Mutex<Vec<u8>>>);
    impl Write for LogBuf {
        fn write(&mut self, b: &[u8]) -> std::io::Result<usize> {
            self.0.lock().unwrap().extend_from_slice(b);
            Ok(b.len())
        }
        fn flush(&mut self) -> std::io::Result<()> { Ok(()) }
    }
    impl LogBuf {
        fn text(&self) -> String { String::from_utf8_lossy(&self.0.lock().unwrap()).into_owned() }
    }

    /// A base URL on localhost where nothing is listening (connection refused).
    fn closed_port_url() -> String {
        let l = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let port = l.local_addr().unwrap().port();
        drop(l);
        format!("http://127.0.0.1:{}", port)
    }

    fn capture_logs() -> (LogBuf, tracing::subscriber::DefaultGuard) {
        let buf = LogBuf::default();
        let w = buf.clone();
        let sub = tracing_subscriber::fmt()
            .with_writer(move || w.clone())
            .with_ansi(false)
            .with_max_level(tracing::Level::WARN)
            .finish();
        (buf, tracing::subscriber::set_default(sub))
    }

    #[test]
    fn error_chain_includes_every_source() {
        #[derive(Debug)]
        struct Inner;
        impl std::fmt::Display for Inner { fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result { write!(f, "root cause") } }
        impl std::error::Error for Inner {}
        #[derive(Debug)]
        struct Outer(Inner);
        impl std::fmt::Display for Outer { fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result { write!(f, "top level") } }
        impl std::error::Error for Outer { fn source(&self) -> Option<&(dyn std::error::Error + 'static)> { Some(&self.0) } }
        assert_eq!(error_chain(&Outer(Inner)), "top level: root cause");
    }

    #[tokio::test]
    async fn save_graph_failure_logs_root_cause() {
        let (buf, _guard) = capture_logs();
        save_graph(&closed_port_url(), "s1", &SessionGraph::new("s1")).await;
        let log = buf.text();
        assert!(log.contains("farga: PUT"), "log: {log}");
        // The top-level reqwest message alone is "error sending request for url (...)";
        // the connection-refused root cause must also be present.
        assert!(log.to_lowercase().contains("refused"), "root cause missing from log: {log}");
    }

    #[tokio::test]
    async fn load_graph_failure_logs_root_cause() {
        let (buf, _guard) = capture_logs();
        assert!(load_graph(&closed_port_url(), "s1").await.is_none());
        let log = buf.text();
        assert!(log.contains("farga: GET"), "log: {log}");
        assert!(log.to_lowercase().contains("refused"), "root cause missing from log: {log}");
    }

    // ── timeouts (#52) ───────────────────────────────────────────────────────

    #[test]
    fn parse_secs_uses_default_for_unset_blank_zero_and_garbage() {
        assert_eq!(parse_secs(None, 7, "X"), 7);
        assert_eq!(parse_secs(Some(""), 7, "X"), 7);
        assert_eq!(parse_secs(Some("  "), 7, "X"), 7);
        assert_eq!(parse_secs(Some("0"), 7, "X"), 7);
        assert_eq!(parse_secs(Some("-3"), 7, "X"), 7);
        assert_eq!(parse_secs(Some("abc"), 7, "X"), 7);
    }

    #[test]
    fn parse_secs_accepts_positive_override() {
        assert_eq!(parse_secs(Some("25"), 7, "X"), 25);
        assert_eq!(parse_secs(Some(" 4 "), 7, "X"), 4);
    }

    /// A server that accepts connections and never answers.
    async fn hanging_server_url() -> (String, tokio::task::JoinHandle<()>) {
        let l = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("http://{}", l.local_addr().unwrap());
        let h = tokio::spawn(async move {
            let mut held = Vec::new();
            while let Ok((sock, _)) = l.accept().await {
                held.push(sock); // keep open, never respond
            }
        });
        (url, h)
    }

    #[tokio::test]
    async fn save_graph_times_out_instead_of_hanging() {
        let (buf, _guard) = capture_logs();
        let (url, server) = hanging_server_url().await;
        let client = client_with(std::time::Duration::from_millis(200), std::time::Duration::from_millis(300));
        let started = std::time::Instant::now();
        tokio::time::timeout(
            std::time::Duration::from_secs(5),
            save_graph_with(&client, &url, "s1", &SessionGraph::new("s1")),
        ).await.expect("save_graph must return on its own, not hang");
        assert!(started.elapsed() < std::time::Duration::from_secs(3));
        assert!(buf.text().to_lowercase().contains("timed out"), "log: {}", buf.text());
        server.abort();
    }

    #[tokio::test]
    async fn load_graph_times_out_instead_of_hanging() {
        let (buf, _guard) = capture_logs();
        let (url, server) = hanging_server_url().await;
        let client = client_with(std::time::Duration::from_millis(200), std::time::Duration::from_millis(300));
        let got = tokio::time::timeout(
            std::time::Duration::from_secs(5),
            load_graph_with(&client, &url, "s1"),
        ).await.expect("load_graph must return on its own, not hang");
        assert!(got.is_none());
        assert!(buf.text().to_lowercase().contains("timed out"), "log: {}", buf.text());
        server.abort();
    }
}
