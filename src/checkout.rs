use serde::{Deserialize, Serialize};
use url::Url;

use crate::{Environment, stripe_id, valid_account_id};

#[derive(schemars::JsonSchema, Clone, Copy, Debug, Deserialize, Serialize, Eq, PartialEq)]
#[serde(rename_all = "snake_case")]
pub enum SaleMode {
    Direct,
    ManagedPayments,
}

#[derive(schemars::JsonSchema, Clone, Copy, Debug, Deserialize, Serialize, Eq, PartialEq)]
#[serde(rename_all = "snake_case")]
pub enum BuyerKind {
    Consumer,
    Business,
}

#[derive(
    schemars::JsonSchema, Clone, Copy, Debug, Default, Deserialize, Serialize, Eq, PartialEq,
)]
pub enum UiMode {
    #[default]
    #[serde(rename = "hosted", alias = "hosted_page")]
    HostedPage,
    #[serde(rename = "elements", alias = "custom")]
    Elements,
}

/// Resolve this mapping from an approved Core offer revision. No field comes
/// from the public Checkout request.
#[derive(schemars::JsonSchema, Clone, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct Offer {
    pub id: String,
    pub revision: u32,
    pub environment: Environment,
    pub stripe_account: String,
    pub stripe_price: String,
    pub stripe_product: String,
    /// Monthly unit price in the smallest currency unit, including tax.
    pub unit_amount: u64,
    pub tax_code: String,
    /// Expected currency to verify against Stripe before sending a request.
    pub currency: String,
    pub sale_mode: SaleMode,
    #[serde(default)]
    pub ui_mode: UiMode,
    pub buyer_kinds: Vec<BuyerKind>,
    pub invoice_countries: Vec<String>,
    pub success_url: Url,
    pub cancel_url: Url,
}

/// A binding owned by Core after Billing IAM and tenant validation.
pub struct CheckoutIntent<'a> {
    pub offer: &'a str,
    pub revision: u32,
    pub environment: Environment,
    pub stripe_account: &'a str,
    pub stripe_customer: &'a str,
    pub requested_mode: SaleMode,
    pub buyer_kind: BuyerKind,
    pub invoice_country: &'a str,
    /// Stable, non-personal key for this specific Checkout attempt, persisted by Core.
    pub attempt_key: &'a str,
}

/// Persist the exact form and idempotency key before its first submission.
pub struct PreparedCheckout {
    pub environment: Environment,
    pub stripe_account: String,
    pub idempotency_key: String,
    pub fields: Vec<(&'static str, String)>,
}

#[derive(Debug, Eq, PartialEq, thiserror::Error)]
pub enum CheckoutError {
    #[error("invalid Stripe offer configuration")]
    Configuration,
    #[error("checkout intent does not match the approved Stripe offer and customer binding")]
    Binding,
    #[error("offer is unavailable for this buyer or expected invoice country")]
    MarketUnavailable,
    #[error("live Checkout requires a qualified pre-payment invoice-country control")]
    LiveUnavailable,
}

impl Offer {
    pub fn prepare(&self, intent: CheckoutIntent<'_>) -> Result<PreparedCheckout, CheckoutError> {
        if self.id.is_empty()
            || (self.ui_mode == UiMode::Elements && self.sale_mode == SaleMode::ManagedPayments)
            || self.revision == 0
            || !valid_account_id(&self.stripe_account)
            || !stripe_id(&self.stripe_price, "price_")
            || !stripe_id(&self.stripe_product, "prod_")
            || self.unit_amount == 0
            || !stripe_id(&self.tax_code, "txcd_")
            || self.currency.len() != 3
            || !self.currency.bytes().all(|byte| byte.is_ascii_lowercase())
            || self.buyer_kinds.is_empty()
            || self.invoice_countries.is_empty()
            || self.invoice_countries.iter().any(|value| !country(value))
            || !return_url(&self.success_url)
            || !return_url(&self.cancel_url)
        {
            return Err(CheckoutError::Configuration);
        }
        if self.id != intent.offer
            || self.revision != intent.revision
            || self.environment != intent.environment
            || self.stripe_account != intent.stripe_account
            || self.sale_mode != intent.requested_mode
            || !stripe_id(intent.stripe_customer, "cus_")
            || !attempt_key(intent.attempt_key)
        {
            return Err(CheckoutError::Binding);
        }
        if !self.buyer_kinds.contains(&intent.buyer_kind)
            || !self
                .invoice_countries
                .iter()
                .any(|value| value == intent.invoice_country)
        {
            return Err(CheckoutError::MarketUnavailable);
        }
        // Stripe-hosted billing address collection alone does not enforce this
        // offer's allowlist before charging the customer.
        if self.environment == Environment::Live {
            return Err(CheckoutError::LiveUnavailable);
        }
        let mut fields = vec![
            ("mode", "subscription".into()),
            ("currency", self.currency.clone()),
            ("line_items[0][price]", self.stripe_price.clone()),
            ("line_items[0][quantity]", "1".into()),
            ("customer", intent.stripe_customer.into()),
            ("client_reference_id", intent.attempt_key.into()),
            ("billing_address_collection", "required".into()),
        ];
        match self.ui_mode {
            // Preserve the exact form for previously persisted hosted attempts.
            UiMode::HostedPage => fields.extend([
                ("success_url", self.success_url.to_string()),
                ("cancel_url", self.cancel_url.to_string()),
                (
                    "managed_payments[enabled]",
                    (self.sale_mode == SaleMode::ManagedPayments).to_string(),
                ),
            ]),
            UiMode::Elements => fields.extend([
                ("ui_mode", "elements".into()),
                ("return_url", self.success_url.to_string()),
            ]),
        }
        Ok(PreparedCheckout {
            environment: self.environment,
            stripe_account: self.stripe_account.clone(),
            idempotency_key: format!("checkout-v1:{}", intent.attempt_key),
            fields,
        })
    }
}

fn country(value: &str) -> bool {
    value.len() == 2 && value.bytes().all(|byte| byte.is_ascii_uppercase())
}

pub(crate) fn attempt_key(value: &str) -> bool {
    (16..=128).contains(&value.len())
        && value
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'_'))
}

