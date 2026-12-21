//! Durable non-secret policy and deployment-owned sandbox credential sets.
use super::*;
use crate::{valid_account_id, webhook};
use tokio::sync::RwLock;

pub struct Credentials {
    pub(super) account: String,
    pub(super) connected: bool,
    key: Zeroizing<String>,
    signing_secret: Zeroizing<Vec<u8>>,
}
impl Credentials {
    pub fn new(
        account: String,
        connected: bool,
        key: Zeroizing<Vec<u8>>,
        signing_secret: Zeroizing<Vec<u8>>,
    ) -> anyhow::Result<Self> {
        ensure!(
            valid_account_id(&account) && signing_secret.starts_with(b"whsec_"),
            "invalid account or signing key"
        );
        let key = Zeroizing::new(std::str::from_utf8(&key)?.to_owned());
        ensure!(
            stripe_id(&key, "sk_test_") || stripe_id(&key, "rk_test_"),
            "sandbox Stripe key required"
        );
        Ok(Self {
            account,
            connected,
            key,
            signing_secret,
        })
    }
}
impl Config {
    pub fn connected_mode(&self) -> bool {
        self.params.connect.is_some()
    }
}
pub struct Installation {
    pub(super) bootstrap: Option<super::Bootstrap>,
    pub(super) active: RwLock<Backend>,
    pub(super) token: Zeroizing<Vec<u8>>,
    pub(super) profiles: BTreeMap<String, Credentials>,
}
#[derive(schemars::JsonSchema, Deserialize, serde::Serialize)]
#[serde(deny_unknown_fields)]
pub(super) struct Snapshot {
    revision: i32,
    account: String,
    credentials: String,
    #[serde(flatten)]
    params: Parameters,
}
impl Snapshot {
    fn build(
        self,
        inbox: Inbox,
        profiles: &BTreeMap<String, Credentials>,
    ) -> anyhow::Result<Backend> {
        validate(&self.params, &self.account)?;
        let profile = profiles
            .get(&self.credentials)
            .ok_or_else(|| anyhow::anyhow!("unknown credential set"))?;
        ensure!(
            profile.account == self.account && profile.connected == self.params.connect.is_some(),
            "credential account or mode mismatch"
        );
        let key = profile.key.clone();
        let payments = Payments::new(self.account.clone(), key.clone(), profile.connected)?;
        let http = reqwest::Client::builder()
            .https_only(true)
            .redirect(reqwest::redirect::Policy::none())
            .timeout(Duration::from_secs(12))
            .build()?;
        Ok(Backend {
            account: self.account,
            credentials: self.credentials,
            revision: self.revision,
            config: self.params,
            inbox,
            key,
            payments,
            http,
            connect_origin: "https://connect.stripe.com".into(),
            pending: Mutex::new(None),
            lifecycle: Default::default(),
        })
    }
}
impl Installation {
    pub(super) async fn open(
        params: Parameters,
        account: String,
        inbox: Inbox,
        profiles: BTreeMap<String, Credentials>,
        token: Zeroizing<Vec<u8>>,
        bootstrap: Option<super::Bootstrap>,
    ) -> anyhow::Result<Shared> {
        ensure!(
            token.len() == 64
                && token
                    .iter()
                    .all(|b| b.is_ascii_digit() || matches!(b, b'a'..=b'f')),
            "use a separate random operator token"
        );
        let mut endpoints = std::collections::HashSet::new();
        for (alias, profile) in &profiles {
            ensure!(
                !alias.is_empty()
                    && alias.len() <= 64
                    && alias
                        .bytes()
                        .all(|c| c.is_ascii_alphanumeric() || matches!(c, b'-' | b'_')),
                "invalid credential set name"
            );
            ensure!(
                endpoints.insert(profile.signing_secret.as_slice()),
                "each credential set needs a dedicated webhook signing key"
            );
        }
        let db = inbox.0.get().await?;
        let seed = Snapshot {
            revision: 1,
            account,
            credentials: "default".into(),
            params,
        };
        let data = serde_json::to_value(&seed)?;
        // Validate before the first durable write. Restart always uses the stored policy.
        seed.build(inbox.clone(), &profiles)?;
        db.execute("INSERT INTO stripe_inbox.configuration(revision,value) VALUES(1,$1) ON CONFLICT DO NOTHING",&[&data]).await?;
        let row=db.query_one("SELECT revision,value FROM stripe_inbox.configuration ORDER BY revision DESC LIMIT 1",&[]).await?;
        let stored: Snapshot = serde_json::from_value(row.get(1))
            .map_err(|_| anyhow::anyhow!("invalid persisted configuration"))?;
        ensure!(
            stored.revision == row.get::<_, i32>(0),
            "configuration revision mismatch"
        );
        let backend = stored.build(inbox, &profiles)?;
        Ok(Arc::new(Self {
            bootstrap,
            active: RwLock::new(backend),
            profiles,
            token,
        }))
    }
    pub async fn verify_webhook(
        &self,
        header: &str,
        body: &[u8],
        now: u64,
    ) -> Result<Option<webhook::Event>, webhook::Error> {
        let active = self.active.read().await;
        let profile = self
            .profiles
            .get(&active.credentials)
            .ok_or(webhook::Error::Binding)?;
        let check = if profile.connected {
            webhook::verify_connected
        } else {
            webhook::verify
        };
        check(
            &profile.signing_secret,
            header,
            body,
            now,
            Environment::Test,
            &active.account,
        )
    }
}
pub(super) async fn read(State(service): State<Shared>) -> Result<Json<Value>, Status> {
    let active = service.active.read().await;
    Ok(Json(json!(Snapshot {
        revision: active.revision,
        account: active.account.clone(),
        credentials: active.credentials.clone(),
        params: active.config.clone()
    })))
}

