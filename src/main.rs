mod tls;

use std::{
    collections::BTreeMap,
    io::Read,
    net::SocketAddr,
    path::{Path, PathBuf},
    sync::Arc,
    time::{SystemTime, UNIX_EPOCH},
};

use anyhow::{Context, ensure};
use axum::{
    Router,
    body::Bytes,
    extract::{DefaultBodyLimit, State},
    http::{HeaderMap, StatusCode},
    routing::{get, post},
};
use rustix::fs::{Mode, OFlags};
use serde::Deserialize;
use spitzli_stripe_provider::{
    Environment,
    billing::{Credentials, Installation},
    inbox::{Inbox, Record},
    valid_account_id, webhook,
};
use zeroize::Zeroizing;

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Config {
    listen: SocketAddr,
    tls: Option<tls::Config>,
    stripe_account: String,
    environment: Environment,
    webhook_secret_file: PathBuf,
    billing: Option<spitzli_stripe_provider::billing::Config>,
    billing_service_token_file: Option<PathBuf>,
    #[serde(default)]
    credential_sets: BTreeMap<String, Profile>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Profile {
    account: String,
    connected: bool,
    api_key_file: PathBuf,
    webhook_secret_file: PathBuf,
}

struct App {
    inbox: Inbox,
    environment: Environment,
    stripe_account: String,
    secret: Zeroizing<Vec<u8>>,
    billing: Option<Arc<Installation>>,
}

#[tokio::main]
async fn main() -> anyhow::Result<()> {
    tracing_subscriber::fmt().init();
    let mut args = std::env::args_os().skip(1);
    let path = args
        .next()
        .context("usage: spitzli-stripe-provider CONFIG.yml")?;
    ensure!(args.next().is_none(), "expected a single config file");
    if path == "--setup-only" {
        return setup_only().await;
    }
    let config = std::fs::read(path).context("cannot read Stripe provider configuration")?;
    // A parse error can include the value an operator accidentally put in YAML.
    let config: Config = yaml_serde::from_slice(&config)
        .map_err(|_| anyhow::anyhow!("invalid Stripe provider configuration"))?;
    ensure!(
        config.listen.ip().is_loopback() && config.environment == Environment::Test,
        "this Stripe adapter accepts loopback test endpoints only"
    );
    ensure!(
        valid_account_id(&config.stripe_account),
        "invalid Stripe account ID"
    );
    let secret = read_secret(&config.webhook_secret_file, b"whsec_")?;
    let dsn = Zeroizing::new(
        std::env::var("SPITZLI_STRIPE_INBOX_DSN").context("missing SPITZLI_STRIPE_INBOX_DSN")?,
    );
    let inbox = Inbox::open(&dsn)?;
    drop(dsn);
    inbox.check().await?;
    let (billing, active) = if let Some(b) = config.billing {
        let token = read_secret(&b.operator_token_file, b"")?;
        let mut profiles = BTreeMap::new();
        profiles.insert(
            "default".to_owned(),
            Credentials::new(
                config.stripe_account.clone(),
                b.connected_mode(),
                read_secret(&b.api_key_file, b"")?,
                secret.clone(),
            )?,
        );
        for (alias, p) in config.credential_sets {
            ensure!(alias != "default", "reserved credential set name");
            profiles.insert(
                alias,
                Credentials::new(
                    p.account,
                    p.connected,
                    read_secret(&p.api_key_file, b"")?,
                    read_secret(&p.webhook_secret_file, b"whsec_")?,
                )?,
            );
        }
        let (routes, current) = spitzli_stripe_provider::billing::router(
            b,
            config.stripe_account.clone(),
            inbox.clone(),
            profiles,
            token,
            config
                .billing_service_token_file
                .as_deref()
                .map(|p| read_secret(p, b""))
                .transpose()?,
        )
        .await?;
        (routes, Some(current))
    } else {
        (Router::new(), None)
    };
    let app = Arc::new(App {
        inbox,
        environment: config.environment,
        stripe_account: config.stripe_account,
        secret,
        billing: active,
    });
    let router = Router::new()
        .route("/healthz", get(|| async { StatusCode::NO_CONTENT }))
        .route("/readyz", get(ready))
        .route("/webhooks/stripe", post(receive))
        .layer(DefaultBodyLimit::max(webhook::MAX_BODY))
        .with_state(app)
        .merge(billing);
    let listener = tokio::net::TcpListener::bind(config.listen).await?;
    let secure = match config.tls {
        Some(config) => Some(tls::Listener::bind(config).await?),
        None => None,
    };
    tracing::info!(address = %listener.local_addr()?, "Stripe test webhook listening");
    if let Some(secure) = secure {
        use axum::serve::Listener;
        tracing::info!(tls_address = %secure.local_addr()?, "Stripe TLS listening");
        tokio::try_join!(
            axum::serve(listener, router.clone())
                .with_graceful_shutdown(shutdown())
                .into_future(),
            axum::serve(secure, router)
                .with_graceful_shutdown(shutdown())
                .into_future(),
        )?;
    } else {
        axum::serve(listener, router)
            .with_graceful_shutdown(shutdown())
            .await?;
    }
    Ok(())
}

async fn ready(State(app): State<Arc<App>>) -> StatusCode {
    if app.inbox.check().await.is_ok() {
        StatusCode::NO_CONTENT
    } else {
        StatusCode::SERVICE_UNAVAILABLE
    }
}

async fn receive(State(app): State<Arc<App>>, headers: HeaderMap, body: Bytes) -> StatusCode {
    let mut signatures = headers.get_all("stripe-signature").iter();
    let Some(header) = signatures.next().and_then(|value| value.to_str().ok()) else {
        return StatusCode::BAD_REQUEST;
    };
    if signatures.next().is_some() {
        return StatusCode::BAD_REQUEST;
    }
    let Ok(now) = SystemTime::now().duration_since(UNIX_EPOCH) else {
        return StatusCode::SERVICE_UNAVAILABLE;
    };
    let verified = match &app.billing {
        Some(installation) => {
            installation
                .verify_webhook(header, &body, now.as_secs())
                .await
        }
        None => webhook::verify(
            &app.secret,
            header,
            &body,
            now.as_secs(),
            app.environment,
            &app.stripe_account,
        ),
    };
    let event = match verified {
        Ok(Some(event)) => event,
        Ok(None) => return StatusCode::NO_CONTENT,
        Err(_) => return StatusCode::BAD_REQUEST,
    };
    match app.inbox.record(&event).await {
        Ok(record @ (Record::New | Record::Duplicate)) => {
            tracing::info!(
                stripe_event = event.id(),
                kind = event.kind(),
                ?record,
                "Stripe inbox recorded"
            );
            StatusCode::NO_CONTENT
        }
        Ok(Record::Conflict) => {
            tracing::warn!(stripe_event = event.id(), "Stripe event ID conflict");
            StatusCode::CONFLICT
        }
        Err(_) => {
            tracing::warn!(stripe_event = event.id(), "Stripe inbox unavailable");
            StatusCode::SERVICE_UNAVAILABLE
        }
    }
}

fn read_private_file(path: &Path, limit: usize) -> anyhow::Result<Zeroizing<Vec<u8>>> {
    let fd = rustix::fs::open(
        path,
        OFlags::RDONLY | OFlags::NOFOLLOW | OFlags::NONBLOCK | OFlags::CLOEXEC,
        Mode::empty(),
    )
    .context("cannot open provider secret file")?;
    let mut file = std::fs::File::from(fd);
    ensure!(file.metadata()?.is_file(), "secret must be a regular file");
    let mut secret = Zeroizing::new(vec![0; limit + 1]);
    let mut length = 0;
    while length < secret.len() {
        let read = file.read(&mut secret[length..])?;
        if read == 0 {
            break;
        }
        length += read;
    }
    secret.truncate(length);
    ensure!(secret.len() <= limit, "invalid provider secret");
    Ok(secret)
}

fn read_secret(path: &Path, prefix: &[u8]) -> anyhow::Result<Zeroizing<Vec<u8>>> {
    let mut secret = read_private_file(path, 512)?;
    let size = secret
        .iter()
        .rposition(|byte| !matches!(byte, b'\r' | b'\n'))
        .map_or(0, |index| index + 1);
    secret.truncate(size);
    ensure!(
        secret.strip_prefix(prefix).is_some_and(|suffix| {
            !suffix.is_empty()
                && suffix
                    .iter()
                    .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'_' | b'-'))
        }),
        "invalid provider secret"
    );
    Ok(secret)
}

