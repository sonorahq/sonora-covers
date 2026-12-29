//! A temporary host for the covers Sonora puts on a Discord status. It takes uploads the way Uguu
//! does and keeps each picture in memory for three hours.

mod picture;
mod proxy;
mod rate;
mod seats;

use std::collections::{HashMap, VecDeque};
use std::io::{ErrorKind, Read as _, Write as _};
use std::net::{SocketAddr, TcpStream};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::{Duration, Instant};

use anyhow::{Context as _, Result};
use axum::body::Bytes;
use axum::extract::{ConnectInfo, DefaultBodyLimit, Multipart, Path, State};
use axum::http::{HeaderMap, Request, StatusCode, header};
use axum::response::{IntoResponse as _, Response};
use axum::routing::{get, post};
use axum::{Json, Router};
use hyper::body::Incoming;
use hyper::server::conn::http1;
use hyper::service::service_fn;
use hyper_util::rt::{TokioIo, TokioTimer};
use imagesize::ImageType;
use rand::distr::{Alphanumeric, SampleString as _};
use serde::Serialize;
use tokio::io::{AsyncRead, AsyncReadExt as _, AsyncWrite};
use tokio::net::{TcpListener, TcpSocket};
use tokio::sync::Semaphore;
use tower_service::Service as _;
use tracing_subscriber::EnvFilter;

use crate::proxy::Trusted;
use crate::rate::Rate;
use crate::seats::{Limits, Seats};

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
/// How many covers are kept at most, whatever they weigh.
const MAX_COVERS: usize = 20_000;
/// What keeping a cover takes besides its picture, in bytes.
const OVERHEAD: usize = 512;
/// How many uploads are read at once. Each may hold a whole picture in memory.
const UPLOADS: usize = 64;
/// How many of them one client may hold.
const UPLOADS_EACH: Limits = Limits {
    address: 8,
    site: 16,
    provider: 32,
};
/// How long one upload may take.
const UPLOAD: Duration = Duration::from_secs(20);
/// An upload counts once more against the allowance of its address for every so many bytes. A
/// cover from Sonora mostly stays below it.
const WEIGHT: f64 = (128 << 10) as f64;
/// How many connections one client may hold.
const CONNECTIONS_EACH: Limits = Limits {
    address: 32,
    site: 64,
    provider: 256,
};
/// How many connections the server holds at once. More wait until one ends.
const MAX_CONNECTIONS: usize = 1024;
/// How long a connection may last, from its start until the client has read the whole answer and
/// closed it. Each carries one request. The heaviest picture gets through in that time at 200 kbit/s.
const LIFE: Duration = Duration::from_secs(45);
/// How long a client may take to send the head of a request.
const HEAD: Duration = Duration::from_secs(15);
/// The most a connection may send as the head of a request.
const MAX_HEAD: usize = 16 << 10;
/// How much of an answer the system holds for a client that has not read it yet, in bytes. Linux
/// uses up to twice as much.
const UNREAD: u32 = 128 << 10;
/// How many connections wait to be taken.
const BACKLOG: u32 = 1024;
/// How long to wait before taking connections again when the system has no room for another.
const CROWDED: Duration = Duration::from_secs(1);
/// How often covers past their lifetime are dropped.
const SWEEP: Duration = Duration::from_secs(60);
/// The length of the random part of a cover's name.
const NAME_LENGTH: usize = 12;

/// What every request handler shares.
struct Server {
    covers: Mutex<Covers>,
    /// Room for one more upload to be read.
    uploads: Semaphore,
    /// The uploads every client is sending.
    uploading: Seats,
    rate: Rate,
    /// The connections every client holds.
    seats: Seats,
    trusted: Trusted,
    /// The address covers are served under, from `PUBLIC_URL`, else taken from each upload's
    /// `Host`.
    public: Option<String>,
}

