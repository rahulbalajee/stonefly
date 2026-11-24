//! HTTP: the media routes and `/healthz` on one listener, the control API on another, so
//! nothing a probe or a player reaches can change the stream.

use std::io;
use std::net::{Ipv4Addr, SocketAddr};
use std::time::Duration;

use axum::Router;
use axum::body::{Body, Bytes};
use axum::extract::{Path, RawQuery, Request, State};
use axum::http::header::{AGE, AUTHORIZATION, CACHE_CONTROL, CONTENT_LENGTH, CONTENT_TYPE};
use axum::http::{HeaderMap, HeaderValue, StatusCode};
use axum::middleware::{self, Next};
use axum::response::{IntoResponse, Response};
use axum::routing::get;
use futures_util::{StreamExt, stream};
use tokio::net::TcpListener;
use tokio::task::JoinHandle;
use tokio_util::sync::CancellationToken;

use super::Origin;
use super::faults::{Slow, SlowMode};
use super::segments::SegmentRequest;
use super::stream::{Answer, Credentials, PlaylistBody};

/// RFC 8216 section 4: the media type of an HLS playlist.
const PLAYLIST: &str = "application/vnd.apple.mpegurl";
const MPEG_TS: &str = "video/mp2t";

/// How long [`RunningOrigin::stop`] waits for open connections before it aborts them.
const STOP_TIMEOUT: Duration = Duration::from_secs(5);

/// How long a `hang` connection fault holds a request before closing the connection. Every
/// probe and player gives up long before; the limit only stops a forgotten client from
/// holding the connection for ever.
const HANG_LIMIT: Duration = Duration::from_secs(300);

/// How often a throttled body sends its next piece.
const THROTTLE_STEP: Duration = Duration::from_millis(100);

pub(crate) fn media_router(origin: Origin) -> Router {
    Router::new()
        .route("/healthz", get(healthz))
        .route("/live/{stream}/master.m3u8", get(multivariant))
        .route("/live/{stream}/{rendition}/{file}", get(rendition_file))
        .fallback(not_found)
        .layer(middleware::from_fn(log_request))
        .with_state(origin)
}

/// The process is up and serving. The origin has no dependencies to check.
async fn healthz() -> &'static str {
    "ok\n"
}

async fn not_found() -> Response {
    text(StatusCode::NOT_FOUND, "not found")
}

async fn multivariant(
    State(origin): State<Origin>,
    Path(stream): Path<String>,
    RawQuery(query): RawQuery,
    headers: HeaderMap,
) -> Response {
    let Some(runtime) = origin.stream(&stream) else {
        return text(StatusCode::NOT_FOUND, "no such stream");
    };
    playlist(runtime.multivariant(credentials(&headers, query.as_deref()))).await
}

/// `index.m3u8` is the rendition's media playlist; `<sequence>.ts` is one of its segments.
async fn rendition_file(
    State(origin): State<Origin>,
    Path((stream, rendition, file)): Path<(String, String, String)>,
    RawQuery(query): RawQuery,
    headers: HeaderMap,
) -> Response {
    let Some(runtime) = origin.stream(&stream) else {
        return text(StatusCode::NOT_FOUND, "no such stream");
    };
    let credentials = credentials(&headers, query.as_deref());
    let now = origin.now();
    if file == "index.m3u8" {
        return playlist(runtime.media(&rendition, now, credentials)).await;
    }
    let plan = match runtime.segment(&rendition, &file, now, credentials) {
        Answer::Serve(plan) => plan,
        Answer::Forbidden => return forbidden(),
        Answer::Status(status) => return injected(status),
        Answer::NotFound(reason) => return text(StatusCode::NOT_FOUND, reason),
        Answer::Reset => return reset(),
        Answer::Hang => return hang().await,
    };
    let Some(config) = runtime.config().rendition(&rendition) else {
        return text(StatusCode::NOT_FOUND, "no such rendition");
    };
    let request = SegmentRequest {
        stream: runtime.config(),
        rendition: config,
        index: plan.index,
    };
    let bytes = match origin.segments().segment(&request) {
        Ok(bytes) => bytes,
        Err(err) => {
            tracing::error!(stream, rendition, index = plan.index, error = %err, "segment unavailable");
            return text(StatusCode::INTERNAL_SERVER_ERROR, "segment unavailable");
        }
    };
    match plan.slow {
        Some(Slow {
            delay,
            mode: SlowMode::Throttle,
        }) if !plan.cut => throttled(MPEG_TS, bytes, duration(delay)),
        Some(Slow { delay, .. }) => {
            tokio::time::sleep(duration(delay)).await;
            complete(MPEG_TS, bytes, plan.cut)
        }
        None => complete(MPEG_TS, bytes, plan.cut),
    }
}

