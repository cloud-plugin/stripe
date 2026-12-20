//! Native gRPC for the private billing listener. Billing owns authorization,
//! validation and effects for every transport, including idempotent retries.
use crate::billing::{Access, Shared, dispatch};
use axum::{
    Router,
    extract::{Request as HttpRequest, State},
    http::{StatusCode, Version, header},
    response::{IntoResponse, Response as HttpResponse},
    routing::post,
};
use serde::{Deserialize, Deserializer, de::DeserializeOwned};
use serde_json::{Value, json};
use tonic::{Request, Response, Status, codegen::Service, server::NamedService};

pub mod wire {
    tonic::include_proto!("spitzli.stripe.v1");
}
use wire::{
    BillingStatus, BuyerKind, CheckoutRequest, CheckoutUi, CreateProductRequest, Empty,
    PortalRequest, Product, ProductList, SaleMode, Session, Settings,
    billing_server::{Billing, BillingServer},
};

// Tonic responses can be printed by a caller's diagnostics. Never include
// hosted session URLs or Elements client secrets in debug output.
impl std::fmt::Debug for Session {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Session").finish_non_exhaustive()
    }
}

fn sale_mode<'de, D: Deserializer<'de>>(d: D) -> Result<i32, D::Error> {
    Ok(SaleMode::deserialize(d)? as i32)
}

fn checkout_ui<'de, D: Deserializer<'de>>(d: D) -> Result<i32, D::Error> {
    Ok(CheckoutUi::deserialize(d)? as i32)
}

struct Operator(Shared, Access);

/// Merge before applying billing's operator authentication middleware.
pub(crate) fn grpc() -> Router<Shared> {
    Router::new().route(
        &format!("/{}/{{method}}", BillingServer::<Operator>::NAME),
        post(serve),
    )
}

async fn serve(
    State(state): State<Shared>,
    axum::Extension(access): axum::Extension<Access>,
    req: HttpRequest,
) -> HttpResponse {
    let media = req
        .headers()
        .get(header::CONTENT_TYPE)
        .and_then(|v| v.to_str().ok())
        .unwrap_or_default()
        .split(';')
        .next()
        .unwrap_or_default()
        .trim();
    if req.version() != Version::HTTP_2
        || !matches!(media, "application/grpc" | "application/grpc+proto")
    {
        return StatusCode::UNSUPPORTED_MEDIA_TYPE.into_response();
    }
    let Ok(response) = BillingServer::new(Operator(state, access))
        .max_decoding_message_size(262144)
        .call(req)
        .await;
    response.into_response()
}

fn grpc_error(code: StatusCode) -> Status {
    match code {
        StatusCode::BAD_REQUEST | StatusCode::UNPROCESSABLE_ENTITY => {
            Status::invalid_argument("invalid billing request")
        }
        StatusCode::UNAUTHORIZED => Status::unauthenticated("authentication required"),
        StatusCode::FORBIDDEN => Status::permission_denied("billing operation denied"),
        StatusCode::NOT_FOUND => Status::not_found("billing resource not found"),
        StatusCode::CONFLICT => Status::failed_precondition("billing state changed"),
        StatusCode::TOO_MANY_REQUESTS => Status::resource_exhausted("request limit exceeded"),
        StatusCode::SERVICE_UNAVAILABLE | StatusCode::BAD_GATEWAY | StatusCode::GATEWAY_TIMEOUT => {
            Status::unavailable("billing provider unavailable")
        }
        _ => Status::internal("billing operation failed"),
    }
}

impl Operator {
    async fn call<T: DeserializeOwned>(
        &self,
        method: &str,
        input: Value,
    ) -> Result<Response<T>, Status> {
        let reply = dispatch(&self.0, self.1, method, input)
            .await
            .map_err(grpc_error)?;
        serde_json::from_value(reply)
            .map(Response::new)
            .map_err(|_| Status::internal("unexpected billing response"))
    }
}

#[tonic::async_trait]
impl Billing for Operator {
    async fn get_configuration(
        &self,
        _: Request<Empty>,
    ) -> Result<Response<wire::Configuration>, Status> {
        self.call("configuration_get", json!({})).await
    }
    async fn replace_configuration(
        &self,
        r: Request<wire::Configuration>,
    ) -> Result<Response<wire::Configuration>, Status> {
        self.call("configuration_replace", json!(r.into_inner()))
            .await
    }
    async fn change_plan(
        &self,
        req: Request<wire::ChangePlanRequest>,
    ) -> Result<Response<wire::ChangePlanReceipt>, Status> {
        self.call("change_plan", json!(req.into_inner())).await
    }
    async fn cancel(
        &self,
        req: Request<wire::CancellationRequest>,
    ) -> Result<Response<wire::CancellationReceipt>, Status> {
        self.call("cancel", json!(req.into_inner())).await
    }
    async fn reconcile(
        &self,
        r: Request<wire::ReconcileRequest>,
    ) -> Result<Response<wire::PaymentStatus>, Status> {
        self.call("reconcile", json!(r.into_inner())).await
    }
    async fn get_status(&self, _: Request<Empty>) -> Result<Response<BillingStatus>, Status> {
        self.call("status", json!({})).await
    }

