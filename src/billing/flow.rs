use super::*;
use axum::Form;

async fn listen(router: Router) -> String {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("http://{}", listener.local_addr().unwrap());
    tokio::spawn(async move { axum::serve(listener, router).await.unwrap() });
    url
}

#[tokio::test]
#[ignore = "run via tests/operator_billing.py with a fresh disposable PostgreSQL fixture"]
async fn sandbox_roundtrip() {
    let inbox = Inbox::open(&std::env::var("STRIPE_DISPOSABLE_FIXTURE").unwrap()).unwrap();
    static CANCELS: std::sync::atomic::AtomicU8 = std::sync::atomic::AtomicU8::new(0);
    static SCHEDULED: std::sync::atomic::AtomicU8 = std::sync::atomic::AtomicU8::new(0);
    static SCHEDULE_POSTS: std::sync::atomic::AtomicU8 = std::sync::atomic::AtomicU8::new(0);
    fn schedule_response() -> Value {
        json!({"id":"sub_sched_test","object":"subscription_schedule","customer":"cus_SANDBOX","subscription":"sub_switch",
          "status":"active","end_behavior":"release","livemode":false,
          "current_phase":{"start_date":1000,"end_date":2000},
          "phases":[{"start_date":1000,"end_date":2000,"items":[{"price":"price_SANDBOX","quantity":1}]}]})
    }
    let mock=Router::new()
 .route("/subscription_schedules",post(|headers:HeaderMap,Form(fields):Form<BTreeMap<String,String>>|async move{
   assert_eq!(fields,BTreeMap::from([("from_subscription".into(),"sub_switch".into())]));
   assert!(headers["idempotency-key"].to_str().unwrap().starts_with("migrate-v1:"));
   SCHEDULE_POSTS.fetch_add(1,std::sync::atomic::Ordering::Relaxed);
   Json(schedule_response())
 }))
 .route("/subscription_schedules/sub_sched_test",get(||async{Json(schedule_response())})
   .post(|headers:HeaderMap,Form(fields):Form<BTreeMap<String,String>>|async move{
    assert!(headers["idempotency-key"].to_str().unwrap().starts_with("schedule-v1:"));
    assert_eq!(fields["phases[0][items][0][price]"],"price_SANDBOX");
    assert_eq!(fields["phases[1][items][0][price]"],"price_PRO");
    assert_eq!(fields["phases[0][end_date]"],"2000");
    assert_eq!(fields["phases[1][start_date]"],"2000");
    assert_eq!(fields["proration_behavior"],"none");
    assert_eq!(fields["phases[1][proration_behavior]"],"none");
    assert_eq!(fields["end_behavior"],"release");
    let mut reply=schedule_response();
    reply["phases"].as_array_mut().unwrap().push(json!({
       "start_date":2000,"end_date":3000,"items":[{"price":"price_PRO","quantity":1}],"proration_behavior":"none",
       "metadata":{"spitzli_change":fields["phases[1][metadata][spitzli_change]"]}
    }));
    SCHEDULE_POSTS.fetch_add(1,std::sync::atomic::Ordering::Relaxed);
    SCHEDULED.store(1,std::sync::atomic::Ordering::Relaxed);
    Json(reply)
 }))
 .route("/prices/price_PRO",get(||async{Json(json!({"id":"price_PRO","active":true,"livemode":false,"currency":"eur","tax_behavior":"inclusive","unit_amount":1500,"recurring":{"interval":"month","interval_count":1,"usage_type":"licensed"},"product":{"id":"prod_PRO","active":true,"livemode":false,"tax_code":"txcd_10701100"}}))}))
 .route("/oauth/token",post(|Form(f):Form<BTreeMap<String,String>>|async move{
 assert_eq!(f["code"],"ac_fixture");
 assert_eq!(f["grant_type"],"authorization_code");
 assert_eq!(f["client_secret"],"sk_test_fixture");
 Json(json!({"livemode":false,"stripe_user_id":"acct_SANDBOX","scope":"read_write","access_token":"discard-me"}))
 }))
 .route("/oauth/deauthorize",post(|Form(f):Form<BTreeMap<String,String>>|async move{
 assert_eq!(f["client_id"],"ca_SANDBOX");
 Json(json!({"stripe_user_id":f["stripe_user_id"]}))
 }))
 .route("/products",post(|Form(fields):Form<BTreeMap<String,String>>|async move{
 assert_eq!(fields["default_price_data[recurring][interval]"],"month");
 Json(json!({"object":"product","name":"Cloud Hosting","id":"prod_SANDBOX","active":true,"livemode":false,
 "tax_code":"txcd_10701100","default_price":{"id":"price_SANDBOX","product":"prod_SANDBOX","currency":"eur","unit_amount":900,"active":true,"livemode":false,"tax_behavior":"inclusive","recurring":{"interval":"month","interval_count":1,"usage_type":"licensed"}}}))
 }))
 .route("/account",get(||async{Json(json!({"id":"acct_SANDBOX"}))}))
 .route("/checkout/sessions/{id}",get(|axum::extract::Path(id):axum::extract::Path<String>|async move{
    use std::sync::atomic::{AtomicU8,Ordering};
    static LOOKUPS:AtomicU8=AtomicU8::new(0);
    let bridge=id=="cs_test_billing";
    let step=if bridge{LOOKUPS.fetch_add(1,Ordering::Relaxed)}else{1};
    let mut snapshot=json!({
       "id":id,"livemode":false,"mode":"subscription","customer":"cus_SANDBOX",
       "object":"checkout.session","status":"complete","payment_status":"paid","currency":"eur",
       "customer_details":{"address":{"country":"DE"}},
       "client_reference_id":if bridge{"billing_checkout01"}else if id=="cs_test_catalog"{"catalog_123456789"}else{"attempt_123456789"},
       "subscription":{"id":"sub_demo","object":"subscription","customer":"cus_SANDBOX","livemode":false,"status":"active",
         "latest_invoice":{"object":"invoice","customer":"cus_SANDBOX","currency":"eur","livemode":false,"status":"paid","amount_remaining":0},
         "items":{"has_more":false,"data":[{"quantity":1,"price":{"unit_amount":900,"id":"price_SANDBOX","product":"prod_SANDBOX","livemode":false,"currency":"eur"}}]}}
    });
    if step==0{snapshot["status"]=json!("open");snapshot["payment_status"]=json!("unpaid");snapshot["subscription"]=Value::Null;}
    if bridge && CANCELS.load(Ordering::Relaxed)>0 {snapshot["subscription"]["status"]=json!("canceled");}
    if id=="cs_test_switch"{
        let phase=if SCHEDULED.load(Ordering::Relaxed)>0{SCHEDULED.fetch_add(1,Ordering::Relaxed)}else{0};
        snapshot["client_reference_id"]=json!("billing_checkout02");
        let sub=&mut snapshot["subscription"];
        sub["id"]=json!("sub_switch");
        sub["collection_method"]=json!("charge_automatically");
        sub["cancel_at_period_end"]=json!(false);
        if phase>0{sub["schedule"]=json!("sub_sched_test")}
        let item=&mut sub["items"]["data"][0];
        item["current_period_start"]=json!(if phase>=2{2000}else{1000});
        item["current_period_end"]=json!(if phase>=2{3000}else{2000});
        item["price"]["recurring"]=json!({"interval":"month","interval_count":1,"usage_type":"licensed"});
        item["price"]["tax_behavior"]=json!("inclusive");
        if phase>=2{
            item["price"]["id"]=json!("price_PRO");
            item["price"]["product"]=json!("prod_PRO");
            item["price"]["unit_amount"]=json!(1500);
        }
        let fresh=phase>=3;
        let invoice=&mut sub["latest_invoice"];
        invoice["amount_paid"]=json!(if fresh{1500}else{900});
        invoice["lines"]=json!({"has_more":false,"data":[{
            "pricing":{"price_details":{"price":if fresh{"price_PRO"}else{"price_SANDBOX"},"product":if fresh{"prod_PRO"}else{"prod_SANDBOX"}}},
            "parent":{"subscription_item_details":{"subscription":"sub_switch","proration":false}},
            "period":{"start":if fresh{2000}else{1000},"end":if fresh{3000}else{2000}}
        }]});
    }
    Json(snapshot)
 }))
 .route("/subscriptions/sub_demo",post(|headers:HeaderMap,Form(fields):Form<BTreeMap<String,String>>|async move{
   assert_eq!(fields,BTreeMap::from([("cancel_at_period_end".into(),"true".into())]));
   assert!(headers["idempotency-key"].to_str().unwrap().starts_with("cancel-v1:"));
   assert_eq!(headers["stripe-account"],"acct_SANDBOX");
   CANCELS.fetch_add(1,std::sync::atomic::Ordering::Relaxed);
   Json(json!({"object":"subscription","id":"sub_demo","livemode":false,"customer":"cus_SANDBOX","cancel_at_period_end":true}))
 }))
 .route("/prices/price_SANDBOX",get(||async{Json(json!({"id":"price_SANDBOX","active":true,"livemode":false,"currency":"eur","tax_behavior":"inclusive","unit_amount":900,"recurring":{"interval":"month","interval_count":1,"usage_type":"licensed"},"product":{"id":"prod_SANDBOX","active":true,"livemode":false,"tax_code":"txcd_10701100"}}))}))
 .route("/checkout/sessions",post(|Form(fields):Form<BTreeMap<String,String>>|async move{let id=if fields["client_reference_id"]=="billing_checkout02"{"cs_test_switch"}else if fields["client_reference_id"]=="billing_checkout01"{"cs_test_billing"}else if fields["client_reference_id"]=="catalog_123456789"{"cs_test_catalog"}else{"cs_test_fixture"};Json(json!({"id":id,"object":"checkout.session","mode":"subscription","currency":"eur","livemode":false,"customer":"cus_SANDBOX","client_reference_id":fields["client_reference_id"],"url":"https://checkout.stripe.com/c/pay/cs_test_fixture"}))}))
 .route("/billing_portal/sessions",post(||async{Json(json!({"id":"bps_fixture","object":"billing_portal.session","livemode":false,"customer":"cus_SANDBOX","url":"https://billing.stripe.com/p/session/fixture"}))}));
    let origin = listen(mock).await;
    let yaml = include_str!("../../manifests/stripe/config.example.yml");
    let value: Value = yaml_serde::from_str(yaml).unwrap();
    let mut config: Config = serde_json::from_value(value["billing"].clone()).unwrap();
    let mut pro = config.params.offers[0].clone();
    pro.id = "hosting_pro".into();
    pro.unit_amount = 1500;
    pro.stripe_price = "price_PRO".into();
    pro.stripe_product = "prod_PRO".into();
    config.params.offers.push(pro);
    let key = Zeroizing::new("sk_test_fixture".to_owned());
    let account = "acct_SANDBOX".to_owned();
    let mut payments = Payments::new(account.clone(), key.clone(), true).unwrap();
    payments.fixture_origin(origin.clone());
    let token = random().unwrap();
    let client = reqwest::Client::new();
    let revision = inbox
        .0
        .get()
        .await
        .unwrap()
        .query_one("SELECT max(revision) FROM stripe_inbox.configuration", &[])
        .await
        .unwrap()
        .get::<_, i32>(0);
    let credentials = Credentials::new(
        account.clone(),
        true,
        Zeroizing::new(key.as_bytes().to_vec()),
        Zeroizing::new(b"whsec_fixture".to_vec()),
    )
    .unwrap();
    let backend = Backend {
        config: config.params,
        revision,
        credentials: "default".into(),
        account,
        inbox: inbox.clone(),

        key,
        payments,
        http: client.clone(),
        connect_origin: origin.clone(),
        pending: Mutex::new(None),
        lifecycle: Default::default(),
    };
    let backend = Arc::new(Installation {
        bootstrap: None,
        active: tokio::sync::RwLock::new(backend),
        profiles: BTreeMap::from([("default".into(), credentials)]),
        token: Zeroizing::new(token.as_bytes().to_vec()),
    });
    let base = listen(serve_backend(backend.clone(), None).await.unwrap()).await;
    let post = |path: &str| {
        client
            .post(format!("{base}/billing/{path}"))
            .bearer_auth(&token)
    };
    let response = post("connect").send().await.unwrap();
    let cookie = response.headers()["set-cookie"]
        .to_str()
        .unwrap()
        .split(';')
        .next()
        .unwrap()
        .to_owned();
    let link = response.json::<Value>().await.unwrap();
    let state = Url::parse(link["url"].as_str().unwrap())
        .unwrap()
        .query_pairs()
        .find(|(k, _)| k == "state")
        .unwrap()
        .1
        .into_owned();
    let callback = || {
        client
            .get(format!(
                "{base}/oauth/callback?state={state}&code=ac_fixture"
            ))
            .header("cookie", &cookie)
    };
    assert_eq!(callback().send().await.unwrap().status(), 200);
    assert_eq!(callback().send().await.unwrap().status(), 400);
    assert_eq!(
        post("settings")
            .json(&json!({"revision":1,"checkout_enabled":true,"portal_enabled":true}))
            .send()
            .await
            .unwrap()
            .status(),
        204
    );
    let buy = json!({"billing_account":"10001","offer":"hosting","revision":1,"buyer_kind":"consumer","invoice_country":"DE","attempt_key":"attempt_123456789"});
    for (field, val) in [
        ("expected_currency", json!("usd")),
        ("expected_unit_amount", json!(999)),
    ] {
        let mut wrong = buy.clone();
        wrong[field] = val;
        assert_eq!(
            post("checkout").json(&wrong).send().await.unwrap().status(),
            409
        );
    }
    for _ in 0..2 {
        assert_eq!(
            post("checkout").json(&buy).send().await.unwrap().status(),
            200
        );
    }
    let reconcile = json!({"billing_account":"10001","attempt_key":"attempt_123456789","session_id":"cs_test_fixture"});
    let paid = post("reconcile")
        .json(&reconcile)
        .send()
        .await
        .unwrap()
        .json::<Value>()
        .await
        .unwrap();
    assert_eq!(paid["active"], true);
    let mut other = reconcile.clone();
    other["billing_account"] = json!("10002");
    assert_eq!(
        post("reconcile")
            .json(&other)
            .send()
            .await
            .unwrap()
            .status(),
        404
    );
    let portal = json!({"billing_account":"10001","attempt_key":"attempt_123456789"});
    assert_eq!(
        post("portal").json(&portal).send().await.unwrap().status(),
        200
    );
    let mut product = json!({"name":"Cloud Hosting","unit_amount":900,"tax_code":"txcd_10701100","sale_mode":"managed_payments","checkout_ui":"hosted","attempt_key":"product_123456789"});
    assert_eq!(
        post("products")
            .json(&product)
            .send()
            .await
            .unwrap()
            .status(),
        422
    );
    product["sale_mode"] = json!("direct");
    for _ in 0..2 {
        let response = post("products").json(&product).send().await.unwrap();
        assert_eq!(response.status(), 200);
        assert_eq!(
            response.json::<Value>().await.unwrap()["id"],
            "prod_SANDBOX"
        );
    }
    product["name"] = json!("Changed");
    assert_eq!(
        post("products")
            .json(&product)
            .send()
            .await
            .unwrap()
            .status(),
        409
    );
    let mut purchase = buy.clone();
    purchase["offer"] = json!("prod_SANDBOX");
    purchase["attempt_key"] = json!("catalog_123456789");
    assert_eq!(
        post("checkout")
            .json(&purchase)
            .send()
            .await
            .unwrap()
            .status(),
        200
    );
    let rpc = |method: &str, params: Value| {
        post("mcp")
            .header("Accept", "application/json, text/event-stream")
            .header("MCP-Protocol-Version", "2025-11-25")
            .json(&json!({"jsonrpc":"2.0","id":1,"method":method,"params":params}))
    };
    let hello = rpc(
        "initialize",
        json!({
            "protocolVersion":"2025-11-25","capabilities":{},
            "clientInfo":{"name":"operator-test","version":"1.0"}
        }),
    )
    .send()
    .await
    .unwrap()
    .json::<Value>()
    .await
    .unwrap();
    assert_eq!(
        hello["result"]["serverInfo"]["name"], "spitzli-stripe",
        "{hello}"
    );
    let tools = rpc("tools/list", json!({})).send().await.unwrap();
    let payload = tools.text().await.unwrap();
    let parsed: Value = serde_json::from_str(&payload).expect("MCP JSON");
    assert_eq!(
        parsed["result"]["tools"].as_array().map(Vec::len),
        Some(9),
        "{payload}"
    );
    let policy = rpc(
        "tools/call",
        json!({"name":"stripe_configuration_get","arguments":{}}),
    )
    .send()
    .await
    .unwrap()
    .json::<Value>()
    .await
    .unwrap();
    let mut revision = policy["result"]["structuredContent"].clone();
    assert_eq!(revision["account"], "acct_SANDBOX");
    revision["revision"] = json!(0);
    let stale = rpc(
        "tools/call",
        json!({"name":"stripe_configuration_replace","arguments":revision}),
    )
    .send()
    .await
    .unwrap()
    .json::<Value>()
    .await
    .unwrap();
    assert_eq!(stale["result"]["structuredContent"]["status"], 409);
    let charge = rpc(
        "tools/call",
        json!({"name":"stripe_reconcile","arguments":reconcile}),
    )
    .send()
    .await
    .unwrap()
    .json::<Value>()
    .await
    .unwrap();
    assert_eq!(charge["result"]["structuredContent"]["active"], true);
    let res = rpc(
        "tools/call",
        json!({"name":"stripe_products_list","arguments":{}}),
    )
    .send()
    .await
    .unwrap()
    .json::<Value>()
    .await
    .unwrap();
    assert_eq!(
        res["result"]["structuredContent"]["products"][0]["id"], "prod_SANDBOX",
        "{res}"
    );
    let res = rpc(
        "tools/call",
        json!({"name":"stripe_portal","arguments":portal}),
    )
    .send()
    .await
    .unwrap()
    .json::<Value>()
    .await
    .unwrap();
    assert_eq!(res["result"]["structuredContent"]["id"], "bps_fixture");
    assert!(!res["result"]["content"].to_string().contains("https://"));
    assert!(res["result"]["_meta"]["spitzli.cloud/session"]["url"].is_string());
    crate::transports::exercise_grpc(&base, &token).await;
    let db = inbox.0.get().await.unwrap();
    assert_eq!(db.query_one("SELECT count(*) FROM stripe_inbox.attempts WHERE session_id IS NOT NULL AND account='acct_SANDBOX'",&[]).await.unwrap().get::<_,i64>(0),3);
    let billing_key = random().unwrap();
    let managed = listen(
        serve_backend(
            backend.clone(),
            Some(Zeroizing::new(billing_key.as_bytes().to_vec())),
        )
        .await
        .unwrap(),
    )
    .await;
    let service_post = |op: &str| {
        client
            .post(format!("{managed}/billing/{op}"))
            .bearer_auth(&billing_key)
    };
    assert_eq!(
        service_post("checkout")
            .json(&buy)
            .send()
            .await
            .unwrap()
            .status(),
        422
    );
    for method in ["cancel", "change_plan", "checkout", "portal", "reconcile"] {
        assert_eq!(
            client
                .post(format!("{managed}/billing/{method}"))
                .bearer_auth(&token)
                .json(&buy)
                .send()
                .await
                .unwrap()
                .status(),
            403
        );
    }
    assert_eq!(
        service_post("products")
            .json(&product)
            .send()
            .await
            .unwrap()
            .status(),
        403
    );
    assert_eq!(
        client
            .get(format!("{managed}/billing/configuration"))
            .bearer_auth(&billing_key)
            .send()
            .await
            .unwrap()
            .status(),
        403
    );
    assert_eq!(
        post("cancel")
            .json(&reconcile)
            .send()
            .await
            .unwrap()
            .status(),
        403
    );
    for (key, count) in [(&token, 6), (&billing_key, 5)] {
        let listing = client
            .post(format!("{managed}/billing/mcp"))
            .bearer_auth(key)
            .header("Accept", "application/json, text/event-stream")
            .header("MCP-Protocol-Version", "2025-11-25")
            .json(&json!({"jsonrpc":"2.0","id":1,"method":"tools/list","params":{}}))
            .send()
            .await
            .unwrap()
            .json::<Value>()
            .await
            .unwrap();
        assert_eq!(listing["result"]["tools"].as_array().unwrap().len(), count);
    }
    let wrong = json!({"operation_id":"wrong_customer_01","billing_account":"10002","attempt_key":"attempt_123456789","session_id":"cs_test_fixture"});
    assert_eq!(
        service_post("cancel")
            .json(&wrong)
            .send()
            .await
            .unwrap()
            .status(),
        404
    );
    assert_eq!(CANCELS.load(std::sync::atomic::Ordering::Relaxed), 0);
    if std::env::var_os("SPITZLI_BILLING_SOURCE").is_some() {
        let token = billing_key.clone();
        let base = managed.clone();
        tokio::task::spawn_blocking(move || {
            use std::{
                io::Write,
                process::{Command, Stdio},
            };
            let mut child = Command::new("python3")
                .args(["tests/billing_bridge.py", &base])
                .stdin(Stdio::piped())
                .spawn()
                .unwrap();
            child
                .stdin
                .take()
                .unwrap()
                .write_all(token.as_bytes())
                .unwrap();
            assert!(child.wait().unwrap().success());
        })
        .await
        .unwrap();
    }
    let before = CANCELS.load(std::sync::atomic::Ordering::Relaxed);
    if std::env::var_os("SPITZLI_BILLING_SOURCE").is_some() {
        let mut command:Value=db.query_one("SELECT request->'command' FROM stripe_inbox.attempts WHERE account='acct_SANDBOX' AND operation='change_plan'",&[]).await.unwrap().get(0);
        let receipt = service_post("change_plan")
            .json(&command)
            .send()
            .await
            .unwrap()
            .json::<Value>()
            .await
            .unwrap();
        assert_eq!(receipt["scheduled"], true);
        command["expected_unit_amount"] = json!(1501);
        assert_eq!(
            service_post("change_plan")
                .json(&command)
                .send()
                .await
                .unwrap()
                .status(),
            409
        );
        assert_eq!(SCHEDULE_POSTS.load(std::sync::atomic::Ordering::Relaxed), 2);
        assert_eq!(before, 1)
    }
    let mut cancel = json!({"operation_id":"cancel_123456789","billing_account":"10001","attempt_key":"attempt_123456789","session_id":"cs_test_fixture"});
    for _ in 0..2 {
        let result = service_post("cancel")
            .json(&cancel)
            .send()
            .await
            .unwrap()
            .json::<Value>()
            .await
            .unwrap();
        assert_eq!(result["cancel_at_period_end"], true);
        assert_eq!(result["subscription_id"], "sub_demo");
    }
    crate::transports::exercise_managed_grpc(&managed, &token, &billing_key).await;
    for (key, allowed) in [(&token, false), (&billing_key, true)] {
        let res=client.post(format!("{managed}/billing/mcp")).bearer_auth(key)
            .header("Accept","application/json, text/event-stream")
            .header("MCP-Protocol-Version","2025-11-25")
            .json(&json!({"jsonrpc":"2.0","id":1,"method":"tools/call","params":{"name":"stripe_cancel","arguments":cancel}}))
            .send().await.unwrap().json::<Value>().await.unwrap();
        if allowed {
            assert_eq!(
                res["result"]["structuredContent"]["cancel_at_period_end"],
                true
            );
        } else {
            assert!(res.get("error").is_some() || res["result"]["isError"] == true);
        }
    }
    cancel["session_id"] = json!("cs_test_other");
    assert_eq!(
        service_post("cancel")
            .json(&cancel)
            .send()
            .await
            .unwrap()
            .status(),
        409
    );
    assert_eq!(
        CANCELS.load(std::sync::atomic::Ordering::Relaxed),
        before + 1
    );
    db.execute("UPDATE stripe_inbox.attempts SET created_at=now()-interval '25 hours' WHERE account='acct_SANDBOX'",&[]).await.unwrap();
    assert_eq!(
        post("checkout").json(&buy).send().await.unwrap().status(),
        409
    );
    let cfg_endpoint = format!("{base}/billing/configuration");
    let mut policy = client
        .get(&cfg_endpoint)
        .bearer_auth(&token)
        .send()
        .await
        .unwrap()
        .json::<Value>()
        .await
        .unwrap();
    let replace = |v: &Value| client.put(&cfg_endpoint).bearer_auth(&token).json(v);
    let mut switch = policy.clone();
    switch["connect"] = Value::Null;
    assert_eq!(replace(&switch).send().await.unwrap().status(), 409);
    policy["offers"] = json!([]);
    policy["catalog"] = Value::Null;
    policy["customers"] = json!({});
    assert_eq!(replace(&policy).send().await.unwrap().status(), 200);
    {
        // Preserve the actual policy transition, replacing only the external Stripe transport.
        let mut active = backend.active.write().await;
        active.payments.fixture_origin(origin.clone());
        active.connect_origin = origin.clone();
        active.http = client.clone();
    }
    assert_eq!(
        post("checkout").json(&buy).send().await.unwrap().status(),
        400
    );
    for old in [
        reconcile,
        json!({"billing_account":"10001","attempt_key":"catalog_123456789","session_id":"cs_test_catalog"}),
    ] {
        let record = post("reconcile")
            .json(&old)
            .send()
            .await
            .unwrap()
            .json::<Value>()
            .await
            .unwrap();
        assert_eq!(record["active"], true);
    }
    assert_eq!(post("disconnect").send().await.unwrap().status(), 204);
    assert_eq!(
        post("portal").json(&portal).send().await.unwrap().status(),
        409
    );
}
