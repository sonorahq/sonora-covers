//! A temporary host for the covers Sonora puts on a Discord status. It takes uploads the way Uguu
//! does and keeps each picture in memory for three hours.

use std::collections::HashMap;
use std::io::{Read as _, Write as _};
use std::net::{SocketAddr, TcpStream};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use anyhow::{Context as _, Result};
use axum::body::Bytes;
use axum::extract::{DefaultBodyLimit, Multipart, Path, State};
use axum::http::{HeaderMap, StatusCode, header};
use axum::response::{IntoResponse as _, Response};
use axum::routing::{get, post};
use axum::{Json, Router};
use imagesize::ImageType;
use rand::distr::{Alphanumeric, SampleString as _};
use serde::Serialize;
use tokio::net::TcpListener;
use tracing_subscriber::EnvFilter;

/// The port the server listens on when `PORT` names none.
const PORT: u16 = 8080;
/// How long a cover is served after its upload. Sonora uploads it again after two and a half
/// hours.
const LIFETIME: Duration = Duration::from_secs(3 * 60 * 60);
/// The heaviest picture taken. Sonora sends at most 1 MiB.
const MAX_PICTURE: usize = 1 << 20;
/// The longest side of a picture taken, so the host carries covers and little else. Sonora sends
/// at most 512 pixels.
const MAX_SIDE: usize = 1024;
/// How much all kept covers may weigh together when `MAX_MEMORY` names no other number of bytes.
/// Past it the oldest covers go first.
const MAX_MEMORY: usize = 256 << 20;
/// How often covers past their lifetime are dropped.
const SWEEP: Duration = Duration::from_secs(60);
/// The length of the random part of a cover's name.
const NAME_LENGTH: usize = 12;

/// What every request handler shares.
struct Server {
    covers: Mutex<Covers>,
    /// The address covers are served under, from `PUBLIC_URL`, else taken from each upload's
    /// `Host`.
    public: Option<String>,
}

/// The covers being served, and their weight together.
struct Covers {
    by_name: HashMap<String, Cover>,
    weight: usize,
    limit: usize,
}

struct Cover {
    bytes: Bytes,
    kind: &'static str,
    at: Instant,
}

/// The answer to an upload, in the shape Uguu gives it so any client of Uguu works here.
#[derive(Serialize)]
struct Answer {
    success: bool,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    files: Vec<Uploaded>,
    #[serde(skip_serializing_if = "Option::is_none")]
    errorcode: Option<u16>,
    #[serde(skip_serializing_if = "Option::is_none")]
    description: Option<&'static str>,
}

#[derive(Serialize)]
struct Uploaded {
    filename: String,
    url: String,
    size: usize,
}

impl Covers {
    /// Keeps `cover` under `name`, dropping the oldest covers while the total weighs more than
    /// the limit.
    fn insert(&mut self, name: String, cover: Cover) {
        self.weight += cover.bytes.len();
        self.by_name.insert(name, cover);
        while self.weight > self.limit {
            let Some(oldest) = self
                .by_name
                .iter()
                .min_by_key(|(_, cover)| cover.at)
                .map(|(name, _)| name.clone())
            else {
                break;
            };
            self.remove(&oldest);
        }
    }

    fn remove(&mut self, name: &str) {
        if let Some(cover) = self.by_name.remove(name) {
            self.weight -= cover.bytes.len();
        }
    }

    fn sweep(&mut self) {
        let gone: Vec<String> = self
            .by_name
            .iter()
            .filter(|(_, cover)| cover.at.elapsed() >= LIFETIME)
            .map(|(name, _)| name.clone())
            .collect();
        for name in gone {
            self.remove(&name);
        }
    }
}

impl Answer {
    fn failed(code: StatusCode, description: &'static str) -> Response {
        let answer = Self {
            success: false,
            files: Vec::new(),
            errorcode: Some(code.as_u16()),
            description: Some(description),
        };
        (code, Json(answer)).into_response()
    }
}

#[tokio::main]
async fn main() -> Result<()> {
    let port = match std::env::var("PORT") {
        Ok(port) => port.parse().context("cannot read PORT")?,
        Err(_) => PORT,
    };
    if std::env::args().nth(1).as_deref() == Some("health") {
        return health(port);
    }

    tracing_subscriber::fmt()
        .with_env_filter(
            EnvFilter::try_from_default_env().unwrap_or_else(|_| "sonora_covers=info".into()),
        )
        .init();

    let limit = match std::env::var("MAX_MEMORY") {
        Ok(max) => max.parse().context("cannot read MAX_MEMORY")?,
        Err(_) => MAX_MEMORY,
    };
    let public = std::env::var("PUBLIC_URL")
        .ok()
        .map(|url| url.trim_end_matches('/').to_owned())
        .filter(|url| !url.is_empty());
    let server = Arc::new(Server {
        covers: Mutex::new(Covers {
            by_name: HashMap::new(),
            weight: 0,
            limit,
        }),
        public,
    });

    let sweeper = server.clone();
    tokio::spawn(async move {
        let mut every = tokio::time::interval(SWEEP);
        loop {
            every.tick().await;
            sweeper.covers.lock().expect("covers lock").sweep();
        }
    });

    let app = Router::new()
        .route("/", get(|| async { "sonora-covers" }))
        .route("/health", get(|| async { "ok" }))
        .route(
            "/upload",
            post(upload).layer(DefaultBodyLimit::max(MAX_PICTURE + (16 << 10))),
        )
        .route("/{name}", get(serve))
        .with_state(server);
    let listener = TcpListener::bind(("0.0.0.0", port))
        .await
        .with_context(|| format!("cannot listen on port {port}"))?;
    tracing::info!("listening on port {port}, keeping up to {limit} bytes of covers");
    axum::serve(listener, app)
        .with_graceful_shutdown(shutdown())
        .await
        .context("cannot serve")
}

