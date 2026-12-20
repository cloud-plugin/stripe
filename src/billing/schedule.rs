//! Single-item monthly migrations only. All other schedules require operator review.
use super::*;
use crate::checkout::SaleMode;
use reconcile::QuerySession;
const UNSUPPORTED: Status = Status::UNPROCESSABLE_ENTITY;
const CONFLICT: Status = Status::CONFLICT;
const UPSTREAM: Status = Status::BAD_GATEWAY;

#[derive(schemars::JsonSchema, Deserialize, serde::Serialize)]
#[serde(deny_unknown_fields)]
pub(super) struct Change {
    operation_id: String,
    #[serde(flatten)]
    payment: QuerySession,
    offer: String,
    revision: u32,
    expected_currency: String,
    expected_unit_amount: u64,
}

fn payment_error(err: PaymentError) -> Status {
    match err {
        PaymentError::Unavailable => DOWN,
        PaymentError::Rejected => UNSUPPORTED,
        PaymentError::Binding => CONFLICT,
        _ => UPSTREAM,
    }
}

fn one(value: &Value) -> Result<&Value, Status> {
    match value.as_array().map(Vec::as_slice) {
        Some([single]) => Ok(single),
        _ => Err(UNSUPPORTED),
    }
}

fn empty_fields(value: &Value, keys: &[&str]) -> bool {
    keys.iter().all(|k| {
        let v = &value[*k];
        v.is_null()
            || v.as_array().is_some_and(Vec::is_empty)
            || v.as_object().is_some_and(serde_json::Map::is_empty)
    })
}

fn qualify(sub: &Value) -> Result<(i64, i64), Status> {
    let item = one(&sub["items"]["data"])?;
    let recurring = &item["price"]["recurring"];
    if sub["collection_method"] != "charge_automatically"
        || sub["cancel_at_period_end"] != false
        || !empty_fields(
            sub,
            &[
                "cancel_at",
                "pause_collection",
                "pending_update",
                "discounts",
                "default_tax_rates",
                "transfer_data",
                "application_fee_percent",
                "billing_thresholds",
            ],
        )
        || !empty_fields(item, &["tax_rates", "discounts", "billing_thresholds"])
        || sub["automatic_tax"]["enabled"] == true
        || recurring["interval"] != "month"
        || recurring["interval_count"] != 1
        || recurring["usage_type"] != "licensed"
        || item["price"]["tax_behavior"] != "inclusive"
        || item["quantity"] != 1
    {
        return Err(UNSUPPORTED);
    }
    let start = item["current_period_start"].as_i64().ok_or(UNSUPPORTED)?;
    let end = item["current_period_end"].as_i64().ok_or(UNSUPPORTED)?;
    if start <= 0 || end <= start {
        return Err(UNSUPPORTED);
    }
    Ok((start, end))
}

fn checked_schedule(s: &Value, request: &Value, id: &str) -> Result<bool, Status> {
    if s["object"] != "subscription_schedule"
        || s["id"] != id
        || s["customer"] != request["customer"]
        || s["subscription"] != request["subscription"]
        || s["livemode"] != false
        || s["status"] != "active"
        || s["end_behavior"] != "release"
        || s["current_phase"]["start_date"] != request["start"]
        || s["current_phase"]["end_date"] != request["boundary"]
    {
        return Err(CONFLICT);
    }
    let phases = s["phases"].as_array().ok_or(UPSTREAM)?;
    let current = phases.first().ok_or(UPSTREAM)?;
    let item = one(&current["items"])?;
    if current["start_date"] != request["start"]
        || current["end_date"] != request["boundary"]
        || item["price"] != request["old_price"]
        || item["quantity"] != 1
        || !empty_fields(
            current,
            &[
                "discounts",
                "default_tax_rates",
                "trial_end",
                "transfer_data",
                "application_fee_percent",
                "add_invoice_items",
                "metadata",
                "billing_thresholds",
                "on_behalf_of",
                "description",
                "default_payment_method",
            ],
        )
        || !empty_fields(
            item,
            &["tax_rates", "discounts", "metadata", "billing_thresholds"],
        )
        || current["automatic_tax"]["enabled"] == true
    {
        return Err(UNSUPPORTED);
    }
    match phases.as_slice() {
        [_] => Ok(false),
        [_, next] => {
            let next_item = one(&next["items"])?;
            if next["start_date"] != request["boundary"]
                || next_item["quantity"] != 1
                || next_item["price"] != request["target"]["price"]
                || next["proration_behavior"] != "none"
                || next["metadata"]["spitzli_change"] != request["command"]["operation_id"]
            {
                return Err(CONFLICT);
            }
            Ok(true)
        }
        _ => Err(CONFLICT),
    }
}

