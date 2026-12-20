use hmac::{Hmac, Mac};
use serde::Deserialize;
use serde_json::value::RawValue;
use sha2::Sha256;

use crate::{Environment, stripe_id, valid_account_id};

type Signature = Hmac<Sha256>;

const MAX_HEADER: usize = 2048;
const TOLERANCE_SECONDS: u64 = 300;

pub const MAX_BODY: usize = 1024 * 1024;

#[derive(Debug, thiserror::Error)]
pub enum Error {
    #[error("invalid Stripe signature")]
    Signature,
    #[error("invalid Stripe event")]
    Event,
    #[error("unexpected Stripe environment or account")]
    Binding,
}

pub struct Event {
    pub(crate) environment: Environment,
    pub(crate) account: String,
    pub(crate) id: String,
    pub(crate) kind: String,
    pub(crate) resource_id: String,
}

impl Event {
    pub fn id(&self) -> &str {
        &self.id
    }

    pub fn kind(&self) -> &str {
        &self.kind
    }
}

#[derive(Deserialize)]
struct Envelope<'a> {
    object: &'a str,
    id: &'a str,
    #[serde(rename = "type")]
    kind: &'a str,
    livemode: bool,
    account: Option<&'a str>,
    context: Option<&'a str>,
    #[serde(borrow)]
    data: Option<&'a RawValue>,
}

#[derive(Deserialize)]
struct Data<'a> {
    #[serde(borrow)]
    object: Resource<'a>,
}

#[derive(Deserialize)]
struct Resource<'a> {
    object: &'a str,
    id: &'a str,
}

/// Decode a Stripe v1 snapshot delivery for a dedicated account endpoint.
/// The webhook secret must only be used with this account and environment.
/// Events outside the selected set are acknowledged without creating work.
pub fn verify(
    secret: &[u8],
    header: &str,
    body: &[u8],
    now: u64,
    environment: Environment,
    account: &str,
) -> Result<Option<Event>, Error> {
    verify_delivery(secret, header, body, now, environment, account, false)
}

pub fn verify_connected(
    secret: &[u8],
    header: &str,
    body: &[u8],
    now: u64,
    environment: Environment,
    account: &str,
) -> Result<Option<Event>, Error> {
    verify_delivery(secret, header, body, now, environment, account, true)
}

fn verify_delivery(
    secret: &[u8],
    header: &str,
    body: &[u8],
    now: u64,
    environment: Environment,
    account: &str,
    connected: bool,
) -> Result<Option<Event>, Error> {
    if body.len() > MAX_BODY {
        return Err(Error::Event);
    }
    verify_signature(secret, header, body, now)?;
    let envelope: Envelope<'_> = serde_json::from_slice(body).map_err(|_| Error::Event)?;
    if envelope.object != "event" || !stripe_id(envelope.id, "evt_") {
        return Err(Error::Event);
    }
    if (connected && envelope.account != Some(account))
        || !valid_account_id(account)
        || envelope.livemode != environment.livemode()
        || envelope.account.is_some_and(|id| id != account)
        || envelope.context.is_some_and(|id| id != account)
    {
        return Err(Error::Binding);
    }
    let (object, prefix) = match envelope.kind {
        "checkout.session.completed"
        | "checkout.session.async_payment_succeeded"
        | "checkout.session.async_payment_failed"
        | "checkout.session.expired" => (
            "checkout.session",
            if environment.livemode() {
                "cs_live_"
            } else {
                "cs_test_"
            },
        ),
        "invoice.paid" | "invoice.payment_failed" => ("invoice", "in_"),
        "customer.subscription.created"
        | "customer.subscription.updated"
        | "customer.subscription.deleted" => ("subscription", "sub_"),
        _ => return Ok(None),
    };
    let data: Data<'_> =
        serde_json::from_str(envelope.data.ok_or(Error::Event)?.get()).map_err(|_| Error::Event)?;
    let resource = data.object;
    if resource.object != object || !stripe_id(resource.id, prefix) {
        return Err(Error::Event);
    }
    Ok(Some(Event {
        environment,
        account: account.into(),
        id: envelope.id.into(),
        kind: envelope.kind.into(),
        resource_id: resource.id.into(),
    }))
}

