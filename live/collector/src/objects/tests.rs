//! Exercise the real gRPC handlers, SQLite queue and dashboard routes against a
//! loopback bucket. All requests use synthetic credentials and the real signer.
use super::*;
use crate::{
    Db, archive, canonical, http, logs,
    rpc::{
        Ingress,
        wire::{self, reporting_server::Reporting},
    },
    store, views,
};
use axum::{
    Router,
    body::Bytes,
    extract::State,
    http::{HeaderMap, StatusCode, Uri},
    response::{IntoResponse, Response},
};
use serde_json::{Value, json};
use std::{
    collections::HashMap,
    sync::{Arc, Mutex},
};
use tokio::{net::TcpListener, sync::Notify, time::timeout};
use tonic::{Code, Status};

const KEY: &str = "github:org/repo:42:1";
const DRV: &str = "/nix/store/aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa-hello.drv";
const BASE: &str = "https://private.example.test/bucket";

fn config(base: &str) -> Result<Bucket> {
    Bucket::configure(|key| match key {
        "NIX_CI_LIVE_GRAPH_URL" => Some(base.into()),
        "NIX_CI_LIVE_GRAPH_ACCESS_KEY_ID" => Some("fixture".into()),
        "NIX_CI_LIVE_GRAPH_SECRET_ACCESS_KEY" => Some("not-a-real-key".into()),
        _ => None,
    })?
    .context("Expected private storage")
}

#[test]
fn private_bucket_only_accepts_explicit_credentials_and_safe_targets() -> Result<()> {
    assert!(Bucket::configure(|k| (k == "AWS_ACCESS_KEY_ID").then(|| "ambient".into()))?.is_none());
    assert!(Bucket::configure(|k| (k == "NIX_CI_LIVE_GRAPH_URL").then(|| BASE.into())).is_err());
    for unsafe_url in [
        "http://localhost",
        "https://account:pass@bucket.test",
        "https://bucket.test/?token=oops",
        "https://bucket.test/#id",
    ] {
        assert!(config(unsafe_url).is_err());
    }
    let bucket = config(BASE)?;
    assert_eq!(bucket.graph, digest(format!("{BASE}/")));
    assert_eq!(bucket.logs, digest(format!("{BASE}/logs/v1/")));
    assert_eq!(bucket.logs, config(&format!("{BASE}/"))?.logs);
    let invalid = Block {
        id: "../logs/other".into(),
        namespace: None,
        data: None,
        log: None,
    };
    assert!(bucket.request(&invalid, None).is_err());
    Ok(())
}

#[test]
fn decompression_rejects_incorrect_lengths_digests_and_oversized_payloads() -> Result<()> {
    let mut block = Block {
        id: digest(b"abc"),
        data: None,
        namespace: None,
        log: Some((1, 0, 3)),
    };
    assert_eq!(block.decode(&zstd::bulk::compress(b"abc", 3)?)?, b"abc");
    assert!(block.decode(&zstd::bulk::compress(b"abd", 3)?).is_err());
    block.log = Some((1, 0, 4));
    assert!(block.decode(&zstd::bulk::compress(b"abc", 3)?).is_err());
    for (limit, log) in [
        (BLOCK_SIZE, Some((1, 0, BLOCK_SIZE as i64 + 1))),
        (1 << 20, None),
    ] {
        let payload = vec![1; limit + 1];
        block.log = log;
        block.id = digest(&payload);
        assert!(block.decode(&zstd::bulk::compress(&payload, 3)?).is_err());
    }
    Ok(())
}

#[derive(Default, PartialEq)]
enum Fault {
    #[default]
    None,
    Reject,
    Corrupt,
    Oversize,
    Missing,
    Redirect,
}

#[derive(Default)]
struct Remote {
    fault: Fault,
    objects: HashMap<String, Bytes>,
    requests: Vec<(Method, String)>,
    pause: Option<(Arc<Notify>, Arc<Notify>)>,
}

