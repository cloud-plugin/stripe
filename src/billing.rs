//! Private operator API for one sandbox installation. Never expose through public ingress.
mod catalog;
mod configuration;
mod reconcile;
mod schedule;
pub use configuration::{Credentials, Installation};
mod channels;
use crate::{
    Environment,
    checkout::{BuyerKind, CheckoutIntent, Offer},
    inbox::Inbox,
    payments::{PaymentError, Payments, PortalIntent},
    stripe_id,
};
use anyhow::ensure;
use axum::{
    Extension, Json, Router,
    extract::{DefaultBodyLimit, Query, Request, State},
    http::{HeaderMap, StatusCode as Status, header},
    middleware::{self, Next},
    response::{IntoResponse, Response},
    routing::{get, post},
};
use serde::Deserialize;
use serde_json::{Value, json};
use std::{
    collections::BTreeMap,
    path::PathBuf,
    sync::Arc,
    time::{Duration, Instant},
};
use subtle::ConstantTimeEq;
use tokio::sync::Mutex;
use url::Url;
use zeroize::Zeroizing;

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Config {
    pub api_key_file: PathBuf,
    pub operator_token_file: PathBuf,
    #[serde(flatten)]
    pub(crate) params: Parameters,
}
#[derive(schemars::JsonSchema, Clone, Deserialize, serde::Serialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct Parameters {
    pub connect: Option<Connect>,
    customers: BTreeMap<String, String>,
    offers: Vec<Offer>,
    catalog: Option<catalog::Catalog>,
    portal_return_url: Url,
    portal_configuration: Option<String>,
}
#[derive(schemars::JsonSchema, Clone, Deserialize, serde::Serialize, PartialEq)]
#[serde(deny_unknown_fields)]
pub struct Connect {
    client_id: String,
    pub redirect_uri: Url,
}
pub(crate) struct Backend {
    config: Parameters,
    account: String,
    credentials: String,
    revision: i32,
    inbox: Inbox,
    key: Zeroizing<String>,
    payments: Payments,
    http: reqwest::Client,
    connect_origin: String,
    pending: Mutex<Option<Pending>>,
    lifecycle: tokio::sync::RwLock<()>,
}
struct Pending {
    state: String,
    browser: String,
    started: Instant,
}
pub(crate) type Shared = Arc<Installation>;
const DOWN: Status = Status::SERVICE_UNAVAILABLE;
const BAD: Status = Status::BAD_REQUEST;
const COOKIE: &str = "stripe_connect_browser";
fn random() -> Result<String, Status> {
    let mut bytes = [0; 32];
    getrandom::fill(&mut bytes).map_err(|_| DOWN)?;
    Ok(hex::encode(bytes))
}
fn safe_url(url: &Url) -> bool {
    url.username().is_empty()
        && url.password().is_none()
        && url.fragment().is_none()
        && url.host().is_some()
        && url.scheme() == "https"
}
fn valid_redirect(u: &Url) -> bool {
    (safe_url(u)
        || (u.scheme() == "http"
            && u.host_str() == Some("127.0.0.1")
            && u.username().is_empty()
            && u.password().is_none()
            && u.fragment().is_none()))
        && u.path().ends_with("/plugins/stripe/connect/oauth/callback")
        && u.query().is_none()
}
impl Backend {
    async fn connected(&self) -> Result<bool, Status> {
        let Some(c) = &self.config.connect else {
            return Ok(true);
        };
        let db = self.inbox.0.get().await.map_err(|_| DOWN)?;
        Ok(db
            .query_opt(
                "SELECT connected FROM stripe_inbox.connections WHERE account=$1 AND client_id=$2",
                &[&self.account, &c.client_id],
            )
            .await
            .map_err(|_| DOWN)?
            .is_some_and(|row| row.get(0)))
    }
    async fn bind(&self, client: &str, enabled: bool) -> Result<(), Status> {
        let db = self.inbox.0.get().await.map_err(|_| DOWN)?;
        db.execute(
            "INSERT INTO stripe_inbox.connections(account,client_id,connected) VALUES($1,$2,$3)
             ON CONFLICT(account,client_id) DO UPDATE SET connected=EXCLUDED.connected,changed_at=now()",
            &[&self.account,&client,&enabled]
        ).await.map_err(|_|DOWN)?;
        tracing::info!(account=%self.account,connected=enabled,"Stripe connection updated");
        Ok(())
    }
}
fn validate(config: &Parameters, account: &str) -> anyhow::Result<()> {
    ensure!(crate::valid_account_id(account), "invalid account");
    ensure!(
        safe_url(&config.portal_return_url)
            && config
                .portal_configuration
                .as_ref()
                .is_none_or(|v| stripe_id(v, "bpc_")),
        "invalid portal settings"
    );
    if let Some(c) = &config.connect {
        ensure!(
            stripe_id(&c.client_id, "ca_") && valid_redirect(&c.redirect_uri),
            "invalid Stripe Connect settings"
        );
    }
    let mut unique = std::collections::HashSet::new();
    for (id, cus) in &config.customers {
        ensure!(
            !id.is_empty() && id.len() <= 128 && stripe_id(cus, "cus_") && unique.insert(cus),
            "invalid or duplicate customer mapping"
        );
    }
    if let Some(catalog) = &config.catalog {
        ensure!(catalog.valid(), "invalid product catalog policy");
        ensure!(
            config.offers.iter().all(|o| !o.id.starts_with("prod_")),
            "prod_ IDs are reserved for the Stripe catalog"
        );
    }
    let mut revisions = std::collections::HashSet::new();
    for offer in &config.offers {
        ensure!(
            offer.environment == Environment::Test
                && offer.stripe_account == account
                && revisions.insert((&offer.id, offer.revision)),
            "invalid offer binding"
        );
        ensure!(
            offer.sale_mode != crate::checkout::SaleMode::ManagedPayments
                || (config.connect.is_none()
                    && offer.ui_mode == crate::checkout::UiMode::HostedPage),
            "Managed Payments requires a direct hosted session"
        );
        offer.prepare(CheckoutIntent {
            offer: &offer.id,
            revision: offer.revision,
            environment: Environment::Test,
            stripe_account: account,
            stripe_customer: "cus_validation",
            requested_mode: offer.sale_mode,
            buyer_kind: *offer
                .buyer_kinds
                .first()
                .ok_or_else(|| anyhow::anyhow!("missing buyer kind"))?,
            invoice_country: offer.invoice_countries.first().map_or("", String::as_str),
            attempt_key: "validation_00001",
        })?;
    }
    Ok(())
}