async fn get_change(b: &Backend, key: &str) -> Result<Option<(Value, Option<String>)>, Status> {
    let row=b.inbox.0.get().await.map_err(|_|DOWN)?.query_opt(
        "SELECT request,session_id FROM stripe_inbox.attempts WHERE account=$1 AND operation='change_plan' AND attempt_key=$2",
        &[&b.account,&key]).await.map_err(|_|DOWN)?;
    Ok(row.map(|r| (r.get(0), r.get(1))))
}

pub(super) async fn change(
    State(service): State<Shared>,
    Json(input): Json<Change>,
) -> Result<Json<Value>, Status> {
    let b = service.active.read().await;
    // Serialize with cancellations and other schedule changes for this installation.
    let _guard = b.lifecycle.write().await;
    let key = &input.operation_id;
    if !crate::checkout::attempt_key(key) {
        return Err(BAD);
    }
    let command = json!(input);
    let receipt = |id: &str| {
        Json(json!({"billing_account":input.payment.billing_account,
        "session_id":input.payment.session_id,"subscription_id":id,"offer":input.offer,"revision":input.revision,"scheduled":true}))
    };
    let existing = get_change(&b, key).await?;
    if let Some((saved, confirmed)) = &existing {
        if saved["command"] != command {
            return Err(CONFLICT);
        }
        if confirmed.is_some() {
            return Ok(receipt(saved["subscription"].as_str().ok_or(DOWN)?));
        }
    }
    if !b.settings().await?.checkout_enabled {
        return Err(Status::FORBIDDEN);
    }
    let (verified, session, intent) = reconcile::details(&b, &input.payment).await?;
    if verified["active"] != true
        || session["managed_payments"]["enabled"] == true
        || verified["currency"] != input.expected_currency
    {
        return Err(UNSUPPORTED);
    }
    let sub = &session["subscription"];
    let subscription = verified["subscription_id"].as_str().ok_or(UPSTREAM)?;
    let (start, end) = qualify(sub)?;
    let old_price = &sub["items"]["data"][0]["price"]["id"];
    if existing.is_none() && !sub["schedule"].is_null() {
        return Err(CONFLICT);
    }
    let dynamic;
    let offer = if let Some(o) = b
        .config
        .offers
        .iter()
        .find(|o| o.id == input.offer && o.revision == input.revision)
    {
        o
    } else {
        dynamic = catalog::lookup(&b, &input.offer, input.revision).await?;
        &dynamic
    };
    if offer.sale_mode != SaleMode::Direct
        || offer.stripe_price == *old_price
        || offer.currency != input.expected_currency
        || offer.unit_amount != input.expected_unit_amount
    {
        return Err(UNSUPPORTED);
    }
    let customer = verified["customer"].as_str().ok_or(UPSTREAM)?;
    if b.config
        .customers
        .get(&input.payment.billing_account)
        .map(String::as_str)
        != Some(customer)
    {
        return Err(CONFLICT);
    }
    offer
        .prepare(CheckoutIntent {
            offer: &input.offer,
            revision: input.revision,
            environment: Environment::Test,
            stripe_account: &b.account,
            stripe_customer: customer,
            requested_mode: SaleMode::Direct,
            buyer_kind: if intent["business"] == true {
                BuyerKind::Business
            } else {
                BuyerKind::Consumer
            },
            invoice_country: intent["country"].as_str().ok_or(DOWN)?,
            attempt_key: key,
        })
        .map_err(|_| UNSUPPORTED)?;
    b.payments
        .verify_price(offer)
        .await
        .map_err(payment_error)?;
    let change = json!({"command":command,"start":start,"boundary":end,"old_price":old_price,"subscription":subscription,
        "customer":customer,"target":{"offer":offer.id,"revision":offer.revision,"price":offer.stripe_price,
        "amount":offer.unit_amount,"currency":offer.currency,"product":offer.stripe_product,"tax_code":offer.tax_code}});
    let busy:bool=b.inbox.0.get().await.map_err(|_|DOWN)?.query_one(
        "SELECT EXISTS(SELECT 1 FROM stripe_inbox.attempts WHERE account=$1 AND operation='change_plan'
         AND request->>'subscription'=$2 AND attempt_key<>$3
         AND (session_id IS NULL OR (request->>'boundary')::bigint >= $4))",
        &[&b.account,&subscription,&key,&end]).await.map_err(|_|DOWN)?.get(0);
    if busy {
        return Err(CONFLICT);
    }
    b.reserve("change_plan", key, change.clone()).await?;
    // The creation endpoint accepts only from_subscription. Reissue the exact same
    // request on a retry to recover the schedule ID via Stripe's idempotency key.
    let migrated = b
        .payments
        .migrate_subscription(subscription, key)
        .await
        .map_err(payment_error)?;
    let schedule = migrated["id"]
        .as_str()
        .filter(|v| stripe_id(v, "sub_sched_"))
        .ok_or(UPSTREAM)?;
    if !sub["schedule"].is_null() && sub["schedule"] != schedule {
        return Err(CONFLICT);
    }
    let current = b.payments.schedule(schedule).await.map_err(payment_error)?;
    if !checked_schedule(&current, &change, schedule)? {
        let fields = vec![
            ("proration_behavior", "none".into()),
            ("end_behavior", "release".into()),
            ("phases[0][start_date]", start.to_string()),
            ("phases[0][end_date]", end.to_string()),
            (
                "phases[0][items][0][price]",
                old_price.as_str().ok_or(UPSTREAM)?.to_owned(),
            ),
            ("phases[0][items][0][quantity]", "1".into()),
            ("phases[1][start_date]", end.to_string()),
            ("phases[1][duration][interval]", "month".into()),
            ("phases[1][duration][interval_count]", "1".into()),
            ("phases[1][items][0][price]", offer.stripe_price.clone()),
            ("phases[1][items][0][quantity]", "1".into()),
            ("phases[1][proration_behavior]", "none".into()),
            ("phases[1][metadata][spitzli_change]", key.clone()),
        ];
        let updated = b
            .payments
            .update_schedule(schedule, key, &fields)
            .await
            .map_err(payment_error)?;
        if !checked_schedule(&updated, &change, schedule)? {
            return Err(UPSTREAM);
        }
    }
    let n=b.inbox.0.get().await.map_err(|_|DOWN)?.execute(
       "UPDATE stripe_inbox.attempts SET session_id=$3 WHERE account=$1 AND operation='change_plan' AND attempt_key=$2
        AND (session_id IS NULL OR session_id=$3)",&[&b.account,key,&schedule]).await.map_err(|_|DOWN)?;
    if n != 1 {
        return Err(CONFLICT);
    }
    tracing::info!(operation = key, "Stripe subscription schedule confirmed");
    Ok(receipt(subscription))
}