/// The covers being served, and their weight together.
struct Covers {
    by_name: HashMap<String, Cover>,
    /// The name of every cover, oldest first.
    order: VecDeque<String>,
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
    fn new(limit: usize) -> Self {
        Self {
            by_name: HashMap::new(),
            order: VecDeque::new(),
            weight: 0,
            limit,
        }
    }

    /// Keeps `cover` under `name`, a new one, dropping the oldest covers while there are too many
    /// or they weigh more than the limit together.
    fn insert(&mut self, name: String, cover: Cover) {
        self.weight += cover.weight();
        self.order.push_back(name.clone());
        self.by_name.insert(name, cover);
        while self.weight > self.limit || self.order.len() > MAX_COVERS {
            self.drop_oldest();
        }
    }

    fn drop_oldest(&mut self) {
        if let Some(cover) = self
            .order
            .pop_front()
            .and_then(|name| self.by_name.remove(&name))
        {
            self.weight -= cover.weight();
        }
    }

    fn sweep(&mut self) {
        let old = |cover: &Cover| cover.at.elapsed() >= LIFETIME;
        while let Some(name) = self.order.front()
            && self.by_name.get(name).is_none_or(old)
        {
            self.drop_oldest();
        }
    }
}

impl Cover {
    fn weight(&self) -> usize {
        self.bytes.len() + OVERHEAD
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
        covers: Mutex::new(Covers::new(limit)),
        uploads: Semaphore::new(UPLOADS),
        uploading: Seats::new(UPLOADS_EACH),
        rate: Rate::new(),
        seats: Seats::new(CONNECTIONS_EACH),
        trusted: Trusted::from_env().context("cannot read TRUSTED_PROXIES")?,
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
        .with_state(server.clone());
    let listener = listen(SocketAddr::from(([0, 0, 0, 0], port)))
        .with_context(|| format!("cannot listen on port {port}"))?;
    tracing::info!("listening on port {port}, keeping up to {limit} bytes of covers");
    tokio::select! {
        () = serve_all(listener, app, server) => {}
        () = shutdown() => {}
    }
    Ok(())
}

/// Listens on `address`. Every connection taken there gets the send buffer of [`UNREAD`] bytes.
fn listen(address: SocketAddr) -> std::io::Result<TcpListener> {
    let socket = TcpSocket::new_v4()?;
    #[cfg(unix)]
    socket.set_reuseaddr(true)?;
    socket.set_send_buffer_size(UNREAD)?;
    socket.bind(address)?;
    socket.listen(BACKLOG)
}

/// Takes connections, no more than [`MAX_CONNECTIONS`] at once, and answers each on a task of its
/// own.
async fn serve_all(listener: TcpListener, app: Router, server: Arc<Server>) {
    let room = Arc::new(Semaphore::new(MAX_CONNECTIONS));
    loop {
        let held = room.clone().acquire_owned().await;
        let (stream, peer) = match listener.accept().await {
            Ok(accepted) => accepted,
            // the client went away before it was its turn
            Err(error)
                if matches!(
                    error.kind(),
                    ErrorKind::ConnectionAborted | ErrorKind::ConnectionReset
                ) =>
            {
                continue;
            }
            Err(error) => {
                tracing::error!("cannot take a connection: {error}");
                tokio::time::sleep(CROWDED).await;
                continue;
            }
        };
        let (app, server) = (app.clone(), server.clone());
        tokio::spawn(async move {
            let _held = held;
            let mut stream = stream;
            if answer(&mut stream, peer, app, server).await {
                // otherwise the system goes on sending an unread answer for minutes
                stream.set_zero_linger().ok();
            }
        });
    }
}

/// Answers the one request of a connection within [`LIFE`], and says whether the client was let in.
/// Its connection then counts against it until it closes it, since an answer handed to the system may
/// still be unread. A client that holds too many is refused without waiting for it to read that.
async fn answer(
    stream: &mut (impl AsyncRead + AsyncWrite + Unpin),
    peer: SocketAddr,
    app: Router,
    server: Arc<Server>,
) -> bool {
    let seat = OnceLock::new();
    let service = service_fn(|mut request: Request<Incoming>| {
        let from = server.trusted.client(request.headers(), peer.ip());
        let seated = server.seats.take(from).map(|taken| seat.set(taken));
        request.extensions_mut().insert(ConnectInfo(peer));
        let mut app = app.clone();
        async move {
            match seated {
                Some(_) => app.call(request).await,
                None => Ok(Answer::failed(
                    StatusCode::TOO_MANY_REQUESTS,
                    "too many connections",
                )),
            }
        }
    });
    let whole = async {
        http1::Builder::new()
            .timer(TokioTimer::new())
            // a reused connection would count against whoever used it last
            .keep_alive(false)
            .header_read_timeout(HEAD)
            .max_buf_size(MAX_HEAD)
            .serve_connection(TokioIo::new(&mut *stream), service)
            .await?;
        let mut rest = [0; 1 << 10];
        while seat.get().is_some() && stream.read(&mut rest).await.is_ok_and(|read| read > 0) {}
        hyper::Result::Ok(())
    };
    match tokio::time::timeout(LIFE, whole).await {
        Ok(Ok(())) => {}
        Ok(Err(error)) => tracing::debug!("a connection failed: {error}"),
        Err(_) => tracing::debug!("a connection took too long"),
    }
    seat.get().is_some()
}

/// Takes the first file of a multipart upload, Uguu's `files[]`, when it is a small JPEG, PNG or
/// WebP picture, and answers the address it is served at. Whatever follows the picture in the file
/// is left out.
async fn upload(
    State(server): State<Arc<Server>>,
    ConnectInfo(peer): ConnectInfo<SocketAddr>,
    headers: HeaderMap,
    form: Multipart,
) -> Response {
    let length = headers
        .get(header::CONTENT_LENGTH)
        .and_then(|length| length.to_str().ok()?.parse().ok())
        .unwrap_or(MAX_PICTURE)
        .min(MAX_PICTURE);
    let from = server.trusted.client(&headers, peer.ip());
    let Some(_place) = server.uploading.take(from) else {
        return Answer::failed(StatusCode::TOO_MANY_REQUESTS, "too many uploads at once");
    };
    if let Err(wait) = server.rate.spend(from, 1. + length as f64 / WEIGHT) {
        let refusal = Answer::failed(StatusCode::TOO_MANY_REQUESTS, "too many uploads");
        let wait = (wait.as_secs() + 1).to_string();
        return ([(header::RETRY_AFTER, wait)], refusal).into_response();
    }
    let Ok(_room) = server.uploads.try_acquire() else {
        return Answer::failed(StatusCode::SERVICE_UNAVAILABLE, "the server is busy");
    };
    let bytes = match tokio::time::timeout(UPLOAD, file(form)).await {
        Ok(Ok(bytes)) => bytes,
        Ok(Err(wrong)) => return Answer::failed(StatusCode::BAD_REQUEST, wrong),
        Err(_) => return Answer::failed(StatusCode::REQUEST_TIMEOUT, "the upload took too long"),
    };
    if bytes.len() > MAX_PICTURE {
        return Answer::failed(StatusCode::PAYLOAD_TOO_LARGE, "the picture is too heavy");
    }
    let (format, kind, extension) = match imagesize::image_type(&bytes) {
        Ok(ImageType::Jpeg) => (ImageType::Jpeg, "image/jpeg", "jpg"),
        Ok(ImageType::Png) => (ImageType::Png, "image/png", "png"),
        Ok(ImageType::Webp) => (ImageType::Webp, "image/webp", "webp"),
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
    let Some(end) = picture::end(&bytes, format) else {
        return Answer::failed(StatusCode::BAD_REQUEST, "cannot read the picture");
    };
    // a copy holds no more memory than it counts for, which the buffer of an upload may
    let bytes = Bytes::copy_from_slice(&bytes[..end]);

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

/// The first file of a form, or what is wrong with the form.
async fn file(mut form: Multipart) -> Result<Bytes, &'static str> {
    while let Some(field) = form
        .next_field()
        .await
        .map_err(|_| "cannot read the form")?
    {
        if field.file_name().is_some() {
            return field.bytes().await.map_err(|_| "cannot read the file");
        }
    }
    Err("no file was sent")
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

#[cfg(test)]
mod tests {
    use tokio::io::AsyncWriteExt as _;

    use super::*;

    fn cover(weight: usize) -> Cover {
        Cover {
            bytes: vec![0; weight - OVERHEAD].into(),
            kind: "image/png",
            at: Instant::now(),
        }
    }

    #[test]
    fn the_oldest_covers_make_room() {
        let mut covers = Covers::new(MAX_COVERS * 1_000);
        for n in 0..=MAX_COVERS {
            covers.insert(n.to_string(), cover(1_000));
        }
        // one too many
        assert_eq!(covers.by_name.len(), MAX_COVERS);
        assert!(!covers.by_name.contains_key("0"));
        covers.insert("heavy".to_owned(), cover(10_000));
        assert_eq!(covers.by_name.len(), MAX_COVERS - 9);
        assert_eq!(covers.weight, covers.limit);
        let Some(past) = Instant::now().checked_sub(LIFETIME) else {
            return;
        };
        for name in ["11", "12"] {
            covers.by_name.get_mut(name).unwrap().at = past;
        }
        covers.sweep();
        assert_eq!(covers.order.front().unwrap(), "13");
        assert_eq!(covers.weight, covers.limit - 2_000);
    }

    #[tokio::test(start_paused = true)]
    async fn an_answer_nobody_reads_gives_its_connection_back() {
        let server = Arc::new(Server {
            covers: Mutex::new(Covers::new(0)),
            uploads: Semaphore::new(UPLOADS),
            uploading: Seats::new(UPLOADS_EACH),
            rate: Rate::new(),
            seats: Seats::new(CONNECTIONS_EACH),
            trusted: Trusted::from_env().unwrap(),
            public: None,
        });
        let app = Router::new()
            .route("/", get(|| async { vec![0; MAX_PICTURE] }))
            .route("/small", get(|| async { "small" }));
        let peer = SocketAddr::from(([203, 0, 113, 1], 1));
        let ask = async |path: &str| {
            let (mut client, mut stream) = tokio::io::duplex(1 << 10);
            let request = format!("GET {path} HTTP/1.1\r\n\r\n");
            client.write_all(request.as_bytes()).await.unwrap();
            let (app, server) = (app.clone(), server.clone());
            let answered = async move { answer(&mut stream, peer, app, server).await };
            (client, tokio::spawn(answered))
        };
        let mut stalled = Vec::new();
        while server.seats.take(peer.ip()).is_some() {
            stalled.push(ask("/").await);
            tokio::time::sleep(Duration::from_millis(1)).await;
        }
        let (mut client, refused) = ask("/").await;
        assert!(!refused.await.unwrap());
        let mut refusal = String::new();
        client.read_to_string(&mut refusal).await.unwrap();
        assert!(refusal.starts_with("HTTP/1.1 429"));
        tokio::time::sleep(LIFE).await;
        for (_client, answered) in stalled {
            assert!(answered.is_finished());
            answered.await.unwrap();
        }
        assert!(server.seats.take(peer.ip()).is_some());

        // an answer that fits into the buffers on the way is as unread as a long one
        let (client, answered) = ask("/small").await;
        tokio::time::sleep(LIFE / 2).await;
        assert!(!answered.is_finished());
        drop(client);
        tokio::time::sleep(Duration::from_millis(1)).await;
        assert!(answered.is_finished());
    }
}