type BucketState = Arc<Mutex<Remote>>;

async fn respond(
    State(state): State<BucketState>,
    method: Method,
    uri: Uri,
    headers: HeaderMap,
    body: Bytes,
) -> Response {
    let signature = headers["authorization"].to_str().unwrap();
    assert!(signature.starts_with("AWS4-HMAC-SHA256 Credential=fixture/"));
    assert!(signature.contains("/auto/s3/aws4_request"));
    assert_eq!(headers["x-amz-content-sha256"], digest(&body));
    let path = uri.path().to_owned();
    let pause = {
        let mut bucket = state.lock().unwrap();
        bucket.requests.push((method.clone(), path.clone()));
        if method == Method::PUT {
            assert_eq!(headers["if-none-match"], "*");
            assert_eq!(headers["content-type"], "application/zstd");
            if bucket.fault == Fault::Reject {
                return StatusCode::SERVICE_UNAVAILABLE.into_response();
            }
            if bucket.objects.contains_key(&path) {
                return StatusCode::PRECONDITION_FAILED.into_response();
            }
            bucket.objects.insert(path, body);
            return StatusCode::OK.into_response();
        }
        assert_eq!(method, Method::GET);
        bucket.pause.take()
    };
    if let Some((started, resume)) = pause {
        started.notify_one();
        resume.notified().await;
    }
    let bucket = state.lock().unwrap();
    match bucket.fault {
        Fault::Corrupt => zstd::bulk::compress(b"[]", 3).unwrap().into_response(),
        Fault::Oversize => vec![0; (2 << 20) + 1].into_response(),
        Fault::Missing => (StatusCode::NOT_FOUND, "private bucket diagnostics").into_response(),
        Fault::Redirect => (StatusCode::FOUND, [("location", "/never-follow")]).into_response(),
        _ => bucket.objects.get(&path).cloned().unwrap().into_response(),
    }
}

struct Fixture {
    app: App,
    remote: BucketState,
    base: String,
}

impl Fixture {
    async fn new() -> Result<Self> {
        let mut app = App::test(Db::open(":memory:")?);
        app.db.with(views::init)?;
        app.client = reqwest::Client::builder()
            .no_proxy()
            .redirect(reqwest::redirect::Policy::none())
            .timeout(Duration::from_secs(5))
            .build()?;
        let remote = BucketState::default();
        let socket = TcpListener::bind("127.0.0.1:0").await?;
        let mut bucket = config(BASE)?;
        bucket.base = Url::parse(&format!("http://{}/bucket/", socket.local_addr()?))?;
        app.objects = Some(Arc::new(bucket));
        let router = Router::new().fallback(respond).with_state(remote.clone());
        tokio::spawn(async move {
            axum::serve(socket, router).await.unwrap();
        });
        let listener = TcpListener::bind("127.0.0.1:0").await?;
        let address = listener.local_addr()?;
        let router = http::router(app.clone(), address)?;
        tokio::spawn(async move {
            axum::serve(listener, router).await.unwrap();
        });
        let fixture = Self {
            app,
            remote,
            base: format!("http://{address}/api/runs"),
        };
        fixture.register("live", "42").await?;
        Ok(fixture)
    }

    fn url(&self, key: &str) -> String {
        let encoded: String = url::form_urlencoded::byte_serialize(key.as_bytes()).collect();
        format!("{}/{encoded}", self.base)
    }

    async fn register(&self, id: &str, run: &str) -> Result<()> {
        let registration = wire::RegisterRequest {
            invocation_id: id.into(),
            run: Some(wire::RunMetadata {
                repository: "org/repo".into(),
                repository_id: "123".into(),
                run_id: run.into(),
                run_attempt: Some(1),
                ..Default::default()
            }),
            job: Some(wire::JobMetadata {
                job_id: "plan".into(),
                kind: "planner".into(),
                check_run_id: "44".into(),
                ..Default::default()
            }),
        };
        let response = Ingress(self.app.clone())
            .register_invocation(request(registration))
            .await?;
        assert!(response.get_ref().accepts_log_chunks);
        Ok(())
    }