async fn shutdown() {
    let terminate = async {
        if let Ok(mut signal) =
            tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate())
        {
            signal.recv().await;
        } else {
            std::future::pending::<()>().await;
        }
    };
    tokio::select! {
        _ = tokio::signal::ctrl_c() => {},
        _ = terminate => {},
    }
}

/// Provide a truthful connection state before a sandbox profile is provisioned.
/// No provider, payment, webhook or database endpoint is active in this mode.
async fn setup_only() -> anyhow::Result<()> {
    use subtle::ConstantTimeEq;
    let address: SocketAddr = std::env::var("STRIPE_SETUP_LISTEN")?.parse()?;
    ensure!(address.ip().is_loopback(), "Stripe setup requires loopback");
    let key = read_secret(
        Path::new(
            &std::env::var_os("STRIPE_SETUP_OPERATOR_FILE")
                .context("missing operator credential")?,
        ),
        b"",
    )?;
    ensure!(
        key.len() == 64 && key.iter().all(u8::is_ascii_hexdigit),
        "invalid operator credential"
    );
    let router=Router::new().route("/healthz",get(||async{StatusCode::NO_CONTENT}))
        .route("/billing/status",get(move |headers:HeaderMap|async move{
            let value=headers.get("authorization").and_then(|v|v.as_bytes().strip_prefix(b"Bearer "));
            if headers.get_all("authorization").iter().count()!=1 || !value.is_some_and(|v|bool::from(v.ct_eq(&key))){
                return Err(StatusCode::UNAUTHORIZED)
            }
            Ok(([("cache-control","no-store")],axum::Json(serde_json::json!({"environment":"test","configured":false,"authorized":false}))))
        }));
    let socket = tokio::net::TcpListener::bind(address).await?;
    tracing::info!(address=%socket.local_addr()?,"Stripe setup only");
    axum::serve(socket, router)
        .with_graceful_shutdown(shutdown())
        .await?;
    Ok(())
}