pub async fn router(
    config: Config,
    account: String,
    inbox: Inbox,
    profiles: BTreeMap<String, Credentials>,
    token: Zeroizing<Vec<u8>>,
    service: Option<Zeroizing<Vec<u8>>>,
) -> anyhow::Result<(Router, Shared)> {
    let installation =
        Installation::open(config.params, account, inbox, profiles, token, None).await?;
    let routes = serve_backend(installation.clone(), service).await?;
    Ok((routes, installation))
}

/// A runtime-selected sandbox profile. Reopening retains the database's
/// non-secret configuration and its original account and connection mode.
pub struct Bootstrap {
    pub revision: u64,
    pub current: Arc<dyn Fn() -> bool + Send + Sync>,
}

pub async fn sandbox_router(
    bootstrap: Bootstrap,
    credentials: Credentials,
    connect: Option<Connect>,
    portal_return_url: Url,
    inbox: Inbox,
    token: Zeroizing<Vec<u8>>,
    service: Zeroizing<Vec<u8>>,
) -> anyhow::Result<(Router, Shared)> {
    let params = Parameters {
        connect,
        portal_return_url,
        customers: BTreeMap::new(),
        offers: Vec::new(),
        catalog: None,
        portal_configuration: None,
    };
    let account = credentials.account.clone();
    let profiles = BTreeMap::from([("default".into(), credentials)]);
    let installation =
        Installation::open(params, account, inbox, profiles, token, Some(bootstrap)).await?;
    let routes = serve_backend(installation.clone(), Some(service)).await?;
    Ok((routes, installation))
}

