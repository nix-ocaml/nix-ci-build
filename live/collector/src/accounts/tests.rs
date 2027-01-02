//! Real SQLite and loopback HTTP with a synthetic GitHub App key.
use super::*;
use axum::{
    Json, Router,
    body::{Bytes, to_bytes},
    extract::State,
    http::{StatusCode, Uri, header},
    response::{IntoResponse, Response},
};
use base64::{Engine, engine::general_purpose::URL_SAFE_NO_PAD as B64};
use serde_json::json;
use sha2::{Digest, Sha256};
use tokio::sync::Notify;

const SECRET: &str = "session-secret-only-for-unit-tests-123456";
const PRIVATE_KEY: &[u8] = include_bytes!("../../tests/github-test.pem");

fn environment(name: &str) -> Option<String> {
    Some(
        match name {
            "NIX_CI_LIVE_ACCESS_MODE" => "github",
            "NIX_CI_LIVE_GITHUB_APP_ID" => "12",
            "NIX_CI_LIVE_PUBLIC_URL" => "https://dashboard.example.test/",
            "NIX_CI_LIVE_ADMIN_IDS" => "1, 4",
            "NIX_CI_LIVE_GITHUB_CLIENT_ID" => "client",
            "NIX_CI_LIVE_GITHUB_CLIENT_SECRET" => "secret",
            "NIX_CI_LIVE_SESSION_SECRET" | "NIX_CI_LIVE_GITHUB_WEBHOOK_SECRET" => SECRET,
            "NIX_CI_LIVE_GITHUB_PRIVATE_KEY_FILE" => "github-test.pem",
            _ => return None,
        }
        .to_string(),
    )
}

pub(super) fn application(db: Db) -> Result<GitHubApp> {
    let client = reqwest::Client::builder()
        .redirect(reqwest::redirect::Policy::none())
        .no_proxy()
        .build()?;
    db.with(crate::sync::init)?;
    GitHubApp::configure(db, client, environment, |_| Ok(PRIVATE_KEY.to_vec()))?
        .context("Expected GitHub mode")
}

fn cookie(value: &str) -> HeaderMap {
    let mut headers = HeaderMap::new();
    headers.insert(
        header::COOKIE,
        value.split(';').next().unwrap().parse().unwrap(),
    );
    headers
}

fn install() -> Value {
    json!({"id":10,"app_id":12,"account":{"id":500,"login":"our-team","type":"Organization"},"permissions":{"checks":"write"}})
}

fn repo() -> Value {
    json!({"id":101,"full_name":"Our-Team/Project","private":true})
}
fn other() -> Value {
    json!({"id":102,"full_name":"our-team/other","private":true})
}
fn identity() -> Value {
    json!({"repositoryId":"101","repository":"our-team/project","startedAtMs":now_ms()+10_000})
}

#[test]
fn config_rejects_unsafe_origins_ids_and_keys() -> Result<()> {
    for value in [
        "http://example.org",
        "https://u:p@example.com",
        "https://example.com/path",
        "https://example.com/?q=a",
        "//invalid",
    ] {
        assert!(origin(value).is_err());
    }
    assert_eq!(origin("http://[::1]:8799")?, "http://[::1]:8799");
    for value in ["", "0", "01", "+1", "9007199254740992"] {
        assert!(!valid_id(value));
    }
    for value in [
        "https://evil.test",
        "//evil.test",
        "/\\evil.test",
        "/\nnext",
    ] {
        assert_eq!(credentials::safe_return(value), "/");
    }
    let db = Db::open(":memory:")?;
    let client = reqwest::Client::new();
    assert!(
        GitHubApp::configure(db.clone(), client.clone(), |_| None, |_| unreachable!())?.is_none()
    );
    assert!(GitHubApp::configure(db.clone(), client.clone(), environment, |_| Ok(vec![])).is_err());
    let app = application(db)?;
    let jwt = app.app_jwt()?;
    assert_eq!(
        jsonwebtoken::decode_header(&jwt)?.alg,
        jsonwebtoken::Algorithm::RS256
    );
    let claims: Value = serde_json::from_slice(&B64.decode(jwt.split('.').nth(1).unwrap())?)?;
    assert_eq!(claims["iss"], "12");
    assert_eq!(
        claims["exp"].as_i64().unwrap() - claims["iat"].as_i64().unwrap(),
        600
    );
    Ok(())
}