pub(super) async fn replace(
    State(service): State<Shared>,
    Json(mut next): Json<Snapshot>,
) -> Result<Json<Value>, Status> {
    let mut active = service.active.write().await;
    if next.revision != active.revision {
        return Err(Status::CONFLICT);
    }
    // Never lose the local revocation handle of an active grant.
    if active.config.connect.is_some()
        && (next.account != active.account
            || next.params.connect.as_ref().map(|c| &c.client_id)
                != active.config.connect.as_ref().map(|c| &c.client_id))
        && active.connected().await?
    {
        return Err(Status::CONFLICT);
    }
    next.revision = next.revision.checked_add(1).ok_or(Status::CONFLICT)?;
    let value = json!(next);
    let candidate = next
        .build(active.inbox.clone(), &service.profiles)
        .map_err(|_| Status::UNPROCESSABLE_ENTITY)?;
    let mut db = active.inbox.0.get().await.map_err(|_| DOWN)?;
    let tx = db.transaction().await.map_err(|_| DOWN)?;
    if candidate.config.catalog.is_some() {
        let grants:bool=tx.query_one("SELECT has_table_privilege('stripe_inbox.products','SELECT') AND has_table_privilege('stripe_inbox.products','INSERT')",&[]).await.map_err(|_|DOWN)?.get(0);
        if !grants {
            return Err(DOWN);
        }
    }
    // A published offer revision and a Stripe customer's billing owner are immutable,
    // even if the mapping was removed in an intervening revision.
    let conflict:bool=tx.query_one(
       "SELECT EXISTS(SELECT 1 FROM stripe_inbox.configuration c,
          LATERAL jsonb_array_elements(c.value->'offers') previous,
          LATERAL jsonb_array_elements($1::jsonb->'offers') incoming
          WHERE c.value->>'account'=$2 AND previous->>'id'=incoming->>'id'
          AND previous->>'revision'=incoming->>'revision' AND previous<>incoming)
        OR EXISTS(SELECT 1 FROM stripe_inbox.configuration c,
          LATERAL jsonb_each_text(c.value->'customers') previous,
          LATERAL jsonb_each_text($1::jsonb->'customers') incoming
          WHERE c.value->>'account'=$2 AND previous.value=incoming.value AND previous.key<>incoming.key)",
       &[&value,&candidate.account]).await.map_err(|_|DOWN)?.get(0);
    if conflict {
        return Err(Status::CONFLICT);
    }
    tx.execute(
        "INSERT INTO stripe_inbox.settings(account) VALUES($1) ON CONFLICT DO NOTHING",
        &[&candidate.account],
    )
    .await
    .map_err(|_| DOWN)?;
    let written=tx.execute("INSERT INTO stripe_inbox.configuration(revision,value) VALUES($1,$2) ON CONFLICT DO NOTHING",&[&candidate.revision,&value]).await.map_err(|_|DOWN)?;
    if written != 1 {
        return Err(Status::CONFLICT);
    }
    tx.commit().await.map_err(|_| DOWN)?;
    tracing::info!(revision=candidate.revision,account=%candidate.account,"Stripe configuration replaced");
    *active = candidate;
    Ok(Json(value))
}