async fn serve_backend(
    installation: Shared,
    service: Option<Zeroizing<Vec<u8>>>,
) -> anyhow::Result<Router> {
    if let Some(key) = &service {
        ensure!(
            key.len() == 64
                && key
                    .iter()
                    .all(|b| b.is_ascii_digit() || matches!(b, b'a'..=b'f'))
                && !bool::from(key.ct_eq(&installation.token)),
            "use a distinct random billing service token"
        );
    }
    let backend = installation.active.read().await;
    let db = backend.inbox.0.get().await?;
    db.execute(
        "INSERT INTO stripe_inbox.settings(account) VALUES($1) ON CONFLICT DO NOTHING",
        &[&backend.account],
    )
    .await?;
    let permissions: bool = db
        .query_one(
            "SELECT bool_and(has_table_privilege(relation, privilege))
         FROM unnest(ARRAY['stripe_inbox.settings','stripe_inbox.attempts',
                           'stripe_inbox.connections']) AS relation
         CROSS JOIN unnest(ARRAY['SELECT','INSERT','UPDATE']) AS privilege",
            &[],
        )
        .await?
        .get(0);
    ensure!(permissions, "missing sandbox billing grants");
    if backend.config.catalog.is_some() {
        let grants:bool=db.query_one("SELECT has_table_privilege('stripe_inbox.products','SELECT') AND has_table_privilege('stripe_inbox.products','INSERT')",&[]).await?.get(0);
        ensure!(grants, "missing Stripe catalog grants");
    }
    drop(backend);
    Ok(Router::new()
        .route(
            "/billing/configuration",
            get(configuration::read).put(configuration::replace),
        )
        .route("/billing/describe", get(channels::describe))
        .route("/billing/reconcile", post(reconcile::lookup))
        .route("/billing/cancel", post(reconcile::cancel))
        .route("/billing/change_plan", post(schedule::change))
        .merge(crate::transports::grpc())
        .route(
            "/billing/products",
            get(catalog::list).post(catalog::create),
        )
        .route("/billing/ws", get(channels::websocket))
        .route("/billing/mcp", axum::routing::any(channels::mcp))
        .route("/billing/settings", post(update_settings))
        .route("/billing/status", get(status))
        .route("/billing/connect", post(start))
        .route("/billing/disconnect", post(disconnect))
        .route("/billing/checkout", post(checkout))
        .route("/billing/portal", post(portal))
        .route_layer(middleware::from_fn_with_state(
            (installation.clone(), Arc::new(service)),
            authorize,
        ))
        .route("/oauth/callback", get(callback))
        .layer(DefaultBodyLimit::max(262144))
        .layer(middleware::from_fn(headers))
        .with_state(installation))
}
async fn headers(req: Request, next: Next) -> Response {
    let mut response = next.run(req).await;
    let h = response.headers_mut();
    h.insert(header::CACHE_CONTROL, "no-store".parse().unwrap());
    h.insert(header::REFERRER_POLICY, "no-referrer".parse().unwrap());
    h.insert(
        header::CONTENT_SECURITY_POLICY,
        "default-src 'none'; frame-ancestors 'none'; base-uri 'none'; form-action 'none'"
            .parse()
            .unwrap(),
    );
    response
}
#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) enum Access {
    Standalone,
    Operator,
    Billing,
}
impl Access {
    fn allows(self, method: &str) -> bool {
        if matches!(method, "cancel" | "change_plan") {
            return self == Self::Billing;
        }
        let payment = matches!(method, "checkout" | "portal" | "reconcile");
        match self {
            Self::Standalone => true,
            Self::Operator => !payment,
            Self::Billing => payment,
        }
    }
}
type Tokens = (Shared, Arc<Option<Zeroizing<Vec<u8>>>>);
async fn authorize(State((b, service)): State<Tokens>, mut req: Request, next: Next) -> Response {
    let headers = req.headers();
    let Some(value) = headers
        .get(header::AUTHORIZATION)
        .and_then(|v| v.as_bytes().strip_prefix(b"Bearer "))
    else {
        return Status::UNAUTHORIZED.into_response();
    };
    if headers.get_all(header::AUTHORIZATION).iter().count() != 1 {
        return Status::UNAUTHORIZED.into_response();
    }
    let access = match (service.as_ref(), bool::from(value.ct_eq(&b.token))) {
        (None, true) => Access::Standalone,
        (Some(_), true) => Access::Operator,
        (Some(token), false) if bool::from(value.ct_eq(token)) => Access::Billing,
        _ => return Status::UNAUTHORIZED.into_response(),
    };
    // WS, gRPC and MCP are multiplexed. Dispatch checks every action on those channels.
    if let Some(method) = req.uri().path().strip_prefix("/billing/")
        && !matches!(method, "ws" | "mcp" | "describe")
        && !access.allows(method)
    {
        return Status::FORBIDDEN.into_response();
    }
    req.headers_mut().remove(header::AUTHORIZATION);
    req.extensions_mut().insert(access);
    next.run(req).await
}
async fn status(
    State(b): State<Shared>,
    Extension(access): Extension<Access>,
) -> Result<Json<Value>, Status> {
    let revision = b.bootstrap.as_ref().map(|b| b.revision);
    let credentials = b
        .profiles
        .iter()
        .map(|(alias, c)| {
            (
                alias.clone(),
                json!({"account":c.account,"connected":c.connected}),
            )
        })
        .collect::<BTreeMap<_, _>>();
    let b = b.active.read().await;
    let offers = b
        .config
        .offers
        .iter()
        .map(|o| {
            json!({
                "id":o.id, "revision":o.revision, "currency":o.currency, "unit_amount":o.unit_amount
            })
        })
        .collect::<Vec<_>>();
    let mut result = json!({
        "settings": b.settings().await?,
        "environment": "test",
        "billing_managed": access!=Access::Standalone,
        "account": b.account,
        "connect": b.config.connect.is_some(),
        "catalog_enabled": b.config.catalog.is_some(),
        "credential_sets": credentials,
        "authorized": b.connected().await?,
        "offers": offers,
        "customer_count": b.config.customers.len()
    });
    if let Some(revision) = revision {
        result["configured"] = json!(true);
        result["bootstrap_revision"] = json!(revision);
    }
    Ok(Json(result))
}
async fn start(State(b): State<Shared>) -> Result<Response, Status> {
    let b = b.active.read().await;
    let c = b.config.connect.as_ref().ok_or(Status::NOT_FOUND)?;
    let _lock = b.lifecycle.write().await;
    if b.connected().await? {
        return Err(Status::CONFLICT);
    }
    let pending = Pending {
        state: random()?,
        browser: random()?,
        started: Instant::now(),
    };
    let mut url = Url::parse("https://connect.stripe.com/oauth/authorize").unwrap();
    url.query_pairs_mut().extend_pairs([
        ("response_type", "code"),
        ("client_id", &c.client_id),
        ("scope", "read_write"),
        ("redirect_uri", c.redirect_uri.as_str()),
        ("state", &pending.state),
    ]);
    let secure = if c.redirect_uri.scheme() == "https" {
        "; Secure"
    } else {
        ""
    };
    let cookie = format!(
        "{COOKIE}={}; Path=/oauth/callback; HttpOnly; SameSite=Lax; Max-Age=600{secure}",
        pending.browser
    );
    *b.pending.lock().await = Some(pending);
    Ok(([(header::SET_COOKIE, cookie)], Json(json!({"url":url}))).into_response())
}
#[derive(Deserialize)]
struct Callback {
    state: String,
    code: Option<String>,
    error: Option<String>,
}
#[derive(Deserialize)]
struct Grant {
    stripe_user_id: String,
    livemode: bool,
    scope: String,
}
impl Grant {
    fn valid(&self, account: &str) -> bool {
        !self.livemode && self.scope == "read_write" && self.stripe_user_id == account
    }
}
fn consume(slot: &mut Option<Pending>, state: &str, cookie: &str) -> Result<(), Status> {
    let p = slot.as_ref().ok_or(BAD)?;
    if p.started.elapsed() >= Duration::from_secs(600)
        || !bool::from(
            p.state.as_bytes().ct_eq(state.as_bytes())
                & p.browser.as_bytes().ct_eq(cookie.as_bytes()),
        )
    {
        return Err(BAD);
    }
    slot.take();
    Ok(())
}
async fn callback(
    State(b): State<Shared>,
    headers: HeaderMap,
    Query(query): Query<Callback>,
) -> Result<Status, Status> {
    let b = b.active.read().await;
    let c = b.config.connect.as_ref().ok_or(Status::NOT_FOUND)?;
    let cookie = headers
        .get(header::COOKIE)
        .and_then(|v| v.to_str().ok())
        .and_then(|s| {
            s.split(';')
                .filter_map(|v| v.trim().split_once('='))
                .find(|(k, _)| *k == COOKIE)
        })
        .ok_or(BAD)?
        .1;
    let _lock = b.lifecycle.write().await;
    consume(&mut *b.pending.lock().await, &query.state, cookie)?;
    if query.error.is_some() {
        return Err(Status::FORBIDDEN);
    }
    let code = query
        .code
        .filter(|v| !v.is_empty() && v.len() <= 1024 && v.bytes().all(|b| b.is_ascii_graphic()))
        .ok_or(BAD)?;
    let grant = b
        .http
        .post(format!("{}/oauth/token", b.connect_origin))
        .form(&[
            ("grant_type", "authorization_code"),
            ("code", &code),
            ("client_secret", b.key.as_str()),
        ])
        .send()
        .await
        .and_then(|r| r.error_for_status())
        .map_err(|_| Status::BAD_GATEWAY)?
        .json::<Grant>()
        .await
        .map_err(|_| Status::BAD_GATEWAY)?;
    if !grant.valid(&b.account) {
        return Err(Status::FORBIDDEN);
    }
    b.bind(&c.client_id, true).await?;
    Ok(Status::OK)
}
async fn disconnect(State(b): State<Shared>) -> Result<Status, Status> {
    let b = b.active.read().await;
    let c = b.config.connect.as_ref().ok_or(Status::NOT_FOUND)?;
    let _lock = b.lifecycle.write().await;
    *b.pending.lock().await = None;
    if !b.connected().await? {
        return Err(Status::CONFLICT);
    }
    let result = b
        .http
        .post(format!("{}/oauth/deauthorize", b.connect_origin))
        .basic_auth(b.key.as_str(), Some(""))
        .form(&[("client_id", &c.client_id), ("stripe_user_id", &b.account)])
        .send()
        .await
        .and_then(|r| r.error_for_status())
        .map_err(|_| Status::BAD_GATEWAY)?
        .json::<Value>()
        .await
        .map_err(|_| Status::BAD_GATEWAY)?;
    if result["stripe_user_id"] != b.account {
        return Err(Status::BAD_GATEWAY);
    }
    b.bind(&c.client_id, false).await?;
    Ok(Status::NO_CONTENT)
}
#[derive(schemars::JsonSchema, Deserialize)]
#[serde(deny_unknown_fields)]
struct Purchase {
    expected_unit_amount: Option<u64>,
    expected_currency: Option<String>,
    billing_account: String,
    offer: String,
    revision: u32,
    buyer_kind: BuyerKind,
    invoice_country: String,
    attempt_key: String,
}
#[derive(schemars::JsonSchema, Deserialize)]
#[serde(deny_unknown_fields)]
struct Portal {
    billing_account: String,
    attempt_key: String,
}
impl Backend {
    async fn reserve(&self, op: &str, key: &str, payload: Value) -> Result<(), Status> {
        if !crate::checkout::attempt_key(key) {
            return Err(BAD);
        }
        let db = self.inbox.0.get().await.map_err(|_| DOWN)?;
        let args: &[&(dyn tokio_postgres::types::ToSql + Sync)] =
            &[&self.account, &op, &key, &payload];
        db.execute(
            "INSERT INTO stripe_inbox.attempts(account,operation,attempt_key,request) VALUES($1,$2,$3,$4)
             ON CONFLICT DO NOTHING",
            args
        ).await.map_err(|_|DOWN)?;
        let ok:bool=db.query_one(
            "SELECT request=$4 AND created_at > now()-interval '23 hours' FROM stripe_inbox.attempts
             WHERE account=$1 AND operation=$2 AND attempt_key=$3",
            args
        ).await.map_err(|_|DOWN)?.get(0);
        if !ok {
            return Err(Status::CONFLICT);
        }
        tracing::info!(operation = op, attempt = key, "Stripe attempt reserved");
        Ok(())
    }
    async fn finish(
        &self,
        op: &str,
        key: &str,
        result: Result<crate::payments::Session, PaymentError>,
    ) -> Result<Json<crate::payments::Session>, Status> {
        let session = result.map_err(|err| {
            tracing::warn!(operation=op,attempt=key,error=%err,"Stripe attempt incomplete");
            match err {
                PaymentError::Unavailable => DOWN,
                PaymentError::InvalidResponse => Status::BAD_GATEWAY,
                _ => Status::UNPROCESSABLE_ENTITY,
            }
        })?;
        let db = self.inbox.0.get().await.map_err(|_| DOWN)?;
        let count=db.execute(
            "UPDATE stripe_inbox.attempts SET session_id=$4
             WHERE account=$1 AND operation=$2 AND attempt_key=$3 AND (session_id IS NULL OR session_id=$4)",
            &[&self.account,&op,&key,&session.id]
        ).await.map_err(|_|DOWN)?;
        if count != 1 {
            return Err(Status::CONFLICT);
        }
        tracing::info!(operation = op, attempt = key, "Stripe session recorded");
        Ok(Json(session))
    }
}
async fn checkout(
    State(b): State<Shared>,
    Extension(access): Extension<Access>,
    Json(p): Json<Purchase>,
) -> Result<Json<crate::payments::Session>, Status> {
    let b = b.active.read().await;
    let _lock = b.lifecycle.read().await;
    if access == Access::Billing
        && (p.expected_unit_amount.is_none() || p.expected_currency.is_none())
    {
        return Err(Status::UNPROCESSABLE_ENTITY);
    }
    if !b.settings().await?.checkout_enabled {
        return Err(Status::FORBIDDEN);
    }
    if !b.connected().await? {
        return Err(Status::CONFLICT);
    }
    let dynamic;
    let o = if let Some(offer) = b
        .config
        .offers
        .iter()
        .find(|o| o.id == p.offer && o.revision == p.revision)
    {
        offer
    } else {
        dynamic = catalog::lookup(&b, &p.offer, p.revision).await?;
        &dynamic
    };
    let customer = b.config.customers.get(&p.billing_account).ok_or(BAD)?;
    if p.expected_unit_amount.is_some_and(|v| v != o.unit_amount)
        || p.expected_currency
            .as_ref()
            .is_some_and(|v| v != &o.currency)
    {
        return Err(Status::CONFLICT);
    }
    let intent = || CheckoutIntent {
        offer: &o.id,
        revision: o.revision,
        environment: Environment::Test,
        stripe_account: &b.account,
        stripe_customer: customer,
        requested_mode: o.sale_mode,
        buyer_kind: p.buyer_kind,
        invoice_country: &p.invoice_country,
        attempt_key: &p.attempt_key,
    };
    let form = o.prepare(intent()).map_err(|_| BAD)?;
    b.reserve(
        "checkout",
        &p.attempt_key,
        json!({
            "billing_account":p.billing_account,
            "form":form.fields,
            "idempotency_key":form.idempotency_key,
            "offer":p.offer,
            "revision":p.revision,
            "country":p.invoice_country,
            "business":p.buyer_kind==BuyerKind::Business,
            "amount":o.unit_amount,
            "currency":o.currency,
            "tax_code":o.tax_code,
            "product":o.stripe_product
        }),
    )
    .await?;
    b.finish(
        "checkout",
        &p.attempt_key,
        b.payments.checkout(o, intent()).await,
    )
    .await
}
async fn portal(
    State(b): State<Shared>,
    Json(p): Json<Portal>,
) -> Result<Json<crate::payments::Session>, Status> {
    let b = b.active.read().await;
    let _lock = b.lifecycle.read().await;
    if !b.settings().await?.portal_enabled {
        return Err(Status::FORBIDDEN);
    }
    if !b.connected().await? {
        return Err(Status::CONFLICT);
    }
    let customer = b.config.customers.get(&p.billing_account).ok_or(BAD)?;
    b.reserve(
        "portal",
        &p.attempt_key,
        json!({
            "billing_account":p.billing_account,
            "customer":customer,
            "return_url":b.config.portal_return_url,
            "configuration":b.config.portal_configuration,
            "idempotency_key":format!("portal-v1:{}",p.attempt_key)
        }),
    )
    .await?;
    b.finish(
        "portal",
        &p.attempt_key,
        b.payments
            .portal(PortalIntent {
                environment: Environment::Test,
                stripe_account: &b.account,
                stripe_customer: customer,
                return_url: &b.config.portal_return_url,
                configuration: b.config.portal_configuration.as_deref(),
                attempt_key: &p.attempt_key,
            })
            .await,
    )
    .await
}

