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

    /// A GET rustdusa makes to Medusa itself (not a forwarded request, so not logged as a
    /// fallback): its JSON answer, or `None` on any error or a status other than 200.
    pub async fn get_json(&self, path: &str) -> Option<serde_json::Value> {
        let res = self
            .client
            .get(format!("{}{}", self.base, path))
            .send()
            .await
            .ok()?;
        if res.status() != StatusCode::OK {
            return None;
        }
        serde_json::from_slice(&res.bytes().await.ok()?).ok()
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
        // A request that came without a body goes on without one: Medusa's body parser answers
        // differently to `content-length: 0` (an empty body) and to no body at all.
        let bodyless = body.is_empty()
            && !parts.headers.contains_key(header::CONTENT_LENGTH)
            && !parts.headers.contains_key(header::TRANSFER_ENCODING);
        let mut request = self.client.request(parts.method, url).headers(headers);
        if !bodyless {
            if let Some(len) = parts.headers.get(header::CONTENT_LENGTH) {
                request = request.header(header::CONTENT_LENGTH, len);
            }
            request = request.body(body);
        }
        let upstream = request.send().await?;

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