fn duration(delay: jiff::SignedDuration) -> Duration {
    Duration::try_from(delay).unwrap_or_default()
}

fn credentials<'a>(headers: &'a HeaderMap, query: Option<&'a str>) -> Credentials<'a> {
    Credentials {
        bearer: headers
            .get(AUTHORIZATION)
            .and_then(|value| value.to_str().ok())
            .and_then(bearer),
        query: query.and_then(|query| {
            query
                .split('&')
                .find_map(|pair| pair.strip_prefix("token="))
        }),
    }
}

/// The credentials of a `Bearer` authorization. RFC 7235 section 2.1: the scheme is
/// case-insensitive and one or more spaces separate it from the credentials.
fn bearer(value: &str) -> Option<&str> {
    let (scheme, credentials) = value.split_once(' ')?;
    let credentials = credentials.trim_start_matches(' ');
    (scheme.eq_ignore_ascii_case("bearer") && !credentials.is_empty()).then_some(credentials)
}

async fn playlist(answer: Answer<PlaylistBody>) -> Response {
    match answer {
        Answer::Serve(body) => {
            let mut response = complete(PLAYLIST, Bytes::from(body.text), body.cut);
            // Players and probes must not cache: the stale-cache fault is the only cache, so
            // a test controls exactly how old a playlist is.
            let headers = response.headers_mut();
            headers.insert(CACHE_CONTROL, HeaderValue::from_static("no-cache"));
            if let Some(age) = body.age {
                headers.insert(AGE, HeaderValue::from(age));
            }
            response
        }
        Answer::Forbidden => forbidden(),
        Answer::Status(status) => injected(status),
        Answer::NotFound(reason) => text(StatusCode::NOT_FOUND, reason),
        Answer::Reset => reset(),
        Answer::Hang => hang().await,
    }
}

/// The whole body, or with `cut` its first half and then a closed connection.
fn complete(content_type: &'static str, bytes: Bytes, cut: bool) -> Response {
    if !cut {
        return ([(CONTENT_TYPE, content_type)], bytes).into_response();
    }
    // The full length is declared, so the client knows the body stopped short.
    let length = bytes.len();
    let half = stream::once(async move { Ok(bytes.slice(..length / 2)) });
    // Yield once before failing: the server writes out what it holds when the body has
    // nothing ready, and drops it unsent when the body fails straight away.
    let failure = stream::once(async {
        tokio::task::yield_now().await;
        Err(io::Error::other("injected close mid-body"))
    });
    with_length(content_type, length, Body::from_stream(half.chain(failure)))
}

/// The headers and the first piece at once, the rest spread evenly over `delay`.
fn throttled(content_type: &'static str, bytes: Bytes, delay: Duration) -> Response {
    let length = bytes.len();
    let steps = usize::try_from(delay.as_millis() / THROTTLE_STEP.as_millis().max(1))
        .unwrap_or(usize::MAX)
        .clamp(1, 600);
    // One piece more than there are waits, and never an empty piece.
    let pieces = (steps + 1).min(length).max(1);
    let waits = u32::try_from(pieces - 1).unwrap_or(u32::MAX);
    let interval = delay.checked_div(waits).unwrap_or(delay);
    let body = stream::unfold(0usize, move |piece| {
        let bytes = bytes.clone();
        async move {
            if piece >= pieces {
                return None;
            }
            if piece > 0 || pieces == 1 {
                tokio::time::sleep(interval).await;
            }
            let range = piece * length / pieces..(piece + 1) * length / pieces;
            Some((Ok::<Bytes, io::Error>(bytes.slice(range)), piece + 1))
        }
    });
    with_length(content_type, length, Body::from_stream(body))
}