/// Takes the first file of a multipart upload, Uguu's `files[]`, when it is a small JPEG, PNG or
/// WebP picture, and answers the address it is served at.
async fn upload(
    State(server): State<Arc<Server>>,
    headers: HeaderMap,
    mut form: Multipart,
) -> Response {
    let bytes = loop {
        match form.next_field().await {
            Ok(Some(field)) if field.file_name().is_some() => match field.bytes().await {
                Ok(bytes) => break bytes,
                Err(_) => return Answer::failed(StatusCode::BAD_REQUEST, "cannot read the file"),
            },
            Ok(Some(_)) => continue,
            Ok(None) => return Answer::failed(StatusCode::BAD_REQUEST, "no file was sent"),
            Err(_) => return Answer::failed(StatusCode::BAD_REQUEST, "cannot read the form"),
        }
    };
    if bytes.len() > MAX_PICTURE {
        return Answer::failed(StatusCode::PAYLOAD_TOO_LARGE, "the picture is too heavy");
    }
    let (kind, extension) = match imagesize::image_type(&bytes) {
        Ok(ImageType::Jpeg) => ("image/jpeg", "jpg"),
        Ok(ImageType::Png) => ("image/png", "png"),
        Ok(ImageType::Webp) => ("image/webp", "webp"),
        _ => {
            return Answer::failed(
                StatusCode::UNSUPPORTED_MEDIA_TYPE,
                "only JPEG, PNG and WebP pictures are taken",
            );
        }
    };
    match imagesize::blob_size(&bytes) {
        Ok(size) if size.width <= MAX_SIDE && size.height <= MAX_SIDE => {}
        Ok(_) => return Answer::failed(StatusCode::BAD_REQUEST, "the picture is too large"),
        Err(_) => return Answer::failed(StatusCode::BAD_REQUEST, "cannot read the picture"),
    }

    let Some(public) = server.public.clone().or_else(|| {
        let host = headers.get(header::HOST)?.to_str().ok()?;
        let scheme = headers
            .get("x-forwarded-proto")
            .and_then(|proto| proto.to_str().ok())
            .unwrap_or("http");
        Some(format!("{scheme}://{host}"))
    }) else {
        return Answer::failed(StatusCode::BAD_REQUEST, "the request names no host");
    };
    let name = format!(
        "{}.{extension}",
        Alphanumeric.sample_string(&mut rand::rng(), NAME_LENGTH)
    );
    let size = bytes.len();
    server.covers.lock().expect("covers lock").insert(
        name.clone(),
        Cover {
            bytes,
            kind,
            at: Instant::now(),
        },
    );
    Json(Answer {
        success: true,
        files: vec![Uploaded {
            url: format!("{public}/{name}"),
            filename: name,
            size,
        }],
        errorcode: None,
        description: None,
    })
    .into_response()
}

/// Serves the cover kept under `name` until its lifetime ends.
async fn serve(State(server): State<Arc<Server>>, Path(name): Path<String>) -> Response {
    let covers = server.covers.lock().expect("covers lock");
    let Some(cover) = covers
        .by_name
        .get(&name)
        .filter(|cover| cover.at.elapsed() < LIFETIME)
    else {
        return StatusCode::NOT_FOUND.into_response();
    };
    let left = LIFETIME.saturating_sub(cover.at.elapsed()).as_secs();
    (
        [
            (header::CONTENT_TYPE, cover.kind.to_owned()),
            (header::CACHE_CONTROL, format!("public, max-age={left}")),
            (header::X_CONTENT_TYPE_OPTIONS, "nosniff".to_owned()),
        ],
        cover.bytes.clone(),
    )
        .into_response()
}

/// Resolves on Ctrl+C or SIGTERM, which is how a container is stopped.
async fn shutdown() {
    let interrupt = async {
        tokio::signal::ctrl_c().await.ok();
    };
    #[cfg(unix)]
    let terminate = async {
        match tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate()) {
            Ok(mut signal) => {
                signal.recv().await;
            }
            Err(_) => std::future::pending().await,
        }
    };
    #[cfg(not(unix))]
    let terminate = std::future::pending::<()>();
    tokio::select! {
        () = interrupt => {}
        () = terminate => {}
    }
    tracing::info!("shutting down");
}

/// Asks the server on this machine whether it answers, for the container's health check, which
/// has no curl to do it with.
fn health(port: u16) -> Result<()> {
    let mut stream = TcpStream::connect_timeout(
        &SocketAddr::from(([127, 0, 0, 1], port)),
        Duration::from_secs(2),
    )
    .context("cannot reach the server")?;
    stream.set_read_timeout(Some(Duration::from_secs(2)))?;
    stream.write_all(b"GET /health HTTP/1.0\r\nHost: localhost\r\n\r\n")?;
    let mut answer = String::new();
    stream.read_to_string(&mut answer)?;
    anyhow::ensure!(
        answer.starts_with("HTTP/1.0 200") || answer.starts_with("HTTP/1.1 200"),
        "unhealthy"
    );
    Ok(())
}