    async fn log(&self, suffix: &str) -> Result<reqwest::Response> {
        Ok(self
            .app
            .client
            .get(format!("{}?log={DRV}{suffix}", self.url(KEY)))
            .send()
            .await?)
    }

    async fn page(&self, suffix: &str) -> Result<Value> {
        let res = self.log(suffix).await?.error_for_status()?;
        assert_eq!(res.headers()["cache-control"], "no-store");
        Ok(res.json::<Value>().await?["log"].take())
    }

    async fn download(&self) -> Result<Bytes> {
        let res = self.log("&download=1").await?.error_for_status()?;
        assert_eq!(res.headers()["content-type"], "application/octet-stream");
        assert!(
            res.headers()["content-disposition"]
                .to_str()?
                .starts_with("attachment;")
        );
        Ok(res.bytes().await?)
    }

    async fn upload(&self, logs: bool) -> Result<bool> {
        self.app
            .objects
            .as_ref()
            .unwrap()
            .upload(&self.app, logs)
            .await
    }

    fn pause(&self) -> (Arc<Notify>, Arc<Notify>) {
        let pair = (Arc::new(Notify::new()), Arc::new(Notify::new()));
        self.remote.lock().unwrap().pause = Some(pair.clone());
        pair
    }

    fn fault(&self, value: Fault) {
        self.remote.lock().unwrap().fault = value;
    }
    fn age(&self) -> Result<()> {
        self.app.db.with(|c| {
            c.execute("UPDATE log_blocks SET modified=0", [])?;
            Ok(())
        })
    }
    fn pending(&self) -> Result<i64> {
        self.app.db.with(|c| {
            Ok(c.query_row(
                "SELECT value FROM metadata WHERE key='log_pending_bytes'",
                [],
                |r| r.get(0),
            )?)
        })
    }
}

fn request<T>(data: T) -> tonic::Request<T> {
    let mut req = tonic::Request::new(data);
    req.metadata_mut()
        .insert("authorization", "Bearer local-test".parse().unwrap());
    req
}

async fn publish(app: &App, events: Vec<wire::Event>) -> Result<u64, Status> {
    let batch = wire::EventBatch {
        invocation_id: "live".into(),
        stream_id: "reporter".into(),
        events,
    };
    Ok(Ingress(app.clone())
        .publish(request(batch))
        .await?
        .into_inner()
        .last_sequence)
}

fn chunk(sequence: u64, offset: usize, bytes: &[u8]) -> wire::Event {
    wire::Event {
        sequence: Some(sequence),
        occurred_at_ms: Some(1000),
        kind: "log_chunk".into(),
        drv_path: DRV.into(),
        log_offset: Some(offset as u64),
        log_chunk: Some(bytes.to_vec()),
        ..Default::default()
    }
}

fn plan() -> wire::Event {
    wire::Event {
        sequence: Some(1),
        occurred_at_ms: Some(1000),
        kind: "plan".into(),
        derivations: (0..128)
            .map(|i| wire::Derivation {
                drv_path: format!("/nix/store/{i}.drv"),
                outputs: vec![format!("out-{i}")],
                dependencies: vec!["lib.drv".into()],
                ..Default::default()
            })
            .collect(),
        ..Default::default()
    }
}

