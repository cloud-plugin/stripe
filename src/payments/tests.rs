use super::*;
use crate::checkout::BuyerKind;
use axum::{
    Json, Router,
    body::Bytes,
    extract::OriginalUri,
    http::{HeaderMap, Method},
};
use serde_json::{Value, json};
use std::sync::{Arc, Mutex};

const ATTEMPT: &str = "fixture_attempt_123456";
fn offer() -> Offer {
    serde_json::from_value(json!({
        "id":"starter","revision":1,"stripe_account":"acct_fixture","environment":"test",
        "stripe_price":"price_monthly","stripe_product":"prod_hosting","unit_amount":900,
        "tax_code":"txcd_10701100","currency":"eur","sale_mode":"managed_payments",
        "buyer_kinds":["consumer"],"invoice_countries":["DE"],
        "success_url":"https://example.test/ok","cancel_url":"https://example.test/cancel"
    }))
    .unwrap()
}
fn checkout() -> CheckoutIntent<'static> {
    CheckoutIntent {
        offer: "starter",
        revision: 1,
        environment: Environment::Test,
        stripe_account: "acct_fixture",
        stripe_customer: "cus_fixture",
        requested_mode: SaleMode::ManagedPayments,
        buyer_kind: BuyerKind::Consumer,
        invoice_country: "DE",
        attempt_key: ATTEMPT,
    }
}
fn portal(url: &Url) -> PortalIntent<'_> {
    PortalIntent {
        environment: Environment::Test,
        stripe_account: "acct_fixture",
        stripe_customer: "cus_fixture",
        return_url: url,
        configuration: Some("bpc_example"),
        attempt_key: ATTEMPT,
    }
}

fn price() -> Value {
    json!({"id":"price_monthly","active":true,"livemode":false,"currency":"eur",
        "tax_behavior":"inclusive","unit_amount":900,
        "recurring":{"interval":"month","interval_count":1,"usage_type":"licensed"},
        "product":{"id":"prod_hosting","active":true,"livemode":false,"tax_code":"txcd_10701100"}})
}

fn checkout_session() -> Value {
    json!({"id":"cs_test_abc","object":"checkout.session","mode":"subscription",
        "client_reference_id":ATTEMPT,"customer":"cus_fixture","livemode":false,
        "currency":"eur","managed_payments":{"enabled":true},"url":"https://checkout.stripe.com/c/pay/cs_test_abc#token"})
}

fn portal_session() -> Value {
    json!({"id":"bps_abc","object":"billing_portal.session","configuration":"bpc_example",
        "customer":"cus_fixture","livemode":false,"url":"https://billing.stripe.com/p/session?secret=test"})
}

struct Call {
    method: Method,
    path: String,
    headers: HeaderMap,
    fields: std::collections::HashMap<String, String>,
}

async fn fixture(
    connected: bool,
    responses: Vec<(StatusCode, Value)>,
) -> (Payments, Arc<Mutex<Vec<Call>>>) {
    let calls = Arc::new(Mutex::new(Vec::new()));
    let recorded = calls.clone();
    let queue = Arc::new(Mutex::new(responses.into_iter()));
    let router = Router::new().fallback(
        move |method: Method, OriginalUri(uri): OriginalUri, headers: HeaderMap, body: Bytes| {
            let fields = url::form_urlencoded::parse(&body).into_owned().collect();
            recorded.lock().unwrap().push(Call {
                method,
                path: uri.to_string(),
                headers,
                fields,
            });
            let (status, response) = queue.lock().unwrap().next().unwrap();
            async move { (status, Json(response)) }
        },
    );
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let mut provider = Payments::new(
        "acct_fixture".into(),
        Zeroizing::new("sk_test_fixture".into()),
        connected,
    )
    .unwrap();
    provider.fixture_origin(format!("http://{}/v1", listener.local_addr().unwrap()));
    tokio::spawn(async move { axum::serve(listener, router).await.unwrap() });
    (provider, calls)
}

fn ok(data: Value) -> (StatusCode, Value) {
    (StatusCode::OK, data)
}
fn account() -> (StatusCode, Value) {
    ok(json!({"id":"acct_fixture"}))
}

