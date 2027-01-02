//! Exercise authentication through the same tonic RPCs used by Actions.
//! The synthetic public JWK matches tests/github-test.pem. No network lookup
//! or production credentials are needed for token validation.
use super::*;
use crate::{
    Db, accounts, now_ms,
    rpc::{
        Ingress,
        wire::{self, reporting_server::Reporting},
    },
};
use axum::{
    Json, Router,
    http::{StatusCode, Uri},
    response::IntoResponse,
};
use jsonwebtoken::{EncodingKey, Header, encode};
use std::{
    fs::Permissions,
    os::unix::fs::PermissionsExt,
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    },
};
use tonic::{Code, Request};

const AUDIENCE: &str = "https://ci.example.test";
const KID: &str = "github-test";
const N: &str = "x_Lp0K0IkZKz-QfV41AGFCXNQ7t410WbbRC1YR9keCz1VBaPIog4uw0fSQx-1csLkeYEY8nX1gM6H3M8SZ2IpbYoj7-g2HRHOlFi5g9h0udnzo4EHJLNQ1gjK8BwFhxe5eO-C990W64AMFdvRuaqiBzZyX3NGxyMtla7AAY6vYK8y1ea2eeGjweX47aliApGXtADoQquH7x7U6R3q2s82kInpqsU7vb5WjKD4rgrNutWQVRsraNBc91p7F0mxxhvvj_60_XqmPsM4AJ8JFc3F0qbCZ8XUJjkUKk26LinCGOs8YO1VPXAe1CfCq5tzy98LVBovd0qzQyB2r1a25I30Q";

fn configure(github: bool, values: &[(&str, &str)]) -> Result<Auth> {
    Auth::configure(github, |key| {
        let short = key.strip_prefix("NIX_CI_LIVE_")?;
        values
            .iter()
            .find(|(name, _)| *name == short)
            .map(|(_, v)| v.to_string())
    })
}

fn oidc(github: bool) -> Result<App> {
    let mut app = App::test(Db::open(":memory:")?);
    let mut env = vec![("OIDC_AUDIENCE", AUDIENCE)];
    if !github {
        env.push(("REPOSITORIES", "Org/Repo"));
    }
    let auth = configure(github, &env)?;
    let Mode::Oidc { keys, .. } = &auth.mode else {
        unreachable!()
    };
    let jwks = json!({"keys":[{"kty":"RSA","e":"AQAB","n":N,"alg":"RS256","kid":KID,"use":"sig"}]});
    *keys.try_lock()? = Some((Instant::now(), serde_json::from_value(jwks)?));
    app.auth = Arc::new(auth);
    Ok(app)
}

fn claims() -> Value {
    let at = now_ms() / 1000;
    json!({"iss":ISSUER,"sub":"repo:Org/Repo:ref:refs/heads/main","aud":AUDIENCE,"exp":at+300,
        "iat":at,"repository":"Org/Repo","repository_id":"123","run_id":"456","run_attempt":"2","check_run_id":"789"})
}

fn signed(claims: &Value) -> Result<String> {
    let key = EncodingKey::from_rsa_pem(include_bytes!("../../tests/github-test.pem"))?;
    let mut header = Header::new(Algorithm::RS256);
    header.kid = Some(KID.into());
    Ok(encode(&header, claims, &key)?)
}

fn request<T>(data: T, token: &str) -> Request<T> {
    let mut request = Request::new(data);
    request
        .metadata_mut()
        .insert("authorization", format!("Bearer {token}").parse().unwrap());
    request
}

fn registration() -> wire::RegisterRequest {
    wire::RegisterRequest {
        invocation_id: "worker".into(),
        run: Some(wire::RunMetadata {
            repository: "org/repo".into(),
            repository_id: "123".into(),
            run_id: "456".into(),
            run_attempt: Some(2),
            ..Default::default()
        }),
        job: Some(wire::JobMetadata {
            job_id: "build".into(),
            check_run_id: "789".into(),
            ..Default::default()
        }),
    }
}