// Match the observed subscription period to a confirmed, immutable migration.
// Never rely solely on an expected clock transition or the original paid session.
pub(super) async fn apply_binding(
    b: &Backend,
    q: &QuerySession,
    s: &Value,
    intent: &mut Value,
    form: &mut BTreeMap<String, String>,
) -> Result<bool, Status> {
    let sub = &s["subscription"];
    let item = &sub["items"]["data"][0];
    let Some(start) = item["current_period_start"].as_i64() else {
        // Original checkout sessions can be open or still lack an expanded item.
        return Ok(false);
    };
    let row=b.inbox.0.get().await.map_err(|_|DOWN)?.query_opt(
       "SELECT request FROM stripe_inbox.attempts WHERE account=$1 AND operation='change_plan' AND session_id IS NOT NULL
       AND request->'command'->>'attempt_key'=$2 AND request->'command'->>'session_id'=$3
       AND (request->>'boundary')::bigint <= $4 ORDER BY (request->>'boundary')::bigint DESC LIMIT 1",
       &[&b.account,&q.attempt_key,&q.session_id,&start]).await.map_err(|_|DOWN)?;
    let Some(change) = row.map(|r| r.get::<_, Value>(0)) else {
        return Ok(false);
    };
    if change["subscription"] != sub["id"] || change["customer"] != sub["customer"] {
        return Err(UPSTREAM);
    }
    let target = &change["target"];
    for field in [
        "offer", "revision", "amount", "currency", "product", "tax_code",
    ] {
        intent[field] = target[field].clone()
    }
    form.insert(
        "line_items[0][price]".into(),
        target["price"].as_str().ok_or(DOWN)?.to_owned(),
    );
    Ok(true)
}

