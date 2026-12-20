//! Re-read Stripe instead of treating a notification or browser redirect as a grant.
use super::*;

#[derive(schemars::JsonSchema, Deserialize, serde::Serialize)]
#[serde(deny_unknown_fields)]
pub(super) struct QuerySession {
    pub(super) billing_account: String,
    pub(super) attempt_key: String,
    pub(super) session_id: String,
}

pub(super) async fn lookup(
    State(service): State<Shared>,
    Json(input): Json<QuerySession>,
) -> Result<Json<Value>, Status> {
    let b = service.active.read().await;
    let _guard = b.lifecycle.read().await;
    Ok(Json(snapshot(&b, &input).await?))
}

async fn snapshot(b: &Backend, input: &QuerySession) -> Result<Value, Status> {
    Ok(details(b, input).await?.0)
}

pub(super) async fn details(
    b: &Backend,
    input: &QuerySession,
) -> Result<(Value, Value, Value), Status> {
    if !stripe_id(&input.session_id, "cs_test_")
        || !crate::checkout::attempt_key(&input.attempt_key)
    {
        return Err(BAD);
    }
    if !b.connected().await? {
        return Err(Status::CONFLICT);
    }
    // Use the immutable intent, even after an offer has been retired.
    let mut intent:Value=b.inbox.0.get().await.map_err(|_|DOWN)?
        .query_opt("SELECT request FROM stripe_inbox.attempts WHERE account=$1 AND operation='checkout' AND attempt_key=$2 AND session_id=$3 AND request->>'billing_account'=$4",
        &[&b.account,&input.attempt_key,&input.session_id,&input.billing_account]).await.map_err(|_|DOWN)?.ok_or(Status::NOT_FOUND)?.get(0);
    let mut form: BTreeMap<String, String> =
        serde_json::from_value::<Vec<(String, String)>>(intent["form"].clone())
            .map_err(|_| DOWN)?
            .into_iter()
            .collect();
    let elements = form.get("ui_mode").is_some_and(|v| v == "elements");
    let snapshot = b
        .payments
        .subscription_snapshot(&input.session_id, elements)
        .await
        .map_err(|e| match e {
            PaymentError::Unavailable => DOWN,
            _ => Status::BAD_GATEWAY,
        })?;
    let migrated = schedule::apply_binding(b, input, &snapshot, &mut intent, &mut form).await?;
    let mut verified = evaluate(input, &b.account, &intent, &form, &snapshot)?;
    if migrated && !schedule::paid_for_current_period(&snapshot["subscription"]) {
        verified["paid"] = json!(false);
        verified["active"] = json!(false);
    }
    Ok((verified, snapshot, intent))
}