#[derive(schemars::JsonSchema, Deserialize, serde::Serialize)]
#[serde(deny_unknown_fields)]
struct Settings {
    checkout_enabled: bool,
    portal_enabled: bool,
    revision: i32,
}
impl Backend {
    async fn settings(&self) -> Result<Settings, Status> {
        let db = self.inbox.0.get().await.map_err(|_| DOWN)?;
        let row = db
            .query_one(
                "SELECT checkout_enabled,portal_enabled,revision FROM stripe_inbox.settings
             WHERE account=$1",
                &[&self.account],
            )
            .await
            .map_err(|_| DOWN)?;
        Ok(Settings {
            checkout_enabled: row.get(0),
            portal_enabled: row.get(1),
            revision: row.get(2),
        })
    }
}
async fn update_settings(
    State(b): State<Shared>,
    Json(s): Json<Settings>,
) -> Result<Status, Status> {
    let b = b.active.read().await;
    let _lock = b.lifecycle.write().await;
    let db = b.inbox.0.get().await.map_err(|_| DOWN)?;
    let changed = db
        .execute(
            "UPDATE stripe_inbox.settings
             SET checkout_enabled=$2,portal_enabled=$3,revision=revision+1,changed_at=now()
             WHERE account=$1 AND revision=$4",
            &[
                &b.account,
                &s.checkout_enabled,
                &s.portal_enabled,
                &s.revision,
            ],
        )
        .await
        .map_err(|_| DOWN)?;
    if changed != 1 {
        return Err(Status::CONFLICT);
    }
    tracing::info!(account=%b.account,previous_revision=s.revision,checkout=s.checkout_enabled,portal=s.portal_enabled,"Stripe settings updated");
    Ok(Status::NO_CONTENT)
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn oauth_grant_is_bound_to_sandbox_account() {
        let mut grant = Grant {
            stripe_user_id: "acct_fixture".into(),
            livemode: false,
            scope: "read_write".into(),
        };
        assert!(grant.valid("acct_fixture"));
        assert!(!grant.valid("acct_other"));
        grant.livemode = true;
        assert!(!grant.valid("acct_fixture"));
        grant.livemode = false;
        grant.scope = "read_only".into();
        assert!(!grant.valid("acct_fixture"));
    }
    #[test]
    fn state_must_match_browser_and_is_one_time() {
        let mut p = Some(Pending {
            state: "one".into(),
            browser: "two".into(),
            started: Instant::now(),
        });
        assert!(consume(&mut p, "other", "two").is_err());
        assert!(consume(&mut p, "one", "other").is_err());
        consume(&mut p, "one", "two").unwrap();
        assert!(consume(&mut p, "one", "two").is_err());
        let mut p = Some(Pending {
            state: "one".into(),
            browser: "two".into(),
            started: Instant::now() - Duration::from_secs(601),
        });
        assert!(consume(&mut p, "one", "two").is_err());
    }
    #[test]
    fn operator_callback_only() {
        for (origin, ok) in [
            ("https://operator.example/operator", true),
            ("http://operator.example", false),
            ("https://user@example.com", false),
            ("http://127.0.0.1:9000", true),
        ] {
            let url =
                Url::parse(&format!("{origin}/plugins/stripe/connect/oauth/callback")).unwrap();
            assert_eq!(valid_redirect(&url), ok);
        }
    }
}

