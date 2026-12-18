//! Client for an Apache Tika server: the OCR half of content extraction.
//!
//! Optional, off by default (`OXICLOUD_CONTENT_EXTRACTOR=tika` turns it on
//! for the server, each organization then decides for itself). Tika is
//! Apache-2.0 and runs as its own service, so nothing of it is linked into
//! this binary. Design: `docs/architecture/content-extraction.md`.
//!
//! **One request per file**: `PUT /rmeta/text` with the file's bytes. The
//! answer is a JSON array, one object per document (the file, then each
//! embedded part), and the same endpoint and shape serve Tika 3 and Tika 4;
//! only the key names differ (`X-TIKA:content` in 3, `tk:content` in 4).
//! With Tesseract installed (the `-full` images) Tika OCRs images and
//! text-poor PDF pages by itself: no per-request OCR switch is needed, and
//! Tika 4 no longer accepts one.
//!
//! **Outcomes are kept apart**, because they lead to different things in
//! the worker (AGENTS.md, Resilience: a read failure is never proof that
//! data is absent):
//! * [`TikaOutcome::Text`] / [`TikaOutcome::Empty`] / [`TikaOutcome::Failed`] /
//!   [`TikaOutcome::TooLarge`] are about THIS file, and are recorded;
//! * [`TikaOutcome::Unavailable`] is about Tika (down, overloaded, wrong
//!   address): nothing is recorded and the file is retried later.
//!
//! A parse failure comes back as HTTP 200 with an exception key instead of
//! content; only that key tells it apart from a file without text. A
//! timeout is a failure of the file only if Tika still answers its version
//! afterwards; if it does not, Tika is down or hung and the file is not to
//! blame.
//!
//! The client never goes through an HTTP proxy from the environment: Tika
//! receives file contents in plaintext and belongs on the same host or a
//! private network, not behind a forward proxy.

use std::time::Duration;

use bytes::Bytes;
use reqwest::StatusCode;
use serde_json::{Map, Value};

use super::text_extractor::normalize_and_cap;

/// How long Tika may take to answer `GET /version`. It answers that even
/// while it is busy with a hard file.
const PROBE_TIMEOUT: Duration = Duration::from_secs(5);

/// How long connecting may take.
const CONNECT_TIMEOUT: Duration = Duration::from_secs(5);

/// Least response size accepted, whatever the text cap.
const MIN_RESPONSE_CAP: usize = 16 * 1024 * 1024;

/// Content keys, Tika 4 first.
const CONTENT_KEYS: &[&str] = &["tk:content", "X-TIKA:content"];

/// Parse-failure keys on the container document, Tika 4 first.
const EXCEPTION_KEYS: &[&str] = &[
    "tk:exception:container-exception",
    "X-TIKA:EXCEPTION:container_exception",
];

/// What became of one file.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum TikaOutcome {
    /// Usable text (whitespace-normalized, capped).
    Text(String),
    /// Tika read the file and found no text.
    Empty,
    /// Tika could not read this file (broken, encrypted, took too long
    /// while Tika stayed up). Recorded; not retried for this extractor
    /// version.
    Failed(String),
    /// Tika refused the size, or its answer is bigger than this server
    /// takes in. Recorded as too large: indexed by name only.
    TooLarge,
    /// Tika is down, overloaded or misconfigured. Nothing is recorded; the
    /// file is retried later.
    Unavailable(String),
}

pub struct TikaClient {
    http: reqwest::Client,
    base: String,
    timeout: Duration,
}

impl TikaClient {
    /// `base_url` without a trailing slash (`http://127.0.0.1:9998`).
    pub fn new(base_url: &str, timeout: Duration) -> Result<Self, String> {
        let http = reqwest::Client::builder()
            .no_proxy()
            .connect_timeout(CONNECT_TIMEOUT)
            .build()
            .map_err(|e| format!("tika client: {e}"))?;
        Ok(Self {
            http,
            base: base_url.trim_end_matches('/').to_owned(),
            timeout,
        })
    }

