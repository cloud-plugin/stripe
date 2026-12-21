//! Optional live sandbox bootstrap for the loopback setup listener.
//! Delivery is by atomic replacement of an owner-only file in a private
//! directory. The document cannot configure listeners, databases or hosts.
use super::{App, Credentials, Environment, Inbox, configured_routes, read_secret};
use anyhow::{Context, ensure};
use axum::{
    Router,
    extract::{Request, State},
    http::{HeaderMap, StatusCode, header},
    response::Response,
    routing::get,
};
use rustix::fs::{Mode, OFlags};
use serde::Deserialize;
use sha2::{Digest, Sha256};
use spitzli_stripe_provider::billing::{Bootstrap, Connect, sandbox_router};
use std::{
    io::Read,
    os::unix::fs::MetadataExt,
    path::{Path, PathBuf},
    sync::Arc,
};
use subtle::ConstantTimeEq;
use tokio::sync::RwLock;
use tower::ServiceExt;
use url::Url;
use zeroize::Zeroizing;

const DOWN: StatusCode = StatusCode::SERVICE_UNAVAILABLE;
const LIMIT: u64 = 16 * 1024;

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Document {
    revision: u64,
    configured: bool,
    account: Option<String>,
    api_key: Option<String>,
    webhook_secret: Option<String>,
    portal_return_url: Option<Url>,
    connect: Option<Connect>,
}

fn read(path: &Path) -> anyhow::Result<Zeroizing<Vec<u8>>> {
    let fd = rustix::fs::open(
        path,
        OFlags::RDONLY | OFlags::NOFOLLOW | OFlags::NONBLOCK | OFlags::CLOEXEC | OFlags::NOCTTY,
        Mode::empty(),
    )?;
    let file = std::fs::File::from(fd);
    let meta = file.metadata()?;
    ensure!(
        meta.is_file()
            && meta.uid() == rustix::process::geteuid().as_raw()
            && meta.mode() & 0o777 == 0o600
            && meta.len() <= LIMIT,
        "invalid Stripe settings file"
    );
    let mut buffer = Zeroizing::new(Vec::with_capacity(meta.len() as usize + 1));
    file.take(LIMIT + 1).read_to_end(&mut buffer)?;
    ensure!(buffer.len() as u64 <= LIMIT, "oversized settings");
    Ok(buffer)
}

pub(super) fn disabled(key: Zeroizing<Vec<u8>>, revision: Option<u64>) -> Router {
    Router::new()
        .route("/healthz", get(|| async { StatusCode::NO_CONTENT }))
        .route(
            "/billing/status",
            get(move |headers: HeaderMap| async move {
                let bearer = headers
                    .get(header::AUTHORIZATION)
                    .and_then(|v| v.as_bytes().strip_prefix(b"Bearer "));
                if headers.get_all(header::AUTHORIZATION).iter().count() != 1
                    || !bearer.is_some_and(|v| bool::from(v.ct_eq(&key)))
                {
                    return Err(StatusCode::UNAUTHORIZED);
                }
                let mut status =
                    serde_json::json!({"environment":"test","configured":false,"authorized":false});
                if let Some(revision) = revision {
                    status["bootstrap_revision"] = serde_json::json!(revision);
                }
                Ok(([(header::CACHE_CONTROL, "no-store")], axum::Json(status)))
            }),
        )
}

struct Release {
    digest: [u8; 32],
    revision: u64,
    routes: Router,
}
struct Runtime {
    path: PathBuf,
    operator: Zeroizing<Vec<u8>>,
    service: Zeroizing<Vec<u8>>,
    active: RwLock<Option<Release>>,
}

pub(super) fn router(path: PathBuf, operator: Zeroizing<Vec<u8>>) -> anyhow::Result<Router> {
    ensure!(path.is_absolute(), "live settings need an absolute path");
    let service = match std::env::var_os("SPITZLI_STRIPE_SERVICE_TOKEN_FILE") {
        Some(path) => read_secret(Path::new(&path), b"")?,
        None => {
            // Reserve the payment channel even before a Billing grant exists.
            let mut bytes = Zeroizing::new([0u8; 32]);
            getrandom::fill(bytes.as_mut())
                .map_err(|_| anyhow::anyhow!("cannot initialize channel"))?;
            Zeroizing::new(hex::encode(bytes.as_slice()).into_bytes())
        }
    };
    for key in [&operator, &service] {
        ensure!(
            key.len() == 64
                && key
                    .iter()
                    .all(|c| c.is_ascii_digit() || matches!(c, b'a'..=b'f')),
            "invalid channel token"
        );
    }
    ensure!(
        !bool::from(operator.ct_eq(&service)),
        "payment channel must be separate"
    );
    Ok(Router::new()
        .route("/healthz", get(|| async { StatusCode::NO_CONTENT }))
        .fallback(dispatch)
        .with_state(Arc::new(Runtime {
            path,
            operator,
            service,
            active: RwLock::new(None),
        })))
}