#[test]
fn node_credentials_oauth_and_sessions_survive_restart() -> Result<()> {
    let folder = tempfile::tempdir()?;
    let path = folder.path().join("events.sqlite");
    {
        let app = application(Db::open(&path)?)?;
        // Produced with the previous collector's AES-256-GCM codec. This must
        // continue to work independently of the Rust encoder.
        let ciphertext = "MDEyMzQ1Njc4OWFi.G0ETmfQAgv6h7tAa7ZLSKA.y-FMCetFh79tpWAUrPogGGBhoe5RadKwUcswyYFEjxhMFF69ao02aEs388h2ZoWL_joSiPS1A1jYE7iqEk_V0brHjuOuQ3_RONpzssK4dMRABTmK9dU4wJ38TqGDzBvNzaZTjKpFYI4E6A";
        app.db.write(|tx| {
            store::save_user(tx, &json!({"login":"alice"}), "1", ciphertext)?;
            tx.execute_batch("INSERT INTO connection_sessions VALUES (
                '3f3af1ecebbd1410ab417ec0d27bbfcb5d340e177ae159b59fc8626c2dfd9175','1','csrf',4102444800000);
                INSERT INTO connection_oauth VALUES (
                '4ba69735ca53765ed6a709edb56c6ea236b7193a3b29a6b390c346f0f4340e4e',
                'd4c3e8a11256ab82a4fc72560eb4a2b0e87bad820c290dd9b03616de240aa6db',
                'MDEyMzQ1Njc4OWFi.REwWjxUOZCaI7LqDn6_uWQ.krVIGOFGnalL6A','/runs/123',4102444800000)")?;
            Ok(())
        })?;
    }
    let app = application(Db::open(&path)?)?;
    let value: String = app.db.with(|db| {
        Ok(db.query_row("SELECT credentials FROM connection_users", [], |r| r.get(0))?)
    })?;
    let data = credentials::open(&app.cipher, &value, "1")?;
    assert_eq!(data["accessToken"], "user-secret");
    assert_eq!(data["refreshToken"], "refresh-secret");
    assert!(credentials::open(&app.cipher, &value, "2").is_err());
    let headers = cookie("__Host-nix_ci_live_session=session");
    assert_eq!(app.require_session(&headers)?.user["login"], "alice");
    let oauth = cookie("__Host-nix_ci_live_oauth=browser");
    assert!(app.consume_oauth(&headers, "state").is_err());
    assert_eq!(
        app.consume_oauth(&oauth, "state")?,
        (json!("verifier"), "/runs/123".into())
    );
    assert!(app.consume_oauth(&oauth, "state").is_err());
    assert!(app.logout(&headers)?.contains("Max-Age=0"));
    assert!(app.session(&headers)?.is_none());
    Ok(())
}

#[test]
fn signatures_cover_exact_body_and_reject_ambiguous_headers() {
    // GitHub webhook validation example.
    let expected = "sha256=757107ea0eb2509fc211221cce984b8a37570b6d7586c22c46f4379c8b043e17";
    let secret = b"It's a Secret to Everybody";
    assert!(http::verify_webhook(
        b"Hello, World!",
        Some(expected),
        secret
    ));
    assert!(!http::verify_webhook(
        b"Hello, World! ",
        Some(expected),
        secret
    ));
    assert!(!http::verify_webhook(b"Hello, World!", None, secret));
    assert!(!http::verify_webhook(
        b"Hello, World!",
        Some(&expected.to_uppercase()),
        secret
    ));
}

#[derive(Default)]
struct Fixture {
    installation: Value,
    inventory: Vec<Value>,
    total: Option<u64>,
    user_error: Option<StatusCode>,
    verifier: Option<String>,
    renewals: usize,
    grants: Vec<Value>,
    pause_at: &'static str,
    pause: Option<(Arc<Notify>, Arc<Notify>)>,
}

