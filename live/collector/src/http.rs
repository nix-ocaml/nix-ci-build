use crate::{ApiError, ApiResult, App, Change, accounts, allowed, logs, now_ms, store, views};
use axum::{
    Json, Router,
    body::Body,
    extract::{Path, Query, Request, State},
    http::{HeaderMap, Method, StatusCode, header},
    middleware::{self, Next},
    response::{IntoResponse, Response, Sse, sse::Event},
    routing::get,
};
use serde_json::{Value, json};
use std::{collections::HashMap, convert::Infallible, sync::Arc, time::Duration};
use tokio::sync::broadcast::error::RecvError;
use tower_http::services::{ServeDir, ServeFile};

fn missing() -> ApiError {
    ApiError::new(404, "Run not found")
}
pub async fn recheck(app: &App, headers: &HeaderMap, run: &Value) -> ApiResult<()> {
    if app.accounts.is_some() && !allowed(accounts::viewer(app, headers).await?.as_ref(), run) {
        return Err(missing());
    }
    Ok(())
}
fn json_bytes(data: Vec<u8>) -> Response {
    (
        [(header::CONTENT_TYPE, "application/json; charset=utf-8")],
        Body::from(data),
    )
        .into_response()
}
async fn list(State(app): State<App>, headers: HeaderMap) -> ApiResult<Response> {
    app.compacted.cancelled().await;
    let ids = accounts::viewer(&app, &headers).await?;
    let grants = ids.clone();
    let views = app.views.clone();
    let result = app
        .db
        .read(move |conn| {
            let mut runs = store::list_runs(conn)?;
            runs.retain(|r| allowed(ids.as_ref(), r));
            let list = views.project_runs(conn, &runs, now_ms(), app.stale_after_ms)?;
            Ok(serde_json::to_vec(&list)?)
        })
        .await?;
    if app.accounts.is_some() && accounts::viewer(&app, &headers).await? != grants {
        return Err(ApiError::new(
            403,
            "Repository access changed. Refresh the run list.",
        ));
    }
    Ok(json_bytes(result))
}
async fn detail(
    State(app): State<App>,
    Path(key): Path<String>,
    headers: HeaderMap,
    Query(q): Query<HashMap<String, String>>,
) -> ApiResult<Response> {
    app.compacted.cancelled().await;
    let ids = accounts::viewer(&app, &headers).await?;
    let run = app
        .db
        .with(|c| store::run(c, &key))?
        .filter(|r| allowed(ids.as_ref(), r))
        .ok_or_else(missing)?;
    if q.contains_key("log") {
        return logs::serve(app, headers, run, &q).await;
    }
    if ["packages", "package", "impact", "graph"]
        .iter()
        .any(|k| q.contains_key(*k))
    {
        let value = views::query(&app, run["id"].as_str().unwrap(), &q, ids.as_ref()).await?;
        recheck(&app, &headers, &run).await?;
        return Ok(Json(value).into_response());
    }
    let meta = run.clone();
    let requested = q.get("derivations").cloned();
    let data = app
        .db
        .read(move |c| {
            let report = views::project_run(c, &meta, now_ms(), app.stale_after_ms, false)?;
            if let Some(id) = requested {
                let member = report["derivationBlocks"]
                    .as_array()
                    .is_some_and(|rows| rows.iter().any(|b| b["id"] == id.as_str()));
                Ok(member.then(Vec::new))
            } else {
                Ok(Some(serde_json::to_vec(&report)?))
            }
        })
        .await?
        .ok_or_else(|| ApiError::new(404, "Graph block not found"))?;
    if let Some(id) = q.get("derivations") {
        // A block hash alone is never authority to read from the bucket.
        let data = app
            .read_block(id)
            .await
            .map_err(|_| ApiError::new(503, "Graph block unavailable"))?;
        recheck(&app, &headers, &run).await?;
        return Ok(json_bytes(data));
    }
    recheck(&app, &headers, &run).await?;
    Ok(json_bytes(data))
}
fn event(name: &str, v: Value) -> Result<Event, Infallible> {
    Ok(Event::default().event(name).data(v.to_string()))
}
async fn events(State(app): State<App>, headers: HeaderMap, method: Method) -> ApiResult<Response> {
    accounts::viewer(&app, &headers).await?;
    if method == Method::HEAD {
        return Ok(StatusCode::OK.into_response());
    }
    let permit = app
        .viewers
        .clone()
        .try_acquire_owned()
        .map_err(|_| ApiError::new(503, "Too many live viewers"))?;
    let mut rx = app.changes.subscribe();
    let revision = app.db.with(store::revision)?;
    let stream = async_stream::stream! {
        let _permit = permit;
        yield event("ready", json!({"revision":revision,"runId":null}));
        let mut interval = tokio::time::interval(Duration::from_secs(15));
        interval.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
        interval.tick().await;
        loop {
            let signal = tokio::select! {
                _ = app.shutdown.cancelled() => break,
                _ = interval.tick() => None,
                change = rx.recv() => match change {
                    Ok(c) => Some(c),
                    Err(RecvError::Closed) => break,
                    // Slow viewers must refresh their complete, authorized list.
                    Err(RecvError::Lagged(_)) => Some(Change::Access)
                }
            };
            // Never deliver a run ID using the permissions from stream setup.
            let access = match signal {
                Some(Change::Invalidate(_)) => accounts::cached_viewer(&app, &headers),
                _ => accounts::viewer(&app, &headers).await,
            };
            let ids = match access {
                Ok(v) => v,
                Err(e) if e.status == 401 => {
                    yield event("auth", json!({}));
                    break
                }
                Err(_) => {
                    yield event("access", json!({}));
                    continue
                }
            };
            let Ok(revision) = app.db.with(store::revision) else { break };
            match signal {
                Some(Change::Invalidate(key)) => {
                    if let Some(ids) = &ids {
                        let Some(id) = &key else { continue };
                        let Ok(Some(run)) = app.db.with(|c| store::run(c,id)) else { continue };
                        if !allowed(Some(ids), &run) { continue }
                    }
                    yield event("invalidate", json!({"revision":revision,"runId":key}));
                }
                Some(Change::Access) => {
                    yield event("access", json!({}));
                    yield event("invalidate", json!({"revision":revision,"runId":null}));
                }
                None => yield event("invalidate", json!({"revision":revision,"runId":null,"reason":"liveness"})),
            }
        }
    };
    Ok(Sse::new(stream).into_response())
}

