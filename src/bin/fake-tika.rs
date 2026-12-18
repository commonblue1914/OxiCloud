//! A stand-in for an Apache Tika server, for the test suites.
//!
//! The multi-tenant gate (`tests/multitenant/run.sh`, step 90) runs the
//! server with `OXICLOUD_CONTENT_EXTRACTOR=tika` against this, to prove
//! what a real Tika cannot show: which files were SENT (an organization
//! with OCR off must send none), and that an outage is retried rather
//! than recorded as "no text". `tests/ocr/real-tika.sh` checks the same
//! client against the real Apache Tika images.
//!
//! It speaks the one exchange the server uses:
//! * `GET /version` → a version line;
//! * `PUT /rmeta/text` → a Tika 4 style answer, `[{"tk:content": …}]`.
//!   The "recognised text" is whatever follows the marker `OCRTEXT:` in
//!   the uploaded bytes, up to the end of that line (so a fixture PNG can
//!   carry it in a text chunk); no marker, no text.
//!
//! Each `PUT` appends one line to the log file: the body's length and
//! BLAKE3 hash. Nothing else of the body is kept.
//!
//! Usage: `FAKE_TIKA_PORT=19998 FAKE_TIKA_LOG=/tmp/tika.log fake-tika`

use std::io::Write;
use std::sync::Arc;

use axum::Router;
use axum::body::Bytes;
use axum::extract::State;
use axum::routing::{get, put};

const MARKER: &[u8] = b"OCRTEXT:";

fn recognised_text(body: &[u8]) -> String {
    let Some(start) = body.windows(MARKER.len()).position(|w| w == MARKER) else {
        return String::new();
    };
    let rest = &body[start + MARKER.len()..];
    let end = rest
        .iter()
        .position(|&b| b == b'\n' || b == 0 || !(b.is_ascii_graphic() || b == b' '))
        .unwrap_or(rest.len());
    String::from_utf8_lossy(&rest[..end]).trim().to_owned()
}

async fn rmeta(State(log): State<Arc<String>>, body: Bytes) -> String {
    let line = format!("{} {}\n", body.len(), blake3::hash(&body).to_hex());
    if let Ok(mut f) = std::fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(log.as_str())
    {
        let _ = f.write_all(line.as_bytes());
    }
    serde_json::json!([{
        "Content-Type": "application/octet-stream",
        "tk:content": recognised_text(&body),
    }])
    .to_string()
}

#[tokio::main]
async fn main() {
    let port: u16 = std::env::var("FAKE_TIKA_PORT")
        .ok()
        .and_then(|p| p.parse().ok())
        .unwrap_or(19998);
    let log = Arc::new(std::env::var("FAKE_TIKA_LOG").unwrap_or_else(|_| "fake-tika.log".into()));
    let app = Router::new()
        .route(
            "/version",
            get(|| async { "Apache Tika 4.3.0 (test stand-in)" }),
        )
        .route("/rmeta/text", put(rmeta))
        .with_state(log);
    let listener = tokio::net::TcpListener::bind(("127.0.0.1", port))
        .await
        .unwrap_or_else(|e| panic!("fake-tika: cannot listen on 127.0.0.1:{port}: {e}"));
    axum::serve(listener, app).await.expect("fake-tika: server");
}