async fn respond(
    State(state): State<Arc<Mutex<Fixture>>>,
    path: Uri,
    headers: HeaderMap,
    body: Bytes,
) -> Response {
    let pause = {
        let mut data = state.lock().unwrap();
        if data.pause_at == path.path() {
            data.pause.take()
        } else {
            None
        }
    };
    if let Some((started, resume)) = pause {
        started.notify_one();
        resume.notified().await;
    }
    let mut data = state.lock().unwrap();
    let body: Value = serde_json::from_slice(&body).unwrap_or_default();
    let token = headers
        .get(header::AUTHORIZATION)
        .and_then(|v| v.to_str().ok())
        .unwrap_or("");
    let result = match path.path() {
        "/login/oauth/access_token" => {
            let token = if body["grant_type"] == "refresh_token" {
                assert_eq!(body["refresh_token"], "refresh-secret");
                data.renewals += 1;
                "alice"
            } else {
                data.verifier = body["code_verifier"].as_str().map(str::to_owned);
                body["code"].as_str().unwrap()
            };
            json!({"access_token":token, "refresh_token":"refresh-secret", "expires_in":3600})
        }
        "/user" => {
            if token == "Bearer alice" {
                json!({"id":1,"login":"alice"})
            } else {
                json!({"id":2,"login":"bob"})
            }
        }
        "/app" => json!({"slug":"nix-ci-build"}),
        "/user/installations" => {
            if let Some(status) = data.user_error {
                return (status, "sensitive upstream error").into_response();
            }
            json!({"installations":[data.installation]})
        }
        "/user/installations/10/repositories" => {
            let visible = if token == "Bearer alice" {
                repo()
            } else {
                other()
            };
            json!({"repositories":[visible]})
        }
        "/repos/our-team/project/installation" => data.installation.clone(),
        "/repos/our-team/project" => repo(),
        "/app/installations" => json!([data.installation]),
        "/app/installations/10/access_tokens" => {
            data.grants.push(body.clone());
            let token = if body["permissions"]["checks"] == "write" {
                "writer"
            } else if body["repository_ids"].is_null() {
                "inventory"
            } else {
                "reader"
            };
            json!({"token":token,"permissions":body["permissions"],"expires_at":"2100-01-01T00:00:00Z"})
        }
        "/installation/repositories" => {
            assert_eq!(token, "Bearer inventory");
            let start = if path.query().unwrap().ends_with("page=2") {
                100
            } else {
                0
            };
            let page: Vec<_> = data.inventory.iter().skip(start).take(100).collect();
            json!({"repositories":page,"total_count":data.total.unwrap_or(data.inventory.len() as u64)})
        }
        _ => return StatusCode::NOT_FOUND.into_response(),
    };
    Json(result).into_response()
}

async fn setup() -> Result<(GitHubApp, Arc<Mutex<Fixture>>)> {
    let state = Arc::new(Mutex::new(Fixture {
        installation: install(),
        inventory: vec![repo(), other()],
        ..Fixture::default()
    }));
    let fake = Router::new().fallback(respond).with_state(state.clone());
    let socket = tokio::net::TcpListener::bind("127.0.0.1:0").await?;
    let github = test_application(
        Db::open(":memory:")?,
        format!("http://{}", socket.local_addr()?),
    )?;
    tokio::spawn(async move {
        axum::serve(socket, fake).await.unwrap();
    });
    Ok((github, state))
}

async fn login(github: &GitHubApp, user: &str) -> Result<(HeaderMap, String)> {
    let (url, browser) = github.begin_oauth("/runs/123?job=1")?;
    let auth = Url::parse(&url)?;
    let params = auth.query_pairs().collect::<HashMap<_, _>>();
    assert_eq!(params["code_challenge_method"], "S256");
    let state = &params["state"];
    let cookie = cookie(&browser);
    assert!(
        github
            .finish_oauth(&HeaderMap::new(), user, state)
            .await
            .is_err()
    );
    let (target, cookies) = github.finish_oauth(&cookie, user, state).await?;
    assert!(github.finish_oauth(&cookie, user, state).await.is_err());
    assert_eq!(target, "/runs/123?job=1");
    assert!(cookies[0].starts_with("__Host-nix_ci_live_session="));
    assert!(cookies[0].ends_with("; Path=/; HttpOnly; SameSite=Lax; Max-Age=604800; Secure"));
    Ok((
        self::cookie(&cookies[0]),
        params["code_challenge"].to_string(),
    ))
}