pub(super) fn paid_for_current_period(sub: &Value) -> bool {
    let item = &sub["items"]["data"][0];
    let invoice = &sub["latest_invoice"];
    let Ok(line) = one(&invoice["lines"]["data"]) else {
        return false;
    };
    invoice["lines"]["has_more"] == false
        && invoice["status"] == "paid"
        && invoice["amount_remaining"] == 0
        && invoice["amount_paid"] == item["price"]["unit_amount"]
        && line["pricing"]["price_details"]["price"] == item["price"]["id"]
        && line["pricing"]["price_details"]["product"] == item["price"]["product"]
        && line["parent"]["subscription_item_details"]["subscription"] == sub["id"]
        && line["parent"]["subscription_item_details"]["proration"] == false
        && line["period"]["start"] == item["current_period_start"]
        && line["period"]["end"].is_i64()
        && line["period"]["end"] == item["current_period_end"]
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn refuses_unsupported_current_terms_before_migration() {
        let base = json!({
            "collection_method":"charge_automatically","cancel_at_period_end":false,
            "items":{"data":[{"current_period_start":1,"current_period_end":2,"quantity":1,
              "price":{"tax_behavior":"inclusive","recurring":{"interval":"month","interval_count":1,"usage_type":"licensed"}}}]}
        });
        assert_eq!(qualify(&base), Ok((1, 2)));
        for (path, value) in [
            ("/cancel_at_period_end", json!(true)),
            ("/items/data/0/quantity", json!(2)),
            ("/items/data/0/current_period_end", json!(0)),
            ("/items/data/0/price/recurring/usage_type", json!("metered")),
            ("/items/data/0/price/recurring/interval", json!("year")),
            ("/items/data/0/price/tax_behavior", json!("exclusive")),
            ("/collection_method", json!("send_invoice")),
        ] {
            let mut s = base.clone();
            *s.pointer_mut(path).unwrap() = value;
            assert_eq!(qualify(&s), Err(UNSUPPORTED));
        }
        let mut more = base.clone();
        more["items"]["data"]
            .as_array_mut()
            .unwrap()
            .push(base["items"]["data"][0].clone());
        assert_eq!(qualify(&more), Err(UNSUPPORTED));
        let mut discount = base.clone();
        discount["discounts"] = json!(["di_example"]);
        assert_eq!(qualify(&discount), Err(UNSUPPORTED));
    }
    #[test]
    fn foreign_phases_and_wrong_schedule_ids_fail_closed() {
        let request = json!({"start":1,"boundary":2,"old_price":"price_old","customer":"cus_1","subscription":"sub_1",
            "target":{"price":"price_new"},"command":{"operation_id":"change_operation_01"}});
        let mut response = json!({"id":"sub_sched_test","object":"subscription_schedule","livemode":false,
            "customer":"cus_1","subscription":"sub_1","status":"active","end_behavior":"release",
            "current_phase":{"start_date":1,"end_date":2},
            "phases":[{"start_date":1,"end_date":2,"items":[{"price":"price_old","quantity":1}]}]});
        assert_eq!(
            checked_schedule(&response, &request, "sub_sched_test"),
            Ok(false)
        );
        assert_eq!(
            checked_schedule(&response, &request, "sub_sched_other"),
            Err(CONFLICT)
        );
        response["phases"].as_array_mut().unwrap().push(json!({
            "start_date":2,"end_date":3,"proration_behavior":"none","items":[{"price":"price_new","quantity":1}],
            "metadata":{"spitzli_change":"a_different_operation"}
        }));
        assert_eq!(
            checked_schedule(&response, &request, "sub_sched_test"),
            Err(CONFLICT)
        );
        response["phases"][1]["metadata"]["spitzli_change"] = json!("change_operation_01");
        assert_eq!(
            checked_schedule(&response, &request, "sub_sched_test"),
            Ok(true)
        );
        response["phases"][1]["proration_behavior"] = json!("always_invoice");
        assert_eq!(
            checked_schedule(&response, &request, "sub_sched_test"),
            Err(CONFLICT)
        );
    }
}
