use std::{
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
    inbox::{Inbox, Record},
    valid_account_id, webhook,
};
use zeroize::Zeroizing;

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Config {
    listen: SocketAddr,
    stripe_account: String,
    environment: Environment,
    webhook_secret_file: PathBuf,
}

struct App {
    inbox: Inbox,
    environment: Environment,
    stripe_account: String,
    secret: Zeroizing<Vec<u8>>,
}

#[tokio::main]
async fn main() -> anyhow::Result<()> {
    tracing_subscriber::fmt().init();
    let mut args = std::env::args_os().skip(1);
    let path = args
        .next()
        .context("usage: spitzli-stripe-provider CONFIG.yml")?;
    ensure!(args.next().is_none(), "expected a single config file");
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
    let secret = read_secret(&config.webhook_secret_file)?;
    let dsn = Zeroizing::new(
        std::env::var("SPITZLI_STRIPE_INBOX_DSN").context("missing SPITZLI_STRIPE_INBOX_DSN")?,
    );
    let inbox = Inbox::open(&dsn)?;
    drop(dsn);
    inbox.check().await?;
    let app = Arc::new(App {
        inbox,
        environment: config.environment,
        stripe_account: config.stripe_account,
        secret,
    });
    let router = Router::new()
        .route("/healthz", get(|| async { StatusCode::NO_CONTENT }))
        .route("/readyz", get(ready))
        .route("/webhooks/stripe", post(receive))
        .layer(DefaultBodyLimit::max(webhook::MAX_BODY))
        .with_state(app);
    let listener = tokio::net::TcpListener::bind(config.listen).await?;
    tracing::info!(address = %listener.local_addr()?, "Stripe test webhook listening");
    axum::serve(listener, router)
        .with_graceful_shutdown(shutdown())
        .await?;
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
    let event = match webhook::verify(
        &app.secret,
        header,
        &body,
        now.as_secs(),
        app.environment,
        &app.stripe_account,
    ) {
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

fn read_secret(path: &Path) -> anyhow::Result<Zeroizing<Vec<u8>>> {
    const MAX_SECRET: usize = 512;
    let fd = rustix::fs::open(
        path,
        OFlags::RDONLY | OFlags::NOFOLLOW | OFlags::NONBLOCK | OFlags::CLOEXEC,
        Mode::empty(),
    )
    .context("cannot open Stripe signing secret file")?;
    let mut file = std::fs::File::from(fd);
    ensure!(file.metadata()?.is_file(), "secret must be a regular file");
    let mut secret = Zeroizing::new(vec![0; MAX_SECRET + 1]);
    let mut length = 0;
    while length < secret.len() {
        let read = file.read(&mut secret[length..])?;
        if read == 0 {
            break;
        }
        length += read;
    }
    secret.truncate(length);
    ensure!(secret.len() <= MAX_SECRET, "invalid Stripe signing secret");
    let size = secret
        .iter()
        .rposition(|byte| !matches!(byte, b'\r' | b'\n'))
        .map_or(0, |index| index + 1);
    secret.truncate(size);
    ensure!(
        secret.strip_prefix(b"whsec_").is_some_and(|suffix| {
            !suffix.is_empty()
                && suffix
                    .iter()
                    .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'_' | b'-'))
        }),
        "invalid Stripe signing secret"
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