async fn parse(response: Response) -> Result<Value> {
    Ok(serde_json::from_slice(
        &to_bytes(response.into_body(), 100_000).await?,
    )?)
}

#[tokio::test]
async fn oauth_pkce_csrf_two_users_and_admin_filtering() -> Result<()> {
    let (app, fixture) = setup().await?;
    let (mut alice, challenge) = login(&app, "alice").await?;
    let verifier = fixture.lock().unwrap().verifier.take().unwrap();
    assert_eq!(B64.encode(Sha256::digest(verifier)), challenge);
    let (bob, _) = login(&app, "bob").await?;
    assert_eq!(
        app.cached_ids(&alice)?.unwrap(),
        HashSet::from(["101".to_owned()])
    );
    assert_eq!(
        app.cached_ids(&bob)?.unwrap(),
        HashSet::from(["102".to_owned()])
    );
    let payload = parse(app.session_payload(&alice, false).await?).await?;
    assert_eq!(
        payload["connections"][0]["repositories"],
        json!([{"id":"101","fullName":"our-team/project","private":true}])
    );
    assert_eq!(
        payload["installUrl"],
        "https://github.com/apps/nix-ci-build/installations/new"
    );
    assert_eq!(payload["isAdmin"], true);
    assert!(!payload.to_string().contains("refresh-secret"));
    let session = app.require_session(&alice)?;
    assert_eq!(
        http::require_csrf(&session, &alice).unwrap_err().status,
        403
    );
    alice.insert(
        "x-csrf-token",
        payload["csrfToken"].as_str().unwrap().parse()?,
    );
    http::require_csrf(&session, &alice)?;
    alice.append("x-csrf-token", "wrong".parse()?);
    assert!(http::require_csrf(&session, &alice).is_err());
    let health = parse(app.admin_health(&alice).await?).await?;
    assert_eq!(health["repositories"].as_array().unwrap().len(), 1);
    assert_eq!(health["repositories"][0]["repository"], "our-team/project");
    assert_eq!(app.admin_health(&bob).await.unwrap_err().status, 403);
    alice.append(header::COOKIE, alice[header::COOKIE].clone());
    assert!(app.session(&alice)?.is_none());
    Ok(())
}

#[tokio::test]
async fn stale_grants_and_rotation_cannot_keep_revoked_sessions_alive() -> Result<()> {
    let (app, fixture) = setup().await?;
    let (alice, _) = login(&app, "alice").await?;
    let old = credentials::seal(
        &app.cipher,
        &json!({"accessToken":"expired","expiresAtMs":100,"refreshToken":"refresh-secret"}),
        "1",
    )?;
    app.db.with(|db| {
        db.execute(
            "UPDATE connection_users SET credentials=?, refreshed_at=0",
            [old],
        )?;
        Ok(())
    })?;
    assert!(app.cached_ids(&alice)?.is_none());
    let (a, b) = tokio::join!(
        app.refresh_session(&alice, false),
        app.refresh_session(&alice, false)
    );
    a?;
    b?;
    assert_eq!(fixture.lock().unwrap().renewals, 1);
    fixture.lock().unwrap().user_error = Some(StatusCode::INTERNAL_SERVER_ERROR);
    let error = app.refresh_session(&alice, true).await.unwrap_err();
    assert_eq!(error.status, 503);
    assert!(!error.message.contains("sensitive"));
    assert!(app.session(&alice)?.is_some());
    fixture.lock().unwrap().user_error = Some(StatusCode::UNAUTHORIZED);
    assert_eq!(
        app.refresh_session(&alice, true).await.unwrap_err().status,
        401
    );
    assert!(app.session(&alice)?.is_none());
    assert!(app.db.with(|db| store::repository_ids(db, "1"))?.is_empty());
    Ok(())
}