#[tokio::test]
async fn hosted_checkout_verifies_price_and_replays_identical_intent() {
    let responses = [account(), ok(price()), ok(checkout_session())]
        .into_iter()
        .cycle()
        .take(6)
        .collect();
    let (api, calls) = fixture(false, responses).await;
    for _ in 0..2 {
        let session = api.checkout(&offer(), checkout()).await.unwrap();
        assert_eq!(session.id, "cs_test_abc");
        assert_eq!(
            serde_json::to_value(session).unwrap(),
            json!({"id":"cs_test_abc", "url":"https://checkout.stripe.com/c/pay/cs_test_abc#token"})
        );
    }
    let calls = calls.lock().unwrap();
    assert_eq!(calls.len(), 6);
    for call in &*calls {
        assert_eq!(call.headers["authorization"], "Bearer sk_test_fixture");
        assert!(!call.headers.contains_key("stripe-account"));
        assert_eq!(call.headers["stripe-version"], VERSION);
    }
    assert_eq!(calls[0].path, "/v1/account");
    assert_eq!(
        calls[1].path,
        "/v1/prices/price_monthly?expand%5B%5D=product"
    );
    let post = &calls[2];
    assert_eq!(post.method, Method::POST);
    assert_eq!(post.path, "/v1/checkout/sessions");
    assert_eq!(post.fields["customer"], "cus_fixture");
    assert_eq!(post.fields["managed_payments[enabled]"], "true");
    assert_eq!(post.fields["currency"], "eur");
    assert_eq!(post.fields["line_items[0][price]"], "price_monthly");
    assert_eq!(
        post.headers["idempotency-key"],
        format!("checkout-v1:{ATTEMPT}")
    );
    assert_eq!(post.fields, calls[5].fields);
    assert_eq!(
        post.headers["idempotency-key"],
        calls[5].headers["idempotency-key"]
    );
}

#[tokio::test]
async fn direct_portal_uses_only_bound_customer_and_server_configuration() {
    let (api, calls) = fixture(false, vec![account(), ok(portal_session())]).await;
    let session = api.portal(portal(&offer().cancel_url)).await.unwrap();
    assert_eq!(session.id, "bps_abc");
    let calls = calls.lock().unwrap();
    assert!(
        calls
            .iter()
            .all(|call| !call.headers.contains_key("stripe-account"))
    );
    let post = &calls[1];
    assert_eq!(post.path, "/v1/billing_portal/sessions");
    assert_eq!(
        post.headers["idempotency-key"],
        format!("portal-v1:{ATTEMPT}")
    );
    assert_eq!(post.fields["configuration"], "bpc_example");
    assert_eq!(post.fields["return_url"], "https://example.test/cancel");
    assert_eq!(post.fields["customer"], "cus_fixture");
}

#[tokio::test]
async fn reject_before_posting_on_account_price_or_policy_mismatch() {
    assert!(
        Payments::new(
            "acct_fixture".into(),
            Zeroizing::new("sk_live_fixture".into()),
            false
        )
        .is_err()
    );
    let (api, calls) = fixture(false, vec![ok(json!({"id":"acct_other"}))]).await;
    let url = offer().cancel_url;
    let mut intent = portal(&url);
    intent.environment = Environment::Live;
    assert!(matches!(
        api.portal(intent).await,
        Err(PaymentError::Binding)
    ));
    assert!(matches!(
        api.portal(portal(&offer().cancel_url)).await,
        Err(PaymentError::Binding)
    ));
    assert_eq!(calls.lock().unwrap().len(), 1);
    for (pointer, value) in [
        ("/unit_amount", json!(901)),
        ("/currency", json!("usd")),
        ("/product/tax_code", json!("txcd_other")),
        ("/recurring/interval", json!("year")),
        ("/active", json!(false)),
        ("/livemode", json!(true)),
    ] {
        let mut wrong = price();
        *wrong.pointer_mut(pointer).unwrap() = value;
        let (api, calls) = fixture(false, vec![account(), ok(wrong)]).await;
        assert!(matches!(
            api.checkout(&offer(), checkout()).await,
            Err(PaymentError::Binding)
        ));
        assert_eq!(calls.lock().unwrap().len(), 2);
    }
}

#[tokio::test]
async fn reject_misbound_or_unsafe_sessions_and_redact_stripe_errors() {
    for (name, value) in [
        ("customer", json!("cus_other")),
        ("livemode", json!(true)),
        ("configuration", json!("bpc_other")),
        ("url", json!("https://billing.stripe.com.example.test/")),
    ] {
        let mut wrong = portal_session();
        wrong[name] = value;
        let (api, _) = fixture(false, vec![account(), ok(wrong)]).await;
        assert!(matches!(
            api.portal(portal(&offer().cancel_url)).await,
            Err(PaymentError::InvalidResponse)
        ));
    }
    for status in [StatusCode::TOO_MANY_REQUESTS, StatusCode::BAD_REQUEST] {
        let (api, _) = fixture(
            false,
            vec![account(), (status, json!({"error":"private text"}))],
        )
        .await;
        let err = api.portal(portal(&offer().cancel_url)).await.err().unwrap();
        assert_eq!(
            matches!(err, PaymentError::Unavailable),
            status == StatusCode::TOO_MANY_REQUESTS
        );
        assert!(!format!("{err:?}").contains("private"));
    }
}