    async fn update_settings(&self, req: Request<Settings>) -> Result<Response<Empty>, Status> {
        let s = req.into_inner();
        let (Some(checkout), Some(portal)) = (s.checkout_enabled, s.portal_enabled) else {
            return Err(Status::invalid_argument("both settings are required"));
        };
        if s.revision <= 0 {
            return Err(Status::invalid_argument("missing settings revision"));
        }
        self.call(
            "settings",
            json!({
                "checkout_enabled": checkout, "portal_enabled": portal, "revision": s.revision
            }),
        )
        .await
    }

    async fn list_products(&self, _: Request<Empty>) -> Result<Response<ProductList>, Status> {
        self.call("products_list", json!({})).await
    }

    async fn create_product(
        &self,
        req: Request<CreateProductRequest>,
    ) -> Result<Response<Product>, Status> {
        let p = req.into_inner();
        if p.sale_mode() == SaleMode::Unspecified || p.checkout_ui() == CheckoutUi::Unspecified {
            return Err(Status::invalid_argument("invalid sale mode or checkout UI"));
        }
        self.call(
            "products_create",
            json!({
                "name": p.name,
                "unit_amount": p.unit_amount,
                "tax_code": p.tax_code,
                "sale_mode": p.sale_mode(),
                "checkout_ui": p.checkout_ui(),
                "attempt_key": p.attempt_key
            }),
        )
        .await
    }

    async fn checkout(&self, req: Request<CheckoutRequest>) -> Result<Response<Session>, Status> {
        let c = req.into_inner();
        if c.buyer_kind() == BuyerKind::Unspecified {
            return Err(Status::invalid_argument("invalid buyer kind"));
        }
        self.call(
            "checkout",
            json!({
                "billing_account": c.billing_account,
                "offer": c.offer,
                "revision": c.revision,
                "buyer_kind": c.buyer_kind(),
                "invoice_country": c.invoice_country,
                "expected_currency":c.expected_currency,
                "expected_unit_amount":c.expected_unit_amount,
                "attempt_key": c.attempt_key
            }),
        )
        .await
    }

    async fn portal(&self, req: Request<PortalRequest>) -> Result<Response<Session>, Status> {
        let p = req.into_inner();
        self.call(
            "portal",
            json!({
                "billing_account": p.billing_account, "attempt_key": p.attempt_key
            }),
        )
        .await
    }
}

#[cfg(test)]
pub(crate) async fn exercise_grpc(base: &str, token: &str) {
    use tonic::Code;
    use wire::billing_client::BillingClient;
    let mut anonymous = BillingClient::connect(base.to_owned()).await.unwrap();
    assert_eq!(
        anonymous.get_status(Empty {}).await.unwrap_err().code(),
        Code::Unauthenticated
    );
    let mut invalid_auth = Request::new(Empty {});
    invalid_auth
        .metadata_mut()
        .insert("authorization", "Bearer invalid".parse().unwrap());
    assert_eq!(
        anonymous.get_status(invalid_auth).await.unwrap_err().code(),
        Code::Unauthenticated
    );
    let channel = tonic::transport::Endpoint::from_shared(base.to_owned())
        .unwrap()
        .connect()
        .await
        .unwrap();
    let mut auth = format!("Bearer {token}")
        .parse::<tonic::metadata::MetadataValue<_>>()
        .unwrap();
    auth.set_sensitive(true);
    let mut client = BillingClient::with_interceptor(channel, move |mut req: Request<()>| {
        req.metadata_mut().insert("authorization", auth.clone());
        Ok(req)
    });
    let status = client.get_status(Empty {}).await.unwrap().into_inner();
    assert_eq!(status.environment, "test");
    assert_eq!(status.account, "acct_SANDBOX");
    assert!(status.authorized && status.connect);
    let current = status.settings.unwrap();
    assert_eq!(current.checkout_enabled, Some(true));
    assert_eq!(current.portal_enabled, Some(true));
    let stale = Settings {
        revision: current.revision - 1,
        ..current
    };
    assert_eq!(
        client.update_settings(stale).await.unwrap_err().code(),
        Code::FailedPrecondition
    );
    let partial = Settings {
        checkout_enabled: None,
        ..current
    };
    assert_eq!(
        client.update_settings(partial).await.unwrap_err().code(),
        Code::InvalidArgument
    );
    assert!(status.catalog_enabled);
    client.update_settings(current).await.unwrap();
    let updated = client.get_status(Empty {}).await.unwrap().into_inner();
    assert_eq!(updated.settings.unwrap().revision, current.revision + 1);
    let product = CreateProductRequest {
        name: "Cloud Hosting".into(),
        unit_amount: 900,
        tax_code: "txcd_10701100".into(),
        sale_mode: SaleMode::Direct.into(),
        checkout_ui: CheckoutUi::Hosted.into(),
        attempt_key: "product_123456789".into(),
    };
    let product = client.create_product(product).await.unwrap().into_inner();
    let listed = client.list_products(Empty {}).await.unwrap().into_inner();
    assert_eq!(product.id, "prod_SANDBOX");
    assert_eq!(listed.products, [product]);
    let invalid = CreateProductRequest {
        sale_mode: 99,
        ..Default::default()
    };
    assert_eq!(
        client.create_product(invalid).await.unwrap_err().code(),
        Code::InvalidArgument
    );
    // Reuse the HTTP attempts to verify both protocols share idempotency.
    let config = client
        .get_configuration(Empty {})
        .await
        .unwrap()
        .into_inner();
    assert_eq!(config.account, "acct_SANDBOX");
    let mut stale = config.clone();
    stale.revision = 0;
    assert_eq!(
        client
            .replace_configuration(stale)
            .await
            .unwrap_err()
            .code(),
        Code::FailedPrecondition
    );
    let status = client
        .reconcile(wire::ReconcileRequest {
            session_id: "cs_test_fixture".into(),
            billing_account: "10001".into(),
            attempt_key: "attempt_123456789".into(),
        })
        .await
        .unwrap()
        .into_inner();
    assert!(status.paid && status.active);
    let checkout = CheckoutRequest {
        expected_unit_amount: Some(900),
        expected_currency: Some("eur".into()),
        billing_account: "10001".into(),
        offer: "hosting".into(),
        revision: 1,
        buyer_kind: BuyerKind::Consumer.into(),
        invoice_country: "DE".into(),
        attempt_key: "attempt_123456789".into(),
    };
    let result = client.checkout(checkout).await.unwrap().into_inner();
    assert_eq!(result.id, "cs_test_fixture");
    assert!(result.url.is_some() && result.client_secret.is_none());
    let portal = PortalRequest {
        billing_account: "10001".into(),
        attempt_key: "attempt_123456789".into(),
    };
    let result = client.portal(portal).await.unwrap().into_inner();
    assert_eq!(result.id, "bps_fixture");
    assert!(result.url.is_some() && result.client_secret.is_none());
}