    /// Extract the text of one file. `max_text_bytes` caps the text kept.
    pub async fn extract(&self, bytes: Bytes, max_text_bytes: usize) -> TikaOutcome {
        let sent = self
            .http
            .put(format!("{}/rmeta/text", self.base))
            .header(reqwest::header::ACCEPT, "application/json")
            .timeout(self.timeout)
            .body(bytes)
            .send()
            .await;
        let response = match sent {
            Ok(response) => response,
            Err(e) if e.is_timeout() => return self.after_timeout().await,
            Err(e) => return TikaOutcome::Unavailable(format!("request failed: {e}")),
        };

        let status = response.status();
        match status {
            StatusCode::OK => {}
            StatusCode::PAYLOAD_TOO_LARGE => return TikaOutcome::TooLarge,
            // Tika's own answers about a file it cannot take.
            StatusCode::UNSUPPORTED_MEDIA_TYPE | StatusCode::UNPROCESSABLE_ENTITY => {
                return TikaOutcome::Failed(format!("tika answered {status}"));
            }
            StatusCode::TOO_MANY_REQUESTS
            | StatusCode::BAD_GATEWAY
            | StatusCode::SERVICE_UNAVAILABLE
            | StatusCode::GATEWAY_TIMEOUT => {
                return TikaOutcome::Unavailable(format!("tika answered {status}"));
            }
            s if s.is_server_error() => {
                // A crash while parsing this file, or Tika itself broken:
                // the version probe tells which.
                return if self.probe().await {
                    TikaOutcome::Failed(format!("tika answered {status}"))
                } else {
                    TikaOutcome::Unavailable(format!(
                        "tika answered {status} and does not answer /version"
                    ))
                };
            }
            // 401/403/404/405 and the like: the address or credentials are
            // wrong. Not the file's fault, so never recorded against it.
            _ => {
                return TikaOutcome::Unavailable(format!(
                    "tika answered {status}: check OXICLOUD_TIKA_URL"
                ));
            }
        }

        let cap = response_cap(max_text_bytes);
        let mut response = response;
        let mut body: Vec<u8> = Vec::new();
        loop {
            match response.chunk().await {
                Ok(Some(chunk)) => {
                    if body.len() + chunk.len() > cap {
                        return TikaOutcome::TooLarge;
                    }
                    body.extend_from_slice(&chunk);
                }
                Ok(None) => break,
                Err(e) if e.is_timeout() => return self.after_timeout().await,
                Err(e) => return TikaOutcome::Unavailable(format!("reading the answer: {e}")),
            }
        }
        parse_rmeta(&body, max_text_bytes)
    }

    /// Whether Tika answers `GET /version`.
    pub async fn probe(&self) -> bool {
        matches!(
            self.http
                .get(format!("{}/version", self.base))
                .timeout(PROBE_TIMEOUT)
                .send()
                .await,
            Ok(r) if r.status().is_success()
        )
    }

    /// The file ran out of time. Tika still answering means the file is
    /// what is slow: a failure of the file (a retry would take as long
    /// again). Tika not answering means it is down or hung.
    async fn after_timeout(&self) -> TikaOutcome {
        if self.probe().await {
            TikaOutcome::Failed(format!(
                "took longer than {} s (OXICLOUD_TIKA_TIMEOUT_SECS)",
                self.timeout.as_secs()
            ))
        } else {
            TikaOutcome::Unavailable("timed out and does not answer /version".to_owned())
        }
    }
}

/// The most response bytes taken in: JSON-escaped text runs larger than
/// the text, so well above the text cap, with a floor.
fn response_cap(max_text_bytes: usize) -> usize {
    max_text_bytes.saturating_mul(16).max(MIN_RESPONSE_CAP)
}

fn first_string(entry: &Map<String, Value>, keys: &[&str]) -> Option<String> {
    keys.iter().find_map(|k| match entry.get(*k)? {
        Value::String(s) => Some(s.clone()),
        Value::Array(values) => values.iter().find_map(|v| v.as_str().map(str::to_owned)),
        _ => None,
    })
}