pub(crate) fn return_url(value: &Url) -> bool {
    value.scheme() == "https"
        && value.host().is_some()
        && value.username().is_empty()
        && value.password().is_none()
        && value.fragment().is_none()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn checkout_is_explicitly_mode_bound_and_never_opens_live() {
        let mut offer = Offer {
            id: "starter".into(),
            revision: 1,
            environment: Environment::Test,
            stripe_account: "acct_fixture".into(),
            stripe_price: "price_monthly".into(),
            stripe_product: "prod_fixture".into(),
            unit_amount: 900,
            tax_code: "txcd_10701100".into(),
            currency: "eur".into(),
            sale_mode: SaleMode::ManagedPayments,
            ui_mode: UiMode::HostedPage,
            buyer_kinds: vec![BuyerKind::Consumer],
            invoice_countries: vec!["DE".into()],
            success_url: Url::parse("https://console.example.test/billing/done").unwrap(),
            cancel_url: Url::parse("https://console.example.test/billing").unwrap(),
        };
        let intent = |requested_mode, environment, invoice_country| CheckoutIntent {
            offer: "starter",
            revision: 1,
            environment,
            stripe_account: "acct_fixture",
            stripe_customer: "cus_fixture",
            requested_mode,
            buyer_kind: BuyerKind::Consumer,
            invoice_country,
            attempt_key: "test_attempt_0123456789",
        };
        let prepared = offer
            .prepare(intent(SaleMode::ManagedPayments, Environment::Test, "DE"))
            .unwrap();
        assert_eq!(
            prepared.idempotency_key,
            "checkout-v1:test_attempt_0123456789"
        );
        assert!(
            prepared
                .fields
                .contains(&("managed_payments[enabled]", "true".into()))
        );
        assert_eq!(
            offer
                .prepare(intent(SaleMode::Direct, Environment::Test, "DE"))
                .err(),
            Some(CheckoutError::Binding)
        );
        assert_eq!(
            offer
                .prepare(intent(SaleMode::ManagedPayments, Environment::Test, "US"))
                .err(),
            Some(CheckoutError::MarketUnavailable)
        );
        offer.environment = Environment::Live;
        assert_eq!(
            offer
                .prepare(intent(SaleMode::ManagedPayments, Environment::Live, "DE"))
                .err(),
            Some(CheckoutError::LiveUnavailable)
        );
        offer.environment = Environment::Test;
        offer.sale_mode = SaleMode::Direct;
        assert!(
            offer
                .prepare(intent(SaleMode::Direct, Environment::Test, "DE"))
                .unwrap()
                .fields
                .contains(&("managed_payments[enabled]", "false".into()))
        );
    }
}
