use super::*;
use crate::checkout::{SaleMode, UiMode};

#[derive(schemars::JsonSchema, Clone, Deserialize, serde::Serialize)]
#[serde(deny_unknown_fields)]
pub(super) struct Catalog {
    success_url: Url,
    cancel_url: Url,
    invoice_countries: Vec<String>,
    buyer_kinds: Vec<BuyerKind>,
}
impl Catalog {
    pub(super) fn valid(&self) -> bool {
        safe_url(&self.success_url)
            && safe_url(&self.cancel_url)
            && !self.buyer_kinds.is_empty()
            && !self.invoice_countries.is_empty()
            && self
                .invoice_countries
                .iter()
                .all(|c| c.len() == 2 && c.bytes().all(|b| b.is_ascii_uppercase()))
    }
}
#[derive(schemars::JsonSchema, Deserialize, serde::Serialize)]
#[serde(deny_unknown_fields)]
pub(super) struct Create {
    name: String,
    unit_amount: u64,
    tax_code: String,
    sale_mode: SaleMode,
    checkout_ui: UiMode,
    attempt_key: String,
}
impl Create {
    fn validate(&self, connect: bool) -> Result<(), Status> {
        if self.name.is_empty()
            || self.name.trim() != self.name
            || self.name.chars().count() > 100
            || self.name.chars().any(char::is_control)
            || !(50..=99_999_999).contains(&self.unit_amount)
            || !self
                .tax_code
                .strip_prefix("txcd_")
                .is_some_and(|s| s.len() == 8 && s.bytes().all(|b| b.is_ascii_digit()))
            || !crate::checkout::attempt_key(&self.attempt_key)
        {
            return Err(BAD);
        }
        if self.sale_mode == SaleMode::ManagedPayments
            && (connect || self.checkout_ui == UiMode::Elements)
        {
            return Err(Status::UNPROCESSABLE_ENTITY);
        }
        Ok(())
    }
}
#[derive(Deserialize, serde::Serialize)]
struct Product {
    id: String,
    name: String,
    unit_amount: u64,
    currency: String,
    tax_code: String,
    sale_mode: SaleMode,
    checkout_ui: UiMode,
    stripe_price: String,
    revision: u32,
}
pub(super) async fn lookup(b: &Backend, id: &str, revision: u32) -> Result<Offer, Status> {
    let config = b.config.catalog.as_ref().ok_or(BAD)?;
    if revision != 1 || !stripe_id(id, "prod_") {
        return Err(BAD);
    }
    let db = b.inbox.0.get().await.map_err(|_| DOWN)?;
    let row = db
        .query_opt(
            "SELECT details FROM stripe_inbox.products WHERE account=$1 AND product_id=$2",
            &[&b.account, &id],
        )
        .await
        .map_err(|_| DOWN)?
        .ok_or(BAD)?;
    let p: Product = serde_json::from_value(row.get(0)).map_err(|_| DOWN)?;
    if p.id != id || p.revision != revision {
        return Err(DOWN);
    }
    Ok(Offer {
        id: p.id.clone(),
        revision,
        environment: Environment::Test,
        stripe_account: b.account.clone(),
        stripe_price: p.stripe_price,
        stripe_product: p.id,
        unit_amount: p.unit_amount,
        tax_code: p.tax_code,
        currency: p.currency,
        sale_mode: p.sale_mode,
        ui_mode: p.checkout_ui,
        buyer_kinds: config.buyer_kinds.clone(),
        invoice_countries: config.invoice_countries.clone(),
        success_url: config.success_url.clone(),
        cancel_url: config.cancel_url.clone(),
    })
}
pub(super) async fn list(State(b): State<Shared>) -> Result<Json<Value>, Status> {
    let b = b.active.read().await;
    b.config.catalog.as_ref().ok_or(Status::NOT_FOUND)?;
    let db = b.inbox.0.get().await.map_err(|_| DOWN)?;
    let rows=db.query("SELECT details FROM stripe_inbox.products WHERE account=$1 ORDER BY created_at DESC,product_id",&[&b.account]).await.map_err(|_|DOWN)?;
    let products: Vec<Value> = rows.iter().map(|r| r.get(0)).collect();
    Ok(Json(json!({"products":products})))
}
pub(super) async fn create(
    State(b): State<Shared>,
    Json(p): Json<Create>,
) -> Result<Json<Value>, Status> {
    let b = b.active.read().await;
    let _guard = b.lifecycle.read().await;
    b.config.catalog.as_ref().ok_or(Status::NOT_FOUND)?;
    p.validate(b.config.connect.is_some())?;
    if !b.connected().await? {
        return Err(Status::CONFLICT);
    }
    let key = format!("product-v1:{}", p.attempt_key);
    let fields = vec![
        ("name", p.name.clone()),
        ("tax_code", p.tax_code.clone()),
        ("default_price_data[currency]", "eur".into()),
        ("default_price_data[unit_amount]", p.unit_amount.to_string()),
        ("default_price_data[recurring][interval]", "month".into()),
        ("default_price_data[tax_behavior]", "inclusive".into()),
        ("expand[]", "default_price".into()),
    ];
    b.reserve(
        "product",
        &p.attempt_key,
        json!({"fields":fields,"input":p,"idempotency_key":key}),
    )
    .await?;
    let args: &[&(dyn tokio_postgres::types::ToSql + Sync)] = &[&b.account, &p.attempt_key];
    let find = "SELECT details FROM stripe_inbox.products WHERE account=$1 AND attempt_key=$2";
    if let Some(row) = b
        .inbox
        .0
        .get()
        .await
        .map_err(|_| DOWN)?
        .query_opt(find, args)
        .await
        .map_err(|_| DOWN)?
    {
        return Ok(Json(row.get(0)));
    }
    let product = b
        .payments
        .create_product(&fields, &key)
        .await
        .map_err(|err| match err {
            PaymentError::Unavailable => DOWN,
            PaymentError::InvalidResponse => Status::BAD_GATEWAY,
            _ => Status::UNPROCESSABLE_ENTITY,
        })?;
    let price = &product["default_price"];
    let id = product["id"]
        .as_str()
        .filter(|v| stripe_id(v, "prod_"))
        .ok_or(Status::BAD_GATEWAY)?;
    let price_id = price["id"]
        .as_str()
        .filter(|v| stripe_id(v, "price_"))
        .ok_or(Status::BAD_GATEWAY)?;
    if product["livemode"] != false
        || product["active"] != true
        || product["name"] != p.name
        || product["tax_code"] != p.tax_code
        || price["livemode"] != false
        || price["active"] != true
        || price["product"] != id
        || price["unit_amount"] != p.unit_amount
        || price["currency"] != "eur"
        || price["tax_behavior"] != "inclusive"
        || price["recurring"]["interval"] != "month"
        || price["recurring"]["interval_count"] != 1
        || price["recurring"]["usage_type"] != "licensed"
    {
        return Err(Status::BAD_GATEWAY);
    }
    let details = json!(Product {
        id: id.into(),
        name: p.name,
        unit_amount: p.unit_amount,
        currency: "eur".into(),
        tax_code: p.tax_code,
        sale_mode: p.sale_mode,
        checkout_ui: p.checkout_ui,
        stripe_price: price_id.into(),
        revision: 1
    });
    let db = b.inbox.0.get().await.map_err(|_| DOWN)?;
    db.execute(
        "INSERT INTO stripe_inbox.products(account,product_id,attempt_key,details)
 VALUES ($1,$2,$3,$4) ON CONFLICT DO NOTHING",
        &[&b.account, &id, &p.attempt_key, &details],
    )
    .await
    .map_err(|_| DOWN)?;
    let saved: Value = db.query_one(find, args).await.map_err(|_| DOWN)?.get(0);
    if saved != details {
        return Err(Status::CONFLICT);
    }
    tracing::info!(
        product = id,
        attempt = p.attempt_key,
        "Stripe product recorded"
    );
    Ok(Json(details))
}
