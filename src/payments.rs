//! Server-side test-mode Checkout and Customer Portal sessions. The caller
//! resolves offers, return URLs and customer IDs after Billing IAM checks.
use crate::{
    Environment,
    checkout::{CheckoutError, CheckoutIntent, Offer, SaleMode, UiMode, attempt_key, return_url},
    stripe_id, valid_account_id,
};
use reqwest::{Client, RequestBuilder, StatusCode};
use serde::{Deserialize, Serialize, de::DeserializeOwned};
use std::time::Duration;
use url::Url;
use zeroize::Zeroizing;

const ELEMENTS_VERSION: &str = "2026-12-16.endive";
const VERSION: &str = "2026-11-18.endive";

pub struct Payments {
    client: Client,
    origin: String,
    account: String,
    key: Zeroizing<String>,
    connected: bool,
}

pub struct PortalIntent<'a> {
    pub environment: Environment,
    pub stripe_account: &'a str,
    pub stripe_customer: &'a str,
    pub return_url: &'a Url,
    pub configuration: Option<&'a str>,
    pub attempt_key: &'a str,
}

/// The URL or client secret grants access. Never log it or store it in audit rows.
#[derive(Serialize)]
pub struct Session {
    pub id: String,
    #[serde(flatten)]
    access: SessionAccess,
}

#[derive(Serialize)]
#[serde(untagged)]
enum SessionAccess {
    Hosted {
        url: Url,
    },
    Elements {
        ui_mode: UiMode,
        client_secret: String,
    },
}

#[derive(Debug, thiserror::Error)]
pub enum PaymentError {
    #[error("invalid Stripe sandbox configuration")]
    Configuration,
    #[error("Stripe account, customer or offer mismatch")]
    Binding,
    #[error(transparent)]
    Checkout(#[from] CheckoutError),
    #[error("Stripe unavailable or outcome unknown")]
    Unavailable,
    #[error("Stripe rejected the request")]
    Rejected,
    #[error("unexpected Stripe response")]
    InvalidResponse,
}

#[derive(Deserialize)]
struct Account {
    id: String,
}

#[derive(Deserialize)]
struct Price {
    id: String,
    active: bool,
    livemode: bool,
    unit_amount: Option<u64>,
    currency: String,
    tax_behavior: String,
    recurring: Option<Recurring>,
    product: Product,
    transform_quantity: Option<serde_json::Value>,
}

#[derive(Deserialize)]
struct Recurring {
    interval: String,
    interval_count: u32,
    usage_type: String,
}

#[derive(Deserialize)]
struct Product {
    id: String,
    active: bool,
    livemode: bool,
    tax_code: Option<String>,
}

#[derive(Deserialize)]
struct StripeSession {
    id: String,
    object: String,
    livemode: bool,
    customer: String,
    url: Option<Url>,
    client_secret: Option<String>,
    ui_mode: Option<UiMode>,
    mode: Option<String>,
    currency: Option<String>,
    client_reference_id: Option<String>,
    managed_payments: Option<ManagedPayments>,
    configuration: Option<String>,
}

#[derive(Deserialize)]
struct ManagedPayments {
    enabled: bool,
}

impl Payments {
    pub fn new(
        account: String,
        key: Zeroizing<String>,
        connected: bool,
    ) -> Result<Self, PaymentError> {
        if !valid_account_id(&account)
            || !(stripe_id(&key, "sk_test_") || stripe_id(&key, "rk_test_"))
        {
            return Err(PaymentError::Configuration);
        }
        let client = Client::builder()
            .redirect(reqwest::redirect::Policy::none())
            .timeout(Duration::from_secs(15))
            .build()
            .map_err(|_| PaymentError::Configuration)?;
        Ok(Self {
            client,
            origin: "https://api.stripe.com/v1".into(),
            account,
            key,
            connected,
        })
    }

    async fn send<T: DeserializeOwned>(&self, request: RequestBuilder) -> Result<T, PaymentError> {
        self.send_version(request, VERSION).await
    }

    async fn send_version<T: DeserializeOwned>(
        &self,
        request: RequestBuilder,
        version: &str,
    ) -> Result<T, PaymentError> {
        let mut request = request
            .bearer_auth(self.key.as_str())
            .header("Stripe-Version", version);
        if self.connected {
            request = request.header("Stripe-Account", &self.account);
        }
        let mut response = request
            .send()
            .await
            .map_err(|_| PaymentError::Unavailable)?;
        match response.status() {
            StatusCode::OK => (),
            StatusCode::REQUEST_TIMEOUT | StatusCode::CONFLICT | StatusCode::TOO_MANY_REQUESTS => {
                return Err(PaymentError::Unavailable);
            }
            status if status.is_server_error() => return Err(PaymentError::Unavailable),
            _ => return Err(PaymentError::Rejected),
        }
        let mut body = Vec::new();
        while let Some(chunk) = response
            .chunk()
            .await
            .map_err(|_| PaymentError::Unavailable)?
        {
            if body.len() + chunk.len() > 1024 * 1024 {
                return Err(PaymentError::InvalidResponse);
            }
            body.extend_from_slice(&chunk);
        }
        serde_json::from_slice(&body).map_err(|_| PaymentError::InvalidResponse)
    }