fn with_length(content_type: &'static str, length: usize, body: Body) -> Response {
    let mut response = Response::new(body);
    let headers = response.headers_mut();
    headers.insert(CONTENT_TYPE, HeaderValue::from_static(content_type));
    headers.insert(CONTENT_LENGTH, HeaderValue::from(length));
    response
}

/// Closes the connection without a response: the body fails before its first byte, so the
/// server drops the connection before writing the head it had buffered.
fn reset() -> Response {
    let failed = stream::once(async {
        Err::<Bytes, io::Error>(io::Error::new(
            io::ErrorKind::ConnectionReset,
            "injected connection reset",
        ))
    });
    Response::new(Body::from_stream(failed))
}

/// Answers nothing until the client gives up, or until [`HANG_LIMIT`].
async fn hang() -> Response {
    tokio::time::sleep(HANG_LIMIT).await;
    reset()
}

fn forbidden() -> Response {
    text(StatusCode::FORBIDDEN, "a token is required")
}

fn injected(status: u16) -> Response {
    let status = StatusCode::from_u16(status).unwrap_or(StatusCode::INTERNAL_SERVER_ERROR);
    text(status, "injected fault")
}

fn text(status: StatusCode, message: &'static str) -> Response {
    (
        status,
        [(CONTENT_TYPE, "text/plain; charset=utf-8")],
        message,
    )
        .into_response()
}

/// One debug line per request: a probe polls every few seconds, so info would drown the
/// control actions that matter.
async fn log_request(request: Request, next: Next) -> Response {
    let method = request.method().clone();
    let path = request.uri().path().to_owned();
    let response = next.run(request).await;
    tracing::debug!(%method, path, status = response.status().as_u16(), "request");
    response
}

/// Serves `origin` until `shutdown` is cancelled: the media routes on `media`, the control
/// API on `control`.
pub async fn serve(
    origin: Origin,
    media: TcpListener,
    control: TcpListener,
    shutdown: CancellationToken,
) -> io::Result<()> {
    let media = axum::serve(media, origin.router())
        .with_graceful_shutdown(shutdown.clone().cancelled_owned());
    let control = axum::serve(control, origin.control_router())
        .with_graceful_shutdown(shutdown.cancelled_owned());
    tokio::try_join!(media.into_future(), control.into_future()).map(|_| ())
}

/// An origin serving on two loopback ports, for tests in this workspace. It stops when
/// dropped, or with [`RunningOrigin::stop`] to see how it ended.
#[derive(Debug)]
pub struct RunningOrigin {
    media: SocketAddr,
    control: SocketAddr,
    shutdown: CancellationToken,
    task: JoinHandle<io::Result<()>>,
}

impl RunningOrigin {
    pub async fn start(origin: Origin) -> io::Result<Self> {
        let media = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).await?;
        let control = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).await?;
        let (media_addr, control_addr) = (media.local_addr()?, control.local_addr()?);
        let shutdown = CancellationToken::new();
        let task = tokio::spawn(serve(origin, media, control, shutdown.clone()));
        Ok(Self {
            media: media_addr,
            control: control_addr,
            shutdown,
            task,
        })
    }

    pub fn media_addr(&self) -> SocketAddr {
        self.media
    }

    pub fn control_addr(&self) -> SocketAddr {
        self.control
    }

    /// `http://127.0.0.1:<port><path>` on the media listener.
    pub fn media_url(&self, path: &str) -> String {
        format!("http://{}{path}", self.media)
    }

    /// `http://127.0.0.1:<port><path>` on the control listener.
    pub fn control_url(&self, path: &str) -> String {
        format!("http://{}{path}", self.control)
    }

    /// Stops serving and waits for it, up to 5 s for open connections to close.
    pub async fn stop(mut self) -> io::Result<()> {
        self.shutdown.cancel();
        match tokio::time::timeout(STOP_TIMEOUT, &mut self.task).await {
            Ok(joined) => joined.map_err(io::Error::other)?,
            Err(_) => {
                self.task.abort();
                Err(io::Error::new(
                    io::ErrorKind::TimedOut,
                    "connections still open after 5 s",
                ))
            }
        }
    }
}

impl Drop for RunningOrigin {
    fn drop(&mut self) {
        self.shutdown.cancel();
    }
}