#[tokio::test]
async fn fresh_checks_need_a_separate_repo_scope_and_an_active_grant() -> Result<()> {
    let (app, fixture) = setup().await?;
    let (alice, _) = login(&app, "alice").await?;
    let identity = identity();
    assert!(!app.can_publish_checks(&identity).await?);
    assert!(app.reconcile_installations().await?);
    assert!(app.can_publish_checks(&identity).await?);
    let mut prior = identity.clone();
    prior["startedAtMs"] = json!(1);
    assert!(app.installation_token(&prior, true).await?.is_none());
    assert_eq!(
        app.installation_token(&identity, true).await?.as_deref(),
        Some("writer")
    );
    assert_eq!(
        app.installation_token(&identity, false).await?.as_deref(),
        Some("reader")
    );
    {
        let mut data = fixture.lock().unwrap();
        assert_eq!(
            data.grants,
            vec![
                json!({"permissions":{"metadata":"read"}}),
                json!({"repository_ids":[101],"permissions":{"checks":"write"}}),
                json!({"repository_ids":[101],"permissions":{"actions":"read","metadata":"read"}})
            ]
        );
        data.installation["permissions"]["checks"] = json!("read");
    }
    assert!(app.installation_token(&identity, true).await?.is_none());
    assert!(!app.can_publish_checks(&identity).await?);
    assert!(app.cached_ids(&alice)?.is_none());
    assert_eq!(
        app.db.with(|db| store::repository_ids(db, "1"))?,
        HashSet::from(["101".into()])
    );
    Ok(())
}

#[tokio::test]
async fn repository_verification_binds_both_name_and_id() -> Result<()> {
    let (app, _) = setup().await?;
    let mut current = identity();
    assert!(app.is_repository_connected(&current).await?);
    current["installationId"] = json!("999");
    assert!(!app.is_repository_connected(&current).await?);
    current["installationId"] = json!("10");
    current["repository"] = json!("other-team/project");
    assert!(!app.is_repository_connected(&current).await?);
    current["repository"] = json!("our-team/project");
    current["repositoryId"] = json!("999");
    assert!(!app.is_repository_connected(&current).await?);
    Ok(())
}

#[tokio::test]
async fn signed_removal_wins_over_inflight_paginated_inventory() -> Result<()> {
    let (app, fixture) = setup().await?;
    let (alice, _) = login(&app, "alice").await?;
    fixture
        .lock()
        .unwrap()
        .inventory
        .extend((103..202).map(|n| {
            json!({
                "id":n,"full_name":format!("our-team/r{n}"), "private":true
            })
        }));
    assert!(app.reconcile_installations().await?);
    assert_eq!(app.connected_repositories().await?.len(), 101);
    fixture.lock().unwrap().total = Some(200);
    assert!(app.reconcile_installations().await.is_err());
    assert_eq!(app.connected_repositories().await?.len(), 101);
    fixture.lock().unwrap().total = None;
    let (started, resume) = (Arc::new(Notify::new()), Arc::new(Notify::new()));
    fixture.lock().unwrap().pause_at = "/installation/repositories";
    fixture.lock().unwrap().pause = Some((started.clone(), resume.clone()));
    let deliver = async {
        started.notified().await;
        let payload = json!({"action":"deleted","installation":install()});
        let bytes = serde_json::to_vec(&payload)?;
        assert_eq!(
            app.lifecycle("installation", "signed", &bytes, &payload)?,
            Some(false)
        );
        assert_eq!(
            app.lifecycle("installation", "signed", &bytes, &payload)?,
            Some(true)
        );
        assert_eq!(
            app.lifecycle("installation", "signed", b"{}", &json!({}))?,
            None
        );
        resume.notify_one();
        Ok::<_, anyhow::Error>(())
    };
    let (scan, delivered) = tokio::time::timeout(std::time::Duration::from_secs(10), async {
        tokio::join!(app.reconcile_installations(), deliver)
    })
    .await?;
    delivered?;
    assert!(scan.unwrap_err().to_string().contains("changed"));
    let delayed = json!({"action":"created","installation":install(),"repositories":[repo()]});
    app.lifecycle(
        "installation",
        "late",
        &serde_json::to_vec(&delayed)?,
        &delayed,
    )?;
    assert!(app.connected_repositories().await?.is_empty());
    assert!(app.cached_ids(&alice)?.is_none());
    assert!(app.db.with(|db| store::repository_ids(db, "1"))?.is_empty());
    assert!(!app.can_publish_checks(&identity()).await?);
    Ok(())
}