struct Origins {
    hosts: Vec<String>,
    origins: Vec<String>,
    github: bool,
}
impl Origins {
    fn accepts(&self, req: &Request) -> bool {
        let headers = req.headers();
        let one = |key: &str| headers.get_all(key).iter().count() == 1;
        let host = if headers.contains_key("host") {
            if !one("host") {
                return false;
            }
            headers.get("host").and_then(|s| s.to_str().ok())
        } else {
            req.uri().authority().map(|s| s.as_str())
        };
        if !host.is_some_and(|h| self.hosts.iter().any(|x| x == h)) {
            return false;
        }
        if headers.contains_key("origin")
            && (!one("origin")
                || !headers
                    .get("origin")
                    .is_some_and(|o| self.origins.iter().any(|x| o == x.as_str())))
        {
            return false;
        }
        let path = req.uri().path();
        let navigation = self.github
            && req.method() == Method::GET
            && !path.starts_with("/api/")
            && path != "/auth/logout";
        navigation
            || !headers
                .get("sec-fetch-site")
                .is_some_and(|x| x == "cross-site")
    }
}
async fn guard(State(origins): State<Arc<Origins>>, req: Request, next: Next) -> Response {
    let api = req.uri().path().starts_with("/api/");
    let path = req.uri().path();
    let valid_page = if let Some(key) = path.strip_prefix("/runs/") {
        percent_encoding::percent_decode_str(key)
            .decode_utf8()
            .is_ok_and(|s| crate::run_path(&s) == path)
    } else if let ["", owner, repo, "runs", id, "attempts", attempt] = path
        .trim_end_matches('/')
        .split('/')
        .collect::<Vec<_>>()
        .as_slice()
    {
        crate::run_path(&format!("github:{owner}/{repo}:{id}:{attempt}"))
            .eq_ignore_ascii_case(path.trim_end_matches('/'))
    } else {
        true
    };
    let mut response = if req.uri().to_string().len() > 8192 {
        ApiError::new(414, "Request path is too long").into_response()
    } else if !origins.accepts(&req) {
        ApiError::new(403, "Use the configured dashboard origin").into_response()
    } else if !valid_page {
        ApiError::new(404, "File not found").into_response()
    } else {
        next.run(req).await
    };
    let h = response.headers_mut();
    for (key, value) in [
        ("x-content-type-options", "nosniff"),
        ("referrer-policy", "no-referrer"),
        ("cross-origin-resource-policy", "same-origin"),
        (
            "content-security-policy",
            "default-src 'self'; script-src 'self'; style-src 'self' 'unsafe-inline'; img-src 'self' data: https://avatars.githubusercontent.com; font-src 'self'; connect-src 'self'; object-src 'none'; base-uri 'none'; frame-ancestors 'none'",
        ),
    ] {
        h.insert(key, value.parse().unwrap());
    }
    if !h.contains_key(header::CACHE_CONTROL) {
        h.insert(
            header::CACHE_CONTROL,
            if api { "no-store" } else { "no-cache" }.parse().unwrap(),
        );
    }
    response
}
pub fn router(app: App, addr: std::net::SocketAddr) -> anyhow::Result<Router> {
    let public = url::Url::parse(&app.public_url)?;
    let mut hosts = vec![public[url::Position::BeforeHost..url::Position::AfterPort].to_owned()];
    let mut origins = vec![public.origin().ascii_serialization()];
    if addr.ip().is_loopback() {
        for host in [addr.to_string(), format!("localhost:{}", addr.port())] {
            origins.push(format!("http://{host}"));
            hosts.push(host);
        }
    }
    let policy = Arc::new(Origins {
        hosts,
        origins,
        github: app.accounts.is_some(),
    });
    let dist =
        std::path::PathBuf::from(crate::env("NIX_CI_LIVE_DIST").unwrap_or_else(|| "dist".into()));
    let index = ServeFile::new(dist.join("index.html"));
    Ok(accounts::router()
        .route("/healthz", get(async || Json(json!({"status":"ok"}))))
        .route("/api/events", get(events))
        .route("/api/runs", get(list))
        .route("/api/runs/{*key}", get(detail))
        .route(
            "/api/{*other}",
            get(async || ApiError::new(404, "Endpoint not found")),
        )
        .route_service("/", index.clone())
        .route_service("/connections", index.clone())
        .route_service("/runs/{key}", index.clone())
        .route_service(
            "/{owner}/{repo}/runs/{id}/attempts/{attempt}",
            index.clone(),
        )
        .route_service("/{owner}/{repo}/runs/{id}/attempts/{attempt}/", index)
        .fallback_service(ServeDir::new(dist).append_index_html_on_directories(false))
        .layer(middleware::from_fn_with_state(policy, guard))
        .with_state(app))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::Db;
    use tokio::net::TcpListener;

    // This is the production Fly topology. A second task trying to use the
    // writer must never block HTTP on a machine with one runtime worker.
    #[tokio::test(flavor = "multi_thread", worker_threads = 1)]
    async fn health_stays_available_during_writer_contention() -> anyhow::Result<()> {
        let db = Db::open(":memory:")?;
        let app = App::test(db.clone());
        let listener = TcpListener::bind("127.0.0.1:0").await?;
        let addr = listener.local_addr()?;
        let router = router(app, addr)?;
        let server = tokio::spawn(async move { axum::serve(listener, router).await });
        let (release, wait) = std::sync::mpsc::channel();
        let (held, active) = tokio::sync::oneshot::channel();
        let holder = db.clone();
        let writer = tokio::task::spawn_blocking(move || {
            holder.write(|_| {
                let _ = held.send(());
                wait.recv_timeout(Duration::from_secs(5))?;
                Ok(())
            })
        });
        active.await?;
        let (attempt, pending) = tokio::sync::oneshot::channel();
        let read = tokio::spawn(async move {
            let _ = attempt.send(());
            db.with(store::revision)
        });
        pending.await?;
        let probe = reqwest::get(format!("http://{addr}/healthz"));
        let reply = tokio::time::timeout(Duration::from_secs(2), probe).await??;
        assert_eq!(reply.status(), StatusCode::OK);
        assert!(!read.is_finished());
        release.send(())?;
        writer.await??;
        assert_eq!(read.await??, 0);
        server.abort();
        Ok(())
    }
}