fn events() -> wire::EventBatch {
    wire::EventBatch {
        invocation_id: "worker".into(),
        stream_id: "live".into(),
        events: vec![wire::Event {
            kind: "invocation_start".into(),
            sequence: Some(1),
            occurred_at_ms: Some(1234),
            ..Default::default()
        }],
    }
}

#[tokio::test]
async fn oidc_binds_registration_and_every_publish_to_the_same_github_job() -> Result<()> {
    let ingress = Ingress(oidc(false)?);
    let token = signed(&claims())?;
    let response = ingress
        .register_invocation(request(registration(), &token))
        .await?
        .into_inner();
    assert_eq!(response.run_key, "github:org/repo:456:2");
    assert!(response.accepts_log_chunks);
    for (field, other) in [
        ("repository", "other/repo"),
        ("repository_id", "124"),
        ("run_id", "457"),
        ("run_attempt", "1"),
        ("check_run_id", "790"),
    ] {
        let mut claims = claims();
        claims[field] = other.into();
        let other = signed(&claims)?;
        let denied = ingress
            .register_invocation(request(registration(), &other))
            .await
            .unwrap_err();
        assert_eq!(denied.code(), Code::PermissionDenied, "{field}");
        let denied = ingress
            .publish(request(events(), &other))
            .await
            .unwrap_err();
        assert_eq!(denied.code(), Code::PermissionDenied, "{field}");
    }
    let mut missing = registration();
    missing.job.as_mut().unwrap().check_run_id.clear();
    let denied = ingress
        .register_invocation(request(missing, &token))
        .await
        .unwrap_err();
    assert_eq!(denied.code(), Code::PermissionDenied);
    assert_eq!(
        ingress
            .publish(Request::new(events()))
            .await
            .unwrap_err()
            .code(),
        Code::Unauthenticated
    );
    assert!(
        ingress
            .0
            .db
            .with(|c| store::events(c, &response.run_key, false))?
            .is_empty()
    );
    assert_eq!(
        ingress
            .publish(request(events(), &token))
            .await?
            .into_inner()
            .last_sequence,
        1
    );
    assert_eq!(
        ingress
            .0
            .db
            .with(|c| store::events(c, &response.run_key, false))?
            .len(),
        1
    );
    Ok(())
}

#[tokio::test]
async fn rejects_bad_signatures_claims_and_duplicate_authorization_headers() -> Result<()> {
    let ingress = Ingress(oidc(false)?);
    let now = now_ms() / 1000;
    for (field, value) in [
        ("aud", json!("https://other.example.test")),
        ("iss", json!("https://issuer.example.test")),
        ("exp", json!(now - 60)),
        ("nbf", json!(now + 60)),
        ("iat", Value::Null),
        ("sub", json!("")),
        ("run_id", json!(456)),
        ("run_attempt", json!("01")),
        ("repository_id", Value::Null),
        ("check_run_id", json!("")),
    ] {
        let mut claims = claims();
        claims[field] = value;
        let invalid = signed(&claims)?;
        let status = ingress
            .register_invocation(request(registration(), &invalid))
            .await
            .unwrap_err();
        assert_eq!(status.code(), Code::Unauthenticated, "{field}");
        assert_eq!(status.message(), "Reporter authentication failed");
    }
    let token = signed(&claims())?;
    let mut duplicate = request(registration(), &token);
    duplicate
        .metadata_mut()
        .append("authorization", format!("Bearer {token}").parse()?);
    let mut modified = claims();
    modified["sub"] = "different".into();
    let mut bad_sig = signed(&modified)?;
    let offset = bad_sig.rfind('.').unwrap();
    bad_sig.replace_range(offset.., &token[token.rfind('.').unwrap()..]);
    for invalid in [
        duplicate,
        request(registration(), &bad_sig),
        request(registration(), "unsigned"),
        request(registration(), "bad token"),
    ] {
        assert_eq!(
            ingress
                .register_invocation(invalid)
                .await
                .unwrap_err()
                .code(),
            Code::Unauthenticated
        );
    }
    assert!(ingress.0.db.with(store::list_runs)?.is_empty());
    Ok(())
}