#[tokio::test]
async fn revocation_clears_all_sessions_and_transfer_drops_both_kinds_of_grants() -> Result<()> {
    let (app, _) = setup().await?;
    let (first, _) = login(&app, "alice").await?;
    let (second, _) = login(&app, "alice").await?;
    app.reconcile_installations().await?;
    let new_owner =
        json!({"id":20,"app_id":12,"account":{"id":600,"login":"another","type":"Organization"}});
    let transfer = json!({"action":"added","installation":new_owner,
        "repositories_added":[{"id":101,"full_name":"another/project","private":true}]});
    app.lifecycle(
        "installation_repositories",
        "transfer",
        &serde_json::to_vec(&transfer)?,
        &transfer,
    )?;
    assert!(app.db.with(|db| store::repository_ids(db, "1"))?.is_empty());
    assert!(!app.can_publish_checks(&identity()).await?);
    let revoked = json!({"action":"revoked","sender":{"id":1}});
    app.lifecycle(
        "github_app_authorization",
        "revoked",
        &serde_json::to_vec(&revoked)?,
        &revoked,
    )?;
    assert_eq!(app.cached_ids(&first).unwrap_err().status, 401);
    assert_eq!(app.cached_ids(&second).unwrap_err().status, 401);
    let stored: String = app.db.with(|db| {
        Ok(db.query_row(
            "SELECT credentials FROM connection_users WHERE id='1'",
            [],
            |r| r.get(0),
        )?)
    })?;
    assert_eq!(credentials::open(&app.cipher, &stored, "1")?, json!({}));
    Ok(())
}

// Test through the same HTTP routing, origin policy and SSE subscription used
// by the dashboard. No GitHub API or installation access is needed.
#[tokio::test]
async fn signed_http_delivery_only_reaches_authorized_viewers() -> Result<()> {
    let (github, _) = setup().await?;
    let (alice, _) = login(&github, "alice").await?;
    let client = github.client.clone();
    let mut app = App::test(github.db.clone());
    app.db.with(crate::views::init)?;
    app.public_url = github.public_url.clone();
    app.accounts = Some(Arc::new(github));
    let socket = tokio::net::TcpListener::bind("127.0.0.1:0").await?;
    let addr = socket.local_addr()?;
    let base = format!("http://{addr}");
    let router = crate::http::router(app, addr)?;
    tokio::spawn(async move {
        axum::serve(socket, router).await.unwrap();
    });
    let get = |path: &str| client.get(format!("{base}{path}"));
    assert_eq!(get("/api/runs").send().await?.status(), 401);
    assert_eq!(
        get("/api/session")
            .header(header::ORIGIN, "https://other.example")
            .send()
            .await?
            .status(),
        403
    );
    assert_eq!(
        get("/auth/logout")
            .headers(alice.clone())
            .send()
            .await?
            .status(),
        405
    );
    assert_eq!(
        client
            .post(format!("{base}/auth/logout"))
            .headers(alice.clone())
            .send()
            .await?
            .status(),
        403
    );
    let failed = get("/auth/github/callback?state=unknown&code=secret")
        .send()
        .await?;
    assert_eq!(failed.status(), 303);
    assert_eq!(failed.headers()[header::LOCATION], "/?auth_error=github");

    let mut events = get("/api/events").headers(alice.clone()).send().await?;
    assert!(next_sse(&mut events).await?.contains("event: ready"));
    let delivery = |event: &str, key: &str, body: Value| {
        use hmac::{Hmac, Mac};
        let bytes = serde_json::to_vec(&body).unwrap();
        let mut mac = Hmac::<Sha256>::new_from_slice(SECRET.as_bytes()).unwrap();
        mac.update(&bytes);
        client
            .post(format!("{base}/webhooks/github"))
            .header("x-github-event", event)
            .header("x-github-delivery", key)
            .header(
                "x-hub-signature-256",
                format!("sha256={}", hex::encode(mac.finalize().into_bytes())),
            )
            .body(bytes)
    };
    let workflow = |repository: Value, id: u64| {
        json!({"repository":repository, "action":"requested",
        "workflow_run":{"id":id,"run_attempt":1,"name":"Nix packages","head_branch":"main","head_sha":"a".repeat(40)}})
    };
    let visible = workflow(repo(), 1);
    let private = workflow(other(), 2);
    let invalid = delivery("workflow_run", "invalid", visible.clone())
        .body("{}")
        .send()
        .await?;
    assert_eq!(invalid.status(), 401);
    assert_eq!(
        delivery("workflow_run", "other", private.clone())
            .send()
            .await?
            .status(),
        200
    );
    assert_eq!(
        delivery("workflow_run", "one", visible.clone())
            .send()
            .await?
            .status(),
        200
    );
    let notification = next_sse(&mut events).await?;
    assert!(notification.contains("github:our-team/project:1:1"));
    assert!(!notification.contains("our-team/other"));
    let duplicate = delivery("workflow_run", "one", visible)
        .send()
        .await?
        .json::<Value>()
        .await?;
    assert_eq!(duplicate["duplicate"], true);
    assert_eq!(
        delivery("workflow_run", "one", private)
            .send()
            .await?
            .status(),
        409
    );
    let list = get("/api/runs")
        .headers(alice.clone())
        .send()
        .await?
        .json::<Value>()
        .await?;
    assert_eq!(list["runs"].as_array().unwrap().len(), 1);
    let denied = get("/api/runs/github%3Aour-team%2Fother%3A2%3A1")
        .headers(alice.clone())
        .send()
        .await?;
    assert_eq!(denied.status(), 404);

    let revoked = json!({"action":"revoked","sender":{"id":1}});
    assert_eq!(
        delivery("github_app_authorization", "revoke", revoked)
            .send()
            .await?
            .status(),
        200
    );
    assert!(next_sse(&mut events).await?.contains("event: auth"));
    assert_eq!(get("/api/runs").headers(alice).send().await?.status(), 401);
    Ok(())
}