    async fn verify_account(&self) -> Result<(), PaymentError> {
        let account: Account = self
            .send(self.client.get(format!("{}/account", self.origin)))
            .await?;
        if account.id != self.account {
            return Err(PaymentError::Binding);
        }
        Ok(())
    }

    pub(crate) async fn verify_price(&self, offer: &Offer) -> Result<(), PaymentError> {
        let price: Price = self
            .send(
                self.client
                    .get(format!("{}/prices/{}", self.origin, offer.stripe_price))
                    .query(&[("expand[]", "product")]),
            )
            .await?;
        if price.id != offer.stripe_price
            || !price.active
            || price.livemode
            || price.currency != offer.currency
            || price.unit_amount != Some(offer.unit_amount)
            || price.tax_behavior != "inclusive"
            || price.transform_quantity.is_some()
            || !price.recurring.is_some_and(|r| {
                r.interval == "month" && r.interval_count == 1 && r.usage_type == "licensed"
            })
            || price.product.id != offer.stripe_product
            || !price.product.active
            || price.product.livemode
            || price.product.tax_code.as_deref() != Some(&offer.tax_code)
        {
            return Err(PaymentError::Binding);
        }
        Ok(())
    }

    pub(crate) async fn migrate_subscription(
        &self,
        id: &str,
        key: &str,
    ) -> Result<serde_json::Value, PaymentError> {
        if !stripe_id(id, "sub_") || !attempt_key(key) {
            return Err(PaymentError::Binding);
        }
        self.send(
            self.client
                .post(format!("{}/subscription_schedules", self.origin))
                .header("Idempotency-Key", format!("migrate-v1:{key}"))
                .form(&[("from_subscription", id)]),
        )
        .await
    }
    pub(crate) async fn schedule(&self, id: &str) -> Result<serde_json::Value, PaymentError> {
        if !stripe_id(id, "sub_sched_") {
            return Err(PaymentError::Binding);
        }
        self.send(
            self.client
                .get(format!("{}/subscription_schedules/{id}", self.origin)),
        )
        .await
    }
    pub(crate) async fn update_schedule(
        &self,
        id: &str,
        key: &str,
        fields: &[(&str, String)],
    ) -> Result<serde_json::Value, PaymentError> {
        if !stripe_id(id, "sub_sched_") || !attempt_key(key) {
            return Err(PaymentError::Binding);
        }
        self.send(
            self.client
                .post(format!("{}/subscription_schedules/{id}", self.origin))
                .header("Idempotency-Key", format!("schedule-v1:{key}"))
                .form(fields),
        )
        .await
    }
    pub(crate) async fn cancel_at_period_end(
        &self,
        id: &str,
        customer: &str,
        key: &str,
    ) -> Result<(), PaymentError> {
        if !stripe_id(id, "sub_") || !stripe_id(customer, "cus_") || !attempt_key(key) {
            return Err(PaymentError::Binding);
        }
        let response: serde_json::Value = self
            .send(
                self.client
                    .post(format!("{}/subscriptions/{id}", self.origin))
                    .header("Idempotency-Key", format!("cancel-v1:{key}"))
                    .form(&[("cancel_at_period_end", "true")]),
            )
            .await?;
        if response["object"] != "subscription"
            || response["id"] != id
            || response["livemode"] != false
            || response["customer"] != customer
            || response["cancel_at_period_end"] != true
        {
            return Err(PaymentError::InvalidResponse);
        }
        Ok(())
    }

    pub(crate) async fn subscription_snapshot(
        &self,
        id: &str,
        elements: bool,
    ) -> Result<serde_json::Value, PaymentError> {
        if !stripe_id(id, "cs_test_") {
            return Err(PaymentError::Binding);
        }
        self.verify_account().await?;
        self.send_version(
            self.client
                .get(format!("{}/checkout/sessions/{id}", self.origin))
                .query(&[("expand[]", "subscription.latest_invoice")]),
            if elements { ELEMENTS_VERSION } else { VERSION },
        )
        .await
    }