fn evaluate(
    q: &QuerySession,
    account: &str,
    intent: &Value,
    form: &BTreeMap<String, String>,
    s: &Value,
) -> Result<Value, Status> {
    let invalid = Status::BAD_GATEWAY;
    let customer = form.get("customer").ok_or(DOWN)?;
    let price = form.get("line_items[0][price]").ok_or(DOWN)?;
    let managed = form
        .get("managed_payments[enabled]")
        .is_some_and(|v| v == "true");
    let status = s["status"].as_str().ok_or(invalid)?;
    let payment = s["payment_status"].as_str().ok_or(invalid)?;
    let country = s
        .pointer("/customer_details/address/country")
        .and_then(Value::as_str)
        .unwrap_or_default();
    if s["id"] != q.session_id
        || s["object"] != "checkout.session"
        || s["livemode"] != false
        || s["customer"] != customer.as_str()
        || s["client_reference_id"] != q.attempt_key
        || s["mode"] != "subscription"
        || s["currency"] != intent["currency"]
        || (s["managed_payments"]["enabled"] == true) != managed
        || !matches!(status, "open" | "complete" | "expired")
        || !matches!(payment, "paid" | "unpaid" | "no_payment_required")
    {
        return Err(invalid);
    }
    let paid = status == "complete" && payment == "paid";
    let sub = &s["subscription"];
    let mut subscription_id = "";
    let mut subscription_status = "";
    let mut settled = false;
    if !sub.is_null() {
        subscription_id = sub["id"]
            .as_str()
            .filter(|v| stripe_id(v, "sub_"))
            .ok_or(invalid)?;
        subscription_status = sub["status"].as_str().ok_or(invalid)?;
        let items = &sub["items"];
        let item = &items["data"][0];
        let current = &item["price"];
        if sub["object"] != "subscription"
            || sub["customer"] != customer.as_str()
            || sub["livemode"] != false
            || items["has_more"] != false
            || items["data"].as_array().map(Vec::len) != Some(1)
            || item["quantity"] != 1
            || current["id"] != price.as_str()
            || current["product"] != intent["product"]
            || current["unit_amount"] != intent["amount"]
            || current["currency"] != intent["currency"]
            || current["livemode"] != false
        {
            return Err(invalid);
        }
        let invoice = &sub["latest_invoice"];
        if !invoice.is_null() {
            if invoice["object"] != "invoice"
                || invoice["customer"] != customer.as_str()
                || invoice["currency"] != intent["currency"]
                || invoice["livemode"] != false
            {
                return Err(invalid);
            }
            settled = invoice["status"] == "paid" && invoice["amount_remaining"] == 0;
        }
    }
    let active = paid
        && settled
        && subscription_status == "active"
        && !country.is_empty()
        && intent["country"] == country;
    Ok(json!({
        "session_id":q.session_id,"billing_account":q.billing_account,"attempt_key":q.attempt_key,
        "offer":intent["offer"],"revision":intent["revision"],"account":account,"customer":customer,
        "subscription_id":subscription_id,"subscription_status":subscription_status,
        "cancel_at_period_end":sub["cancel_at_period_end"]==true,
        "status":status,"payment_status":payment,"paid":paid,"active":active,
        "unit_amount":intent["amount"],"currency":intent["currency"],"invoice_country":country
    }))
}

#[derive(schemars::JsonSchema, Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct Cancellation {
    operation_id: String,
    #[serde(flatten)]
    payment: QuerySession,
}