#[tokio::test]
async fn graph_upload_retries_verify_existing_objects_and_bind_download_to_requested_run()
-> Result<()> {
    let f = Fixture::new().await?;
    f.register("other", "43").await?;
    publish(&f.app, vec![plan()]).await?;
    let detail = f
        .app
        .client
        .get(f.url(KEY))
        .send()
        .await?
        .error_for_status()?
        .json::<Value>()
        .await?;
    let block = &detail["derivationBlocks"][0];
    assert_eq!(block["count"], 128);
    let id = block["id"].as_str().unwrap();
    let original = f.app.read_block(id).await?;
    let url = format!("{}?derivations={id}", f.url(KEY));

    for failure in [
        Fault::Reject,
        Fault::Corrupt,
        Fault::Oversize,
        Fault::Redirect,
    ] {
        f.fault(failure);
        assert!(f.upload(false).await.is_err());
        assert_eq!(f.app.read_block(id).await?, original);
    }
    f.fault(Fault::None);
    assert!(f.upload(false).await?);
    assert!(!f.upload(false).await?);
    f.app.db.with(|c| {
        let (empty, ns): (bool, String) = c.query_row(
            "SELECT data IS NULL,remote FROM graph_blocks WHERE id=?",
            [id],
            |r| Ok((r.get(0)?, r.get(1)?)),
        )?;
        assert!(empty);
        assert_eq!(ns, digest(format!("{BASE}/")));
        Ok(())
    })?;
    let mut switched = f.app.clone();
    switched.objects = None;
    assert!(switched.read_block(id).await.is_err());
    let mut other = config("https://different.invalid/private")?;
    other.base = f.app.objects.as_ref().unwrap().base.clone();
    switched.objects = Some(Arc::new(other));
    assert_eq!(
        switched.read_block(id).await.unwrap_err().to_string(),
        "Wrong storage namespace"
    );
    let response = f.app.client.get(&url).send().await?.error_for_status()?;
    assert_eq!(response.bytes().await?.as_ref(), original);
    let count = f.remote.lock().unwrap().requests.len();
    for invalid in [
        format!("{}?derivations={id}", f.url("github:org/repo:43:1")),
        format!("{}?derivations=unknown", f.url(KEY)),
    ] {
        assert_eq!(
            f.app.client.get(invalid).send().await?.status(),
            StatusCode::NOT_FOUND
        );
    }
    {
        let bucket = f.remote.lock().unwrap();
        assert_eq!(bucket.requests.len(), count);
        assert!(
            bucket
                .requests
                .iter()
                .all(|(_, path)| path == &format!("/bucket/graphs/v1/{id}.json.zst"))
        );
        assert_eq!(bucket.objects.len(), 1);
    }
    f.fault(Fault::Missing);
    let unavailable = f.app.client.get(url).send().await?;
    assert_eq!(unavailable.status(), StatusCode::SERVICE_UNAVAILABLE);
    assert!(
        !unavailable
            .text()
            .await?
            .contains("private bucket diagnostics")
    );
    Ok(())
}

#[tokio::test]
async fn shutdown_before_verification_leaves_the_pending_block_local() -> Result<()> {
    let f = Fixture::new().await?;
    publish(&f.app, vec![plan()]).await?;
    let (started, _resume) = f.pause();
    let task = tokio::spawn(offload(f.app.clone(), false));
    timeout(Duration::from_secs(5), started.notified()).await?;
    f.app.shutdown.cancel();
    timeout(Duration::from_secs(5), task).await??;
    f.app.db.with(|c| {
        assert!(c.query_row(
            "SELECT data IS NOT NULL AND remote IS NULL FROM graph_blocks",
            [],
            |r| r.get::<_, bool>(0)
        )?);
        Ok(())
    })
}

