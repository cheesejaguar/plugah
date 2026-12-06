use std::{convert::Infallible, env, net::SocketAddr, path::Path, time::Duration};

use anyhow::{Context, Result, ensure};
use axum::{
    Json, Router,
    extract::{DefaultBodyLimit, Path as RoutePath, Query, Request, State},
    http::{HeaderMap, HeaderValue, StatusCode, header},
    middleware::{self, Next},
    response::{
        IntoResponse, Response, Sse,
        sse::{Event, KeepAlive},
    },
    routing::{get, post},
};
use plugah_domain::{MAX_DOCUMENT_BYTES, Plan};
use plugah_engine::runtime::{Control, Coordinator};
use serde::Deserialize;
use serde_json::{Value, json};
use tokio::{net::TcpListener, sync::watch};

#[derive(Clone)]
struct Api {
    control: Control,
    shutdown: watch::Receiver<bool>,
}

#[derive(Debug)]
struct ApiError(StatusCode, String);

impl ApiError {
    fn bad(error: impl std::fmt::Display) -> Self {
        Self(StatusCode::BAD_REQUEST, error.to_string())
    }
    fn missing(message: &str) -> Self {
        Self(StatusCode::NOT_FOUND, message.into())
    }
    fn internal(error: impl std::fmt::Display) -> Self {
        tracing::error!(%error, "operator API error");
        Self(
            StatusCode::INTERNAL_SERVER_ERROR,
            "operator API error".into(),
        )
    }
}

impl IntoResponse for ApiError {
    fn into_response(self) -> Response {
        (self.0, Json(json!({"error":self.1}))).into_response()
    }
}

pub async fn serve(state_dir: &Path, control: Control, bind: SocketAddr) -> Result<()> {
    ensure!(
        bind.ip().is_loopback(),
        "the operator API binds to loopback; put a TLS proxy in front of it for remote access"
    );
    let token = env::var("PLUGAH_CONTROL_TOKEN")
        .context("set PLUGAH_CONTROL_TOKEN to a random API bearer token")?;
    ensure!(
        token.len() >= 16 && token.bytes().all(|byte| byte.is_ascii_graphic()),
        "operator token must contain at least 16 printable characters without spaces"
    );
    let mut auth = HeaderValue::from_str(&format!("Bearer {token}"))?;
    auth.set_sensitive(true);
    let coordinator = Coordinator::start(state_dir, control.clone())?;
    let listener = TcpListener::bind(bind).await?;
    let address = listener.local_addr()?;
    let (stop, shutdown) = watch::channel(false);
    let api = Api {
        control,
        shutdown: shutdown.clone(),
    };
    let router = Router::new()
        .route("/health", get(|| async { Json(json!({"status":"ok"})) }))
        .route("/runs", post(submit))
        .route("/runs/{run}", get(status))
        .route("/runs/{run}/events", get(events))
        .route("/runs/{run}/plans/{revision}", get(plan_revision))
        .route("/runs/{run}/artifacts/{task}", get(task_artifact))
        .route("/runs/{run}/cancel", post(cancel))
        .route("/runs/{run}/reorg", post(reorg))
        .layer(DefaultBodyLimit::max(MAX_DOCUMENT_BYTES + 4_096))
        .layer(middleware::from_fn_with_state(auth, authenticate))
        .with_state(api);
    let signal_stop = stop.clone();
    let signal = tokio::spawn(async move {
        crate::wait_for_signal().await;
        let _ = signal_stop.send(true);
    });
    let driver_stop = stop.clone();
    let driver_shutdown = shutdown.clone();
    let driver = tokio::spawn(async move {
        let result = coordinator.drive(None, driver_shutdown).await;
        let _ = driver_stop.send(true);
        result
    });
    eprintln!("Plugah operator API at http://{address}");
    let server = axum::serve(listener, router)
        .with_graceful_shutdown(wait_for_shutdown(shutdown))
        .await;
    let _ = stop.send(true);
    signal.abort();
    driver.await??;
    server?;
    Ok(())
}

async fn authenticate(
    State(expected): State<HeaderValue>,
    request: Request,
    next: Next,
) -> Response {
    if request.headers().get(header::AUTHORIZATION) != Some(&expected) {
        return (
            StatusCode::UNAUTHORIZED,
            [(header::WWW_AUTHENTICATE, "Bearer")],
            Json(json!({"error":"valid operator token required"})),
        )
            .into_response();
    }
    next.run(request).await
}

async fn wait_for_shutdown(mut signal: watch::Receiver<bool>) {
    let _ = signal.wait_for(|stopped| *stopped).await;
}

async fn submit(
    State(api): State<Api>,
    Json(plan): Json<Plan>,
) -> Result<impl IntoResponse, ApiError> {
    let id = api.control.submit(plan).await.map_err(ApiError::bad)?;
    Ok((StatusCode::ACCEPTED, Json(json!({"run_id":id}))))
}