#[cfg(test)]
mod flow;

pub(crate) async fn dispatch(
    b: &Shared,
    access: Access,
    method: &str,
    input: Value,
) -> Result<Value, Status> {
    // Upgraded WebSockets and long-lived transports can outlast their HTTP
    // request. Never dispatch another action through a superseded credential set.
    if b.bootstrap
        .as_ref()
        .is_some_and(|binding| !(binding.current)())
    {
        return Err(DOWN);
    }
    if !access.allows(method) {
        return Err(Status::FORBIDDEN);
    }
    let state = State(b.clone());
    match method {
        "configuration_get" if input == json!({}) => Ok(configuration::read(state).await?.0),
        "configuration_replace" => Ok(configuration::replace(
            state,
            Json(serde_json::from_value(input).map_err(|_| BAD)?),
        )
        .await?
        .0),
        "change_plan" => Ok(schedule::change(
            state,
            Json(serde_json::from_value(input).map_err(|_| BAD)?),
        )
        .await?
        .0),
        "cancel" => Ok(reconcile::cancel(
            state,
            Json(serde_json::from_value(input).map_err(|_| BAD)?),
        )
        .await?
        .0),
        "reconcile" => Ok(reconcile::lookup(
            state,
            Json(serde_json::from_value(input).map_err(|_| BAD)?),
        )
        .await?
        .0),
        "status" if input == json!({}) => Ok(status(state, Extension(access)).await?.0),
        "products_list" if input == json!({}) => Ok(catalog::list(state).await?.0),
        "products_create" => Ok(catalog::create(
            state,
            Json(serde_json::from_value(input).map_err(|_| BAD)?),
        )
        .await?
        .0),
        "settings" => {
            update_settings(state, Json(serde_json::from_value(input).map_err(|_| BAD)?)).await?;
            Ok(json!({}))
        }
        "checkout" => serde_json::to_value(
            checkout(
                state,
                Extension(access),
                Json(serde_json::from_value(input).map_err(|_| BAD)?),
            )
            .await?
            .0,
        )
        .map_err(|_| DOWN),
        "portal" => serde_json::to_value(
            portal(state, Json(serde_json::from_value(input).map_err(|_| BAD)?))
                .await?
                .0,
        )
        .map_err(|_| DOWN),
        _ => Err(BAD),
    }
}