async fn next_sse(response: &mut reqwest::Response) -> Result<String> {
    tokio::time::timeout(std::time::Duration::from_secs(4), async {
        let mut frame = Vec::new();
        while !frame.ends_with(b"\n\n") {
            frame.extend_from_slice(
                &response
                    .chunk()
                    .await?
                    .context("SSE connection closed early")?,
            );
        }
        Ok(String::from_utf8(frame)?)
    })
    .await?
}

#[tokio::test]
async fn suspension_prevents_inflight_user_and_token_requests_from_restoring_grants() -> Result<()>
{
    for endpoint in [
        "/user/installations/10/repositories",
        "/app/installations/10/access_tokens",
    ] {
        let (app, fixture) = setup().await?;
        let (alice, _) = login(&app, "alice").await?;
        let (started, resume) = (Arc::new(Notify::new()), Arc::new(Notify::new()));
        {
            let mut data = fixture.lock().unwrap();
            data.pause_at = endpoint;
            data.pause = Some((started.clone(), resume.clone()));
        }
        let fetch = async {
            if endpoint.starts_with("/user") {
                assert_eq!(
                    app.refresh_session(&alice, true).await.unwrap_err().status,
                    503
                );
            } else {
                assert!(app.installation_token(&identity(), false).await.is_err());
            }
        };
        let suspend = async {
            started.notified().await;
            let event = json!({"action":"suspend","installation":install()});
            app.lifecycle(
                "installation",
                "suspend",
                &serde_json::to_vec(&event)?,
                &event,
            )?;
            resume.notify_one();
            Ok::<_, anyhow::Error>(())
        };
        let (_, suspended) = tokio::time::timeout(std::time::Duration::from_secs(10), async {
            tokio::join!(fetch, suspend)
        })
        .await?;
        suspended?;
        assert!(app.connected_repositories().await?.is_empty());
        assert!(app.db.with(|db| store::repository_ids(db, "1"))?.is_empty());
        assert!(app.cached_ids(&alice)?.is_none());
    }
    Ok(())
}
