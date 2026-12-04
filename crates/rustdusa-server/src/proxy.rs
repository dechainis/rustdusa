//! Forwarding to Medusa: method, path, query, headers and body go through unchanged, and so does
//! the answer, apart from hop-by-hop headers.

use axum::{
    body::Body,
    extract::Request,
    http::{HeaderMap, HeaderName, StatusCode, header},
    response::{IntoResponse, Response},
};

const HOP_BY_HOP: [HeaderName; 5] = [
    header::CONNECTION,
    header::TRANSFER_ENCODING,
    header::UPGRADE,
    header::TE,
    header::TRAILER,
];

pub struct Upstream {
    base: String,
    client: reqwest::Client,
}

impl Upstream {
    pub fn new(base: &str) -> Self {
        let client = reqwest::Client::builder()
            .redirect(reqwest::redirect::Policy::none())
            .build()
            .expect("http client");
        Upstream {
            base: base.trim_end_matches('/').to_string(),
            client,
        }
    }

    pub async fn forward(&self, req: Request<Body>) -> Response {
        log_fallback(&req);
        match self.try_forward(req).await {
            Ok(res) => res,
            Err(err) => {
                eprintln!("rustdusa: upstream error: {err}");
                (StatusCode::BAD_GATEWAY, "upstream unavailable").into_response()
            }
        }
    }

    async fn try_forward(
        &self,
        req: Request<Body>,
    ) -> Result<Response, Box<dyn std::error::Error>> {
        let (parts, body) = req.into_parts();
        let path = parts.uri.path_and_query().map_or("/", |p| p.as_str());
        let url = format!("{}{}", self.base, path);
        let body = axum::body::to_bytes(body, usize::MAX).await?;

        let mut headers = strip(&parts.headers);
        headers.remove(header::HOST);
        let upstream = self
            .client
            .request(parts.method, url)
            .headers(headers)
            .body(body)
            .send()
            .await?;

        let status = upstream.status();
        let headers = strip(upstream.headers());
        let bytes = upstream.bytes().await?;
        let mut res = Response::new(Body::from(bytes));
        *res.status_mut() = status;
        *res.headers_mut() = headers;
        Ok(res)
    }
}

/// One line per request forwarded to Medusa, in the file `RUST_ANYTHING_FALLBACK_LOG` names (set
/// by `rust-anything app replay`, which turns it into the fallback rate).
fn log_fallback(req: &Request<Body>) {
    use std::io::Write;
    if let Ok(path) = std::env::var("RUST_ANYTHING_FALLBACK_LOG")
        && let Ok(mut f) = std::fs::OpenOptions::new()
            .create(true)
            .append(true)
            .open(path)
    {
        let _ = writeln!(f, "{} {}", req.method(), req.uri().path());
    }
}

fn strip(headers: &HeaderMap) -> HeaderMap {
    let mut out = headers.clone();
    for h in HOP_BY_HOP {
        out.remove(h);
    }
    out.remove("keep-alive");
    out.remove(header::CONTENT_LENGTH);
    out
}
