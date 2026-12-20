use std::time::Duration;

use deadpool_postgres::{Manager, Pool};
use tokio_postgres::{Config, NoTls, config::Host};

use crate::webhook::Event;

const TIMEOUT: Duration = Duration::from_secs(3);

#[derive(Clone)]
pub struct Inbox(pub(crate) Pool);

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Record {
    New,
    Duplicate,
    Conflict,
}

#[derive(Debug, thiserror::Error)]
#[error("Stripe inbox unavailable")]
pub struct Unavailable;

impl Inbox {
    /// This test deployment accepts a local PostgreSQL connection only.
    pub fn open(dsn: &str) -> Result<Self, Unavailable> {
        let config: Config = dsn.parse().map_err(|_| Unavailable)?;
        if config.get_hosts().is_empty()
            || !config
                .get_hostaddrs()
                .iter()
                .all(std::net::IpAddr::is_loopback)
            || !config.get_hosts().iter().all(|host| match host {
                Host::Unix(_) => true,
                Host::Tcp(host) => host
                    .parse::<std::net::IpAddr>()
                    .is_ok_and(|addr| addr.is_loopback()),
            })
        {
            return Err(Unavailable);
        }
        let pool = Pool::builder(Manager::new(config, NoTls))
            .max_size(8)
            .build()
            .map_err(|_| Unavailable)?;
        Ok(Self(pool))
    }

    pub async fn check(&self) -> Result<(), Unavailable> {
        tokio::time::timeout(TIMEOUT, async {
            let client = self.0.get().await.map_err(|_| Unavailable)?;
            let row = client
                .query_one(
                    "SELECT has_schema_privilege('stripe_inbox', 'USAGE') AND
                        has_table_privilege('stripe_inbox.incoming_events', 'SELECT') AND
                        has_table_privilege('stripe_inbox.incoming_events', 'INSERT')",
                    &[],
                )
                .await
                .map_err(|_| Unavailable)?;
            if row.get(0) { Ok(()) } else { Err(Unavailable) }
        })
        .await
        .map_err(|_| Unavailable)?
    }

    pub async fn record(&self, event: &Event) -> Result<Record, Unavailable> {
        tokio::time::timeout(TIMEOUT, self.insert(event))
            .await
            .map_err(|_| Unavailable)?
    }

    async fn insert(&self, event: &Event) -> Result<Record, Unavailable> {
        let mut client = self.0.get().await.map_err(|_| Unavailable)?;
        let transaction = client
            .build_transaction()
            .isolation_level(tokio_postgres::IsolationLevel::ReadCommitted)
            .start()
            .await
            .map_err(|_| Unavailable)?;
        transaction
            .batch_execute("SET LOCAL synchronous_commit = on")
            .await
            .map_err(|_| Unavailable)?;
        let live = event.environment.livemode();
        let inserted = transaction.execute(
            "INSERT INTO stripe_inbox.incoming_events (livemode, account, event_id, kind, resource_id)
             VALUES ($1, $2, $3, $4, $5) ON CONFLICT (livemode, account, event_id) DO NOTHING",
            &[&live, &event.account, &event.id, &event.kind, &event.resource_id],
        ).await.map_err(|_| Unavailable)?;

        let record = if inserted == 1 {
            Record::New
        } else {
            // A separate READ COMMITTED statement can see the concurrently
            // committed row that caused ON CONFLICT to skip this insert.
            let row = transaction
                .query_one(
                    "SELECT kind = $4 AND resource_id = $5 FROM stripe_inbox.incoming_events
                 WHERE livemode = $1 AND account = $2 AND event_id = $3",
                    &[
                        &live,
                        &event.account,
                        &event.id,
                        &event.kind,
                        &event.resource_id,
                    ],
                )
                .await
                .map_err(|_| Unavailable)?;
            if row.get(0) {
                Record::Duplicate
            } else {
                Record::Conflict
            }
        };
        transaction.commit().await.map_err(|_| Unavailable)?;
        Ok(record)
    }
}