#[tokio::test]
async fn log_batches_are_atomic_replayable_and_separate_from_projection() -> Result<()> {
    let f = Fixture::new().await?;
    let revision = f.app.db.with(store::revision)?;
    let original = chunk(1, 0, b"ci-probe42\n");
    assert_eq!(publish(&f.app, vec![original.clone()]).await?, 1);
    let id = f.page("&job=plan").await?["id"].clone();
    assert_eq!(publish(&f.app, vec![original.clone()]).await?, 1);
    let mut unsafe_path = chunk(2, 11, b"wrong");
    unsafe_path.drv_path = "/tmp/unsafe.drv".into();
    for invalid in [
        vec![chunk(2, 11, &vec![0; 128 * 1024 + 1])],
        vec![unsafe_path],
        vec![chunk(2, 11, b"a"), chunk(3, 13, b"gap")],
        vec![chunk(2, 3, b"overlap")],
    ] {
        assert_eq!(
            publish(&f.app, invalid).await.unwrap_err().code(),
            Code::InvalidArgument
        );
    }
    assert_eq!(f.download().await?.as_ref(), b"ci-probe42\n");
    assert!(f.page("&job=other").await?.is_null());
    for invalid in [
        "&after=-1",
        "&before=foo",
        "&after=9007199254740992",
        "&before=1&after=2",
    ] {
        assert_eq!(f.log(invalid).await?.status(), StatusCode::BAD_REQUEST);
    }
    publish(&f.app, vec![chunk(2, 0, b"new")]).await?;
    assert_ne!(id, f.page("").await?["id"]);
    assert_eq!(publish(&f.app, vec![original]).await?, 2);
    assert_eq!(
        publish(&f.app, vec![chunk(1, 0, b"different")])
            .await
            .unwrap_err()
            .code(),
        Code::AlreadyExists
    );
    assert_eq!(f.download().await?.as_ref(), b"new");
    assert_eq!(f.app.db.with(store::revision)?, revision);
    assert!(f.app.db.with(|c| store::events(c, KEY, false))?.is_empty());
    let raw = f
        .app
        .client
        .get(f.url(KEY))
        .send()
        .await?
        .error_for_status()?
        .text()
        .await?;
    assert!(!raw.contains("ci-probe42") && !raw.contains("log_chunk"));
    f.app.db.with(|c|{
        assert_eq!(c.query_row("SELECT count(*) FROM events WHERE event LIKE '%ci-probe42%' OR json_extract(event,'$.logChunk') IS NOT NULL",[],|r|r.get::<_,i64>(0))?,0);
        Ok(())
    })?;
    publish(&f.app, vec![chunk(3, 0, &[])]).await?;
    assert!(f.page("").await?.is_null());
    assert_eq!(f.log("&download=1").await?.status(), StatusCode::NOT_FOUND);
    assert_eq!(f.pending()?, 0);
    Ok(())
}

#[tokio::test]
async fn stream_pages_preserve_utf8_across_writes_and_in_both_directions() -> Result<()> {
    let f = Fixture::new().await?;
    let text = format!("a☃{}☃end", "x".repeat(BLOCK_SIZE - 4));
    let data = text.as_bytes();
    publish(&f.app, vec![chunk(1, 0, &data[..2])]).await?;
    let start = f.page("").await?;
    assert_eq!(start["text"], "a");
    assert_eq!(start["end"], 1);
    publish(
        &f.app,
        vec![
            chunk(2, 2, &data[2..BLOCK_SIZE / 2]),
            chunk(3, BLOCK_SIZE / 2, &data[BLOCK_SIZE / 2..BLOCK_SIZE]),
            chunk(4, BLOCK_SIZE, &data[BLOCK_SIZE..]),
        ],
    )
    .await?;
    assert!(f.upload(true).await?); // A full block is available before the tail settles.
    let middle = f.page("&after=1").await?;
    let last = f.page(&format!("&after={}", middle["end"])).await?;
    assert_eq!(last["text"], "☃end");
    assert_eq!(
        format!(
            "a{}{}",
            middle["text"].as_str().unwrap(),
            last["text"].as_str().unwrap()
        ),
        text
    );
    assert_eq!(
        f.page(&format!("&after={}", last["end"])).await?["text"],
        ""
    );
    assert_eq!(f.download().await?.as_ref(), data);

    let text = format!("token=example-diagnostic\n☃{}", "z".repeat(BLOCK_SIZE - 2));
    let chunks = text
        .as_bytes()
        .chunks(BLOCK_SIZE / 2)
        .enumerate()
        .map(|(i, bytes)| chunk(i as u64 + 5, i * BLOCK_SIZE / 2, bytes))
        .collect();
    publish(&f.app, chunks).await?;
    let tail = f.page("").await?;
    let head = f.page(&format!("&before={}", tail["start"])).await?;
    assert_eq!(head["end"], tail["start"]);
    assert_eq!(
        format!(
            "{}{}",
            head["text"].as_str().unwrap(),
            tail["text"].as_str().unwrap()
        ),
        text
    );
    Ok(())
}

