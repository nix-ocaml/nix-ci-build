use anyhow::{Result, ensure};
use nix_ci_live::{App, Db, accounts, archive, auth, env, http, objects, rpc, sync, views};
use std::{sync::Arc, time::Duration};
use tokio::{
    net::TcpListener,
    signal::unix::{SignalKind, signal},
    sync::{Semaphore, broadcast},
};
use tokio_stream::wrappers::TcpListenerStream;
use tokio_util::sync::CancellationToken;
use tonic::transport::Server;

fn port(key: &str, default: u16) -> Result<u16> {
    Ok(std::env::var(key)
        .ok()
        .map(|s| s.parse::<u16>())
        .transpose()?
        .unwrap_or(default))
}
#[tokio::main]
async fn main() -> Result<()> {
    let db = Db::open(env("NIX_CI_LIVE_DB").unwrap_or_else(|| "data/events.sqlite".into()))?;
    let client = reqwest::Client::builder()
        .redirect(reqwest::redirect::Policy::none())
        .timeout(Duration::from_secs(45))
        .user_agent("nix-ci-build-live")
        .build()?;
    let accounts = accounts::GitHubApp::from_env(db.clone(), client.clone())?.map(Arc::new);
    let auth = Arc::new(auth::Auth::from_env(accounts.is_some())?);
    let host = env("NIX_CI_LIVE_BIND").unwrap_or_else(|| "127.0.0.1".into());
    ensure!(
        host == "127.0.0.1"
            || (host == "0.0.0.0"
                && accounts
                    .as_ref()
                    .is_some_and(|a| a.public_url.starts_with("https://"))),
        "External listeners require GitHub access mode, HTTPS and OIDC"
    );
    db.with(sync::init)?;
    db.with(views::init)?;
    let web = TcpListener::bind((host.as_str(), port("NIX_CI_LIVE_HTTP_PORT", 8799)?)).await?;
    let rpc = TcpListener::bind((host.as_str(), port("NIX_CI_LIVE_GRPC_PORT", 50051)?)).await?;
    let addr = web.local_addr()?;
    let public_url = accounts
        .as_ref()
        .map_or_else(|| format!("http://{addr}"), |a| a.public_url.clone());
    let stop = CancellationToken::new();
    let app = App {
        db: db.clone(),
        public_url,
        client,
        auth,
        shutdown: stop.clone(),
        stale_after_ms: 90000,
        github_token: if accounts.is_none() {
            env("NIX_CI_LIVE_GITHUB_TOKEN")
        } else {
            None
        },
        accounts,
        views: Arc::new(views::Views::new()),
        objects: objects::Bucket::from_env()?.map(Arc::new),
        changes: broadcast::channel(128).0,
        viewers: Arc::new(Semaphore::new(32)),
        compacted: CancellationToken::new(),
    };
    let router = http::router(app.clone(), addr)?;
    let grpc = rpc::wire::reporting_server::ReportingServer::new(rpc::Ingress(app.clone()))
        .accept_compressed(tonic::codec::CompressionEncoding::Gzip)
        .max_decoding_message_size(5 << 20)
        .max_encoding_message_size(1 << 20);
    let mut term = signal(SignalKind::terminate())?;
    let mut interrupt = signal(SignalKind::interrupt())?;
    println!("Live report: http://{addr}");
    println!(
        "Authenticated reporter ingress: {} (forward this port with HTTP/2 TLS)",
        rpc.local_addr()?
    );
    let mut tasks = tokio::task::JoinSet::<Result<()>>::new();
    let done = stop.clone();
    tasks.spawn(async move {
        axum::serve(web, router)
            .with_graceful_shutdown(done.cancelled_owned())
            .await?;
        Ok(())
    });
    let done = stop.clone();
    tasks.spawn(async move {
        Server::builder()
            .max_concurrent_streams(64)
            .concurrency_limit_per_connection(4)
            .layer(tower::limit::GlobalConcurrencyLimitLayer::new(8))
            .add_service(grpc)
            .serve_with_incoming_shutdown(TcpListenerStream::new(rpc), done.cancelled_owned())
            .await?;
        Ok(())
    });
    let mut background = tokio::task::JoinSet::new();
    for logs in [false, true] {
        background.spawn(objects::offload(app.clone(), logs));
    }
    background.spawn(async move {
        if !matches!(
            tokio::task::spawn_blocking(move || archive::compact(&db)).await,
            Ok(Ok(()))
        ) {
            eprintln!("Graph compaction interrupted. Retrying on next startup.");
        }
        app.compacted.cancel();
        sync::run(app).await;
    });
    let status = tokio::select! {
        _=term.recv()=>Ok(()),
        _=interrupt.recv()=>Ok(()),
        result=tasks.join_next()=>result.unwrap()?,
    };
    stop.cancel();
    let _ = tokio::time::timeout(Duration::from_secs(8), async {
        while tasks.join_next().await.is_some() {}
        while background.join_next().await.is_some() {}
    })
    .await;
    status
}