impl Runtime {
    async fn load(
        &self,
        raw: &[u8],
        digest: [u8; 32],
        previous: Option<u64>,
    ) -> anyhow::Result<Release> {
        // Never expose or log parse errors with provider-owned values.
        let doc: Document =
            serde_json::from_slice(raw).map_err(|_| anyhow::anyhow!("invalid settings"))?;
        let revision = doc.revision;
        ensure!(
            revision <= 9_007_199_254_740_991 && previous.is_none_or(|old| revision > old),
            "invalid settings revision"
        );
        let routes = if doc.configured {
            ensure!(revision > 0, "invalid settings revision");
            let account = doc.account.context("missing account")?;
            let key = Zeroizing::new(doc.api_key.context("missing test key")?.into_bytes());
            let secret = Zeroizing::new(
                doc.webhook_secret
                    .context("missing webhook key")?
                    .into_bytes(),
            );
            ensure!(
                secret.len() <= 512
                    && secret.strip_prefix(b"whsec_").is_some_and(|v| !v.is_empty()
                        && v.iter()
                            .all(|c| c.is_ascii_alphanumeric() || matches!(c, b'_' | b'-'))),
                "invalid webhook key"
            );
            let credentials =
                Credentials::new(account.clone(), doc.connect.is_some(), key, secret.clone())?;
            let portal = doc.portal_return_url.context("missing return URL")?;
            ensure!(
                portal.scheme() == "https"
                    && portal.query().is_none()
                    && doc
                        .connect
                        .as_ref()
                        .is_none_or(|c| c.redirect_uri.origin() == portal.origin()),
                "invalid sandbox origins"
            );
            let dsn = Zeroizing::new(std::env::var("SPITZLI_STRIPE_INBOX_DSN")?);
            let inbox = Inbox::open(&dsn)?;
            inbox.check().await?;
            let path = self.path.clone();
            let bootstrap = Bootstrap {
                revision,
                current: Arc::new(move || {
                    read(&path).is_ok_and(|bytes| fingerprint(&bytes) == digest)
                }),
            };
            let (billing, installation) = sandbox_router(
                bootstrap,
                credentials,
                doc.connect,
                portal,
                inbox.clone(),
                self.operator.clone(),
                self.service.clone(),
            )
            .await?;
            configured_routes(
                Arc::new(App {
                    inbox,
                    environment: Environment::Test,
                    stripe_account: account,
                    secret,
                    billing: Some(installation),
                }),
                billing,
            )
        } else {
            ensure!(
                doc.account.is_none()
                    && doc.api_key.is_none()
                    && doc.webhook_secret.is_none()
                    && doc.portal_return_url.is_none()
                    && doc.connect.is_none(),
                "unexpected disabled settings"
            );
            disabled(self.operator.clone(), Some(revision))
        };
        Ok(Release {
            digest,
            revision,
            routes,
        })
    }
}

fn fingerprint(bytes: &[u8]) -> [u8; 32] {
    Sha256::digest(bytes).into()
}

async fn dispatch(
    State(runtime): State<Arc<Runtime>>,
    request: Request,
) -> Result<Response, StatusCode> {
    // Hold a read lease through dispatch. Concurrent requests use the same
    // installation and OAuth state. A reload waits for in-flight work.
    let mut guard = runtime.active.read().await;
    let digest = fingerprint(&read(&runtime.path).map_err(|_| DOWN)?);
    if guard
        .as_ref()
        .is_none_or(|release| release.digest != digest)
    {
        drop(guard);
        let mut writer = runtime.active.write().await;
        let raw = read(&runtime.path).map_err(|_| DOWN)?;
        let digest = fingerprint(&raw);
        if writer
            .as_ref()
            .is_none_or(|release| release.digest != digest)
        {
            let next = runtime
                .load(&raw, digest, writer.as_ref().map(|old| old.revision))
                .await
                .map_err(|_| DOWN)?;
            if fingerprint(&read(&runtime.path).map_err(|_| DOWN)?) != digest {
                return Err(DOWN);
            }
            tracing::info!(revision = next.revision, "Stripe sandbox bootstrap loaded");
            *writer = Some(next);
        }
        guard = tokio::sync::RwLockWriteGuard::downgrade(writer);
    }
    let routes = guard.as_ref().ok_or(DOWN)?.routes.clone();
    let response = routes
        .oneshot(request)
        .await
        .unwrap_or_else(|never| match never {});
    drop(guard);
    Ok(response)
}