#[tokio::test]
async fn offloaded_log_bytes_mix_with_a_local_tail_and_fail_closed_on_storage_errors() -> Result<()>
{
    let f = Fixture::new().await?;
    let bytes = &[0, 1, 2, 255, 254, 0, 128];
    publish(&f.app, vec![chunk(1, 0, bytes)]).await?;
    assert!(!f.upload(true).await?); // Young, partially filled tails stay local.
    f.age()?;
    f.fault(Fault::Corrupt);
    assert!(f.upload(true).await.is_err());
    assert!(f.pending()? > 0);
    assert_eq!(f.download().await?.as_ref(), bytes);
    f.fault(Fault::None);
    assert!(f.upload(true).await?);
    assert_eq!(f.pending()?, 0);
    assert!(
        f.remote
            .lock()
            .unwrap()
            .objects
            .contains_key(&format!("/bucket/logs/v1/{}.zst", digest(bytes)))
    );
    publish(&f.app, vec![chunk(2, bytes.len(), b"more")]).await?;
    assert_eq!(f.download().await?.as_ref(), [&bytes[..], b"more"].concat());
    f.fault(Fault::Missing);
    assert_eq!(
        f.log("&download=1").await?.status(),
        StatusCode::SERVICE_UNAVAILABLE
    );
    f.fault(Fault::None);
    f.app.db.with(|c| {
        c.execute(
            "UPDATE log_blocks SET remote='another' WHERE data IS NULL",
            [],
        )?;
        Ok(())
    })?;
    assert_eq!(f.log("").await?.status(), StatusCode::SERVICE_UNAVAILABLE);
    Ok(())
}

#[tokio::test]
async fn upload_racing_an_append_does_not_discard_the_tail_and_trimming_is_visible() -> Result<()> {
    let f = Fixture::new().await?;
    publish(&f.app, vec![chunk(1, 0, b"first")]).await?;
    f.age()?;
    let (started, resume) = f.pause();
    let append = async {
        timeout(Duration::from_secs(5), started.notified()).await?;
        let result = publish(&f.app, vec![chunk(2, 5, b" second")]).await;
        resume.notify_one();
        Ok::<_, anyhow::Error>(result?)
    };
    let (upload, through) = tokio::try_join!(f.upload(true), append)?;
    assert!(upload);
    assert_eq!(through, 2);
    assert!(f.pending()? > 0);
    assert_eq!(f.download().await?.as_ref(), b"first second");
    f.app.db.write(|c| logs::trim(c, 1))?;
    assert_eq!(f.pending()?, 0);
    assert_eq!(f.log("&download=1").await?.status(), StatusCode::NOT_FOUND);
    publish(&f.app, vec![chunk(3, 12, b" third")]).await?;
    let page = f.page("").await?;
    assert_eq!(page["truncated"], true);
    assert_eq!(page["retainedFrom"], 12);
    assert_eq!(page["text"], " third");
    let partial = f.log("&download=1").await?;
    assert_eq!(partial.headers()["content-length"], "6");
    assert!(
        partial.headers()["content-disposition"]
            .to_str()?
            .contains("partial")
    );
    assert_eq!(partial.bytes().await?.as_ref(), b" third");
    Ok(())
}