fn elements_session() -> Value {
    let mut session = checkout_session();
    session["url"] = Value::Null;
    session["ui_mode"] = json!("elements");
    session["client_secret"] = json!("cs_test_abc_secret_fixture");
    session["managed_payments"] = Value::Null;
    session
}

fn elements_offer() -> Offer {
    Offer {
        sale_mode: SaleMode::Direct,
        ui_mode: UiMode::Elements,
        ..offer()
    }
}
fn direct() -> CheckoutIntent<'static> {
    CheckoutIntent {
        requested_mode: SaleMode::Direct,
        ..checkout()
    }
}

#[tokio::test]
async fn elements_checkout_sends_only_supported_parameters_and_preserves_session_id() {
    let (api, calls) = fixture(true, vec![account(), ok(price()), ok(elements_session())]).await;
    let session = api.checkout(&elements_offer(), direct()).await.unwrap();
    assert_eq!(session.id, "cs_test_abc");
    assert_eq!(
        serde_json::to_value(session).unwrap(),
        json!({
            "id":"cs_test_abc","ui_mode":"elements","client_secret":"cs_test_abc_secret_fixture"
        })
    );
    let calls = calls.lock().unwrap();
    for call in &*calls {
        assert_eq!(call.headers["stripe-account"], "acct_fixture");
    }
    let post = &calls[2];
    assert_eq!(post.headers["stripe-version"], ELEMENTS_VERSION);
    assert_eq!(post.fields["ui_mode"], "elements");
    assert_eq!(post.fields["return_url"], "https://example.test/ok");
    for name in ["success_url", "cancel_url", "managed_payments[enabled]"] {
        assert!(!post.fields.contains_key(name));
    }
}

#[tokio::test]
async fn reject_unsupported_managed_payments_combinations_before_network_io() {
    let (api, calls) = fixture(true, vec![]).await;
    assert!(matches!(
        api.checkout(&offer(), checkout()).await,
        Err(PaymentError::Configuration)
    ));
    let invalid = Offer {
        ui_mode: UiMode::Elements,
        ..offer()
    };
    assert!(matches!(
        invalid.prepare(checkout()),
        Err(CheckoutError::Configuration)
    ));
    assert!(calls.lock().unwrap().is_empty());
}

#[tokio::test]
async fn elements_rejects_mismatched_response_before_releasing_client_secret() {
    for (field, value) in [
        ("client_secret", Value::Null),
        ("client_secret", json!("")),
        ("ui_mode", json!("hosted_page")),
        ("customer", json!("cus_other")),
        ("livemode", json!(true)),
        ("url", json!("https://checkout.stripe.com/")),
    ] {
        let mut response = elements_session();
        response[field] = value;
        let (api, _) = fixture(false, vec![account(), ok(price()), ok(response)]).await;
        assert!(matches!(
            api.checkout(&elements_offer(), direct()).await,
            Err(PaymentError::InvalidResponse)
        ));
    }
}

#[test]
fn existing_offers_default_to_hosted_and_legacy_modes_are_normalized() {
    assert_eq!(offer().ui_mode, UiMode::HostedPage);
    for (name, canonical) in [
        ("custom", "elements"),
        ("hosted_page", "hosted"),
        ("elements", "elements"),
        ("hosted", "hosted"),
    ] {
        let parsed: UiMode = yaml_serde::from_str(name).unwrap();
        assert_eq!(serde_json::to_value(parsed).unwrap(), canonical);
    }
}

#[tokio::test]
async fn create_product_binds_account_and_price_in_one_idempotent_request() {
    let product = json!({"id":"prod_hosting","object":"product","livemode":false,"default_price":"price_monthly"});
    let (api, calls) = fixture(true, vec![account(), ok(product.clone())]).await;
    let result = api
        .create_product(
            &[
                ("name", "Hosting".into()),
                ("default_price_data[unit_amount]", "900".into()),
            ],
            "product-v1:fixture",
        )
        .await
        .unwrap();
    assert_eq!(result, product);
    let calls = calls.lock().unwrap();
    assert_eq!(calls[0].path, "/v1/account");
    let post = &calls[1];
    assert_eq!(post.method, Method::POST);
    assert_eq!(post.path, "/v1/products");
    assert_eq!(post.headers["idempotency-key"], "product-v1:fixture");
    assert_eq!(post.headers["stripe-account"], "acct_fixture");
    assert_eq!(post.fields["default_price_data[unit_amount]"], "900");
}