#[cfg(test)]
pub(crate) async fn exercise_managed_grpc(base: &str, operator: &str, billing: &str) {
    use tonic::Code;
    use wire::billing_client::BillingClient;
    let channel = tonic::transport::Endpoint::from_shared(base.to_owned())
        .unwrap()
        .connect()
        .await
        .unwrap();
    for (key, is_billing) in [(operator, false), (billing, true)] {
        let mut auth = format!("Bearer {key}")
            .parse::<tonic::metadata::MetadataValue<_>>()
            .unwrap();
        auth.set_sensitive(true);
        let mut client =
            BillingClient::with_interceptor(channel.clone(), move |mut req: Request<()>| {
                req.metadata_mut().insert("authorization", auth.clone());
                Ok(req)
            });
        let receipt = client
            .cancel(wire::CancellationRequest {
                session_id: "cs_test_fixture".into(),
                billing_account: "10001".into(),
                attempt_key: "attempt_123456789".into(),
                operation_id: "cancel_123456789".into(),
            })
            .await;
        if is_billing {
            assert!(receipt.unwrap().into_inner().cancel_at_period_end);
            assert_eq!(
                client.get_configuration(Empty {}).await.unwrap_err().code(),
                Code::PermissionDenied
            );
        } else {
            assert_eq!(receipt.unwrap_err().code(), Code::PermissionDenied);
            assert!(
                client
                    .get_status(Empty {})
                    .await
                    .unwrap()
                    .into_inner()
                    .billing_managed
            );
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use prost::Message;

    #[test]
    fn product_modes_and_integer_amounts_roundtrip() {
        let p: Product = serde_json::from_value(json!({
            "id": "9007199254740993", "name":"Test", "unit_amount": 9007199254740993_u64,
            "currency":"eur","tax_code":"txcd_10701100","sale_mode":"managed_payments",
            "checkout_ui":"elements","stripe_price":"price_test","revision":1
        }))
        .unwrap();
        assert_eq!(p.sale_mode(), SaleMode::ManagedPayments);
        assert_eq!(p.checkout_ui(), CheckoutUi::Elements);
        assert_eq!(p.unit_amount, 9007199254740993);
        assert_eq!(Product::decode(p.encode_to_vec().as_slice()).unwrap(), p);
        assert_eq!(json!(p.sale_mode()), "managed_payments");
        assert_eq!(json!(p.checkout_ui()), "elements");
        assert_eq!(json!(BuyerKind::Consumer), "consumer");
    }

    #[test]
    fn elements_session_does_not_require_a_hosted_url() {
        let session: Session = serde_json::from_value(json!({
            "id":"cs_test_fixture","client_secret":"fixture","ui_mode":"elements"
        }))
        .unwrap();
        assert!(session.url.is_none());
        assert_eq!(session.ui_mode.as_deref(), Some("elements"));
        assert!(session.client_secret.is_some());
        assert!(!format!("{session:?}").contains("fixture"));
    }
}