#[tokio::test]
async fn legacy_inline_evidence_compacts_idempotently_without_changing_acknowledgements()
-> Result<()> {
    let dir = tempfile::tempdir()?;
    let file = dir.path().join("legacy.sqlite");
    let app = App::test(Db::open(&file)?);
    let registration = wire::RegisterRequest {
        invocation_id: "live".into(),
        run: Some(wire::RunMetadata {
            repository: "org/repo".into(),
            repository_id: "123".into(),
            run_id: "42".into(),
            run_attempt: Some(1),
            ..Default::default()
        }),
        job: Some(wire::JobMetadata {
            job_id: "plan".into(),
            kind: "planner".into(),
            check_run_id: "44".into(),
            ..Default::default()
        }),
    };
    Ingress(app.clone())
        .register_invocation(request(registration))
        .await?;
    assert_eq!(publish(&app, vec![plan()]).await?, 1);
    let revision = app.db.with(store::revision)?;
    let mut original: Value = app.db.with(|c| {
        let data: String = c.query_row("SELECT event FROM events", [], |r| r.get(0))?;
        Ok(serde_json::from_str(&data)?)
    })?;
    let block = original
        .as_object_mut()
        .unwrap()
        .shift_remove("derivationBlock")
        .unwrap();
    let id = block["id"].as_str().unwrap();
    let data = app.read_block(id).await?;
    original["derivations"] = serde_json::from_slice(&data)?;

    // Simulate an existing volume with a live batch and two fallback archives
    // from before graph and timeline deduplication.
    app.db.write(|tx|{
        tx.execute("UPDATE events SET event=?",[canonical(&original)])?;
        tx.execute("DELETE FROM graph_blocks",[])?;
        let mut reg=store::invocations(tx,KEY)?.remove(0);
        reg["invocationId"]="archived".into();
        let archives=json!([{"registration":reg,"events":[original,{"kind":"invocation_finish","sequence":2,
            "occurredAtMs":2000,"terminal":true,"status":"success"}]}]);
        for archive in ["plan","report"] {
            tx.execute("INSERT INTO artifact_reports VALUES (?,?,?)",params![KEY,archive,canonical(&archives)])?;
        }
        Ok(())
    })?;
    assert_eq!(publish(&app, vec![plan()]).await?, 1);
    archive::compact(&app.db)?;
    app.db.with(|c| {
        c.execute("DELETE FROM metadata WHERE key='compact_evidence'", [])?;
        Ok(())
    })?;
    drop(app);

    let app = App::test(Db::open(&file)?);
    archive::compact(&app.db)?;
    assert_eq!(publish(&app, vec![plan()]).await?, 1);
    assert_eq!(app.db.with(store::revision)?, revision);
    assert_eq!(app.read_block(id).await?, data);
    let metadata = app.db.with(|db| store::run(db, KEY))?.unwrap();
    let project = |summary| {
        app.db
            .with(|c| views::project_run(c, &metadata, now_ms(), 90000, summary))
    };
    assert_eq!(project(false)?["jobs"][0]["source"], "artifact");
    app.db.with(|c| {
        assert_eq!(
            c.query_row("SELECT count(*) FROM graph_blocks", [], |r| r
                .get::<_, i64>(0))?,
            1
        );
        assert_eq!(
            c.query_row("SELECT count(*) FROM artifact_timelines", [], |r| r
                .get::<_, i64>(0))?,
            1
        );
        for report in store::artifact_headers(c, KEY, None)? {
            assert_eq!(
                store::artifact_events(c, &report)?[0]["derivationBlock"],
                block
            );
        }
        c.execute("DELETE FROM artifact_timelines", [])?;
        Ok(())
    })?;
    // Summary and complete live streams never read a superseded timeline.
    assert!(project(true).is_ok());
    let finish = wire::Event {
        sequence: Some(2),
        occurred_at_ms: Some(2000),
        kind: "invocation_finish".into(),
        terminal: Some(true),
        status: "success".into(),
        ..Default::default()
    };
    assert_eq!(publish(&app, vec![finish]).await?, 2);
    let detail = project(false)?;
    assert_eq!(detail["jobs"][0]["source"], "live");
    assert_eq!(detail["derivationBlocks"], json!([block]));
    Ok(())
}