/// Turn a `/rmeta/text` answer into an outcome.
///
/// The text is every document's content in order (the file, then its
/// embedded parts: pages rendered for OCR, attachments, pictures in a
/// Word file). A parse failure of the file itself is the
/// container-exception key on the first entry; failures of embedded parts
/// are left alone, as the rest of the file still counts.
pub fn parse_rmeta(body: &[u8], max_text_bytes: usize) -> TikaOutcome {
    let entries: Vec<Map<String, Value>> = match serde_json::from_slice(body) {
        Ok(entries) => entries,
        Err(e) => return TikaOutcome::Failed(format!("unreadable tika answer: {e}")),
    };
    let Some(container) = entries.first() else {
        // A file with content always yields metadata: none means Tika
        // failed on it without saying so.
        return TikaOutcome::Failed("tika answered no metadata".to_owned());
    };
    if let Some(trace) = first_string(container, EXCEPTION_KEYS) {
        // A Java stack trace; its first line names the cause.
        let cause = trace.lines().next().unwrap_or_default().trim().to_owned();
        return TikaOutcome::Failed(cause);
    }

    let mut text = String::new();
    for entry in &entries {
        if let Some(content) = first_string(entry, CONTENT_KEYS) {
            if !text.is_empty() {
                text.push('\n');
            }
            text.push_str(&content);
            if text.len() > max_text_bytes.saturating_mul(2) {
                break;
            }
        }
    }
    let text = normalize_and_cap(&text, max_text_bytes);
    if text.is_empty() {
        TikaOutcome::Empty
    } else {
        TikaOutcome::Text(text)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    use axum::Router;
    use axum::http::StatusCode as AxStatus;
    use axum::routing::{get, put};

    // ── Parsing: the shapes the two Tika generations really return ─────
    // (recorded from apache/tika:4.3.0-full and 3.4.0.0-full, trimmed).

    #[test]
    fn tika4_content_is_read() {
        let body = br#"[{"Content-Type":"image/png","tk:content":"\n\n\nInvoice quokkacanary 4471\n\nScanned for OCR testing\n\n"}]"#;
        assert_eq!(
            parse_rmeta(body, 1024),
            TikaOutcome::Text("Invoice quokkacanary 4471 Scanned for OCR testing".into())
        );
    }

    #[test]
    fn tika3_content_is_read() {
        let body =
            br#"[{"Content-Type":"image/png","X-TIKA:content":"\nInvoice quokkacanary 4471\n"}]"#;
        assert_eq!(
            parse_rmeta(body, 1024),
            TikaOutcome::Text("Invoice quokkacanary 4471".into())
        );
    }

    /// The pin for the one case a status code cannot tell: Tika answers a
    /// file it failed to parse with HTTP 200 and no text. Read as "no
    /// text", a broken file would look like an empty one; it is a failure.
    #[test]
    fn a_parse_failure_is_a_failure_not_an_empty_file() {
        for body in [
            &br#"[{"tk:exception:container-exception":"org.apache.tika.exception.TikaException: TIKA-198: Illegal IOException\n\tat x","Content-Type":"application/pdf"}]"#[..],
            &br#"[{"X-TIKA:EXCEPTION:container_exception":"java.io.IOException: Missing root object\n\tat y","X-TIKA:content":""}]"#[..],
        ] {
            match parse_rmeta(body, 1024) {
                TikaOutcome::Failed(cause) => assert!(!cause.contains('\n'), "{cause}"),
                other => panic!("expected Failed, got {other:?}"),
            }
        }
    }

    #[test]
    fn embedded_parts_add_their_text_and_their_failures_do_not_fail_the_file() {
        let body = br#"[
            {"tk:content":"cover letter"},
            {"tk:content":"scanned page two","tk:exception:embedded-exception":"x"},
            {"X-TIKA:EXCEPTION:embedded_exception":"y"}
        ]"#;
        assert_eq!(
            parse_rmeta(body, 1024),
            TikaOutcome::Text("cover letter scanned page two".into())
        );
    }

    #[test]
    fn no_text_is_empty_and_no_metadata_is_a_failure() {
        assert_eq!(
            parse_rmeta(
                br#"[{"Content-Type":"image/png","tk:content":"\n\n\n"}]"#,
                1024
            ),
            TikaOutcome::Empty
        );
        assert_eq!(
            parse_rmeta(br#"[{"Content-Type":"image/png"}]"#, 1024),
            TikaOutcome::Empty
        );
        assert!(matches!(parse_rmeta(b"[]", 1024), TikaOutcome::Failed(_)));
        assert!(matches!(
            parse_rmeta(b"<html>", 1024),
            TikaOutcome::Failed(_)
        ));
    }

    #[test]
    fn text_is_capped() {
        let words = "palabra ".repeat(500);
        let body = serde_json::to_vec(&serde_json::json!([{ "tk:content": words }])).unwrap();
        match parse_rmeta(&body, 64) {
            TikaOutcome::Text(t) => assert!(t.len() <= 64 && t.ends_with("palabra")),
            other => panic!("expected Text, got {other:?}"),
        }
    }

    // ── Wire: a fake Tika on a loopback port ───────────────────────────

    async fn serve(app: Router) -> String {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
        format!("http://{addr}")
    }

    fn client(base: &str, timeout: Duration) -> TikaClient {
        TikaClient::new(base, timeout).unwrap()
    }

    #[tokio::test]
    async fn the_file_goes_to_rmeta_text_and_its_text_comes_back() {
        let app = Router::new().route(
            "/rmeta/text",
            put(|body: axum::body::Bytes| async move {
                assert_eq!(&body[..], b"PNG BYTES");
                r#"[{"tk:content":"quokkacanary"}]"#
            }),
        );
        let base = serve(app).await;
        assert_eq!(
            client(&base, Duration::from_secs(5))
                .extract(Bytes::from_static(b"PNG BYTES"), 1024)
                .await,
            TikaOutcome::Text("quokkacanary".into())
        );
    }

    /// The resilience pin: Tika being away must never be recorded as
    /// "this file has no text". Nothing listening, an overloaded Tika and
    /// a wrong address are all `Unavailable`, which the worker retries.
    #[tokio::test]
    async fn tika_away_is_unavailable_never_a_verdict_on_the_file() {
        // Nothing listens on this port (bound, then dropped).
        let port = {
            let l = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
            l.local_addr().unwrap().port()
        };
        let down = client(&format!("http://127.0.0.1:{port}"), Duration::from_secs(2));
        assert!(matches!(
            down.extract(Bytes::from_static(b"x"), 1024).await,
            TikaOutcome::Unavailable(_)
        ));

        let app = Router::new()
            .route(
                "/rmeta/text",
                put(|| async { (AxStatus::SERVICE_UNAVAILABLE, "busy") }),
            )
            .route("/version", get(|| async { "Apache Tika 4.3.0" }));
        let busy = client(&serve(app).await, Duration::from_secs(5));
        assert!(matches!(
            busy.extract(Bytes::from_static(b"x"), 1024).await,
            TikaOutcome::Unavailable(_)
        ));

        // Wrong path or address: 404 from something that is not Tika.
        let wrong = client(&serve(Router::new()).await, Duration::from_secs(5));
        assert!(matches!(
            wrong.extract(Bytes::from_static(b"x"), 1024).await,
            TikaOutcome::Unavailable(_)
        ));
    }

    /// A timeout blames the file only when Tika still answers its version.
    #[tokio::test]
    async fn a_timeout_is_the_files_failure_only_while_tika_answers() {
        let slow_but_up = Router::new()
            .route(
                "/rmeta/text",
                put(|| async {
                    tokio::time::sleep(Duration::from_secs(5)).await;
                    "[]"
                }),
            )
            .route("/version", get(|| async { "Apache Tika 4.3.0" }));
        let up = client(&serve(slow_but_up).await, Duration::from_millis(300));
        assert!(matches!(
            up.extract(Bytes::from_static(b"x"), 1024).await,
            TikaOutcome::Failed(_)
        ));

        let hung = Router::new().route(
            "/rmeta/text",
            put(|| async {
                tokio::time::sleep(Duration::from_secs(5)).await;
                "[]"
            }),
        );
        let down = client(&serve(hung).await, Duration::from_millis(300));
        assert!(matches!(
            down.extract(Bytes::from_static(b"x"), 1024).await,
            TikaOutcome::Unavailable(_)
        ));
    }

    #[tokio::test]
    async fn file_specific_refusals_are_recorded() {
        let app = Router::new()
            .route(
                "/rmeta/text",
                put(|body: axum::body::Bytes| async move {
                    match &body[..] {
                        b"big" => AxStatus::PAYLOAD_TOO_LARGE,
                        b"locked" => AxStatus::UNPROCESSABLE_ENTITY,
                        _ => AxStatus::INTERNAL_SERVER_ERROR,
                    }
                }),
            )
            .route("/version", get(|| async { "Apache Tika 4.3.0" }));
        let tika = client(&serve(app).await, Duration::from_secs(5));
        assert_eq!(
            tika.extract(Bytes::from_static(b"big"), 1024).await,
            TikaOutcome::TooLarge
        );
        assert!(matches!(
            tika.extract(Bytes::from_static(b"locked"), 1024).await,
            TikaOutcome::Failed(_)
        ));
        // 500 while /version answers: Tika crashed on this file.
        assert!(matches!(
            tika.extract(Bytes::from_static(b"crash"), 1024).await,
            TikaOutcome::Failed(_)
        ));
    }

    #[tokio::test]
    async fn an_answer_over_the_cap_is_too_large() {
        let huge = "x".repeat(MIN_RESPONSE_CAP + 1);
        let app = Router::new().route("/rmeta/text", put(move || async move { huge }));
        let tika = client(&serve(app).await, Duration::from_secs(10));
        assert_eq!(
            tika.extract(Bytes::from_static(b"x"), 1024).await,
            TikaOutcome::TooLarge
        );
    }
}