fn verify_signature(secret: &[u8], header: &str, body: &[u8], now: u64) -> Result<(), Error> {
    if header.len() > MAX_HEADER || secret.is_empty() {
        return Err(Error::Signature);
    }
    let mut timestamp = None;
    for field in header.split(',') {
        if let Some(value) = field.trim().strip_prefix("t=")
            && timestamp.replace(value).is_some()
        {
            return Err(Error::Signature);
        }
    }
    let timestamp = timestamp.ok_or(Error::Signature)?;
    let sent: u64 = timestamp.parse().map_err(|_| Error::Signature)?;
    if timestamp != sent.to_string() || now.abs_diff(sent) > TOLERANCE_SECONDS {
        return Err(Error::Signature);
    }

    let mut mac = Signature::new_from_slice(secret).map_err(|_| Error::Signature)?;
    mac.update(timestamp.as_bytes());
    mac.update(b".");
    mac.update(body);

    for field in header.split(',') {
        if let Some(value) = field.trim().strip_prefix("v1=") {
            let mut signature = [0; 32];
            if hex::decode_to_slice(value, &mut signature).is_ok()
                && mac.clone().verify_slice(&signature).is_ok()
            {
                return Ok(());
            }
        }
    }
    Err(Error::Signature)
}

#[cfg(test)]
mod tests {
    use super::*;

    const SECRET: &[u8] = b"fixture_only";
    const NOW: u64 = 20_000;

    fn signed(body: &[u8], timestamp: u64) -> String {
        let mut mac = Signature::new_from_slice(SECRET).unwrap();
        mac.update(format!("{timestamp}.").as_bytes());
        mac.update(body);
        format!(
            "t={timestamp},v1={},v1={}",
            "00".repeat(32),
            hex::encode(mac.finalize().into_bytes())
        )
    }

    fn envelope(kind: &str, resource: &str, account: Option<&str>, live: bool) -> Vec<u8> {
        serde_json::to_vec(&serde_json::json!({
            "object":"event","type":kind,"id":"evt_fixture","livemode": live,"account": account,
            "data":{"object":{"object":"invoice","id":resource}}
        }))
        .unwrap()
    }

    #[test]
    fn signatures_bind_raw_bytes_and_reject_stale_future_or_ambiguous_timestamps() {
        let body = b"{}";
        let header = signed(body, NOW);
        assert!(verify_signature(SECRET, &header, body, NOW).is_ok());
        assert!(verify_signature(SECRET, &header, b"{ }", NOW).is_err());
        assert!(verify_signature(SECRET, &header, body, NOW + 301).is_err());
        assert!(verify_signature(SECRET, &header, body, NOW - 301).is_err());
        assert!(verify_signature(SECRET, &format!("{header},t={NOW}"), body, NOW).is_err());
    }

    #[test]
    fn accepts_account_snapshot_and_rejects_mismatched_environment_account_or_resource() {
        let check = |body: &[u8]| {
            verify(
                SECRET,
                &signed(body, NOW),
                body,
                NOW,
                Environment::Test,
                "acct_fixture",
            )
        };
        let event = check(&envelope("invoice.paid", "in_fixture", None, false))
            .unwrap()
            .unwrap();
        assert_eq!(event.id, "evt_fixture");
        assert_eq!(event.resource_id, "in_fixture");
        assert!(matches!(
            check(&envelope(
                "invoice.paid",
                "in_fixture",
                Some("acct_other"),
                false
            )),
            Err(Error::Binding)
        ));
        assert!(matches!(
            check(&envelope("invoice.paid", "in_fixture", None, true)),
            Err(Error::Binding)
        ));
        assert!(matches!(
            check(&envelope("invoice.paid", "sub_fixture", None, false)),
            Err(Error::Event)
        ));
        let unknown = br#"{"object":"event","type":"unknown","id":"evt_unknown","livemode":false,"data":{"object":{}}}"#;
        assert!(check(unknown).unwrap().is_none());
    }
}