#[tokio::test]
async fn reinstall_or_revocation_requires_new_github_access_even_for_registered_reporters()
-> Result<()> {
    let installed = Arc::new(AtomicBool::new(true));
    let enabled = installed.clone();
    let mock=Router::new().fallback(move |uri:Uri| {
        let live=enabled.load(Ordering::SeqCst);
        async move {
            let data=match uri.path() {
                "/app/installations" if live => json!([{"id":10,"app_id":12,"account":{"id":1,"type":"Organization","login":"org"}}]),
                "/app/installations" => json!([]),
                "/app/installations/10/access_tokens" => json!({"token":"inventory"}),
                "/installation/repositories" => json!({"repositories":[{"id":123,"full_name":"Org/Repo","private":true}]}),
                _=>return StatusCode::NOT_FOUND.into_response(),
            };
            Json(data).into_response()
        }
    });
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await?;
    let addr = listener.local_addr()?;
    let server = tokio::spawn(async move {
        axum::serve(listener, mock).await.unwrap();
    });
    let mut app = oidc(true)?;
    let github = Arc::new(accounts::test_application(
        app.db.clone(),
        format!("http://{addr}"),
    )?);
    app.accounts = Some(github.clone());
    let ingress = Ingress(app);
    let token = signed(&claims())?;
    github.reconcile_installations().await?;
    ingress
        .register_invocation(request(registration(), &token))
        .await?;
    installed.store(false, Ordering::SeqCst);
    github.reconcile_installations().await?;
    assert_eq!(
        ingress
            .publish(request(events(), &token))
            .await
            .unwrap_err()
            .code(),
        Code::PermissionDenied
    );
    installed.store(true, Ordering::SeqCst);
    github.reconcile_installations().await?;
    assert_eq!(
        ingress
            .publish(request(events(), &token))
            .await?
            .into_inner()
            .last_sequence,
        1
    );
    server.abort();
    Ok(())
}

#[tokio::test]
async fn trust_config_is_required_and_dev_credentials_must_be_private() -> Result<()> {
    let repos = ("REPOSITORIES", "org/repo");
    assert!(configure(false, &[("OIDC_AUDIENCE", AUDIENCE)]).is_err());
    assert!(configure(false, &[repos]).is_err());
    assert!(configure(false, &[repos, ("AUTH_MODE", "none")]).is_err());
    let file = tempfile::NamedTempFile::new()?;
    let path = file.path().to_str().unwrap();
    let token = "only-for-local-testing-never-use-as-a-secret";
    std::fs::write(path, token)?;
    let config = [repos, ("AUTH_MODE", "dev"), ("DEV_TOKEN_FILE", path)];
    assert!(configure(true, &config).is_err());
    assert!(
        configure(
            false,
            &[repos, ("DEV_TOKEN_FILE", path), ("OIDC_AUDIENCE", AUDIENCE)]
        )
        .is_err()
    );
    std::fs::set_permissions(path, Permissions::from_mode(0o644))?;
    assert!(configure(false, &config).is_err());
    std::fs::set_permissions(path, Permissions::from_mode(0o600))?;
    let mut app = App::test(Db::open(":memory:")?);
    app.auth = Arc::new(configure(false, &config)?);
    let ingress = Ingress(app);
    assert_eq!(
        ingress
            .register_invocation(request(registration(), "wrong"))
            .await
            .unwrap_err()
            .code(),
        Code::Unauthenticated
    );
    let mut other = registration();
    other.run.as_mut().unwrap().repository = "other/project".into();
    assert_eq!(
        ingress
            .register_invocation(request(other, token))
            .await
            .unwrap_err()
            .code(),
        Code::PermissionDenied
    );
    ingress
        .register_invocation(request(registration(), token))
        .await?;
    Ok(())
}