async fn status(
    State(api): State<Api>,
    RoutePath(run): RoutePath<String>,
) -> Result<impl IntoResponse, ApiError> {
    require_run(&api.control, &run).await?;
    Ok(Json(
        crate::view(&api.control, &run)
            .await
            .map_err(ApiError::internal)?,
    ))
}

async fn plan_revision(
    State(api): State<Api>,
    RoutePath((run, revision)): RoutePath<(String, u32)>,
) -> Result<Json<Plan>, ApiError> {
    let plan = api
        .control
        .store
        .archived_plan(&run, revision)
        .await
        .map_err(ApiError::internal)?
        .ok_or_else(|| ApiError::missing("unknown plan revision"))?;
    Ok(Json(plan))
}

async fn task_artifact(
    State(api): State<Api>,
    RoutePath((run, task)): RoutePath<(String, String)>,
) -> Result<Json<Value>, ApiError> {
    let run = api
        .control
        .store
        .snapshot(&run)
        .await
        .map_err(ApiError::internal)?
        .ok_or_else(|| ApiError::missing("unknown run"))?;
    let id = run
        .tasks
        .get(&task)
        .and_then(|task| task.artifact.clone())
        .ok_or_else(|| ApiError::missing("no accepted artifact"))?;
    let artifacts = api.control.artifacts.clone();
    let result = tokio::task::spawn_blocking(move || artifacts.read(&id))
        .await
        .map_err(ApiError::internal)?;
    Ok(Json(result.map_err(ApiError::internal)?))
}

async fn cancel(
    State(api): State<Api>,
    RoutePath(run): RoutePath<String>,
) -> Result<Json<Value>, ApiError> {
    require_run(&api.control, &run).await?;
    let cancelled = api.control.cancel(&run).await.map_err(ApiError::internal)?;
    Ok(Json(json!({"run_id":run,"cancelled":cancelled})))
}

#[derive(Deserialize)]
struct Revision {
    expected_revision: u32,
    plan: Plan,
}

async fn reorg(
    State(api): State<Api>,
    RoutePath(run): RoutePath<String>,
    Json(body): Json<Revision>,
) -> Result<Json<Value>, ApiError> {
    require_run(&api.control, &run).await?;
    let revision = api
        .control
        .reorg(&run, body.expected_revision, body.plan)
        .await
        .map_err(|error| {
            if error.to_string().starts_with("revision conflict") {
                ApiError(StatusCode::CONFLICT, error.to_string())
            } else {
                ApiError::bad(error)
            }
        })?;
    Ok(Json(json!({"run_id":run,"revision":revision})))
}

#[derive(Deserialize)]
struct EventQuery {
    after: Option<i64>,
}

async fn events(
    State(api): State<Api>,
    RoutePath(run): RoutePath<String>,
    Query(query): Query<EventQuery>,
    headers: HeaderMap,
) -> Result<impl IntoResponse, ApiError> {
    require_run(&api.control, &run).await?;
    let cursor = headers
        .get("last-event-id")
        .map(|id| {
            id.to_str()
                .ok()
                .and_then(|id| id.parse::<i64>().ok())
                .ok_or_else(|| ApiError::bad("invalid Last-Event-ID"))
        })
        .transpose()?;
    let mut after = cursor.or(query.after).unwrap_or(0);
    if after < 0 {
        return Err(ApiError::bad("event cursor cannot be negative"));
    }
    let stream = async_stream::stream! {
        let mut shutdown = api.shutdown;
        loop {
            if *shutdown.borrow() { break; }
            match api.control.store.events(&run,after,128).await {
                Ok(page) if page.is_empty() => {
                    if crate::terminal(&api.control,&run).await.unwrap_or(false)
                        && api.control.store.events(&run,after,1).await.is_ok_and(|page|page.is_empty()) { break; }
                    tokio::select! {
                        _ = shutdown.changed() => break,
                        _ = tokio::time::sleep(Duration::from_millis(100)) => {}
                    }
                }
                Ok(page) => {
                    for event in page {
                        after=event.seq;
                        if let Ok(data) = serde_json::to_string(&event) {
                            yield Ok::<_,Infallible>(Event::default().id(after.to_string()).event(event.kind).data(data));
                        }
                    }
                }
                Err(error) => {
                    tracing::error!(%error,"event replay failed");
                    yield Ok::<_,Infallible>(Event::default().event("error").data("event replay failed"));
                    break;
                }
            }
        }
    };
    Ok(Sse::new(stream).keep_alive(KeepAlive::default()))
}

async fn require_run(control: &Control, run: &str) -> Result<(), ApiError> {
    if control
        .store
        .snapshot(run)
        .await
        .map_err(ApiError::internal)?
        .is_none()
    {
        return Err(ApiError::missing("unknown run"));
    }
    Ok(())
}