pub(super) async fn cancel(
    State(service): State<Shared>,
    Json(input): Json<Cancellation>,
) -> Result<Json<Value>, Status> {
    let b = service.active.read().await;
    let _guard = b.lifecycle.write().await;
    let key = &input.operation_id;
    let q = &input.payment;
    if !crate::checkout::attempt_key(key)
        || !crate::checkout::attempt_key(&q.attempt_key)
        || !stripe_id(&q.session_id, "cs_test_")
        || q.billing_account.is_empty()
        || q.billing_account.len() > 128
    {
        return Err(BAD);
    }
    let body = json!({"billing_account":q.billing_account,"attempt_key":q.attempt_key,
                    "session_id":q.session_id,"cancel_at_period_end":true});
    let receipt = |id: &str| {
        Json(json!({"subscription_id":id,"session_id":q.session_id,
         "billing_account":q.billing_account,"cancel_at_period_end":true}))
    };
    let args: &[&(dyn tokio_postgres::types::ToSql + Sync)] = &[&b.account, key, &body];
    let row = b
        .inbox
        .0
        .get()
        .await
        .map_err(|_| DOWN)?
        .query_opt(
            "SELECT request=$3,session_id FROM stripe_inbox.attempts
         WHERE account=$1 AND operation='cancel' AND attempt_key=$2",
            args,
        )
        .await
        .map_err(|_| DOWN)?;
    if let Some(row) = row {
        if !row.get::<_, bool>(0) {
            return Err(Status::CONFLICT);
        }
        if let Some(id) = row.get::<_, Option<String>>(1) {
            return Ok(receipt(&id));
        }
    }
    // Never accept a provider subscription identifier from the caller.
    let verified = snapshot(&b, q).await?;
    if verified["status"] != "complete"
        || !matches!(
            verified["subscription_status"].as_str(),
            Some("active" | "trialing" | "past_due" | "unpaid")
        )
    {
        return Err(Status::CONFLICT);
    }
    let id = verified["subscription_id"].as_str().ok_or(DOWN)?;
    let customer = verified["customer"].as_str().ok_or(DOWN)?;
    b.reserve("cancel", key, body).await?;
    if verified["cancel_at_period_end"] != true {
        b.payments
            .cancel_at_period_end(id, customer, key)
            .await
            .map_err(|e| match e {
                PaymentError::Unavailable => DOWN,
                PaymentError::Rejected => Status::UNPROCESSABLE_ENTITY,
                _ => Status::BAD_GATEWAY,
            })?;
    }
    let changed = b
        .inbox
        .0
        .get()
        .await
        .map_err(|_| DOWN)?
        .execute(
            "UPDATE stripe_inbox.attempts SET session_id=$3 WHERE account=$1
        AND operation='cancel' AND attempt_key=$2 AND (session_id IS NULL OR session_id=$3)",
            &[&b.account, key, &id],
        )
        .await
        .map_err(|_| DOWN)?;
    if changed != 1 {
        return Err(Status::CONFLICT);
    }
    tracing::info!(operation = key, "Stripe cancellation scheduled");
    Ok(receipt(id))
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn only_a_current_fully_settled_matching_subscription_is_active() {
        let q = QuerySession {
            billing_account: "10".into(),
            attempt_key: "attempt_123456789".into(),
            session_id: "cs_test_session".into(),
        };
        let intent = json!({"billing_account":"10","offer":"hosting","revision":1,"product":"prod_fixture","currency":"eur","country":"DE","amount":900});
        let form = BTreeMap::from([
            ("customer".into(), "cus_fixture".into()),
            ("line_items[0][price]".into(), "price_fixture".into()),
        ]);
        let base = json!({
          "mode":"subscription","livemode":false,"id":"cs_test_session","customer":"cus_fixture",
          "client_reference_id":q.attempt_key,"object":"checkout.session","currency":"eur",
          "status":"complete","payment_status":"paid","customer_details":{"address":{"country":"DE"}},
          "subscription":{"id":"sub_demo","object":"subscription","customer":"cus_fixture","livemode":false,"status":"active",
            "latest_invoice":{"object":"invoice","customer":"cus_fixture","currency":"eur","livemode":false,"status":"paid","amount_remaining":0},
            "items":{"has_more":false,"data":[{"quantity":1,"price":{"unit_amount":900,"id":"price_fixture","product":"prod_fixture","livemode":false,"currency":"eur"}}]}}
        });
        let result = |s: &Value| evaluate(&q, "acct_example", &intent, &form, s);
        assert_eq!(result(&base).unwrap()["active"], true);
        for (path, value) in [
            ("/subscription/status", json!("canceled")),
            ("/subscription/status", json!("past_due")),
            ("/subscription/latest_invoice/status", json!("open")),
            ("/subscription/latest_invoice/amount_remaining", json!(100)),
            ("/subscription/latest_invoice", Value::Null),
            ("/customer_details/address/country", json!("AT")),
            ("/payment_status", json!("unpaid")),
        ] {
            let mut s = base.clone();
            *s.pointer_mut(path).unwrap() = value;
            assert_eq!(result(&s).unwrap()["active"], false);
        }
        let mut open = base.clone();
        open["subscription"] = Value::Null;
        open["status"] = json!("open");
        open["payment_status"] = json!("unpaid");
        assert_eq!(result(&open).unwrap()["active"], false);
        for (path, value) in [
            ("/livemode", json!(true)),
            ("/subscription/customer", json!("cus_another")),
            ("/subscription/items/data/0/price/unit_amount", json!(500)),
            ("/subscription/items/has_more", json!(true)),
            (
                "/subscription/latest_invoice/customer",
                json!("cus_another"),
            ),
            ("/client_reference_id", json!("different")),
        ] {
            let mut s = base.clone();
            *s.pointer_mut(path).unwrap() = value;
            assert_eq!(result(&s), Err(Status::BAD_GATEWAY));
        }
    }
}
