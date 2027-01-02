//! Private, content-addressed storage. SQLite is both the offline fallback
//! and the durable queue. A verified read precedes deletion of any local bytes.
use crate::{App, digest, env, now_ms};
use anyhow::{Context, Result, ensure};
use aws_credential_types::Credentials;
use aws_sigv4::{
    http_request::{SignableBody, SignableRequest, SigningSettings, sign},
    sign::v4,
};
use reqwest::{Method, Request, Url};
use rusqlite::{OptionalExtension, params};
use std::time::{Duration, SystemTime};

pub const BLOCK_SIZE: usize = 256 << 10;
pub struct Bucket {
    base: Url,
    graph: String,
    logs: String,
    credentials: Credentials,
    region: String,
}
pub struct Block {
    pub id: String,
    pub data: Option<Vec<u8>>,
    pub namespace: Option<String>,
    pub log: Option<(i64, i64, i64)>, // file, offset, size
}
impl Block {
    pub fn decode(&self, compressed: &[u8]) -> Result<Vec<u8>> {
        let data = zstd::bulk::decompress(
            compressed,
            if self.log.is_some() {
                BLOCK_SIZE
            } else {
                1 << 20
            },
        )?;
        ensure!(
            self.log.is_none_or(|(_, _, n)| n == data.len() as i64) && digest(&data) == self.id,
            "Invalid block"
        );
        Ok(data)
    }
    pub async fn read(&self, app: &App) -> Result<Vec<u8>> {
        if let Some(data) = &self.data {
            return self.decode(data);
        }
        let bucket = app.objects.as_ref().context("No object storage")?;
        ensure!(
            self.namespace.as_deref() == Some(bucket.namespace(self)),
            "Wrong storage namespace"
        );
        bucket.get(app, self).await
    }
}
impl Bucket {
    pub fn from_env() -> Result<Option<Self>> {
        Self::configure(env)
    }
    fn configure(env: impl Fn(&str) -> Option<String>) -> Result<Option<Self>> {
        let base = env("NIX_CI_LIVE_GRAPH_URL");
        let key = env("NIX_CI_LIVE_GRAPH_ACCESS_KEY_ID");
        let secret = env("NIX_CI_LIVE_GRAPH_SECRET_ACCESS_KEY");
        if base.is_none() && key.is_none() && secret.is_none() {
            return Ok(None);
        }
        let err = "Incomplete graph storage configuration";
        let base = Url::parse(&format!("{}/", base.context(err)?.trim_end_matches('/')))?;
        ensure!(
            base.scheme() == "https"
                && base.username().is_empty()
                && base.password().is_none()
                && base.query().is_none()
                && base.fragment().is_none(),
            "Expected a private HTTPS bucket URL without credentials, query or fragment"
        );
        Ok(Some(Self {
            graph: digest(base.as_str()),
            logs: digest(base.join("logs/v1/")?.as_str()),
            base,
            credentials: Credentials::new(
                key.context(err)?,
                secret.context(err)?,
                None,
                None,
                "live",
            ),
            region: env("NIX_CI_LIVE_GRAPH_REGION").unwrap_or_else(|| "auto".into()),
        }))
    }
    fn namespace(&self, b: &Block) -> &str {
        if b.log.is_some() {
            &self.logs
        } else {
            &self.graph
        }
    }
    fn request(&self, block: &Block, body: Option<&[u8]>) -> Result<Request> {
        ensure!(
            block.id.len() == 64 && block.id.bytes().all(|x| x.is_ascii_hexdigit()),
            "Invalid block ID"
        );
        let path = if block.log.is_some() {
            format!("logs/v1/{}.zst", block.id)
        } else {
            format!("graphs/v1/{}.json.zst", block.id)
        };
        let url = self.base.join(&path)?;
        let mut req = Request::new(
            if body.is_some() {
                Method::PUT
            } else {
                Method::GET
            },
            url,
        );
        *req.timeout_mut() = Some(Duration::from_secs(15));
        if let Some(data) = body {
            req.headers_mut().insert("if-none-match", "*".parse()?);
            req.headers_mut()
                .insert("content-type", "application/zstd".parse()?);
            *req.body_mut() = Some(data.to_vec().into());
        }
        let identity = self.credentials.clone().into();
        let mut settings = SigningSettings::default();
        settings.payload_checksum_kind = aws_sigv4::http_request::PayloadChecksumKind::XAmzSha256;
        settings.percent_encoding_mode = aws_sigv4::http_request::PercentEncodingMode::Single;
        let params = v4::SigningParams::builder()
            .identity(&identity)
            .region(&self.region)
            .name("s3")
            .time(SystemTime::now())
            .settings(settings)
            .build()?
            .into();
        let signable = SignableRequest::new(
            req.method().as_str(),
            req.url().as_str(),
            req.headers()
                .iter()
                .map(|(k, v)| (k.as_str(), v.to_str().unwrap())),
            SignableBody::Bytes(body.unwrap_or_default()),
        )?;
        let (instructions, _) = sign(signable, &params)?.into_parts();
        for (key, value) in instructions.headers() {
            req.headers_mut().insert(
                reqwest::header::HeaderName::from_bytes(key.as_bytes())?,
                value.parse()?,
            );
        }
        Ok(req)
    }
    async fn get(&self, app: &App, block: &Block) -> Result<Vec<u8>> {
        let mut res = app.client.execute(self.request(block, None)?).await?;
        ensure!(res.status().is_success(), "Object download failed");
        let mut data = Vec::new();
        while let Some(chunk) = res.chunk().await? {
            ensure!(chunk.len() + data.len() <= 2 << 20, "Oversized block");
            data.extend_from_slice(&chunk);
        }
        block.decode(&data)
    }
    async fn upload(&self, app: &App, logs: bool) -> Result<bool> {
        let next = app.db.with(|c| {
            if logs {
                Ok(c.query_row(
                    "SELECT digest,data,file,start,size FROM log_blocks
                     WHERE data IS NOT NULL AND (modified<=? OR size=?)
                     ORDER BY modified LIMIT 1",
                    params![now_ms() - 30000, BLOCK_SIZE as i64],
                    |r| {
                        Ok(Block {
                            id: r.get(0)?,
                            data: r.get(1)?,
                            log: Some((r.get(2)?, r.get(3)?, r.get(4)?)),
                            namespace: None,
                        })
                    },
                )
                .optional()?)
            } else {
                Ok(c.query_row(
                    "SELECT id,data FROM graph_blocks WHERE data IS NOT NULL LIMIT 1",
                    [],
                    |r| {
                        Ok(Block {
                            id: r.get(0)?,
                            data: r.get(1)?,
                            log: None,
                            namespace: None,
                        })
                    },
                )
                .optional()?)
            }
        })?;
        let Some(block) = next else { return Ok(false) };
        let res = app
            .client
            .execute(self.request(&block, block.data.as_deref())?)
            .await?;
        ensure!(
            res.status().is_success() || res.status() == 412,
            "Object upload failed"
        );
        self.get(app, &block).await?;
        let ns = self.namespace(&block);
        app.db.with(|c| {
            // A local log tail may have grown while the upload was in flight.
            if let Some((file, start, _)) = block.log {
                c.execute(
                    "UPDATE log_blocks SET data=NULL,remote=?
                           WHERE file=? AND start=? AND digest=? AND data IS NOT NULL",
                    params![ns, file, start, block.id],
                )?;
            } else {
                c.execute(
                    "UPDATE graph_blocks SET data=NULL,remote=? WHERE id=?",
                    params![ns, block.id],
                )?;
            }
            Ok(true)
        })
    }
}
impl App {
    pub async fn read_block(&self, id: &str) -> Result<Vec<u8>> {
        let block = self.db.with(|c| {
            Ok(c.query_row(
                "SELECT data,remote FROM graph_blocks WHERE id=?",
                [id],
                |r| {
                    Ok(Block {
                        id: id.into(),
                        data: r.get(0)?,
                        namespace: r.get(1)?,
                        log: None,
                    })
                },
            )?)
        })?;
        block.read(self).await
    }
}
pub async fn offload(app: App, logs: bool) {
    let Some(bucket) = &app.objects else { return };
    let mut failures = 0;
    loop {
        let pass = async {
            for _ in 0..32 {
                if !bucket.upload(&app, logs).await? {
                    break;
                }
            }
            Ok::<_, anyhow::Error>(())
        };
        tokio::select! {
            _=app.shutdown.cancelled()=>break,
            result=pass=>if result.is_ok(){failures=0}else{
                if failures==0{eprintln!("{} upload failed. Keeping local blocks and retrying.",if logs{"Log"}else{"Graph"})}
                failures=(failures+1).min(6);
            }
        }
        tokio::select! {
            _=app.shutdown.cancelled()=>break,
            _=tokio::time::sleep(Duration::from_secs((5<<failures).min(300)))=>{}
        }
    }
}

#[cfg(test)]
mod tests;
