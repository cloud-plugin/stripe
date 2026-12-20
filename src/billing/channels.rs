use super::*;
use axum::{
    body::Body,
    extract::ws::{Message, WebSocketUpgrade},
};
use rmcp::{
    ErrorData, RoleServer, ServerHandler,
    model::*,
    service::RequestContext,
    transport::streamable_http_server::{
        StreamableHttpServerConfig, StreamableHttpService, session::local::LocalSessionManager,
    },
};
use tower::ServiceExt;

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Command {
    id: String,
    method: String,
    params: Value,
}

pub(super) async fn websocket(
    State(b): State<Shared>,
    Extension(access): Extension<Access>,
    headers: HeaderMap,
    ws: WebSocketUpgrade,
) -> Result<Response, Status> {
    if headers.contains_key(header::ORIGIN) {
        return Err(Status::FORBIDDEN);
    }
    Ok(ws
        .max_message_size(262144)
        .max_frame_size(262144)
        .on_upgrade(move |mut socket| async move {
            while let Ok(Some(Ok(message))) =
                tokio::time::timeout(Duration::from_secs(300), socket.recv()).await
            {
                let text = match message {
                    Message::Text(text) => text,
                    Message::Ping(_) | Message::Pong(_) => continue,
                    _ => break,
                };
                let reply = match serde_json::from_str::<Command>(&text) {
                    Ok(cmd) if !cmd.id.is_empty() && cmd.id.len() <= 128 => {
                        match dispatch(&b, access, &cmd.method, cmd.params).await {
                            Ok(result) => json!({"id":cmd.id,"result":result}),
                            Err(status) => json!({"id":cmd.id,"error":{"status":status.as_u16()}}),
                        }
                    }
                    _ => json!({"id":null,"error":{"status":400}}),
                };
                if socket
                    .send(Message::Text(reply.to_string().into()))
                    .await
                    .is_err()
                {
                    break;
                }
            }
        }))
}

#[derive(Clone)]
struct Tools(Shared, Access);
#[derive(schemars::JsonSchema, Deserialize)]
#[serde(deny_unknown_fields)]
struct Empty {}

fn tools(access: Access) -> Vec<Tool> {
    fn tool<T: schemars::JsonSchema>(name: &'static str, description: &'static str) -> Tool {
        let schema = json!(schemars::schema_for!(T));
        Tool::new(name, description, schema.as_object().unwrap().clone())
    }
    vec![
        tool::<Empty>(
            "stripe_configuration_get",
            "Read this installation's non-secret settings, mappings and revision.",
        ),
        tool::<configuration::Snapshot>(
            "stripe_configuration_replace",
            "Replace the Stripe policy using the complete configuration returned by stripe_configuration_get. Credentials must be a provisioned alias.",
        ),
        tool::<schedule::Change>("stripe_change_plan","Schedule a direct monthly subscription price change at the next billing boundary."),
        tool::<reconcile::Cancellation>("stripe_cancel","Schedule cancellation at the end of the current billing period using an existing checkout and a unique operation ID."),
        tool::<reconcile::QuerySession>(
            "stripe_reconcile",
            "Refresh a persisted payment attempt from Stripe, including subscription and latest invoice.",
        ),
        tool::<Empty>(
            "stripe_status",
            "Read this installation's Stripe sandbox status.",
        ),
        tool::<Settings>(
            "stripe_settings",
            "Replace both installation switches using the current revision.",
        ),
        tool::<Empty>(
            "stripe_products_list",
            "List products created through this installation.",
        ),
        tool::<catalog::Create>(
            "stripe_products_create",
            "Create a monthly EUR sandbox product. Amount is in cents. Managed Payments requires direct authentication and hosted Checkout.",
        ),
        tool::<Purchase>(
            "stripe_checkout",
            "Create a test subscription session. Session credentials are only returned in client metadata.",
        ),
        tool::<Portal>(
            "stripe_portal",
            "Create a test billing portal session. The private URL is only returned in client metadata.",
        ),
    ].into_iter().filter(|t|access.allows(t.name.trim_start_matches("stripe_"))).map(|mut tool|{
        if access==Access::Billing && tool.name=="stripe_checkout" {
            let schema=Arc::make_mut(&mut tool.input_schema);
            if let Some(required)=schema.get_mut("required").and_then(Value::as_array_mut){
               required.extend([json!("expected_unit_amount"),json!("expected_currency")]);
            }
        }
        tool
    }).collect()
}

/// Generate UI input definitions from the same Rust types used by the transports.
pub(super) async fn describe(Extension(access): Extension<Access>) -> Json<Value> {
    let actions = tools(access)
        .into_iter()
        .map(|t| {
            (
                t.name.trim_start_matches("stripe_").to_owned(),
                Value::Object((*t.input_schema).clone()),
            )
        })
        .collect::<BTreeMap<_, _>>();
    Json(
        json!({"version":1,"actions":actions,"environment":"test","capabilities":{
            "direct":["hosted","elements"],"managed_payments":["hosted"],"managed_payments_with_connect":false,
            "catalog":{"currency":"eur","interval":"month","tax_behavior":"inclusive"}
        }}),
    )
}
impl ServerHandler for Tools {
    fn get_info(&self) -> ServerConfig {
        ServerConfig::new(ServerCapabilities::builder().enable_tools().build()).with_server_info(
            Implementation::new("spitzli-stripe", env!("CARGO_PKG_VERSION")),
        )
    }
    async fn list_tools(
        &self,
        _: Option<PaginatedRequestParams>,
        _: RequestContext<RoleServer>,
    ) -> Result<ListToolsResult, ErrorData> {
        Ok(ListToolsResult::with_all_items(tools(self.1)))
    }
    fn get_tool(&self, name: &str) -> Option<Tool> {
        tools(self.1).into_iter().find(|t| t.name == name)
    }
    async fn call_tool(
        &self,
        req: CallToolRequestParams,
        _: RequestContext<RoleServer>,
    ) -> Result<CallToolResponse, ErrorData> {
        let method = req
            .name
            .strip_prefix("stripe_")
            .filter(|_| self.get_tool(&req.name).is_some())
            .ok_or_else(|| ErrorData::invalid_params("Unknown tool", None))?;
        let input = Value::Object(req.arguments.unwrap_or_default());
        let reply = match dispatch(&self.0, self.1, method, input).await {
            Ok(data) if matches!(method, "checkout" | "portal") => {
                CallToolResult::structured(json!({"id":data["id"]})).with_meta(Some(MetaObject(
                    JsonObject::from_iter([("spitzli.cloud/session".to_owned(), data)]),
                )))
            }
            Ok(data) => CallToolResult::structured(data),
            Err(code) => CallToolResult::structured_error(json!({"status":code.as_u16()})),
        };
        Ok(reply.into())
    }
}
pub(super) async fn mcp(
    State(b): State<Shared>,
    Extension(access): Extension<Access>,
    req: axum::extract::Request,
) -> Result<Response, Status> {
    if req.headers().contains_key(header::ORIGIN) {
        return Err(Status::FORBIDDEN);
    }
    let config = StreamableHttpServerConfig::default()
        .with_legacy_session_mode(false)
        .with_json_response(true)
        .with_max_request_body_bytes(262144);
    let service = StreamableHttpService::new(
        move || Ok(Tools(b.clone(), access)),
        Arc::new(LocalSessionManager::default()),
        config,
    );
    service
        .oneshot(req)
        .await
        .map(|response| response.map(Body::new))
        .map_err(|_| DOWN)
}