    pub(crate) async fn create_product(
        &self,
        fields: &[(&str, String)],
        key: &str,
    ) -> Result<serde_json::Value, PaymentError> {
        self.verify_account().await?;
        let product: serde_json::Value = self
            .send(
                self.client
                    .post(format!("{}/products", self.origin))
                    .header("Idempotency-Key", key)
                    .form(fields),
            )
            .await?;
        if product["object"] != "product"
            || product["livemode"] != false
            || !product["id"]
                .as_str()
                .is_some_and(|id| stripe_id(id, "prod_"))
        {
            return Err(PaymentError::InvalidResponse);
        }
        Ok(product)
    }

    pub async fn checkout(
        &self,
        offer: &Offer,
        intent: CheckoutIntent<'_>,
    ) -> Result<Session, PaymentError> {
        let customer = intent.stripe_customer;
        let attempt = intent.attempt_key;
        let prepared = offer.prepare(intent)?;
        if prepared.stripe_account != self.account {
            return Err(PaymentError::Binding);
        }
        if self.connected && offer.sale_mode == SaleMode::ManagedPayments {
            return Err(PaymentError::Configuration);
        }
        self.verify_account().await?;
        self.verify_price(offer).await?;
        let version = match offer.ui_mode {
            UiMode::HostedPage => VERSION,
            UiMode::Elements => ELEMENTS_VERSION,
        };
        let session: StripeSession = self
            .send_version(
                self.client
                    .post(format!("{}/checkout/sessions", self.origin))
                    .header("Idempotency-Key", prepared.idempotency_key)
                    .form(&prepared.fields),
                version,
            )
            .await?;
        if session.object != "checkout.session"
            || session.ui_mode.unwrap_or_default() != offer.ui_mode
            || session.mode.as_deref() != Some("subscription")
            || session.currency.as_deref() != Some(&offer.currency)
            || session.client_reference_id.as_deref() != Some(attempt)
            || session.managed_payments.as_ref().is_some_and(|m| m.enabled)
                != (offer.sale_mode == SaleMode::ManagedPayments)
        {
            return Err(PaymentError::InvalidResponse);
        }
        match offer.ui_mode {
            UiMode::HostedPage => session.finish(customer, "cs_test_", "checkout.stripe.com"),
            UiMode::Elements => {
                let client_secret = session.client_secret.ok_or(PaymentError::InvalidResponse)?;
                if session.livemode
                    || session.customer != customer
                    || !stripe_id(&session.id, "cs_test_")
                    || session.url.is_some()
                    || client_secret.is_empty()
                    || !client_secret.bytes().all(|b| b.is_ascii_graphic())
                {
                    return Err(PaymentError::InvalidResponse);
                }
                Ok(Session {
                    id: session.id,
                    access: SessionAccess::Elements {
                        ui_mode: UiMode::Elements,
                        client_secret,
                    },
                })
            }
        }
    }

    pub async fn portal(&self, intent: PortalIntent<'_>) -> Result<Session, PaymentError> {
        if intent.environment != Environment::Test
            || intent.stripe_account != self.account
            || !stripe_id(intent.stripe_customer, "cus_")
            || !attempt_key(intent.attempt_key)
            || !return_url(intent.return_url)
            || intent
                .configuration
                .is_some_and(|id| !stripe_id(id, "bpc_"))
        {
            return Err(PaymentError::Binding);
        }
        self.verify_account().await?;
        let mut fields = vec![
            ("customer", intent.stripe_customer),
            ("return_url", intent.return_url.as_str()),
        ];
        if let Some(configuration) = intent.configuration {
            fields.push(("configuration", configuration));
        }
        let session: StripeSession = self
            .send(
                self.client
                    .post(format!("{}/billing_portal/sessions", self.origin))
                    .header(
                        "Idempotency-Key",
                        format!("portal-v1:{}", intent.attempt_key),
                    )
                    .form(&fields),
            )
            .await?;
        if session.object != "billing_portal.session"
            || intent
                .configuration
                .is_some_and(|id| session.configuration.as_deref() != Some(id))
        {
            return Err(PaymentError::InvalidResponse);
        }
        session.finish(intent.stripe_customer, "bps_", "billing.stripe.com")
    }
}

impl StripeSession {
    fn finish(self, customer: &str, prefix: &str, host: &str) -> Result<Session, PaymentError> {
        let url = self.url.ok_or(PaymentError::InvalidResponse)?;
        // Hosted Checkout URLs can contain a Stripe-generated fragment.
        if self.livemode
            || self.customer != customer
            || !stripe_id(&self.id, prefix)
            || url.scheme() != "https"
            || url.host_str() != Some(host)
            || url.port().is_some()
            || !url.username().is_empty()
            || url.password().is_some()
        {
            return Err(PaymentError::InvalidResponse);
        }
        Ok(Session {
            id: self.id,
            access: SessionAccess::Hosted { url },
        })
    }
}

#[cfg(test)]
mod tests;

#[cfg(test)]
impl Payments {
    pub(crate) fn fixture_origin(&mut self, origin: String) {
        self.origin = origin;
    }
}
